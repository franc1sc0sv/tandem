//! The system waking from sleep (T-381). After a wake the displays are reconfigured and the first
//! calls to CoreGraphics fail (`CGCompleteDisplayConfiguration` 1001) or do not answer, so the
//! agent looks at its displays again right away instead of waiting for the next slow tick.
//!
//! There is no run loop to hang an `NSWorkspaceDidWakeNotification` observer on (the agent's main
//! thread runs tokio), so the wake is read off the clocks: the monotonic clock does not count the
//! time asleep and the wall clock does, so a gap between the two is a sleep. The same detector
//! serves macOS and Windows, and it is a pure type that is tested without sleeping.

use std::fmt;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant, SystemTime};

use crate::hotplug::{OnChange, Watch};

/// How often the clocks are compared.
pub const POLL: Duration = Duration::from_secs(1);

/// The least gap between the clocks that counts as a sleep: a loaded machine delays a poll by a
/// moment, never by this much.
pub const SLEEP_GAP: Duration = Duration::from_secs(5);

/// Something that reports the system waking.
pub trait WakeEvents: Send + Sync {
    fn watch(&self, on_wake: OnChange) -> Result<Watch, String>;
}

/// Tells a sleep from the two clocks. It is fed the readings, so it is tested with made-up ones.
#[derive(Debug, Clone, Copy)]
pub struct WakeDetector {
    wall: SystemTime,
    mono: Instant,
    gap: Duration,
}

impl WakeDetector {
    pub fn new(wall: SystemTime, mono: Instant, gap: Duration) -> Self {
        WakeDetector { wall, mono, gap }
    }

    /// A new reading: `true` if the wall clock moved on more than the monotonic one by `gap` or
    /// more since the last, that is, the machine slept in between.
    pub fn observe(&mut self, wall: SystemTime, mono: Instant) -> bool {
        let walked = wall.duration_since(self.wall).unwrap_or_default();
        let ticked = mono.saturating_duration_since(self.mono);
        self.wall = wall;
        self.mono = mono;
        walked.saturating_sub(ticked) >= self.gap
    }
}

/// The system's watcher, if this system has one.
pub fn system() -> Option<Arc<dyn WakeEvents>> {
    #[cfg(any(target_os = "macos", windows))]
    {
        Some(Arc::new(ClockGap))
    }
    #[cfg(not(any(target_os = "macos", windows)))]
    {
        None
    }
}

/// Reads sleeps off the clocks on a thread of its own.
#[derive(Debug, Clone, Copy)]
pub struct ClockGap;

struct Poller {
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Drop for Poller {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(t) = self.thread.take() {
            t.thread().unpark();
            let _ = t.join();
        }
    }
}

impl WakeEvents for ClockGap {
    fn watch(&self, on_wake: OnChange) -> Result<Watch, String> {
        let stop = Arc::new(AtomicBool::new(false));
        let flag = stop.clone();
        let thread = std::thread::Builder::new()
            .name("tandem-wake".into())
            .spawn(move || {
                let mut detector = WakeDetector::new(SystemTime::now(), Instant::now(), SLEEP_GAP);
                while !flag.load(Ordering::SeqCst) {
                    std::thread::park_timeout(POLL);
                    if detector.observe(SystemTime::now(), Instant::now()) {
                        on_wake();
                    }
                }
            })
            .map_err(|e| format!("could not start the wake watcher: {e}"))?;
        Ok(Box::new(Poller {
            stop,
            thread: Some(thread),
        }))
    }
}

/// A test double: [`FakeWakeEvents::fire`] is the system waking.
#[derive(Clone, Default)]
pub struct FakeWakeEvents {
    watchers: Arc<Mutex<Vec<OnChange>>>,
}

impl fmt::Debug for FakeWakeEvents {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FakeWakeEvents").finish_non_exhaustive()
    }
}

impl FakeWakeEvents {
    pub fn new() -> Self {
        FakeWakeEvents::default()
    }

    /// The system wakes up.
    pub fn fire(&self) {
        let watchers: Vec<OnChange> = self
            .watchers
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        for w in watchers {
            w();
        }
    }
}

impl WakeEvents for FakeWakeEvents {
    fn watch(&self, on_wake: OnChange) -> Result<Watch, String> {
        self.watchers
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(on_wake);
        Ok(Box::new(()))
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicU32;

    use super::*;

    fn at(t0: SystemTime, m0: Instant, secs: u64, slept: u64) -> (SystemTime, Instant) {
        (
            t0 + Duration::from_secs(secs + slept),
            m0 + Duration::from_secs(secs),
        )
    }

    #[test]
    fn a_sleep_is_the_wall_clock_moving_on_without_the_monotonic_one() {
        let (t0, m0) = (SystemTime::now(), Instant::now());
        let mut d = WakeDetector::new(t0, m0, SLEEP_GAP);
        let (w, m) = at(t0, m0, 1, 0);
        assert!(!d.observe(w, m), "an ordinary second");
        let (w, m) = at(t0, m0, 3, 0);
        assert!(!d.observe(w, m), "a poll that came late");
        let (w, m) = at(t0, m0, 4, 600);
        assert!(d.observe(w, m), "ten minutes asleep");
        let (w, m) = at(t0, m0, 5, 600);
        assert!(!d.observe(w, m), "it is only reported once");
    }

    #[test]
    fn a_clock_set_back_is_not_a_sleep() {
        let (t0, m0) = (SystemTime::now(), Instant::now());
        let mut d = WakeDetector::new(t0, m0, SLEEP_GAP);
        assert!(!d.observe(t0 - Duration::from_secs(3600), m0 + Duration::from_secs(1)));
    }

    #[test]
    fn the_double_calls_every_watcher() {
        let fake = FakeWakeEvents::new();
        let n = Arc::new(AtomicU32::new(0));
        let c = n.clone();
        let _w = fake
            .watch(Arc::new(move || {
                c.fetch_add(1, Ordering::SeqCst);
            }))
            .unwrap();
        fake.fire();
        fake.fire();
        assert_eq!(n.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn the_system_watcher_starts_and_stops() {
        let w = ClockGap.watch(Arc::new(|| {})).unwrap();
        drop(w);
    }
}
