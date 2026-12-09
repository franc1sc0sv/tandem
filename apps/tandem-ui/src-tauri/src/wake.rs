//! Notices that the machine woke up (or that the process was frozen) to refresh the session
//! (T-371): after a sleep the window may keep a connection that is alive but a scene that is old.
//!
//! Without system notifications: it compares the monotonic clock with the wall clock at each
//! tick. On macOS the monotonic clock stops while the machine sleeps and the wall clock does
//! not; a tick that arrives much later than due (App Nap, a frozen process) counts the same.

use std::time::{Duration, Instant, SystemTime};

/// How often the clocks are compared.
pub const TICK: Duration = Duration::from_secs(2);

/// A gap longer than this between what the clocks say is a sleep, not jitter.
pub const SLEPT_AFTER: Duration = Duration::from_secs(5);

/// Whether a tick that took `mono` on the monotonic clock and `wall` on the wall clock (`None`
/// if the wall clock went back) comes after a sleep or a freeze.
pub fn woke(mono: Duration, wall: Option<Duration>) -> bool {
    mono > TICK + SLEPT_AFTER || wall.is_some_and(|w| w > mono + SLEPT_AFTER)
}

/// The two clocks at the last tick.
#[derive(Debug, Clone, Copy)]
pub struct WakeDetector {
    mono: Instant,
    wall: SystemTime,
}

impl WakeDetector {
    pub fn new(mono: Instant, wall: SystemTime) -> Self {
        WakeDetector { mono, wall }
    }

    /// One tick: `true` if the machine slept (or the process was frozen) since the previous one.
    pub fn tick(&mut self, mono: Instant, wall: SystemTime) -> bool {
        let m = mono.saturating_duration_since(self.mono);
        let w = wall.duration_since(self.wall).ok();
        self.mono = mono;
        self.wall = wall;
        woke(m, w)
    }
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;

    #[test]
    fn a_normal_tick_is_not_a_wake() {
        let (m, w) = (Instant::now(), SystemTime::now());
        let mut d = WakeDetector::new(m, w);
        assert!(!d.tick(m + TICK, w + TICK));
        // The wall clock adjusted back (NTP): not a wake.
        assert!(!d.tick(m + TICK * 2, w));
    }

    #[test]
    fn a_sleep_is_a_wake() {
        let (m, w) = (Instant::now(), SystemTime::now());
        let mut d = WakeDetector::new(m, w);
        // macOS: the monotonic clock stopped while the wall clock went on for an hour.
        assert!(d.tick(m + TICK, w + Duration::from_secs(3600)));
        // And the next tick is normal again.
        assert!(!d.tick(m + TICK * 2, w + Duration::from_secs(3600) + TICK));
    }

    #[test]
    fn a_frozen_process_is_a_wake() {
        assert!(woke(Duration::from_secs(60), Some(Duration::from_secs(60))));
    }

    proptest! {
        /// Jitter under the threshold never counts as a wake.
        #[test]
        fn jitter_is_not_a_wake(late_ms in 0u64..5_000, skew_ms in 0u64..5_000) {
            let mono = TICK + Duration::from_millis(late_ms);
            prop_assert!(!woke(mono, Some(mono + Duration::from_millis(skew_ms))));
        }
    }
}
