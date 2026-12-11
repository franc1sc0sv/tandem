//! Periodic measurements (input latency every 5 s) kept out of the text log's way: the text
//! log gets a line only when a window is slow or once a minute, and the journal gets one
//! summary per minute.

use std::time::{Duration, Instant};

use serde_json::{Value, json};

/// A window is worth a text line of its own over these (the QoS targets are 4/20 ms).
pub const SLOW_P99_US: u32 = 20_000;
pub const SLOW_MAX_US: u32 = 200_000;
/// The text log's steady-state heartbeat, and the journal's summary.
pub const EVERY: Duration = Duration::from_secs(60);

/// One measurement window.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Window {
    pub count: u32,
    pub p50_us: u32,
    pub p99_us: u32,
    pub max_us: u32,
}

impl Window {
    pub fn is_slow(&self) -> bool {
        self.p99_us > SLOW_P99_US || self.max_us > SLOW_MAX_US
    }
}

/// What the minute held.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Summary {
    pub windows: u32,
    pub events: u64,
    /// Event-weighted mean of the windows' medians.
    pub p50_us: u32,
    /// The worst window's p99.
    pub p99_us: u32,
    pub max_us: u32,
    pub slow_windows: u32,
}

impl Summary {
    pub fn fields(&self, what: &str) -> Value {
        json!({
            "what": what,
            "windows": self.windows,
            "events": self.events,
            "p50_us": self.p50_us,
            "p99_us_worst": self.p99_us,
            "max_us": self.max_us,
            "slow_windows": self.slow_windows,
        })
    }
}

/// What to do with a window just measured.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Verdict {
    /// Write a text-log line at INFO (otherwise at DEBUG).
    pub log_info: bool,
    /// The minute is over: record this summary in the journal.
    pub summary: Option<Summary>,
}

#[derive(Debug)]
pub struct Rollup {
    every: Duration,
    since: Instant,
    last_info: Option<Instant>,
    windows: u32,
    events: u64,
    weighted_p50: u64,
    p99: u32,
    max: u32,
    slow: u32,
}

impl Rollup {
    pub fn new(now: Instant) -> Self {
        Self::with_period(now, EVERY)
    }

    pub fn with_period(now: Instant, every: Duration) -> Self {
        Self {
            every,
            since: now,
            last_info: None,
            windows: 0,
            events: 0,
            weighted_p50: 0,
            p99: 0,
            max: 0,
            slow: 0,
        }
    }

    pub fn add(&mut self, now: Instant, w: Window) -> Verdict {
        self.windows += 1;
        self.events += u64::from(w.count);
        self.weighted_p50 += u64::from(w.p50_us) * u64::from(w.count);
        self.p99 = self.p99.max(w.p99_us);
        self.max = self.max.max(w.max_us);
        let slow = w.is_slow();
        self.slow += u32::from(slow);
        // The first window of a run is a line too: it says the session is measuring.
        let due = self
            .last_info
            .is_none_or(|t| now.saturating_duration_since(t) >= self.every);
        let log_info = slow || due;
        if log_info {
            self.last_info = Some(now);
        }
        let summary = (now.saturating_duration_since(self.since) >= self.every).then(|| {
            let s = Summary {
                windows: self.windows,
                events: self.events,
                p50_us: self
                    .weighted_p50
                    .checked_div(self.events)
                    .and_then(|v| u32::try_from(v).ok())
                    .unwrap_or(0),
                p99_us: self.p99,
                max_us: self.max,
                slow_windows: self.slow,
            };
            *self = Self {
                last_info: self.last_info,
                ..Self::with_period(now, self.every)
            };
            s
        });
        Verdict { log_info, summary }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn w(count: u32, p50: u32, p99: u32, max: u32) -> Window {
        Window {
            count,
            p50_us: p50,
            p99_us: p99,
            max_us: max,
        }
    }

    #[test]
    fn healthy_windows_log_once_a_minute_and_summarize_once_a_minute() {
        let t0 = Instant::now();
        let mut r = Rollup::new(t0);
        let mut infos = 0;
        let mut summaries = Vec::new();
        for i in 0..24u64 {
            // Every 5 s for two minutes.
            let v = r.add(t0 + Duration::from_secs(5 * i), w(100, 1000, 3000, 5000));
            infos += u32::from(v.log_info);
            summaries.extend(v.summary);
        }
        // First window + one per minute, instead of 24 lines.
        assert!(infos <= 3, "{infos}");
        assert_eq!(summaries.len(), 1);
        assert_eq!(summaries[0].p50_us, 1000);
        assert_eq!(summaries[0].events, 100 * 13);
        assert_eq!(summaries[0].slow_windows, 0);
    }

    #[test]
    fn a_slow_window_is_always_a_line_and_counts_in_the_summary() {
        let t0 = Instant::now();
        let mut r = Rollup::new(t0);
        r.add(t0, w(10, 100, 200, 300));
        let v = r.add(t0 + Duration::from_secs(5), w(10, 100, 50_000, 60_000));
        assert!(v.log_info);
        let v = r.add(t0 + Duration::from_secs(61), w(10, 100, 200, 300));
        let s = v.summary.unwrap();
        assert_eq!((s.slow_windows, s.p99_us, s.max_us), (1, 50_000, 60_000));
        assert!(!v.log_info);
    }

    #[test]
    fn an_empty_minute_does_not_divide_by_zero() {
        let t0 = Instant::now();
        let mut r = Rollup::with_period(t0, Duration::ZERO);
        let v = r.add(t0, w(0, 0, 0, 0));
        assert_eq!(v.summary.unwrap().p50_us, 0);
    }
}
