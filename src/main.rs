//! rwl — a dynamic Wayland window manager, rewritten in Rust using Smithay.
//!
//! Entry point: parses CLI arguments, sets up tracing, creates the compositor
//! state and the udev/DRM backend, then runs the calloop event loop.

// Multiple versions of the crates below remain in the resolved graph, but none
// of them can be unified from rwl's side:
//   - rustix 0.38/1.x, linux-raw-sys 0.4/0.9/0.12, getrandom 0.3/0.4: pinned by
//     smithay's own Cargo.toml (drm 0.14 → rustix 0.38, drm-sys 0.8 → linux-raw-sys
//     0.9, rand 0.9/tempfile → getrandom). They clear when smithay bumps those.
//   - The rest (thiserror 1, jni-sys, windows-sys 0.48, hermit-abi 0.3, r-efi,
//     redox_syscall, wit-bindgen, hashbrown 0.15, …) exist only on non-Linux
//     targets (Android/Windows/Redox/wasm/UEFI) via winit's platform stacks.
#![allow(clippy::multiple_crate_versions)]

pub mod actions;
pub mod backend;
pub mod config;
pub mod error;
pub mod grab;
pub mod handlers;
pub mod ipc;
pub mod monitor;
pub mod render;
pub mod features;
pub mod state;
pub mod window;

#[cfg(feature = "bar")]
use std::sync::Arc;

use smithay::reexports::calloop::EventLoop;
use smithay::reexports::wayland_server::Display;

use error::Result;
use state::Rwl;

// ---------------------------------------------------------------------------
// Entry point
// ---------------------------------------------------------------------------

fn main() {
    // `doas rwl __chkpwd`: root-side unlock password check for the native lock
    // (FreeBSD/NetBSD). Must run before anything else touches the environment.
    #[cfg(all(feature = "lock", any(target_os = "freebsd", target_os = "netbsd")))]
    if std::env::args().nth(1).as_deref() == Some(features::lock::CHKPWD_ARG) {
        std::process::exit(features::lock::chkpwd_main());
    }

    // Handle `rwl msg …` before any compositor initialisation.
    #[cfg(feature = "ipc")]
    {
        let argv: Vec<String> = std::env::args().collect();
        if argv.get(1).map(String::as_str) == Some("msg") {
            features::ipc::run(&argv[2..]);
            return;
        }
    }

    let args = parse_args();
    init_tracing(args.log_filter);
    config::init();

    if let Err(e) = run(args.startup_cmd) {
        tracing::error!("Fatal error: {}", e);
        std::process::exit(1);
    }
}

// ---------------------------------------------------------------------------
// Compositor main loop
// ---------------------------------------------------------------------------

#[allow(clippy::too_many_lines)]
fn run(startup_cmd: Option<String>) -> Result<()> {
    // XDG_RUNTIME_DIR is required to create the Wayland socket.
    if std::env::var_os("XDG_RUNTIME_DIR").is_none() {
        return Err(error::RwlError::Backend(
            "XDG_RUNTIME_DIR is not set — cannot create Wayland socket".into(),
        ));
    }

    let mut event_loop: EventLoop<'static, Rwl> =
        EventLoop::try_new().map_err(|e| error::RwlError::EventLoop(e.to_string()))?;
    let loop_handle = event_loop.handle();
    let loop_signal = event_loop.get_signal();

    let display: Display<Rwl> =
        Display::new().map_err(|e| error::RwlError::Display(e.to_string()))?;

    let mut state = Rwl::new(display, loop_handle.clone(), loop_signal)?;

    // Register the background wallpaper decoder before any output is added, so
    // the startup `on_startup` / per-tag hooks can preload images off-thread.
    #[cfg(feature = "wallpaper")]
    features::wallpaper::init_decoder(&loop_handle);

    // Select backend: when the `winit` feature is enabled and we are running
    // nested inside an existing compositor, use winit; otherwise use udev/DRM.
    #[cfg(feature = "winit")]
    {
        let is_nested = std::env::var_os("WAYLAND_DISPLAY").is_some()
            || std::env::var_os("DISPLAY").is_some();
        if is_nested {
            tracing::info!("Nested environment detected — using winit backend");
            let winit_data = features::winit::init(&loop_handle, &state.display_handle)?;
            let output = winit_data.output.clone();
            state.backend = Some(backend::BackendData::Winit(Box::new(winit_data)));
            state.output_added(&output);
            // output_added() applies the MonitorRule transform (defaults to Normal).
            // For the EGL/winit backend, Flipped180 is required: the GlesRenderer's
            // built-in flip180 would otherwise produce an upside-down image when the
            // parent compositor composites the EGL surface without any additional flip.
            output.change_current_state(
                None,
                Some(smithay::utils::Transform::Flipped180),
                None,
                None,
            );
            // Kick off the first frame so WinitEvent::Redraw starts firing.
            if let Some(backend::BackendData::Winit(ref data)) = state.backend {
                data.gfx.window().request_redraw();
            }
        } else {
            tracing::info!("No nested compositor detected — using udev/DRM backend");
            let udev_data = backend::udev::init(&loop_handle, &state.display_handle)?;
            state.backend = Some(backend::BackendData::Udev(Box::new(udev_data)));
        }
    }
    #[cfg(not(feature = "winit"))]
    {
        let is_nested = std::env::var_os("WAYLAND_DISPLAY").is_some()
            || std::env::var_os("DISPLAY").is_some();
        if is_nested {
            eprintln!(
                "rwl: a Wayland compositor is already running, \
                 support for nested (winit) mode is disabled in this build."
            );
            std::process::exit(1);
        }
        tracing::info!("Using udev/DRM backend");
        // init() stores existing DRM devices in pending_devices; they will be
        // opened once SessionEvent::ActivateSession fires (first event loop tick).
        let udev_data = backend::udev::init(&loop_handle, &state.display_handle)?;
        state.backend = Some(backend::BackendData::Udev(Box::new(udev_data)));
    }

    state.init_input();

    // The child-process environment — Wayland socket, desktop identity, cursor
    // theme/size, RWL_SOCK, and DISPLAY stripping — is applied per-spawn via
    // `Rwl::configure_child` instead of mutating this process's environment.
    // Global `set_var`/`remove_var` are unsound off the main thread (they race
    // with any thread reading the environment, e.g. the bar thread) and are
    // `unsafe` under edition 2024.
    tracing::info!("WAYLAND_DISPLAY={}", state.socket_name);

    // WM IPC socket — exported to children as RWL_SOCK so `rwl msg` can reach it.
    #[cfg(feature = "ipc")]
    {
        state.rwl_sock = features::ipc::server::register(&loop_handle);
        if let Some(ref path) = state.rwl_sock {
            tracing::info!("RWL_SOCK={}", path.display());
        }
    }

    // Embedded bar — starts in a background thread, connects back to the
    // compositor's Wayland socket as a client.  Started *before* the XWayland
    // wait below so it doesn't sit behind XWayland's (up to 1.5 s) boot: the
    // pump there already services the bar's connection, so the bar is mapped
    // by the time startup finishes.  Its DISPLAY for launched X11 apps is set
    // later via `bar::set_display` once XWayland reports ready.
    // Only runs when no external bar (`-s` startup command or `bar_cmd`) will
    // take the IPC pipe.  A pipe is created so the compositor's IPC status
    // lines reach the bar thread.
    #[cfg(feature = "bar")]
    {
        let external_bar = startup_cmd.is_some()
            || config::get().bar_cmd.as_ref().is_some_and(|argv| !argv.is_empty());
        if !external_bar && state.ipc_out.is_none() {
            match std::io::pipe() {
                Ok((reader, writer)) => {
                    state.ipc_out = Some(writer);
                    features::bar::start(reader, config::get().bar.clone(), state.socket_name.clone(), Arc::clone(&state.bar_has_notification));
                }
                Err(e) => tracing::warn!("[bar] failed to create IPC pipe: {e}"),
            }
        }
    }

    // Start XWayland so X11 apps (Steam, Proton games, legacy tools) can connect.
    // Readiness arrives asynchronously once the event loop runs (below); the X11
    // window manager attaches then and `configure_child` starts exporting DISPLAY
    // to programs spawned afterwards.  We deliberately do NOT pump the event loop
    // here to wait for it — driving renders/clients mid-startup is fragile — so
    // autostart X11 apps launched in the same breath may miss DISPLAY on the very
    // first run; interactively-launched apps always get it.
    // Escape hatch: `RWL_NO_XWAYLAND=1 rwl` skips spawning XWayland entirely,
    // for isolating XWayland-related startup problems without a rebuild.
    #[cfg(feature = "xwayland")]
    if std::env::var_os("RWL_NO_XWAYLAND").is_none() {
        state.start_xwayland();
        // XWayland reports its DISPLAY asynchronously (a few hundred ms after
        // spawn).  Pump the event loop until it's ready — with a cap — so the
        // startup/autostart programs spawned just below inherit DISPLAY via
        // `configure_child`.  Without this, an X11 app (or a terminal that later
        // launches one, e.g. Steam) autostarted at login gets no DISPLAY and
        // fails with "Check your DISPLAY environment variable".  The pump exits
        // the instant DISPLAY arrives, so the cap only bites if XWayland stalls.
        let deadline = std::time::Instant::now() + std::time::Duration::from_millis(1500);
        while state.xdisplay.is_none() && std::time::Instant::now() < deadline {
            if let Err(e) =
                event_loop.dispatch(Some(std::time::Duration::from_millis(20)), &mut state)
            {
                tracing::warn!("event loop error while waiting for XWayland: {e}");
                break;
            }
            // Flush pending events to clients — XWayland can't finish its init
            // handshake (and therefore never reports Ready) until it receives our
            // replies.  `run()` does this in its post-dispatch callback; the pump
            // must do it too, or the loop below always times out.
            state.display_handle.flush_clients().ok();
        }
        if state.xdisplay.is_none() {
            tracing::warn!("XWayland not ready in time; autostart X11 apps may not get DISPLAY");
        }
    } else {
        tracing::info!("RWL_NO_XWAYLAND set — XWayland disabled");
    }

    if let Some(cmd) = startup_cmd {
        tracing::info!("Spawning startup command: {}", cmd);

        // Create a pipe: child reads status from its stdin; compositor writes
        // to ipc_out (the write end) instead of stdout.
        if let Ok((reader, writer)) = std::io::pipe() {
            let mut command = std::process::Command::new("/bin/sh");
            command.arg("-c").arg(&cmd).stdin(reader);
            state.configure_child(&mut command);
            match actions::spawn_reparented(&mut command) {
                Ok(()) => {
                    state.ipc_out = Some(writer);
                }
                Err(e) => {
                    tracing::warn!("Failed to spawn startup command: {}", e);
                }
            }
        } else {
            // pipe() failed — spawn without the pipe.
            let mut command = std::process::Command::new("/bin/sh");
            command.arg("-c").arg(&cmd);
            state.configure_child(&mut command);
            if let Err(e) = actions::spawn_reparented(&mut command) {
                tracing::warn!("Failed to spawn startup command: {}", e);
            }
        }
    }

    // bar_cmd from config — spawned with the IPC pipe on stdin so it receives
    // tag/layout/title updates, just like the CLI `-s` flag.  Only used when
    // `-s` was not already provided (to avoid creating two ipc_out writers).
    {
        // Snapshot config and drop the read guard before spawning: `spawn` /
        // `configure_child` acquire their own config read lock, and nested
        // `RwLock` reads on one thread are not reentrant-safe.
        let bar_cmd = config::get().bar_cmd.clone();
        #[cfg(feature = "startup-cmds")]
        let startup_cmds = config::get().startup_cmds.clone();

        if state.ipc_out.is_none()
            && let Some((prog, args)) = bar_cmd.as_ref().and_then(|argv| argv.split_first())
        {
            match std::io::pipe() {
                Ok((reader, writer)) => {
                    let mut command = std::process::Command::new(prog);
                    command.args(args).stdin(reader);
                    state.configure_child(&mut command);
                    match actions::spawn_reparented(&mut command) {
                        Ok(()) => { state.ipc_out = Some(writer); }
                        Err(e) => tracing::warn!("Failed to spawn bar_cmd: {e}"),
                    }
                }
                Err(e) => tracing::warn!("pipe() failed for bar_cmd: {e}"),
            }
        }

        // Startup commands from config (run once, independent of any tag).
        #[cfg(feature = "startup-cmds")]
        for cmd in &startup_cmds {
            state.spawn(cmd);
        }
    }

    // Push the current tag/layout/title state once, now that the status pipe is
    // wired up. A freshly-started bar draws its first frame before any event
    // (tag switch, window map, focus change) fires a status update, so without
    // this it stays blank until the user changes tag or opens a window. The
    // winit backend makes it worse: `output_added` ran before `ipc_out` was set,
    // so that monitor's initial status went to stdout instead of the bar.
    if state.ipc_out.is_some() {
        ipc::print_status(&mut state);
    }

    // Poll for title/app-id changes that arrive without a wl_surface.commit
    // (Firefox tab-switch pattern). 250 ms is imperceptible to users and avoids
    // the 60 wakeups/sec that a 16 ms event-loop timeout would cause when idle.
    //
    // On OpenBSD this same tick doubles as suspend/resume detection: apm (`zzz`)
    // emits no libseat session event, and OpenBSD's monotonic clock counts
    // suspended time, so the only reliable in-process signal is a wall-clock jump.
    // The timer cannot fire while the machine is suspended, so a gap between ticks
    // far larger than the 250 ms interval means we just resumed — re-initialise
    // input/DRM (across a suspend the pointer device `wsmouse` goes silent, killing
    // the cursor) exactly as `rwl msg resume` does. Normal operation keeps ticking
    // every 250 ms, so a multi-second gap only ever means suspend: no false
    // positives, and no dependency on the monotonic clock freezing.
    #[cfg(target_os = "openbsd")]
    let mut last_tick = std::time::SystemTime::now();
    loop_handle
        .insert_source(
            smithay::reexports::calloop::timer::Timer::from_duration(
                std::time::Duration::from_millis(250),
            ),
            move |_, (), state: &mut Rwl| {
                #[cfg(target_os = "openbsd")]
                {
                    let now = std::time::SystemTime::now();
                    if now.duration_since(last_tick).unwrap_or_default()
                        > std::time::Duration::from_secs(5)
                    {
                        tracing::info!(
                            "Resume from suspend detected (wall-clock jump) — re-initialising input/DRM"
                        );
                        state.ipc_resume();
                    }
                    last_tick = now;
                }
                state.check_toplevel_titles();
                smithay::reexports::calloop::timer::TimeoutAction::ToDuration(
                    std::time::Duration::from_millis(250),
                )
            },
        )
        .map_err(|e| error::RwlError::EventLoop(e.to_string()))?;

    event_loop
        .run(
            None,
            &mut state,
            |state| {
                // Apply any commands enqueued by Lua hooks during this iteration
                // (on_focus / on_tag_switch / on_title_change callbacks).
                #[cfg(feature = "hooks")]
                features::hooks::drain(state);
                state.display_handle.flush_clients().ok();
            },
        )
        .map_err(|e| error::RwlError::EventLoop(e.to_string()))?;

    // Pause DRM devices before state is dropped so Smithay's DrmAtomicSurface::drop()
    // sees the device as inactive and skips the restore-previous-state atomic commit
    // (which fails with EPERM when running without DRM master).
    if let Some(backend::BackendData::Udev(ref mut udev)) = state.backend {
        for dev in udev.devices.values_mut() {
            dev.drm.pause();
        }
    }

    #[cfg(feature = "ipc")]
    if let Some(path) = state.rwl_sock.take() {
        let _unused = std::fs::remove_file(path);
    }

    tracing::info!("rwl exiting");
    Ok(())
}

// ---------------------------------------------------------------------------
// CLI argument parsing
// ---------------------------------------------------------------------------

struct Args {
    startup_cmd: Option<String>,
    log_filter: &'static str,
}

fn parse_args() -> Args {
    let mut args_iter = std::env::args().skip(1);
    let mut startup_cmd: Option<String> = None;
    // Default: rwl's own logs at INFO, dependencies (smithay's chatty EGL/GL
    // extension dumps, per-context and keymap lines) silenced to WARN — clean,
    // dwl-style output.  `-v` shows dependency INFO too; `-d` enables DEBUG.
    let mut log_filter = "warn,rwl=info";

    while let Some(arg) = args_iter.next() {
        match arg.as_str() {
            "-s" => {
                startup_cmd = args_iter.next();
            }
            "-v" | "--verbose" => {
                log_filter = "info";
            }
            "-d" | "--debug" => {
                log_filter = "debug";
            }
            other => {
                eprintln!("Unknown argument: {other}");
                print_usage();
                std::process::exit(1);
            }
        }
    }

    Args { startup_cmd, log_filter }
}

fn print_usage() {
    eprintln!("Usage: rwl [-s <startup-cmd>] [-v] [-d]");
    eprintln!("  -s <cmd>   Run <cmd> after compositor starts");
    eprintln!("  -v         Verbose logging");
    eprintln!("  -d         Debug logging");
}

// ---------------------------------------------------------------------------
// Tracing initialisation
// ---------------------------------------------------------------------------

fn init_tracing(default_filter: &str) {
    use tracing_subscriber::EnvFilter;

    // RUST_LOG always wins; otherwise fall back to the CLI-derived default.
    let filter = EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| EnvFilter::new(default_filter));

    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_target(false)
        .with_writer(std::io::stderr)
        .init();
}
