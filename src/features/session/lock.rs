//! Thin native screen locker (`lock` feature).
//!
//! Unlike the `ext-session-lock-v1` path in [`crate::handlers::session_lock`]
//! (which lets an external client such as swaylock draw the lock screen), this
//! is a *built-in* locker: the compositor itself owns the locked session, draws
//! a minimal password-progress bar, and authenticates against PAM.
//!
//! Security model (paranoid by design):
//! * Reuses the existing `Rwl::locked` gate, so while a native lock is active
//!   the render path composites **only** cursor + black backdrop + this bar
//!   (never client/layer content), and screencopy is refused — see
//!   [`crate::handlers::screencopy`] and the security-hardening invariants.
//! * Keyboard focus is cleared to `None` on lock and every key is intercepted
//!   before it can reach a client (see [`crate::handlers::input`]); there is no
//!   unlock keybind — the *only* way out is a successful PAM authentication.
//! * The typed password never leaves this module as plaintext: it lives in a
//!   pre-allocated [`Zeroizing`] buffer (no reallocation ⇒ no stale copies in
//!   freed pages) and is zeroed on drop. The bar renders only its *length*.
//! * PAM runs on a worker thread — it blocks and deliberately delays on
//!   failure, which must never stall the calloop event loop. The result is fed
//!   back through a calloop channel.

use smithay::backend::renderer::element::solid::SolidColorRenderElement;
use smithay::backend::renderer::element::Id;
use smithay::backend::renderer::utils::CommitCounter;
use smithay::input::keyboard::keysyms as xkb;
use smithay::input::pointer::MotionEvent;
use smithay::output::Output;
use smithay::reexports::calloop::channel::{channel, Channel, Event as ChannelEvent, Sender};
use smithay::reexports::calloop::timer::{TimeoutAction, Timer};
use smithay::reexports::calloop::RegistrationToken;
use smithay::utils::{Physical, Point, Rectangle, Size, SERIAL_COUNTER};
use smithay::wayland::seat::WaylandFocus;
use zeroize::{Zeroize, Zeroizing};

use crate::state::Rwl;

/// Maximum password reservation. The buffer is allocated once at this capacity
/// and never grows, so `push` never reallocates and leaves no plaintext copy in
/// freed heap pages. Typed characters beyond this are ignored.
const PASSWORD_CAP: usize = 1024;

/// Number of typed characters that fill the progress bar completely. Chosen so
/// the bar keeps growing for realistic passwords without revealing the exact
/// length once it saturates.
const FILL_CHARS: usize = 24;

/// How long the red failure flash stays on screen before resetting to the
/// neutral typing state.
const FLASH_MS: u64 = 600;

/// Redraw interval for the auth "working" animation (~60 fps).
const ANIM_FRAME_MS: u64 = 16;

/// How long the auth bar takes to grow from empty to full while the PAM check
/// runs. Tuned to roughly track `pam_unix`'s default failure delay so the bar
/// completes about when a wrong password would turn it red.
const ANIM_FILL_MS: f64 = 2000.0;

/// Fill colour while typing.
const BLUE: [f32; 4] = [0.30, 0.52, 0.90, 1.0];

/// Fill colour while authenticating — a plain grey with no blue tint.
const NEUTRAL: [f32; 4] = [0.72, 0.72, 0.72, 1.0];

/// Fill colour for a rejected attempt.
const RED: [f32; 4] = [0.90, 0.16, 0.16, 1.0];

/// PAM service name. On NixOS this requires `security.pam.services.rwl-lock = {};`
/// (which wires up the standard `pam_unix` user-auth stack); without it every
/// authentication fails closed and the screen stays locked.
#[cfg(not(target_os = "openbsd"))]
const PAM_SERVICE: &str = "rwl-lock";

/// Hidden first argument that turns `rwl` into its own root-side password
/// checker (see [`chkpwd_main`]). FreeBSD/NetBSD `pam_unix` cannot read password
/// hashes from an unprivileged process (only root can read `/etc/master.passwd`)
/// and, unlike Linux, has no `unix_chkpwd` helper — so the compositor re-runs
/// itself through a narrow `doas` rule for each unlock attempt.
#[cfg(any(target_os = "freebsd", target_os = "netbsd"))]
pub(crate) const CHKPWD_ARG: &str = "__chkpwd";

/// Exit status of `rwl __chkpwd` when stdin is empty: a probe proving the
/// `doas` rule works, without attempting (or rate-limiting) a password check.
#[cfg(any(target_os = "freebsd", target_os = "netbsd"))]
const CHKPWD_PROBE_OK: i32 = 3;

/// `doas` locations: FreeBSD ports, then NetBSD pkgsrc.
#[cfg(any(target_os = "freebsd", target_os = "netbsd"))]
const DOAS_PATHS: [&str; 2] = ["/usr/local/bin/doas", "/usr/pkg/bin/doas"];

/// Phase of the locked session, driving the bar colour.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Phase {
    /// Accepting keystrokes.
    Typing,
    /// A PAM authentication is in flight on the worker thread.
    Authenticating,
    /// The last attempt was rejected; the bar flashes red until the timer fires.
    Failed,
}

/// Live state for a native lock session. Held in `Rwl::native_lock` only while
/// locked; dropping it zeroes the password.
pub(crate) struct LockState {
    /// Login name to authenticate against, captured once at lock time.
    user: String,
    /// Typed password. Never rendered; only its length feeds the bar.
    password: Zeroizing<String>,
    /// Current phase.
    phase: Phase,
    /// Monotonic generation, bumped on every visible change so the damage
    /// tracker sees a new commit for the (stable-id) bar elements only when the
    /// bar actually changed.
    generation: usize,
    /// When the in-flight PAM check started, driving the left→right "working"
    /// animation. `None` unless a check is running.
    auth_started: Option<std::time::Instant>,
    /// Sender handed to PAM worker threads; the paired receiver is registered in
    /// the event loop (see `auth_source`).
    tx: Sender<bool>,
    /// Loop registration for the auth-result channel; removed on unlock.
    auth_source: RegistrationToken,
    /// One-shot timer that clears the red failure flash, if pending.
    flash_timer: Option<RegistrationToken>,
    /// Repeating timer that redraws the auth "working" animation, if running.
    anim_timer: Option<RegistrationToken>,
}

// Manual Debug so the password is never printed, even accidentally, via a
// `{:?}` on `Rwl`.
impl std::fmt::Debug for LockState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LockState")
            .field("password_len", &self.password.chars().count())
            .field("phase", &self.phase)
            .finish_non_exhaustive()
    }
}

impl LockState {
    /// Append a printable character, ignoring input once the buffer is at
    /// capacity or a PAM check is already running.
    fn push(&mut self, c: char) {
        if self.phase == Phase::Authenticating || self.password.len() >= PASSWORD_CAP {
            return;
        }
        self.password.push(c);
        self.generation = self.generation.wrapping_add(1);
    }

    /// Remove the last character.
    fn backspace(&mut self) {
        if self.phase == Phase::Authenticating {
            return;
        }
        self.password.pop();
        self.generation = self.generation.wrapping_add(1);
    }

    /// Discard the whole buffer (Escape) without unlocking, wiping the bytes
    /// (including spare capacity) rather than merely truncating. No reallocation
    /// ever happens (buffer is pre-sized to `PASSWORD_CAP`), so this leaves no
    /// plaintext copy behind.
    fn clear(&mut self) {
        if self.phase == Phase::Authenticating {
            return;
        }
        self.password.zeroize();
        self.generation = self.generation.wrapping_add(1);
    }

    /// Hand the current password to a PAM worker thread. The buffer is *moved*
    /// out (replaced by a fresh pre-sized one) so this state never holds the
    /// plaintext during the check, and the worker zeroes it on drop.
    fn submit(&mut self) {
        if self.phase == Phase::Authenticating || self.password.is_empty() {
            return;
        }
        self.phase = Phase::Authenticating;
        self.auth_started = Some(std::time::Instant::now());
        self.generation = self.generation.wrapping_add(1);

        let password =
            std::mem::replace(&mut self.password, Zeroizing::new(String::with_capacity(PASSWORD_CAP)));
        let tx = self.tx.clone();
        let user = self.user.clone();
        std::thread::spawn(move || {
            let ok = authenticate(&user, &password);
            // `password` (Zeroizing) is dropped and wiped here.
            let _ = tx.send(ok);
        });
    }
}

/// Engage the native lock. No-op if the session is already locked (by either a
/// native lock or an external `ext-session-lock-v1` client), so the two schemes
/// can never coexist.
pub(crate) fn lock(state: &mut Rwl) {
    if state.locked || state.native_lock.is_some() {
        return;
    }

    // OpenBSD: refuse to lock if the user cannot run the password helper — the
    // screen would lock with no possible way to unlock. Warn on the bar instead.
    #[cfg(target_os = "openbsd")]
    if !can_bsd_auth() {
        tracing::warn!(
            "[lock] refusing to lock: cannot exec login_passwd (add your user to the 'auth' group)"
        );
        #[cfg(feature = "bar")]
        {
            let user = current_user().unwrap_or_else(|| "<username>".to_owned());
            crate::features::shell::bar::send_bar_command(&format!(
                "all title 5 #ff3333 Add your user to the auth group: doas usermod -G auth {user}"
            ));
        }
        return;
    }

    // FreeBSD/NetBSD: refuse to lock unless the `doas` password check works —
    // otherwise every attempt would fail and trap the session.
    #[cfg(any(target_os = "freebsd", target_os = "netbsd"))]
    if let Err(reason) = can_chkpwd() {
        tracing::warn!("[lock] refusing to lock: {reason}");
        #[cfg(feature = "bar")]
        crate::features::shell::bar::send_bar_command(&format!(
            "all title 5 #ff3333 Lock disabled: {reason} (see docs/freebsd.md)"
        ));
        return;
    }

    // Linux: refuse to lock if libpam could not load one of the stack's modules.
    // A failed module load is silent and fails *closed*: e.g. after a system
    // upgrade, an rwl built against an older glibc cannot dlopen the new
    // `pam_unix.so`, so every password is rejected instantly and the session is
    // trapped behind the lock.
    #[cfg(target_os = "linux")]
    if let Err(reason) = check_pam_modules() {
        tracing::warn!("[lock] refusing to lock: {reason}");
        #[cfg(feature = "bar")]
        crate::features::shell::bar::send_bar_command(&format!(
            "all title 5 #ff3333 Lock disabled: {reason} (rebuild rwl)"
        ));
        return;
    }

    let (tx, channel): (Sender<bool>, Channel<bool>) = channel();
    let Ok(auth_source) = state.loop_handle.insert_source(channel, |event, (), state| {
        if let ChannelEvent::Msg(ok) = event {
            on_auth_result(state, ok);
        }
    }) else {
        tracing::warn!("[lock] failed to register auth channel; not locking");
        return;
    };

    state.native_lock = Some(LockState {
        user: current_user().unwrap_or_default(),
        password: Zeroizing::new(String::with_capacity(PASSWORD_CAP)),
        phase: Phase::Typing,
        generation: 0,
        auth_started: None,
        tx,
        auth_source,
        flash_timer: None,
        anim_timer: None,
    });
    state.locked = true;
    #[cfg(feature = "hooks")]
    crate::features::hooks::lock(state);

    // Abandon any in-progress pointer grab (e.g. locking mid-drag) so it cannot
    // resume against a client window after unlock. Input handlers ignore grabs
    // while locked anyway; this just clears the leftover mode.
    state.cursor_mode = crate::state::CursorMode::Normal;

    // Cancel any key-repeat left over from a held keybind so a repeating action
    // (e.g. a held spawn/focus binding) cannot keep firing behind the lock.
    if let Some(token) = state.key_repeat_timer.take() {
        state.loop_handle.remove(token);
    }
    state.key_repeat_action = None;

    // Strip keyboard focus from every client so no keystroke can reach one even
    // if the input interception were somehow bypassed.
    if let Some(kb) = state.keyboard.clone() {
        kb.set_focus(state, None, SERIAL_COUNTER.next_serial());
    }
    reevaluate_pointer(state);
    state.schedule_render();
}

/// Feed a key press into the locker. Called from the input handler while a
/// native lock is active; returns having fully consumed the key.
pub(crate) fn feed_key(state: &mut Rwl, keysym: u32, ch: Option<char>) {
    let Some(lock) = state.native_lock.as_mut() else {
        return;
    };
    match keysym {
        xkb::KEY_Return | xkb::KEY_KP_Enter => {
            // Diagnostics for "correct password rejected" reports: record the
            // modifier/lock state and typed length (never the content) so a stuck
            // modifier or dropped keys (e.g. after a suspend) shows up in the log.
            if lock.phase != Phase::Authenticating && !lock.password.is_empty() {
                let mods = state.keyboard.as_ref().map(smithay::input::keyboard::KeyboardHandle::modifier_state);
                if let Some(m) = mods {
                    tracing::info!(
                        "[lock] submitting {} chars (shift={} ctrl={} alt={} logo={} caps={} num={} pressed_keys={})",
                        lock.password.chars().count(), m.shift, m.ctrl, m.alt, m.logo, m.caps_lock, m.num_lock,
                        state.keyboard.as_ref().map_or(0, |kb| kb.pressed_keys().len()),
                    );
                }
            }
            lock.submit();
        }
        xkb::KEY_Escape => lock.clear(),
        xkb::KEY_BackSpace => lock.backspace(),
        _ => {
            if let Some(c) = ch
                && !c.is_control()
            {
                lock.push(c);
            }
        }
    }
    // A fresh submit just entered the Authenticating phase — start the left→right
    // "working" animation that runs until the PAM result arrives.
    let start_anim = state
        .native_lock
        .as_ref()
        .is_some_and(|l| l.phase == Phase::Authenticating && l.anim_timer.is_none());
    if start_anim {
        start_auth_animation(state);
    }
    state.schedule_render();
}

/// Register a repeating timer that redraws the auth "working" animation while a
/// PAM check is in flight, dropping itself once the phase leaves Authenticating.
fn start_auth_animation(state: &mut Rwl) {
    let frame = std::time::Duration::from_millis(ANIM_FRAME_MS);
    let token = state
        .loop_handle
        .insert_source(Timer::from_duration(frame), move |_, (), state| {
            let running = state.native_lock.as_mut().is_some_and(|lock| {
                if lock.phase == Phase::Authenticating {
                    lock.generation = lock.generation.wrapping_add(1);
                    true
                } else {
                    lock.anim_timer = None;
                    false
                }
            });
            state.schedule_render();
            if running {
                TimeoutAction::ToDuration(frame)
            } else {
                TimeoutAction::Drop
            }
        })
        .ok();
    if let Some(lock) = state.native_lock.as_mut() {
        lock.anim_timer = token;
    }
}

/// Handle a PAM result delivered from the worker thread.
fn on_auth_result(state: &mut Rwl, ok: bool) {
    if ok {
        unlock(state);
        return;
    }

    // Rejected: clear the buffer and flash red until the one-shot timer resets
    // the phase.
    let has_lock = state
        .native_lock
        .as_mut()
        .map(|lock| {
            lock.password.clear();
            lock.phase = Phase::Failed;
            lock.auth_started = None;
            lock.generation = lock.generation.wrapping_add(1);
        })
        .is_some();
    if !has_lock {
        return;
    }

    let timer = state
        .loop_handle
        .insert_source(
            Timer::from_duration(std::time::Duration::from_millis(FLASH_MS)),
            |_, (), state| {
                let reset = state.native_lock.as_mut().is_some_and(|lock| {
                    lock.flash_timer = None;
                    if lock.phase == Phase::Failed {
                        lock.phase = Phase::Typing;
                        lock.generation = lock.generation.wrapping_add(1);
                        true
                    } else {
                        false
                    }
                });
                if reset {
                    state.schedule_render();
                }
                TimeoutAction::Drop
            },
        )
        .ok();
    if let Some(lock) = state.native_lock.as_mut() {
        lock.flash_timer = timer;
    }
    state.schedule_render();
}

/// Tear down the native lock after a successful authentication and restore
/// input focus to the previously focused window.
fn unlock(state: &mut Rwl) {
    if let Some(lock) = state.native_lock.take() {
        state.loop_handle.remove(lock.auth_source);
        if let Some(timer) = lock.flash_timer {
            state.loop_handle.remove(timer);
        }
        if let Some(timer) = lock.anim_timer {
            state.loop_handle.remove(timer);
        }
        // `lock` (and its Zeroizing password) is wiped as it drops here.
    }
    state.locked = false;
    #[cfg(feature = "hooks")]
    crate::features::hooks::unlock(state);

    // Clear any keys held during the lock before focus returns to a client, or the
    // client sees the key as stuck-down (its release was swallowed by the lock) and
    // repeats it forever.
    state.release_all_pressed_keys();
    if let Some(kb) = state.keyboard.clone() {
        let surface = state
            .focused_window()
            .and_then(|w| w.wl_surface().map(std::borrow::Cow::into_owned));
        kb.set_focus(state, surface, SERIAL_COUNTER.next_serial());
    }
    reevaluate_pointer(state);
    state.schedule_render();
}

/// Re-run pointer focus so it routes correctly for the new locked/unlocked
/// state (mirrors [`crate::handlers::session_lock`]).
fn reevaluate_pointer(state: &mut Rwl) {
    if let Some(ptr) = state.pointer.clone() {
        let loc = ptr.current_location();
        let under = state.pointer_focus_under(loc);
        let serial = SERIAL_COUNTER.next_serial();
        #[allow(clippy::cast_possible_truncation)]
        let time_ms = std::time::Duration::from(state.clock.now()).as_millis() as u32;
        ptr.motion(state, under, &MotionEvent { location: loc, serial, time: time_ms });
        ptr.frame(state);
    }
}

/// Resolve the login name to authenticate against, from the compositor's own
/// environment (the logged-in user's session).
fn current_user() -> Option<String> {
    std::env::var("USER")
        .or_else(|_| std::env::var("LOGNAME"))
        .ok()
        .filter(|u| !u.is_empty())
}

/// Whether this user can actually authenticate via `bsd_auth` — i.e. can execute
/// the `login_passwd` helper, which is `setuid root, group auth, mode 0550`. Only
/// root and members of the `auth` group can run it; without it `auth_userokay`
/// always fails, so locking would trap the session with no way to unlock.
#[cfg(target_os = "openbsd")]
#[allow(unsafe_code)]
fn can_bsd_auth() -> bool {
    // SAFETY: `access` only reads the static NUL-terminated path and tests the
    // X_OK permission bit; it has no other effects.
    unsafe { libc::access(c"/usr/libexec/auth/login_passwd".as_ptr(), libc::X_OK) == 0 }
}

/// Blocking password check. Linux and other PAM targets check in-process (their
/// `pam_unix` has the setuid `unix_chkpwd` helper). Runs on a worker thread.
#[cfg(not(any(target_os = "openbsd", target_os = "freebsd", target_os = "netbsd")))]
fn authenticate(user: &str, password: &str) -> bool {
    pam_authenticate(user, password)
}

/// Blocking PAM password check. Fails closed on any error (missing service,
/// wrong password, PAM misconfiguration).
#[cfg(not(target_os = "openbsd"))]
fn pam_authenticate(user: &str, password: &str) -> bool {
    match pam::Authenticator::with_password(PAM_SERVICE) {
        Ok(mut auth) => {
            auth.get_handler().set_credentials(user, password);
            match auth.authenticate() {
                Ok(()) => true,
                Err(e) => {
                    tracing::warn!("[lock] PAM rejected unlock for {user:?} (service {PAM_SERVICE:?}): {e}");
                    false
                }
            }
        }
        Err(e) => {
            tracing::warn!("[lock] PAM init failed for service {PAM_SERVICE:?}: {e}");
            false
        }
    }
}

/// Try to load every absolute-path module in the `auth`/`account` stack of
/// `/etc/pam.d/<PAM_SERVICE>` (the phases `pam_authenticate` + `pam_acct_mgmt`
/// run), exactly as libpam would inside this process. Bare module names
/// (resolved by libpam's own search path) and optional `-` lines are skipped,
/// as are `include`/`substack` lines. A missing service file is not reported
/// here: libpam falls back to `other`, and the failure then shows up as a
/// rejected unlock with a logged PAM error.
#[cfg(target_os = "linux")]
#[allow(unsafe_code)]
fn check_pam_modules() -> Result<(), String> {
    let Ok(text) = std::fs::read_to_string(format!("/etc/pam.d/{PAM_SERVICE}")) else {
        return Ok(());
    };
    for line in text.lines() {
        let line = line.split('#').next().unwrap_or_default();
        let mut tokens = line.split_whitespace();
        let Some(kind) = tokens.next() else { continue };
        if !matches!(kind, "auth" | "account") {
            continue;
        }
        let Some(control) = tokens.next() else { continue };
        if matches!(control, "include" | "substack") {
            continue;
        }
        // Bracketed controls (`[success=1 default=ignore]`) may contain spaces.
        if control.starts_with('[') && !control.ends_with(']') {
            for t in tokens.by_ref() {
                if t.ends_with(']') { break; }
            }
        }
        let Some(module) = tokens.next() else { continue };
        if !module.starts_with('/') {
            continue;
        }
        let Ok(path) = std::ffi::CString::new(module) else { continue };
        // SAFETY: `path` is a valid NUL-terminated string; the handle is closed
        // right away. libpam loads these very modules into this process anyway.
        let handle = unsafe { libc::dlopen(path.as_ptr(), libc::RTLD_NOW | libc::RTLD_LOCAL) };
        if handle.is_null() {
            // SAFETY: dlerror returns a thread-local C string or null.
            let err = unsafe {
                let e = libc::dlerror();
                if e.is_null() { String::new() } else { std::ffi::CStr::from_ptr(e).to_string_lossy().into_owned() }
            };
            tracing::warn!("[lock] cannot load PAM module {module}: {err}");
            let name = module.rsplit('/').next().unwrap_or(module);
            return Err(format!("cannot load {name}"));
        }
        // SAFETY: `handle` came from a successful dlopen above.
        unsafe { libc::dlclose(handle) };
    }
    Ok(())
}

/// Build `doas -n <this rwl> __chkpwd` with a scrubbed environment. `-n` makes
/// doas fail instead of prompting when no `nopass` rule matches.
#[cfg(any(target_os = "freebsd", target_os = "netbsd"))]
fn chkpwd_command() -> Result<std::process::Command, String> {
    let doas = DOAS_PATHS
        .iter()
        .find(|p| std::path::Path::new(p).is_file())
        .ok_or_else(|| "doas is not installed".to_owned())?;
    let exe = std::env::current_exe().map_err(|e| format!("cannot resolve rwl path: {e}"))?;
    let mut cmd = std::process::Command::new(doas);
    cmd.arg("-n")
        .arg(exe)
        .arg(CHKPWD_ARG)
        .env_clear()
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    Ok(cmd)
}

/// Whether unlocking can work: the running `rwl` binary is root-owned and not
/// group/world-writable (a `doas` rule on a user-writable binary would be a
/// root escalation), and the `doas` rule answers a probe.
#[cfg(any(target_os = "freebsd", target_os = "netbsd"))]
fn can_chkpwd() -> Result<(), String> {
    use std::os::unix::fs::MetadataExt;

    let exe = std::env::current_exe().map_err(|e| format!("cannot resolve rwl path: {e}"))?;
    let meta = std::fs::metadata(&exe).map_err(|e| format!("cannot stat {}: {e}", exe.display()))?;
    if meta.uid() != 0 || meta.mode() & 0o022 != 0 {
        return Err(format!("{} must be owned by root and not writable by others", exe.display()));
    }
    let status = chkpwd_command()?
        .stdin(std::process::Stdio::null())
        .status()
        .map_err(|e| format!("cannot run doas: {e}"))?;
    if status.code() == Some(CHKPWD_PROBE_OK) {
        Ok(())
    } else {
        Err(format!("no doas nopass rule for '{} {CHKPWD_ARG}'", exe.display()))
    }
}

/// Blocking password check via `doas rwl __chkpwd`. Runs on a worker thread and
/// fails closed. The root side takes the user from `DOAS_USER` (set by doas
/// itself), so `_user` is not passed; the password goes over a pipe.
#[cfg(any(target_os = "freebsd", target_os = "netbsd"))]
fn authenticate(_user: &str, password: &str) -> bool {
    use std::io::Write;

    let child = chkpwd_command().and_then(|mut cmd| {
        cmd.stdin(std::process::Stdio::piped()).spawn().map_err(|e| e.to_string())
    });
    let mut child = match child {
        Ok(child) => child,
        Err(e) => {
            tracing::warn!("[lock] failed to run doas password check: {e}");
            return false;
        }
    };
    // Dropping stdin after the write closes the pipe so the checker sees EOF.
    let wrote = child.stdin.take().is_some_and(|mut stdin| {
        stdin.write_all(password.as_bytes()).and_then(|()| stdin.write_all(b"\n")).is_ok()
    });
    let ok = child.wait().is_ok_and(|status| status.success());
    wrote && ok
}

/// Root side of the unlock check: `doas rwl __chkpwd`, dispatched from `main`
/// before any compositor setup. Reads a newline-terminated password from stdin
/// and checks it against PAM for `DOAS_USER`. Returns the process exit status:
/// 0 = match, 1 = no match / error (after a 2 s delay against brute forcing),
/// [`CHKPWD_PROBE_OK`] = empty stdin probe.
#[cfg(any(target_os = "freebsd", target_os = "netbsd"))]
#[allow(unsafe_code)]
pub(crate) fn chkpwd_main() -> i32 {
    use std::io::Read;

    // SAFETY: `geteuid` has no preconditions or side effects.
    if unsafe { libc::geteuid() } != 0 {
        return 1;
    }
    // doas always sets DOAS_USER to the invoking user, overriding the caller's
    // environment, and the rule pins the arguments — so a caller can only ever
    // check their own password.
    let Some(user) = std::env::var("DOAS_USER").ok().filter(|u| !u.is_empty()) else {
        return 1;
    };

    // Fixed buffer: one extra byte for the terminating newline.
    let mut buf = Zeroizing::new([0u8; PASSWORD_CAP + 1]);
    let mut len = 0;
    let mut stdin = std::io::stdin().lock();
    while len < buf.len() && !buf[..len].contains(&b'\n') {
        match stdin.read(&mut buf[len..]) {
            Ok(0) => break,
            Ok(n) => len += n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(_) => return 1,
        }
    }
    if len == 0 {
        return CHKPWD_PROBE_OK;
    }

    let ok = buf[..len]
        .iter()
        .position(|&b| b == b'\n')
        .and_then(|end| std::str::from_utf8(&buf[..end]).ok())
        .is_some_and(|password| !password.is_empty() && pam_authenticate(&user, password));
    if ok {
        0
    } else {
        std::thread::sleep(std::time::Duration::from_secs(2));
        1
    }
}

/// Blocking BSD-auth password check (OpenBSD has no PAM). Runs on a worker
/// thread and fails closed. `auth_userokay(3)` clears the password buffer after
/// use; NULL `style`/`type` selects the user's default login style.
#[cfg(target_os = "openbsd")]
#[allow(unsafe_code)]
fn authenticate(user: &str, password: &str) -> bool {
    use std::ffi::CString;

    // SAFETY: matches the OpenBSD <bsd_auth.h> prototype
    // `int auth_userokay(char *name, char *style, char *type, char *password);`.
    // `name` is declared `*const` (the call never mutates it); this is
    // ABI-identical to `char *`.
    unsafe extern "C" {
        fn auth_userokay(
            name: *const libc::c_char,
            style: *mut libc::c_char,
            type_: *mut libc::c_char,
            password: *mut libc::c_char,
        ) -> libc::c_int;
    }

    let (Ok(name), Ok(pw)) = (CString::new(user), CString::new(password)) else {
        return false; // embedded NUL — cannot be a valid credential
    };
    // Give `auth_userokay` an owned, mutable, NUL-terminated buffer it can clear.
    let pw_ptr = pw.into_raw();
    // SAFETY: `name` is a valid NUL-terminated C string; `pw_ptr` is a valid
    // owned NUL-terminated buffer from `CString::into_raw`; `style`/`type` NULL
    // request defaults. `auth_userokay` zeroes (not frees) the password.
    let ok = unsafe {
        auth_userokay(name.as_ptr(), core::ptr::null_mut(), core::ptr::null_mut(), pw_ptr)
    };
    // Reclaim ownership so the (now-zeroed) buffer is freed.
    // SAFETY: `pw_ptr` came from `CString::into_raw` and has not been freed.
    drop(unsafe { CString::from_raw(pw_ptr) });
    ok != 0
}

// ---------------------------------------------------------------------------
// Rendering — a pure function of the lock state (no mutation, no allocation of
// the password).
// ---------------------------------------------------------------------------

/// Stable render-element ids for the two bar quads, reused across frames so the
/// damage tracker only repaints when `generation` (the commit) advances.
fn bar_ids() -> &'static [Id; 2] {
    static IDS: std::sync::OnceLock<[Id; 2]> = std::sync::OnceLock::new();
    IDS.get_or_init(|| [Id::new(), Id::new()])
}

/// Build the progress-bar elements for `output`: a dark track plus a fill.
/// While typing the fill grows from the centre outward with the number of typed
/// characters; while authenticating it sweeps left→right as a "working"
/// indicator. It stays a neutral grey throughout, turning red only when an
/// attempt is rejected.
#[must_use]
pub(crate) fn bar_elements(lock: &LockState, output: &Output) -> Vec<SolidColorRenderElement> {
    let Some(mode) = output.current_mode() else {
        return Vec::new();
    };
    let (ow, oh) = (mode.size.w, mode.size.h);
    if ow <= 0 || oh <= 0 {
        return Vec::new();
    }
    let scale = output.current_scale().fractional_scale().max(1.0);

    // Track geometry: 60% of the output width, a few px tall, centred.
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let track_w = (f64::from(ow) * 0.6) as i32;
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let height = (8.0 * scale).round() as i32;
    let x = (ow - track_w) / 2;
    let y = oh / 2 - height / 2;

    let commit = CommitCounter::from(lock.generation);

    let track = SolidColorRenderElement::new(
        bar_ids()[0].clone(),
        Rectangle::new(Point::<i32, Physical>::from((x, y)), Size::from((track_w, height))),
        commit,
        [0.14, 0.14, 0.17, 1.0],
        smithay::backend::renderer::element::Kind::Unspecified,
    );

    // Blue while typing, grey while the PAM check is in flight; the bar only
    // turns red once an attempt is actually rejected.
    // Anchor: while typing the fill grows from the centre outward; while
    // authenticating it sweeps left→right as a "working" indicator.
    let (fill_frac, color, from_left) = match lock.phase {
        Phase::Typing => (fill_fraction(lock), BLUE, false),
        Phase::Authenticating => (auth_fraction(lock), NEUTRAL, true),
        Phase::Failed => (1.0, RED, false),
    };
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let fill_w = (f64::from(track_w) * fill_frac) as i32;
    if fill_w <= 0 {
        return vec![track];
    }
    let fill_x = if from_left { x } else { x + (track_w - fill_w) / 2 };
    let fill = SolidColorRenderElement::new(
        bar_ids()[1].clone(),
        Rectangle::new(Point::<i32, Physical>::from((fill_x, y)), Size::from((fill_w, height))),
        commit,
        color,
        smithay::backend::renderer::element::Kind::Unspecified,
    );
    // Fill in front of the track.
    vec![fill, track]
}

/// Fraction of the bar filled by the current password length, saturating at 1.0.
fn fill_fraction(lock: &LockState) -> f64 {
    let chars = lock.password.chars().count().min(FILL_CHARS);
    #[allow(clippy::cast_precision_loss)]
    let frac = chars as f64 / FILL_CHARS as f64;
    frac
}

/// Fraction of the auth "working" sweep, from the time the PAM check started,
/// saturating at 1.0.
fn auth_fraction(lock: &LockState) -> f64 {
    lock.auth_started
        .map_or(0.0, |started| (started.elapsed().as_secs_f64() * 1000.0 / ANIM_FILL_MS).min(1.0))
}
