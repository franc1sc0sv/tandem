//! Keyboard and mouse on the Windows secure desktop (T-027): UAC prompts, the lock and
//! sign-in screens and Ctrl+Alt+Del.
//!
//! The session agent cannot reach those desktops: they belong to `winlogon`, and UIPI keeps
//! a user process away from elevated windows. Three processes share the work:
//!
//! - **The service** (`tandemd --service`, LocalSystem, session 0): it only supervises. It
//!   launches the helper in the session that owns the console, with a copy of its own
//!   LocalSystem token moved to that session and `TokenUIAccess` set, follows session changes (WTS
//!   notifications: fast user switching, sign-out, remote sessions) and restarts the helper
//!   with a backoff if it dies ([`supervisor`]). It is also the one that calls `SendSAS`.
//! - **The helper** (`tandemd --input-helper`, SYSTEM in the console session, on `winsta0`):
//!   it injects with `SendInput` on whatever desktop receives input now, following the
//!   changes with `OpenInputDesktop`/`SetThreadDesktop` ([`desktop`], [`helper`]). It serves
//!   the session agent over a named pipe that only SYSTEM and elevated administrators can open
//!   ([`protocol`]); a Ctrl+Alt+Del request goes up to the service on its stdout.
//! - **The session agent** (`tandemd`): its injector sends each batch of `INPUT` records to
//!   the helper while it is reachable and falls back to its own `SendInput` when it is not
//!   ([`routed`]). It turns Ctrl+Alt+Del into a secure attention request.
//!
//! Installing the service (into Program Files, with recovery actions and the `SendSAS`
//! policy) is a plan of steps tested here ([`install`]); `windows` (only `cfg(windows)`)
//! carries them out and holds every Win32 call.

use std::sync::atomic::{AtomicU8, Ordering};

use tandem_proto::{ModuleState, NO_ELEVATED_INPUT};

pub mod desktop;
pub mod helper;
pub mod install;
pub mod protocol;
pub mod rescue;
pub mod routed;
pub mod supervisor;
pub mod uipi;
pub mod user_input;
#[cfg(windows)]
pub mod windows;

/// Name of the service in the SCM.
pub const SERVICE_NAME: &str = "TandemSecureDesktop";
/// What `services.msc` shows.
pub const SERVICE_DISPLAY_NAME: &str = "Tandem secure desktop";
pub const SERVICE_DESCRIPTION: &str = "Lets the Tandem keyboard and mouse work on UAC prompts, the lock screen and the sign-in screen, and sends Ctrl+Alt+Del.";
/// Folder under `%ProgramFiles%` with the service's own copy of `tandemd.exe`. It is apart
/// from the app's folder so an app update never finds the running service's file locked,
/// and so the copy that runs as SYSTEM sits where only administrators write.
pub const SERVICE_DIR: &str = "Tandem Service";

/// The helper's pipe in session `session`. One per session: with fast user switching each
/// session's agent finds only its own helper (and only the console's exists).
pub fn helper_pipe_name(session: u32) -> String {
    format!(r"\\.\pipe\tandem-secure-input-{session}")
}

/// What the session agent knows about the secure desktop path, for the module's state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum SecureStatus {
    /// Nothing tried yet (no injector created, or not on Windows).
    Unknown = 0,
    /// The service is not installed.
    NotInstalled = 1,
    /// Installed but stopped, or its helper is not up in this session.
    NotRunning = 2,
    /// The helper refuses this agent: the pipe is for elevated administrators only.
    NoAccess = 3,
    /// The helper speaks another protocol version: the service is from another release.
    Outdated = 4,
    /// Injection goes through the helper.
    Connected = 5,
    /// Unelevated agent through the helper's user pipe (T-372): elevated windows work, the
    /// secure desktop and Ctrl+Alt+Del do not.
    ElevatedWindowsOnly = 6,
}

impl SecureStatus {
    fn from_u8(v: u8) -> Self {
        match v {
            1 => SecureStatus::NotInstalled,
            2 => SecureStatus::NotRunning,
            3 => SecureStatus::NoAccess,
            4 => SecureStatus::Outdated,
            5 => SecureStatus::Connected,
            6 => SecureStatus::ElevatedWindowsOnly,
            _ => SecureStatus::Unknown,
        }
    }
}

/// Last status the injector saw. A process-wide value because the module registry and the
/// injector are created in different places and the registry only reads it.
static STATUS: AtomicU8 = AtomicU8::new(SecureStatus::Unknown as u8);

pub fn report_status(status: SecureStatus) {
    let old = STATUS.swap(status as u8, Ordering::Relaxed);
    if old != status as u8 {
        tracing::info!(?status, "secure desktop");
    }
}

/// The status for the module: what the injector saw, or, before it tried, what the SCM says.
pub fn status() -> SecureStatus {
    match SecureStatus::from_u8(STATUS.load(Ordering::Relaxed)) {
        SecureStatus::Unknown => scm_status(),
        s => s,
    }
}

#[cfg(windows)]
fn scm_status() -> SecureStatus {
    match windows::service_state() {
        Ok(None) => SecureStatus::NotInstalled,
        // Running in the SCM is not enough: only reaching the helper proves the path works.
        Ok(Some(_)) => SecureStatus::NotRunning,
        Err(_) => SecureStatus::Unknown,
    }
}

#[cfg(not(windows))]
fn scm_status() -> SecureStatus {
    SecureStatus::NotInstalled
}

/// The module's state for a status, naming the elevated window that blocks the cursor now
/// (T-363) if there is one.
pub fn module_state(status: SecureStatus) -> ModuleState {
    module_state_with(status, uipi::blocked().as_ref())
}

/// [`module_state`] with the UIPI episode given (tests: not the process-wide one).
pub fn module_state_with(status: SecureStatus, blocked: Option<&uipi::Blocked>) -> ModuleState {
    let reason = match status {
        SecureStatus::Connected => return ModuleState::Active,
        // Elevated windows work: only the secure desktop is missing, nothing to warn about.
        SecureStatus::ElevatedWindowsOnly => {
            return ModuleState::Unavailable {
                reason: "Elevated windows get the keyboard and mouse; UAC prompts, the lock \
                         screen and Ctrl+Alt+Del need the agent elevated (Tandem under Program \
                         Files, installed with administrator)"
                    .into(),
            };
        }
        SecureStatus::Unknown | SecureStatus::NotInstalled => {
            "it needs Tandem's system service: install it from the setup (asks for administrator)"
        }
        SecureStatus::NotRunning => "Tandem's system service is installed but not running",
        SecureStatus::NoAccess => {
            "the agent runs without elevation and Tandem's system service is from an older \
             version: install it again from the setup"
        }
        SecureStatus::Outdated => {
            "Tandem's system service is from another version: install it again from the setup"
        }
    };
    let reason = format!("{NO_ELEVATED_INPUT}: {reason}");
    let reason = match blocked {
        Some(b) => format!("{}. {reason}", uipi::blocked_reason(&b.process)),
        None => reason.to_owned(),
    };
    ModuleState::Unavailable { reason }
}

/// The longest wait between two attempts of [`retry_until_ok`].
pub const RETRY_MAX: std::time::Duration = std::time::Duration::from_secs(30);

/// Wait before attempt `n + 1` (1, 2, 4, 8, 16 s, then every [`RETRY_MAX`]).
pub fn retry_delay(failures: u32) -> std::time::Duration {
    std::time::Duration::from_secs(1u64 << failures.saturating_sub(1).min(5)).min(RETRY_MAX)
}

/// Repeats `attempt` until it works (T-386). The helper starts with the console session, often
/// before the user's sign-in has a token (`WTSQueryUserToken`: `ERROR_NO_TOKEN`); a pipe that
/// gave up on the first refusal stayed missing until the next reboot of the service, and with
/// it the input over elevated windows. Logs the first failure and the recovery, not each try.
pub fn retry_until_ok<T, E: std::fmt::Display>(
    what: &str,
    mut attempt: impl FnMut() -> Result<T, E>,
    mut sleep: impl FnMut(std::time::Duration),
) -> T {
    let mut failures = 0u32;
    loop {
        match attempt() {
            Ok(v) => {
                if failures > 0 {
                    tracing::info!(what, failures, "available after retrying");
                }
                return v;
            }
            Err(e) => {
                failures = failures.saturating_add(1);
                if failures == 1 {
                    tracing::warn!(what, error = %e, "not available yet; retrying");
                }
                sleep(retry_delay(failures));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retry_waits_longer_each_time_up_to_the_limit() {
        use std::time::Duration;
        let waits: Vec<_> = (1..=8).map(retry_delay).collect();
        assert_eq!(
            waits,
            [1, 2, 4, 8, 16, 30, 30, 30]
                .map(Duration::from_secs)
                .to_vec()
        );
        assert_eq!(retry_delay(u32::MAX), RETRY_MAX);
    }

    #[test]
    fn retry_keeps_trying_until_the_token_exists() {
        let mut tries = 0;
        let mut slept = Vec::new();
        let sid = retry_until_ok(
            "user sid",
            || {
                tries += 1;
                if tries < 4 {
                    Err("no token")
                } else {
                    Ok("S-1-5-21")
                }
            },
            |d| slept.push(d.as_secs()),
        );
        assert_eq!(sid, "S-1-5-21");
        assert_eq!(tries, 4);
        assert_eq!(slept, [1, 2, 4]);
    }

    #[test]
    fn retry_does_not_wait_when_it_works_at_once() {
        let mut slept = 0;
        let v: u32 = retry_until_ok("x", || Ok::<_, String>(7), |_| slept += 1);
        assert_eq!((v, slept), (7, 0));
    }

    #[test]
    fn pipe_names_are_per_session() {
        assert_eq!(helper_pipe_name(1), r"\\.\pipe\tandem-secure-input-1");
        assert_ne!(helper_pipe_name(1), helper_pipe_name(2));
    }

    #[test]
    fn status_round_trips_through_its_byte() {
        for s in [
            SecureStatus::Unknown,
            SecureStatus::NotInstalled,
            SecureStatus::NotRunning,
            SecureStatus::NoAccess,
            SecureStatus::Outdated,
            SecureStatus::Connected,
            SecureStatus::ElevatedWindowsOnly,
        ] {
            assert_eq!(SecureStatus::from_u8(s as u8), s);
        }
        assert_eq!(SecureStatus::from_u8(200), SecureStatus::Unknown);
    }

    #[test]
    fn only_a_connected_helper_makes_the_module_active() {
        assert_eq!(
            module_state_with(SecureStatus::Connected, None),
            ModuleState::Active
        );
        for s in [
            SecureStatus::Unknown,
            SecureStatus::NotInstalled,
            SecureStatus::NotRunning,
            SecureStatus::NoAccess,
            SecureStatus::Outdated,
        ] {
            let ModuleState::Unavailable { reason } = module_state_with(s, None) else {
                panic!("{s:?} cannot be active");
            };
            assert!(!reason.is_empty());
        }
    }

    #[test]
    fn an_elevated_window_is_named_in_the_module() {
        let blocked = uipi::Blocked {
            process: "Taskmgr.exe".into(),
            count: 3,
        };
        let ModuleState::Unavailable { reason } =
            module_state_with(SecureStatus::NotInstalled, Some(&blocked))
        else {
            panic!("not unavailable");
        };
        assert!(
            reason.starts_with("Taskmgr.exe runs as administrator"),
            "{reason}"
        );
        // A connected helper controls elevated windows: nothing to say.
        assert_eq!(
            module_state_with(SecureStatus::Connected, Some(&blocked)),
            ModuleState::Active
        );
    }
}
