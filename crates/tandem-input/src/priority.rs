//! The agent keeps answering when the host is starved (T-367).
//!
//! On the real desk the PC also runs WSL with up to 24 of its 31 GB and heavy Linux work
//! (renders, builds): Windows is left with little memory and every core busy, and the
//! injection thread measured `queued → injected` p50 8 s. Ordinary priority loses to that
//! load, and a working set the system trims gets paged out and back in on the next event.
//! So, at startup:
//!
//! - **Process** ([`ProcessPlan`]): on Windows, `ABOVE_NORMAL_PRIORITY_CLASS` (above the
//!   WSL VM, below the system's own real-time work) and a hard minimum working set, modest
//!   ([`MIN_WORKING_SET`]), so the agent's pages are not trimmed; the maximum stays soft. On
//!   macOS, a `UserInitiated` + `LatencyCritical` activity, which also keeps App Nap away;
//!   it allows idle system sleep, which the agent's own power features rely on.
//! - **Threads** ([`ThreadRole`]): the input and link threads run above ordinary work
//!   ([`windows_level`], [`macos_qos`]). The hooks' thread stays the only time-critical one:
//!   every `SendInput` of the system waits for it, so nothing may starve it.
//!
//! What to raise is decided here, portable and tested; the system calls are behind
//! [`Scheduler`] ([`SystemScheduler`], and [`FakeScheduler`] for the tests).

use std::sync::Mutex;

/// Hard minimum of the working set on Windows.
pub const MIN_WORKING_SET: usize = 96 * 1024 * 1024;
/// The maximum handed to Windows with the minimum; it stays soft (not enforced).
pub const MAX_WORKING_SET: usize = 1024 * 1024 * 1024;

/// What the process asks for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProcessPlan {
    pub above_normal: bool,
    pub min_working_set: usize,
    pub max_working_set: usize,
    pub latency_critical: bool,
}

impl Default for ProcessPlan {
    fn default() -> Self {
        Self {
            above_normal: true,
            min_working_set: MIN_WORKING_SET,
            max_working_set: MAX_WORKING_SET,
            latency_critical: true,
        }
    }
}

/// Threads that carry input or keep the link alive.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ThreadRole {
    /// The low-level hooks' message pump (Windows) or the event tap (macOS).
    Hooks,
    /// The thread that injects what arrives (T-358).
    Injection,
    /// The input hot path's runtime (T-093).
    InputRuntime,
    /// The network's runtime: QUIC I/O, pings and Pongs.
    Link,
}

/// Windows thread priorities used here.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WindowsLevel {
    TimeCritical,
    Highest,
}

/// macOS quality of service classes used here.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MacQos {
    UserInteractive,
}

/// Only the hooks are time-critical: an injection or a network burst at that level could
/// starve them, and the system's input waits for them.
pub fn windows_level(role: ThreadRole) -> WindowsLevel {
    match role {
        ThreadRole::Hooks => WindowsLevel::TimeCritical,
        ThreadRole::Injection | ThreadRole::InputRuntime | ThreadRole::Link => {
            WindowsLevel::Highest
        }
    }
}

/// On macOS every role is user-interactive: the scheduler keeps the class's own order.
pub fn macos_qos(_role: ThreadRole) -> MacQos {
    MacQos::UserInteractive
}

/// The system calls.
pub trait Scheduler: Send + Sync {
    /// Each step of `plan` with its result, in order; a failed step does not stop the rest.
    fn raise_process(&self, plan: &ProcessPlan) -> Vec<(&'static str, Result<(), String>)>;
    /// Raises the calling thread.
    fn raise_thread(&self, role: ThreadRole) -> Result<(), String>;
}

/// What [`raise_process`] got done.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Raised {
    pub done: Vec<&'static str>,
    pub failed: Vec<(&'static str, String)>,
}

/// Applies `plan` and logs what could not be done (the agent works without it).
pub fn raise_process(s: &dyn Scheduler, plan: &ProcessPlan) -> Raised {
    let mut out = Raised::default();
    for (step, result) in s.raise_process(plan) {
        match result {
            Ok(()) => out.done.push(step),
            Err(e) => {
                tracing::warn!("could not raise the agent's priority ({step}): {e}");
                out.failed.push((step, e));
            }
        }
    }
    if !out.done.is_empty() {
        tracing::info!(steps = ?out.done, "agent priority raised");
    }
    out
}

/// Raises the calling thread with the system's scheduler; a failure is logged once per
/// thread and the thread carries on at its usual priority.
pub fn raise_current_thread(role: ThreadRole) {
    raise_thread_with(&SystemScheduler, role);
}

fn raise_thread_with(s: &dyn Scheduler, role: ThreadRole) {
    if let Err(e) = s.raise_thread(role) {
        tracing::debug!(?role, "thread priority unchanged: {e}");
    }
}

/// The platform's scheduler (Windows and macOS; elsewhere it does nothing).
#[derive(Debug, Default, Clone, Copy)]
pub struct SystemScheduler;

impl Scheduler for SystemScheduler {
    fn raise_process(&self, plan: &ProcessPlan) -> Vec<(&'static str, Result<(), String>)> {
        sys::raise_process(plan)
    }

    fn raise_thread(&self, role: ThreadRole) -> Result<(), String> {
        sys::raise_thread(role)
    }
}

/// Records what it is asked; `fail` names the steps that fail.
#[derive(Debug, Default)]
pub struct FakeScheduler {
    pub fail: Vec<&'static str>,
    pub threads: Mutex<Vec<ThreadRole>>,
}

impl Scheduler for FakeScheduler {
    fn raise_process(&self, plan: &ProcessPlan) -> Vec<(&'static str, Result<(), String>)> {
        let mut steps = Vec::new();
        if plan.above_normal {
            steps.push("priority class");
        }
        if plan.min_working_set > 0 {
            steps.push("working set");
        }
        if plan.latency_critical {
            steps.push("latency-critical activity");
        }
        steps
            .into_iter()
            .map(|s| {
                let r = if self.fail.contains(&s) {
                    Err("denied".to_owned())
                } else {
                    Ok(())
                };
                (s, r)
            })
            .collect()
    }

    fn raise_thread(&self, role: ThreadRole) -> Result<(), String> {
        self.threads
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(role);
        Ok(())
    }
}

#[cfg(windows)]
mod sys {
    use ::windows::Win32::System::Memory::{
        QUOTA_LIMITS_HARDWS_MAX_DISABLE, QUOTA_LIMITS_HARDWS_MIN_ENABLE, SetProcessWorkingSetSizeEx,
    };
    use ::windows::Win32::System::Threading::{
        ABOVE_NORMAL_PRIORITY_CLASS, GetCurrentProcess, GetCurrentThread, SetPriorityClass,
        SetThreadPriority, THREAD_PRIORITY_HIGHEST, THREAD_PRIORITY_TIME_CRITICAL,
    };

    use super::{ProcessPlan, ThreadRole, WindowsLevel, windows_level};

    pub fn raise_process(plan: &ProcessPlan) -> Vec<(&'static str, Result<(), String>)> {
        let mut out = Vec::new();
        if plan.above_normal {
            // SAFETY: pseudo-handle of this process; no pointers.
            let r = unsafe { SetPriorityClass(GetCurrentProcess(), ABOVE_NORMAL_PRIORITY_CLASS) };
            out.push(("priority class", r.map_err(|e| e.to_string())));
        }
        if plan.min_working_set > 0 {
            // SAFETY: pseudo-handle of this process; sizes by value.
            let r = unsafe {
                SetProcessWorkingSetSizeEx(
                    GetCurrentProcess(),
                    plan.min_working_set,
                    plan.max_working_set.max(plan.min_working_set),
                    QUOTA_LIMITS_HARDWS_MIN_ENABLE | QUOTA_LIMITS_HARDWS_MAX_DISABLE,
                )
            };
            out.push(("working set", r.map_err(|e| e.to_string())));
        }
        out
    }

    pub fn raise_thread(role: ThreadRole) -> Result<(), String> {
        let level = match windows_level(role) {
            WindowsLevel::TimeCritical => THREAD_PRIORITY_TIME_CRITICAL,
            WindowsLevel::Highest => THREAD_PRIORITY_HIGHEST,
        };
        // SAFETY: pseudo-handle of the current thread; no pointers.
        unsafe { SetThreadPriority(GetCurrentThread(), level) }.map_err(|e| e.to_string())
    }
}

#[cfg(target_os = "macos")]
mod sys {
    use objc2_foundation::{NSActivityOptions, NSProcessInfo, NSString};

    use super::{MacQos, ProcessPlan, ThreadRole, macos_qos};

    pub fn raise_process(plan: &ProcessPlan) -> Vec<(&'static str, Result<(), String>)> {
        if !plan.latency_critical {
            return Vec::new();
        }
        // `UserInitiated` alone would also forbid idle system sleep: the agent suspends the
        // Mac itself, so that bit stays off.
        let options = NSActivityOptions::UserInitiatedAllowingIdleSystemSleep
            | NSActivityOptions::LatencyCritical;
        let reason = NSString::from_str("Tandem shares the keyboard and mouse in real time");
        let activity =
            NSProcessInfo::processInfo().beginActivityWithOptions_reason(options, &reason);
        // The activity lasts while its token lives: for the whole process.
        std::mem::forget(activity);
        vec![("latency-critical activity", Ok(()))]
    }

    pub fn raise_thread(role: ThreadRole) -> Result<(), String> {
        let MacQos::UserInteractive = macos_qos(role);
        // SAFETY: only affects the calling thread; no pointers.
        let r = unsafe {
            libc::pthread_set_qos_class_self_np(libc::qos_class_t::QOS_CLASS_USER_INTERACTIVE, 0)
        };
        if r == 0 {
            Ok(())
        } else {
            Err(format!("pthread_set_qos_class_self_np: {r}"))
        }
    }
}

#[cfg(not(any(windows, target_os = "macos")))]
mod sys {
    use super::{ProcessPlan, ThreadRole};

    pub fn raise_process(_plan: &ProcessPlan) -> Vec<(&'static str, Result<(), String>)> {
        Vec::new()
    }

    pub fn raise_thread(_role: ThreadRole) -> Result<(), String> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_hooks_are_time_critical() {
        assert_eq!(windows_level(ThreadRole::Hooks), WindowsLevel::TimeCritical);
        for role in [
            ThreadRole::Injection,
            ThreadRole::InputRuntime,
            ThreadRole::Link,
        ] {
            assert_eq!(windows_level(role), WindowsLevel::Highest, "{role:?}");
            assert_eq!(macos_qos(role), MacQos::UserInteractive);
        }
    }

    #[test]
    fn the_working_set_floor_is_modest_and_below_the_cap() {
        let plan = ProcessPlan::default();
        assert!(plan.min_working_set >= 64 * 1024 * 1024);
        assert!(plan.min_working_set <= 128 * 1024 * 1024);
        assert!(plan.max_working_set > plan.min_working_set);
        assert!(plan.above_normal && plan.latency_critical);
    }

    #[test]
    fn a_failed_step_does_not_stop_the_others() {
        let s = FakeScheduler {
            fail: vec!["working set"],
            ..FakeScheduler::default()
        };
        let r = raise_process(&s, &ProcessPlan::default());
        assert_eq!(r.done, vec!["priority class", "latency-critical activity"]);
        assert_eq!(r.failed, vec![("working set", "denied".to_owned())]);
    }

    #[test]
    fn nothing_is_asked_that_the_plan_leaves_out() {
        let s = FakeScheduler::default();
        let plan = ProcessPlan {
            above_normal: false,
            min_working_set: 0,
            max_working_set: 0,
            latency_critical: false,
        };
        assert_eq!(raise_process(&s, &plan), Raised::default());
    }

    #[test]
    fn threads_are_raised_through_the_scheduler() {
        let s = FakeScheduler::default();
        raise_thread_with(&s, ThreadRole::Link);
        raise_thread_with(&s, ThreadRole::Injection);
        assert_eq!(
            *s.threads.lock().unwrap(),
            vec![ThreadRole::Link, ThreadRole::Injection]
        );
    }

    #[test]
    fn the_system_scheduler_runs_on_any_platform() {
        // On Linux it does nothing; on the CI's Windows and macOS it really raises this
        // test thread, which is harmless.
        raise_current_thread(ThreadRole::Injection);
    }
}
