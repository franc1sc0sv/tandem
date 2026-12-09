//! Stall watchdog (T-367): explains in the log what froze the agent and for how long.
//!
//! On the real desk the PC agent once wrote nothing for ~20 s and then every timer fired
//! together; nothing in the log said what had stopped. Here each thing worth watching holds
//! a [`Pulse`] in a [`Registry`] and a plain OS thread ([`Watchdog`]) looks at them every
//! [`CHECK_EVERY`]:
//!
//! - a **runtime** beats from a task of its own ([`Pulse::beat`]); if its beat is late by
//!   more than [`THRESHOLD`], something blocked its threads;
//! - a **thread** that works in bursts (injection, hooks) marks each burst
//!   ([`Pulse::busy`]); a burst longer than [`THRESHOLD`] is a stall;
//! - **labels** ([`Registry::label`]) name a call that may block (a DDC read, a system
//!   command); they are not stalls by themselves, they are listed as what was running when
//!   something else stalled;
//! - if the watchdog thread itself wakes up late, the whole process was not scheduled
//!   (suspended, frozen by the OS): that is reported once instead of one stall per pulse.
//!
//! The decisions are in [`Checker::check`], pure over the instant it is given, so they are
//! tested without sleeping.

use std::collections::HashMap;
use std::fmt;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError, Weak};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// How often the watchdog looks and how often a runtime beats.
pub const CHECK_EVERY: Duration = Duration::from_millis(50);
/// Lateness that counts as a stall.
pub const THRESHOLD: Duration = Duration::from_millis(250);
/// A stall still going after this is reported before it ends (it could never end).
pub const STILL_STUCK: Duration = Duration::from_secs(5);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    /// Beats every `slack` (a runtime) or is busy in bursts (`slack` zero).
    Watched { slack: Duration },
    /// Only context for the reports.
    Label,
}

#[derive(Debug)]
struct Slot {
    name: String,
    kind: Kind,
    epoch: Instant,
    /// Microseconds since `epoch` plus one of the last beat or of the start of the burst;
    /// zero while idle.
    since: AtomicU64,
}

impl Slot {
    fn stamp(&self, now: Instant) -> u64 {
        now.saturating_duration_since(self.epoch).as_micros() as u64 + 1
    }

    fn at(&self, stamp: u64) -> Instant {
        self.epoch + Duration::from_micros(stamp.saturating_sub(1))
    }
}

/// Where the pulses are registered.
#[derive(Debug)]
pub struct Registry {
    epoch: Instant,
    slots: Mutex<Vec<Weak<Slot>>>,
}

impl Default for Registry {
    fn default() -> Self {
        Self {
            epoch: Instant::now(),
            slots: Mutex::new(Vec::new()),
        }
    }
}

impl Registry {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    fn slots(&self) -> MutexGuard<'_, Vec<Weak<Slot>>> {
        self.slots.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn add(&self, name: String, kind: Kind) -> Arc<Slot> {
        let slot = Arc::new(Slot {
            name,
            kind,
            epoch: self.epoch,
            since: AtomicU64::new(0),
        });
        let mut slots = self.slots();
        slots.retain(|s| s.strong_count() > 0);
        slots.push(Arc::downgrade(&slot));
        slot
    }

    /// A runtime that beats every `every` (see [`Pulse::beat`]). It starts beating now.
    pub fn runtime(&self, name: impl Into<String>, every: Duration) -> Pulse {
        let slot = self.add(name.into(), Kind::Watched { slack: every });
        slot.since
            .store(slot.stamp(Instant::now()), Ordering::Relaxed);
        Pulse(slot)
    }

    /// A thread that works in bursts (see [`Pulse::busy`]).
    pub fn thread(&self, name: impl Into<String>) -> Pulse {
        Pulse(self.add(
            name.into(),
            Kind::Watched {
                slack: Duration::ZERO,
            },
        ))
    }

    /// Names a call that may block while the guard lives.
    pub fn label(&self, name: impl Into<String>) -> Label {
        let slot = self.add(name.into(), Kind::Label);
        slot.since
            .store(slot.stamp(Instant::now()), Ordering::Relaxed);
        Label(slot)
    }

    fn live(&self) -> Vec<Arc<Slot>> {
        self.slots().iter().filter_map(Weak::upgrade).collect()
    }
}

/// The process's registry: the one the agent's watchdog looks at.
pub fn global() -> &'static Arc<Registry> {
    static GLOBAL: OnceLock<Arc<Registry>> = OnceLock::new();
    GLOBAL.get_or_init(Registry::new)
}

/// Names a possibly blocking call in the process's registry while the guard lives.
pub fn label(name: impl Into<String>) -> Label {
    global().label(name)
}

/// Something watched. Dropping every clone stops the watching.
#[derive(Debug, Clone)]
pub struct Pulse(Arc<Slot>);

impl Pulse {
    /// A runtime is alive now.
    pub fn beat(&self) {
        self.0
            .since
            .store(self.0.stamp(Instant::now()), Ordering::Relaxed);
    }

    /// A burst of work starts; it ends when the guard is dropped.
    pub fn busy(&self) -> Busy<'_> {
        self.beat();
        Busy(self)
    }
}

/// See [`Pulse::busy`].
#[derive(Debug)]
pub struct Busy<'a>(&'a Pulse);

impl Drop for Busy<'_> {
    fn drop(&mut self) {
        self.0.0.since.store(0, Ordering::Relaxed);
    }
}

/// See [`Registry::label`].
#[derive(Debug)]
pub struct Label(#[allow(dead_code)] Arc<Slot>);

/// What the watchdog has to say.
#[derive(Debug, Clone, PartialEq)]
pub enum Report {
    /// `name` was stalled for `length`; `running` are the labels that were open by then.
    Stalled {
        name: String,
        length: Duration,
        running: Vec<String>,
    },
    /// `name` has been stalled for `so_far` and it has not ended yet.
    StillStalled {
        name: String,
        so_far: Duration,
        running: Vec<String>,
    },
    /// The whole process (the watchdog included) was not scheduled for `length`.
    ProcessFrozen { length: Duration },
}

impl fmt::Display for Report {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fn running(f: &mut fmt::Formatter<'_>, r: &[String]) -> fmt::Result {
            if r.is_empty() {
                Ok(())
            } else {
                write!(f, "; running: {}", r.join(", "))
            }
        }
        match self {
            Report::Stalled {
                name,
                length,
                running: r,
            } => {
                write!(f, "{name} was stalled for {} ms", length.as_millis())?;
                running(f, r)
            }
            Report::StillStalled {
                name,
                so_far,
                running: r,
            } => {
                write!(
                    f,
                    "{name} has been stalled for {} ms and still is",
                    so_far.as_millis()
                )?;
                running(f, r)
            }
            Report::ProcessFrozen { length } => write!(
                f,
                "the whole process was not scheduled for {} ms (suspended or frozen by the \
                 system): every timer fires late",
                length.as_millis()
            ),
        }
    }
}

#[derive(Debug)]
struct Pending {
    since: u64,
    running: Vec<String>,
    /// Caused by a process freeze: already reported as such.
    quiet: bool,
    warned: bool,
}

/// The watchdog's decisions, without the thread.
#[derive(Debug)]
pub struct Checker {
    registry: Arc<Registry>,
    every: Duration,
    threshold: Duration,
    last: Option<Instant>,
    pending: HashMap<usize, Pending>,
}

impl Checker {
    pub fn new(registry: Arc<Registry>) -> Self {
        Self {
            registry,
            every: CHECK_EVERY,
            threshold: THRESHOLD,
            last: None,
            pending: HashMap::new(),
        }
    }

    /// Looks at every pulse at `now`.
    pub fn check(&mut self, now: Instant) -> Vec<Report> {
        let mut out = Vec::new();
        let frozen = self.last.and_then(|last| {
            now.saturating_duration_since(last)
                .checked_sub(self.every)
                .filter(|lag| *lag > self.threshold)
        });
        self.last = Some(now);
        if let Some(length) = frozen {
            out.push(Report::ProcessFrozen { length });
        }
        let slots = self.registry.live();
        let running: Vec<String> = slots
            .iter()
            .filter(|s| s.kind == Kind::Label)
            .filter_map(|s| {
                let since = s.since.load(Ordering::Relaxed);
                let age = now.saturating_duration_since(s.at(since));
                (since != 0 && age > self.threshold)
                    .then(|| format!("{} ({} ms)", s.name, age.as_millis()))
            })
            .collect();
        let mut seen = Vec::new();
        for slot in &slots {
            let Kind::Watched { slack } = slot.kind else {
                continue;
            };
            let key = Arc::as_ptr(slot) as usize;
            seen.push(key);
            let since = slot.since.load(Ordering::Relaxed);
            let lag = if since == 0 {
                Duration::ZERO
            } else {
                now.saturating_duration_since(slot.at(since))
                    .saturating_sub(slack)
            };
            let stalled = since != 0 && lag > self.threshold;
            match self.pending.get_mut(&key) {
                Some(p) if stalled && p.since == since => {
                    if p.running.is_empty() {
                        p.running.clone_from(&running);
                    }
                    if !p.quiet && !p.warned && lag >= STILL_STUCK {
                        p.warned = true;
                        out.push(Report::StillStalled {
                            name: slot.name.clone(),
                            so_far: lag,
                            running: p.running.clone(),
                        });
                    }
                }
                Some(_) | None if stalled => {
                    // A new stall (or the first one): a stall noticed in the same turn as
                    // a process freeze is that freeze.
                    self.pending.insert(
                        key,
                        Pending {
                            since,
                            running: running.clone(),
                            quiet: frozen.is_some(),
                            warned: false,
                        },
                    );
                }
                Some(_) => {
                    let Some(p) = self.pending.remove(&key) else {
                        continue;
                    };
                    if p.quiet {
                        continue;
                    }
                    // It ended at the new beat; a burst that ended is only known now.
                    let end = if since != 0 { slot.at(since) } else { now };
                    let length = end
                        .saturating_duration_since(slot.at(p.since))
                        .saturating_sub(slack);
                    out.push(Report::Stalled {
                        name: slot.name.clone(),
                        length,
                        running: p.running,
                    });
                }
                None => {}
            }
        }
        self.pending.retain(|k, _| seen.contains(k));
        out
    }
}

/// The watchdog's thread; it stops when dropped.
pub struct Watchdog {
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Watchdog {
    /// Looks at `registry` every [`CHECK_EVERY`] and hands what it finds to `report`.
    pub fn spawn(
        registry: Arc<Registry>,
        mut report: impl FnMut(Report) + Send + 'static,
    ) -> std::io::Result<Self> {
        let stop = Arc::new(AtomicBool::new(false));
        let thread = std::thread::Builder::new()
            .name("tandem-watchdog".into())
            .spawn({
                let stop = stop.clone();
                move || {
                    let mut checker = Checker::new(registry);
                    while !stop.load(Ordering::Relaxed) {
                        std::thread::sleep(CHECK_EVERY);
                        for r in checker.check(Instant::now()) {
                            report(r);
                        }
                    }
                }
            })?;
        Ok(Self {
            stop,
            thread: Some(thread),
        })
    }

    /// Leaves the thread running until the process ends.
    pub fn detach(mut self) {
        self.thread.take();
        std::mem::forget(self);
    }
}

impl Drop for Watchdog {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MS: Duration = Duration::from_millis(1);

    fn set(p: &Pulse, at: Instant) {
        p.0.since.store(p.0.stamp(at), Ordering::Relaxed);
    }

    /// Checks every 50 ms from `from` to `to` (exclusive).
    fn run(c: &mut Checker, t0: Instant, from: u64, to: u64) -> Vec<Report> {
        (from..to)
            .step_by(50)
            .flat_map(|ms| c.check(t0 + Duration::from_millis(ms)))
            .collect()
    }

    #[test]
    fn a_runtime_that_beats_on_time_is_never_reported() {
        let reg = Registry::new();
        let rt = reg.runtime("main", CHECK_EVERY);
        let t0 = Instant::now();
        let mut c = Checker::new(reg.clone());
        for ms in (0..10_000u64).step_by(50) {
            // Beats with some jitter, always under the threshold.
            set(&rt, t0 + Duration::from_millis(ms + ms % 40));
            assert!(
                c.check(t0 + Duration::from_millis(ms + 50)).is_empty(),
                "at {ms} ms"
            );
        }
    }

    #[test]
    fn a_late_beat_is_one_stall_with_its_length() {
        let reg = Registry::new();
        let rt = reg.runtime("link runtime", CHECK_EVERY);
        let t0 = Instant::now();
        set(&rt, t0);
        let mut c = Checker::new(reg.clone());
        // No beat for 550 ms (a 500 ms block plus the period).
        assert!(run(&mut c, t0, 0, 550).is_empty());
        set(&rt, t0 + 550 * MS);
        let r = run(&mut c, t0, 550, 1000);
        let [
            Report::Stalled {
                name,
                length,
                running,
            },
        ] = r.as_slice()
        else {
            panic!("{r:?}");
        };
        assert_eq!(name, "link runtime");
        assert_eq!(length.as_millis(), 500);
        assert!(running.is_empty());
    }

    #[test]
    fn a_long_burst_is_reported_with_what_was_running() {
        let reg = Registry::new();
        let th = reg.thread("injection");
        let t0 = Instant::now();
        let mut c = Checker::new(reg.clone());
        let ddc = reg.label("DDC read");
        set_label(&ddc, t0);
        let busy = th.busy();
        set(&th, t0);
        assert!(run(&mut c, t0, 0, 400).is_empty());
        drop(busy);
        drop(ddc);
        let r = c.check(t0 + 400 * MS);
        let [
            Report::Stalled {
                name,
                length,
                running,
            },
        ] = r.as_slice()
        else {
            panic!("{r:?}");
        };
        assert_eq!(name, "injection");
        assert_eq!(length.as_millis(), 400);
        assert_eq!(running.len(), 1);
        assert!(running[0].starts_with("DDC read"), "{running:?}");
    }

    fn set_label(l: &Label, at: Instant) {
        l.0.since.store(l.0.stamp(at), Ordering::Relaxed);
    }

    #[test]
    fn short_bursts_and_idle_threads_are_quiet() {
        let reg = Registry::new();
        let th = reg.thread("hooks");
        let t0 = Instant::now();
        let mut c = Checker::new(reg.clone());
        // Idle for a minute: nothing.
        assert!(run(&mut c, t0, 0, 60_000).is_empty());
        let b = th.busy();
        set(&th, t0 + 60_000 * MS);
        assert!(run(&mut c, t0, 60_000, 60_200).is_empty());
        drop(b);
        assert!(run(&mut c, t0, 60_200, 61_000).is_empty());
    }

    #[test]
    fn a_stall_that_does_not_end_is_reported_once_while_it_lasts() {
        let reg = Registry::new();
        let rt = reg.runtime("main", CHECK_EVERY);
        let t0 = Instant::now();
        set(&rt, t0);
        let mut c = Checker::new(reg.clone());
        let r = run(&mut c, t0, 0, 20_000);
        assert_eq!(r.len(), 1, "{r:?}");
        assert!(matches!(&r[0], Report::StillStalled { so_far, .. } if *so_far >= STILL_STUCK));
        set(&rt, t0 + 20_000 * MS);
        let r = run(&mut c, t0, 20_000, 20_200);
        assert!(matches!(&r[..], [Report::Stalled { length, .. }] if *length > 19 * 1000 * MS));
    }

    #[test]
    fn a_frozen_process_is_one_report_not_one_per_pulse() {
        let reg = Registry::new();
        let a = reg.runtime("main", CHECK_EVERY);
        let b = reg.runtime("link", CHECK_EVERY);
        let t0 = Instant::now();
        set(&a, t0);
        set(&b, t0);
        let mut c = Checker::new(reg.clone());
        assert!(c.check(t0 + 50 * MS).is_empty());
        // Nothing ran for 20 s, the watchdog included.
        let r = c.check(t0 + 20_050 * MS);
        assert_eq!(r.len(), 1, "{r:?}");
        assert!(matches!(r[0], Report::ProcessFrozen { length } if length.as_millis() == 19_950));
        set(&a, t0 + 20_060 * MS);
        set(&b, t0 + 20_060 * MS);
        assert!(run(&mut c, t0, 20_100, 21_000).is_empty());
    }

    #[test]
    fn dropped_pulses_are_forgotten() {
        let reg = Registry::new();
        let t0 = Instant::now();
        let rt = reg.runtime("gone", CHECK_EVERY);
        set(&rt, t0);
        drop(rt);
        let mut c = Checker::new(reg.clone());
        assert!(run(&mut c, t0, 0, 2000).is_empty());
        assert!(reg.live().is_empty());
    }

    #[test]
    fn the_messages_say_what_and_how_long() {
        let r = Report::Stalled {
            name: "main runtime".into(),
            length: 512 * MS,
            running: vec!["DDC read (480 ms)".into()],
        };
        assert_eq!(
            r.to_string(),
            "main runtime was stalled for 512 ms; running: DDC read (480 ms)"
        );
    }

    #[test]
    fn the_thread_reports_a_real_block() {
        let reg = Registry::new();
        let (tx, rx) = std::sync::mpsc::channel();
        let dog = Watchdog::spawn(reg.clone(), move |r| {
            let _ = tx.send(r);
        })
        .unwrap();
        let th = reg.thread("worker");
        {
            let _b = th.busy();
            std::thread::sleep(Duration::from_millis(500));
        }
        let r = rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(
            matches!(&r, Report::Stalled { name, length, .. }
                if name == "worker" && *length >= 450 * MS),
            "{r:?}"
        );
        drop(dog);
    }
}
