//! The agent's runtimes and its stall watchdog (T-367).
//!
//! On the real desk the PC agent once wrote nothing for ~20 s while the Mac saw every link
//! silent, and then all its ping timers fired together. Two things here make the next one
//! impossible to miss and less likely to hurt:
//!
//! - [`LinkRuntime`]: the QUIC endpoint, its connections, the link manager's pings and the
//!   answers to the other agent's pings run on a runtime of their own, so a blocking call
//!   on the main runtime (IPC, monitors, orchestrator) cannot hold a Pong back. The input
//!   hot path already has its own (T-093) and reads its datagrams from these connections.
//! - The watchdog ([`tandem_core::stall`]): every runtime beats from a task of its own;
//!   a late beat, a long burst of the injection or hook threads, or the whole process not
//!   being scheduled ends up as one WARN with its length and what was running.
//!
//! [`offload`] runs a blocking call that has to stay on its thread (a sync trait, a
//! clipboard handle) without holding the runtime's other tasks.

use tandem_core::stall::{self, CHECK_EVERY, Registry, Report, Watchdog};
use tokio::runtime::{Handle, Runtime, RuntimeFlavor};

/// Threads of the link runtime: one can be busy with a slow agent request and the other
/// still answers the pings.
const LINK_WORKERS: usize = 2;

/// Starts the process's watchdog; it lives until the process ends.
pub fn start_watchdog() -> std::io::Result<()> {
    Watchdog::spawn(stall::global().clone(), log).map(Watchdog::detach)
}

fn log(report: Report) {
    let (kind, name, ms, running): (&str, Option<&str>, u128, &[String]) = match &report {
        Report::Stalled {
            name,
            length,
            running,
        } => ("stalled", Some(name), length.as_millis(), running),
        Report::StillStalled {
            name,
            so_far,
            running,
        } => ("still_stalled", Some(name), so_far.as_millis(), running),
        Report::ProcessFrozen { length } => ("process_frozen", None, length.as_millis(), &[]),
    };
    tandem_journal::record(
        "stall",
        tandem_journal::json!({"kind": kind, "what": name, "ms": ms as u64, "running": running}),
    );
    tracing::warn!("stall: {report}");
}

/// Makes `handle`'s runtime beat into the process's registry under `name`.
pub fn watch_runtime(handle: &Handle, name: &str) {
    watch_runtime_in(stall::global(), handle, name);
}

/// Like [`watch_runtime`], in `registry`. The task ends with its runtime.
pub fn watch_runtime_in(registry: &Registry, handle: &Handle, name: &str) {
    let pulse = registry.runtime(name, CHECK_EVERY);
    drop(handle.spawn(async move {
        loop {
            tokio::time::sleep(CHECK_EVERY).await;
            pulse.beat();
        }
    }));
}

/// The network's runtime (see the module). It is never dropped inside an async context:
/// its owner shuts it down in the background.
pub struct LinkRuntime {
    rt: Option<Runtime>,
    handle: Handle,
}

impl LinkRuntime {
    pub fn start() -> std::io::Result<Self> {
        let rt = link_runtime(LINK_WORKERS, || {
            tandem_input::priority::raise_current_thread(tandem_input::priority::ThreadRole::Link);
        })?;
        watch_runtime(rt.handle(), "link runtime");
        Ok(Self {
            handle: rt.handle().clone(),
            rt: Some(rt),
        })
    }

    pub fn handle(&self) -> Handle {
        self.handle.clone()
    }
}

thread_local! {
    /// This thread already ran as a worker of the link runtime and was raised.
    static RAISED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// The link runtime with `raise` run once on each thread that works as one of its async
/// workers (pings and QUIC I/O ahead of a busy host, T-367). Not `on_thread_start`: that
/// also runs on the blocking pool, whose `spawn_blocking` work must stay at ordinary
/// priority. Only workers park and unpark, and a thread that becomes one after a
/// `block_in_place` is raised on its first unpark.
fn link_runtime(workers: usize, raise: fn()) -> std::io::Result<Runtime> {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(workers)
        .thread_name("tandem-link")
        .on_thread_unpark(move || {
            if !RAISED.with(|r| r.replace(true)) {
                raise();
            }
        })
        .enable_all()
        .build()
}

impl Drop for LinkRuntime {
    fn drop(&mut self) {
        if let Some(rt) = self.rt.take() {
            rt.shutdown_background();
        }
    }
}

/// Windows 11 may run a process without a window as "background" under EcoQoS: slower
/// cores and coalesced timers, which stretch the 200 ms ping windows. The agent opts out
/// (T-367); macOS's App Nap is already off for it (it is an accessory app with activity).
#[cfg(windows)]
pub fn opt_out_of_power_throttling() {
    use windows::Win32::System::Threading::{
        GetCurrentProcess, PROCESS_POWER_THROTTLING_CURRENT_VERSION,
        PROCESS_POWER_THROTTLING_EXECUTION_SPEED, PROCESS_POWER_THROTTLING_IGNORE_TIMER_RESOLUTION,
        PROCESS_POWER_THROTTLING_STATE, ProcessPowerThrottling, SetProcessInformation,
    };
    let state = PROCESS_POWER_THROTTLING_STATE {
        Version: PROCESS_POWER_THROTTLING_CURRENT_VERSION,
        // Controlled by the process and off.
        ControlMask: PROCESS_POWER_THROTTLING_EXECUTION_SPEED
            | PROCESS_POWER_THROTTLING_IGNORE_TIMER_RESOLUTION,
        StateMask: 0,
    };
    // SAFETY: pseudo-handle of this process and a pointer to a live struct of the size given.
    let set = unsafe {
        SetProcessInformation(
            GetCurrentProcess(),
            ProcessPowerThrottling,
            std::ptr::from_ref(&state).cast(),
            std::mem::size_of::<PROCESS_POWER_THROTTLING_STATE>() as u32,
        )
    };
    if let Err(e) = set {
        tracing::warn!("could not opt out of power throttling: {e}");
    }
}

/// Runs `f`, which blocks, without holding the runtime's other tasks: on a multi-thread
/// runtime the worker hands them over first (`block_in_place`); elsewhere (current-thread
/// runtimes, the tests) it runs in place. `what` names it for the watchdog.
pub fn offload<T>(what: &str, f: impl FnOnce() -> T) -> T {
    let _label = stall::label(what);
    match Handle::try_current().map(|h| h.runtime_flavor()) {
        Ok(RuntimeFlavor::MultiThread) => tokio::task::block_in_place(f),
        _ => f(),
    }
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc;
    use std::time::Duration;

    use tandem_core::stall::{Registry, Report, Watchdog};

    use super::*;

    /// A runtime watched by a watchdog of its own, with what it reports.
    fn watched() -> (Runtime, mpsc::Receiver<Report>, Watchdog) {
        let reg = Registry::new();
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        watch_runtime_in(&reg, rt.handle(), "main runtime");
        let (tx, rx) = mpsc::channel();
        let dog = Watchdog::spawn(reg, move |r| {
            let _ = tx.send(r);
        })
        .unwrap();
        (rt, rx, dog)
    }

    #[test]
    fn the_watchdog_reports_a_deliberate_runtime_block() {
        let (rt, rx, _dog) = watched();
        rt.block_on(async {
            tokio::time::sleep(Duration::from_millis(200)).await;
            // A blocking call done in place, as a DDC read would be.
            std::thread::sleep(Duration::from_millis(500));
            tokio::time::sleep(Duration::from_millis(300)).await;
        });
        let r = rx.recv_timeout(Duration::from_secs(5)).unwrap();
        let Report::Stalled { name, length, .. } = &r else {
            panic!("{r:?}");
        };
        assert_eq!(name, "main runtime");
        assert!(
            *length >= Duration::from_millis(400) && *length < Duration::from_millis(800),
            "{length:?}"
        );
        assert!(rx.try_recv().is_err(), "a single report");
    }

    #[test]
    fn the_watchdog_stays_quiet_while_the_runtime_answers() {
        // A loaded CI runner can deschedule the whole process for longer than the threshold,
        // and that is a real stall the watchdog must report. So one quiet run out of three
        // is enough; a watchdog that counts the short blocks fails all three.
        let quiet = (0..3).any(|_| {
            let (rt, rx, _dog) = watched();
            rt.block_on(async {
                for _ in 0..20 {
                    // Short blocking bits under the threshold do not count.
                    std::thread::sleep(Duration::from_millis(20));
                    tokio::time::sleep(Duration::from_millis(30)).await;
                }
            });
            std::thread::sleep(Duration::from_millis(200));
            rx.try_recv().is_err()
        });
        assert!(quiet, "the watchdog reported in all three runs");
    }

    static RAISES: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

    fn count_raise() {
        RAISES.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }

    #[test]
    fn only_the_link_runtime_workers_are_raised_not_its_blocking_pool() {
        let rt = link_runtime(2, count_raise).unwrap();
        let (worker, blocking) = rt.block_on(async {
            // Some work so both workers park and unpark.
            for _ in 0..20 {
                tokio::spawn(tokio::time::sleep(Duration::from_millis(5)));
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            let worker = tokio::spawn(async { RAISED.with(std::cell::Cell::get) })
                .await
                .unwrap();
            let blocking = tokio::task::spawn_blocking(|| RAISED.with(std::cell::Cell::get))
                .await
                .unwrap();
            (worker, blocking)
        });
        assert!(worker, "a worker runs raised");
        assert!(!blocking, "spawn_blocking work stays at ordinary priority");
        let raised = RAISES.load(std::sync::atomic::Ordering::Relaxed);
        assert!((1..=2).contains(&raised), "once per worker: {raised}");
        rt.shutdown_background();
    }

    #[test]
    fn offload_runs_in_place_on_a_current_thread_runtime() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        assert_eq!(rt.block_on(async { offload("x", || 7) }), 7);
        assert_eq!(offload("no runtime", || 8), 8);
    }

    #[test]
    fn offload_keeps_the_other_tasks_of_a_multi_thread_runtime_running() {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let ticks = tokio::spawn(async {
                let started = std::time::Instant::now();
                let mut worst = Duration::ZERO;
                for _ in 0..20 {
                    let t = std::time::Instant::now();
                    tokio::time::sleep(Duration::from_millis(10)).await;
                    worst = worst.max(t.elapsed());
                }
                (worst, started.elapsed())
            });
            // On a worker, like a request handler would.
            tokio::spawn(async {
                offload("slow call", || {
                    std::thread::sleep(Duration::from_millis(300))
                });
            })
            .await
            .unwrap();
            let (worst, _) = ticks.await.unwrap();
            assert!(worst < Duration::from_millis(150), "{worst:?}");
        });
    }
}
