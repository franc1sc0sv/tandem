//! Every display call on one dedicated thread, with a timeout (T-374).
//!
//! CoreGraphics display configuration takes a lock the window server shares. A Mac froze for good
//! (2026-12-11) with WindowServer's main thread and an agent thread both stuck in the kernel on
//! it, while the agent was reconfiguring displays every second. So no display call runs on the
//! agent's own threads: they all go through [`ThreadedDisplayPower`], which
//!
//! - runs them one at a time on its own thread (never two reconfigurations at once);
//! - waits at most `timeout` for each; a call that does not come back leaves the thread
//!   "in flight" and every later call fails at once, so the agent never hangs with it;
//! - refuses turning a display off while the system is reconfiguring its
//!   displays, or has been within the quiet period ([`ReconfigWatch`]), so Tandem never piles a
//!   change on macOS's own. Turning one back on is the safe direction and is never refused: it
//!   waits up to [`SETTLE_WAIT`] for the system to settle and then goes ahead (the restores at
//!   exit and start-up chain several, and each one's own reconfiguration must not refuse the
//!   next).

use std::fmt;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use crate::displays::{
    BuiltinState, DisplayControl, DisplayPower, DisplayPowerError, PowerDisplay, SystemDisplay,
};

/// How long a display call may take before the agent gives up waiting for it.
pub const CALL_TIMEOUT: Duration = Duration::from_secs(8);

/// How long turning a display back on waits for the system to settle before going ahead.
pub const SETTLE_WAIT: Duration = Duration::from_secs(2);

/// What a call does to the displays.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Read,
    /// Turns a display on: waits for quiet, never refused for it.
    TurnOn,
    /// Turns one off: refused while the system reconfigures.
    Reduce,
}

/// Says whether the system is reconfiguring its displays now or just was.
pub trait ReconfigWatch: Send + Sync + fmt::Debug {
    fn busy(&self) -> bool;
}

type Job = Box<dyn FnOnce() + Send>;

pub struct ThreadedDisplayPower {
    inner: Arc<dyn DisplayPower>,
    jobs: Mutex<mpsc::Sender<Job>>,
    /// A call was handed to the thread and has not finished (also after it timed out).
    in_flight: Arc<AtomicBool>,
    timeout: Duration,
    watch: Option<Arc<dyn ReconfigWatch>>,
    settle: Duration,
}

impl fmt::Debug for ThreadedDisplayPower {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ThreadedDisplayPower")
            .field("inner", &self.inner)
            .field("in_flight", &self.in_flight.load(Ordering::Relaxed))
            .finish()
    }
}

impl ThreadedDisplayPower {
    pub fn new(
        inner: Arc<dyn DisplayPower>,
        timeout: Duration,
        watch: Option<Arc<dyn ReconfigWatch>>,
    ) -> Self {
        let (tx, rx) = mpsc::channel::<Job>();
        // If the thread cannot start, every call reports it (the sender has no receiver).
        let _ = std::thread::Builder::new()
            .name("tandem-displays".into())
            .spawn(move || {
                while let Ok(job) = rx.recv() {
                    job();
                }
            });
        ThreadedDisplayPower {
            inner,
            jobs: Mutex::new(tx),
            in_flight: Arc::new(AtomicBool::new(false)),
            timeout,
            watch,
            settle: SETTLE_WAIT,
        }
    }

    /// Another wait for the system to settle before turning a display on (tests).
    pub fn with_settle(mut self, settle: Duration) -> Self {
        self.settle = settle;
        self
    }

    /// A previous call has not come back yet.
    pub fn wedged(&self) -> bool {
        self.in_flight.load(Ordering::SeqCst)
    }

    fn call<T: Send + 'static>(
        &self,
        kind: Kind,
        f: impl FnOnce(&dyn DisplayPower) -> Result<T, DisplayPowerError> + Send + 'static,
    ) -> Result<T, DisplayPowerError> {
        let busy = || self.watch.as_ref().is_some_and(|w| w.busy());
        match kind {
            Kind::Read => {}
            Kind::Reduce if busy() => {
                return Err(DisplayPowerError::Platform(
                    "the system is reconfiguring the displays, waiting".into(),
                ));
            }
            Kind::Reduce => {}
            Kind::TurnOn => {
                let until = std::time::Instant::now() + self.settle;
                while busy() && std::time::Instant::now() < until {
                    std::thread::sleep(Duration::from_millis(25));
                }
            }
        }
        if self.in_flight.swap(true, Ordering::SeqCst) {
            return Err(DisplayPowerError::Platform(
                "a display call is still in flight".into(),
            ));
        }
        let (tx, rx) = mpsc::sync_channel(1);
        let inner = self.inner.clone();
        let flag = self.in_flight.clone();
        let job: Job = Box::new(move || {
            let result = f(inner.as_ref());
            flag.store(false, Ordering::SeqCst);
            let _ = tx.send(result);
        });
        let sent = self
            .jobs
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .send(job);
        if sent.is_err() {
            self.in_flight.store(false, Ordering::SeqCst);
            return Err(DisplayPowerError::Platform(
                "the display thread is not running".into(),
            ));
        }
        match rx.recv_timeout(self.timeout) {
            Ok(result) => result,
            Err(_) => Err(DisplayPowerError::Platform(format!(
                "a display call did not answer in {} s",
                self.timeout.as_secs_f32()
            ))),
        }
    }
}

impl DisplayPower for ThreadedDisplayPower {
    fn control(&self) -> DisplayControl {
        self.inner.control()
    }

    fn active(&self) -> Result<Vec<PowerDisplay>, DisplayPowerError> {
        self.call(Kind::Read, |p| p.active())
    }

    fn set_enabled(&self, id: u32, on: bool) -> Result<(), DisplayPowerError> {
        let kind = if on { Kind::TurnOn } else { Kind::Reduce };
        self.call(kind, move |p| p.set_enabled(id, on))
    }

    fn online(&self) -> Result<Vec<SystemDisplay>, DisplayPowerError> {
        self.call(Kind::Read, |p| p.online())
    }

    /// A lid that cannot be read is taken as closed: the built-in display is then left alone.
    fn lid_closed(&self) -> bool {
        self.call(Kind::Read, |p| Ok(p.lid_closed()))
            .unwrap_or(true)
    }

    fn set_builtin(&self, id: u32, state: BuiltinState) -> Result<(), DisplayPowerError> {
        // A mirror keeps the panel showing something (and is what an exit restore may put
        // back on a panel that is off): only turning it off is refused.
        let kind = match state {
            BuiltinState::Own | BuiltinState::Mirror(_) => Kind::TurnOn,
            BuiltinState::Off => Kind::Reduce,
        };
        self.call(kind, move |p| p.set_builtin(id, state))
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicU32;
    use std::sync::mpsc::{Receiver, Sender};
    use std::time::Instant;

    use super::*;
    use crate::displays::FakeDisplayPower;

    /// A display system that records how many changes run at once, and can be made to hang.
    #[derive(Debug)]
    struct Probe {
        running: AtomicU32,
        max_running: AtomicU32,
        calls: AtomicU32,
        /// A call that waits for this before it returns.
        gate: Mutex<Option<Receiver<()>>>,
    }

    impl Probe {
        fn new() -> Arc<Self> {
            Arc::new(Probe {
                running: AtomicU32::new(0),
                max_running: AtomicU32::new(0),
                calls: AtomicU32::new(0),
                gate: Mutex::new(None),
            })
        }

        fn hang(&self) -> Sender<()> {
            let (tx, rx) = mpsc::channel();
            *self.gate.lock().unwrap() = Some(rx);
            tx
        }
    }

    impl DisplayPower for Probe {
        fn control(&self) -> DisplayControl {
            DisplayControl::Available
        }
        fn active(&self) -> Result<Vec<PowerDisplay>, DisplayPowerError> {
            Ok(Vec::new())
        }
        fn set_enabled(&self, _id: u32, _on: bool) -> Result<(), DisplayPowerError> {
            let now = self.running.fetch_add(1, Ordering::SeqCst) + 1;
            self.max_running.fetch_max(now, Ordering::SeqCst);
            self.calls.fetch_add(1, Ordering::SeqCst);
            let gate = self.gate.lock().unwrap().take();
            if let Some(rx) = gate {
                let _ = rx.recv();
            } else {
                std::thread::sleep(Duration::from_millis(5));
            }
            self.running.fetch_sub(1, Ordering::SeqCst);
            Ok(())
        }
    }

    #[derive(Debug)]
    struct Watch(AtomicBool);
    impl ReconfigWatch for Watch {
        fn busy(&self) -> bool {
            self.0.load(Ordering::SeqCst)
        }
    }

    #[test]
    fn changes_from_many_threads_never_run_at_once() {
        let probe = Probe::new();
        let power = Arc::new(ThreadedDisplayPower::new(
            probe.clone(),
            Duration::from_secs(5),
            None,
        ));
        let threads: Vec<_> = (0..8)
            .map(|i| {
                let p = power.clone();
                std::thread::spawn(move || {
                    // One that finds the thread busy is refused, never run beside the other.
                    let _ = p.set_enabled(i, true);
                })
            })
            .collect();
        for t in threads {
            t.join().unwrap();
        }
        assert_eq!(probe.max_running.load(Ordering::SeqCst), 1);
        assert!(probe.calls.load(Ordering::SeqCst) >= 1);
    }

    #[test]
    fn a_call_that_hangs_times_out_and_later_calls_fail_at_once() {
        let probe = Probe::new();
        let release = probe.hang();
        let power = ThreadedDisplayPower::new(probe.clone(), Duration::from_millis(100), None);
        let t = Instant::now();
        let err = power.set_enabled(1, true).unwrap_err();
        assert!(err.to_string().contains("did not answer"), "{err}");
        assert!(t.elapsed() < Duration::from_secs(2));
        assert!(power.wedged());
        // While the first is still in the system, nothing new is issued.
        let t = Instant::now();
        let again = power.set_enabled(1, true).unwrap_err();
        assert!(again.to_string().contains("in flight"), "{again}");
        assert!(t.elapsed() < Duration::from_millis(50));
        assert_eq!(probe.calls.load(Ordering::SeqCst), 1);
        // The system answers at last: the thread is usable again.
        release.send(()).unwrap();
        for _ in 0..200 {
            if !power.wedged() {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(power.set_enabled(1, true).is_ok());
        assert_eq!(probe.calls.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn turning_on_waits_for_quiet_then_goes_ahead_even_if_the_system_stays_busy() {
        // The exit restore chains several "on": each one's own reconfiguration keeps the
        // watch busy, and that must never refuse the next (the panel would stay off).
        let fake = Arc::new(FakeDisplayPower::new([PowerDisplay { id: 1, key: None }]));
        let watch = Arc::new(Watch(AtomicBool::new(true)));
        let power = ThreadedDisplayPower::new(
            fake.clone(),
            Duration::from_secs(5),
            Some(watch.clone() as Arc<dyn ReconfigWatch>),
        )
        .with_settle(Duration::from_millis(100));
        let t = Instant::now();
        assert!(power.set_enabled(1, true).is_ok());
        assert!(
            t.elapsed() >= Duration::from_millis(100),
            "it waited for quiet first"
        );
        // The fake has no panel, so it fails, but not for the reconfiguration.
        for state in [BuiltinState::Own, BuiltinState::Mirror(2)] {
            let r = power.set_builtin(1, state);
            assert!(
                r.as_ref()
                    .err()
                    .is_none_or(|e| !e.to_string().contains("reconfiguring")),
                "{state:?}: {r:?}"
            );
        }
        // Quiet comes during the wait: it goes ahead right then.
        let w = watch.clone();
        let quiet = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(30));
            w.0.store(false, Ordering::SeqCst);
        });
        let power = power.with_settle(Duration::from_secs(5));
        let t = Instant::now();
        assert!(power.set_enabled(1, true).is_ok());
        assert!(t.elapsed() < Duration::from_secs(2));
        quiet.join().unwrap();
    }

    #[test]
    fn no_change_while_the_system_reconfigures_but_reads_go_through() {
        let fake = Arc::new(FakeDisplayPower::new([]));
        let watch = Arc::new(Watch(AtomicBool::new(true)));
        let power = ThreadedDisplayPower::new(
            fake.clone(),
            Duration::from_secs(5),
            Some(watch.clone() as Arc<dyn ReconfigWatch>),
        );
        let err = power.set_enabled(1, false).unwrap_err();
        assert!(err.to_string().contains("reconfiguring"), "{err}");
        assert!(power.set_builtin(1, BuiltinState::Off).is_err());
        assert!(fake.calls().is_empty());
        assert!(power.online().is_ok(), "reading is not a reconfiguration");
        assert!(!power.wedged(), "a refused change is not left in flight");
        watch.0.store(false, Ordering::SeqCst);
        let fake_with = Arc::new(FakeDisplayPower::new([PowerDisplay { id: 1, key: None }]));
        let power = ThreadedDisplayPower::new(fake_with.clone(), Duration::from_secs(5), None);
        assert!(power.set_enabled(1, false).is_ok());
        assert_eq!(fake_with.calls(), [(1, false)]);
    }

    #[test]
    fn an_unreadable_lid_counts_as_closed() {
        let probe = Probe::new();
        let release = probe.hang();
        let power = ThreadedDisplayPower::new(probe.clone(), Duration::from_millis(50), None);
        let _ = power.set_enabled(1, true);
        assert!(power.lid_closed(), "wedged: leave the panel alone");
        release.send(()).unwrap();
    }
}
