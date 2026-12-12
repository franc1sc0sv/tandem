//! This machine's display of a monitor that shows the other, off (T-341, [`crate::displays`]):
//! the loop that follows what each monitor shows, the wake before a switch to this machine's input
//! ([`DisplayWake`]) and the restore at exit. The built-in display follows its mode (T-353) in the
//! same turn.

use std::collections::BTreeSet;
use std::sync::{Arc, PoisonError, Weak};
use std::time::{Duration, Instant};

use tandem_core::{BuiltinMode, Config, Machine, MonitorInput, Scene};
use tandem_input::displays::DisplayControl;
use tandem_input::wake::WakeEvents;
use tandem_proto::{Connection, PeerStatus};
use tokio::task::JoinHandle;

use super::Agent;
use crate::displays::DisplayGuard;
use crate::monitors::{inputs, shows};
use crate::orchestrator::{DisplayWake, StepFuture};

/// How often the displays are looked at without any change: for the grace of an unknown input
/// and the end of a wake.
const DISPLAYS_EVERY: Duration = Duration::from_secs(1);

impl Agent {
    /// Starts display control with `guard`: first it turns back on what a previous run left off,
    /// then it follows the monitors. The orchestrator wakes the displays before each switch.
    pub fn start_displays(self: &Arc<Self>, guard: Arc<DisplayGuard>) -> JoinHandle<()> {
        self.start_displays_with_wake(guard, None)
    }

    /// Like [`Agent::start_displays`], and with `wake` the system waking from sleep makes the
    /// displays be looked at again at once, with the waits after a failure forgotten (T-381).
    pub fn start_displays_with_wake(
        self: &Arc<Self>,
        guard: Arc<DisplayGuard>,
        wake: Option<Arc<dyn WakeEvents>>,
    ) -> JoinHandle<()> {
        guard.restore_saved();
        *self
            .displays
            .write()
            .unwrap_or_else(PoisonError::into_inner) = Some(guard);
        self.orch.set_displays(Arc::new(AgentDisplays {
            agent: Arc::downgrade(self),
        }));
        self.refresh_capabilities();
        tokio::spawn(displays_loop(Arc::downgrade(self), wake))
    }

    /// The input engine tells where the keyboard and mouse focus is (T-370).
    pub fn set_input_away(&self, away: bool) {
        self.input_away
            .store(away, std::sync::atomic::Ordering::Relaxed);
    }

    pub fn input_away(&self) -> bool {
        self.input_away.load(std::sync::atomic::Ordering::Relaxed)
    }

    pub fn display_guard(&self) -> Option<Arc<DisplayGuard>> {
        self.displays
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// For the "Monitors" module.
    pub(super) fn display_control(&self) -> DisplayControl {
        self.display_guard()
            .map_or(DisplayControl::NotNeeded, |g| g.control())
    }

    /// Exit: every display this machine turned off goes back on, and none goes off again.
    pub fn restore_displays(&self) {
        if let Some(g) = self.display_guard() {
            g.shut_down();
        }
    }

    /// What each monitor shows now, for this machine's displays.
    fn shows_now(&self) -> std::collections::BTreeMap<String, Machine> {
        let me = self.machine();
        let mut now = shows(&self.monitors(), &self.desk());
        // A monitor that is off is treated like one showing the other machine (T-349): nobody
        // sees this machine's display of it, so it goes off with the same rules and limits.
        for (id, link) in self.monitors.links() {
            if link.state == tandem_core::LinkState::Off {
                now.insert(id, me.other());
            }
        }
        now
    }

    /// Where the display stays on (Windows) its windows are moved to a screen somebody sees.
    fn rescue_windows(
        &self,
        guard: &DisplayGuard,
        now: &std::collections::BTreeMap<String, Machine>,
        t: Instant,
    ) {
        let me = self.machine();
        let keys = self.monitors.keys();
        let on = |m: Machine| {
            keys.iter()
                .filter(|(id, _)| now.get(*id) == Some(&m))
                .map(|(_, key)| *key)
                .collect::<BTreeSet<_>>()
        };
        guard.rescue_windows(&on(me.other()), &on(me), t);
    }

    /// A window appeared, was restored or moved (T-370): only the rescue.
    fn rescue_turn(&self, guard: &DisplayGuard) {
        if guard.rescue_idle() {
            return;
        }
        self.rescue_windows(guard, &self.shows_now(), Instant::now());
    }

    /// One turn: this machine's displays follow what each monitor shows.
    fn reconcile_displays(&self, guard: &DisplayGuard) {
        let me = self.machine();
        let now = self.shows_now();
        // The runtime's clock, which is the system's one outside tests: on a paused one the
        // graces pass with the simulated time.
        let t = tokio::time::Instant::now().into_std();
        // Connected to the other agent now, or held as such by what the UI shows (smoothed): a
        // path lost for a moment is not a lost link.
        let linked = *self.orch.peer_connected().borrow()
            || matches!(
                self.peer_status(),
                PeerStatus::Paired {
                    connection: Connection::Connected { .. } | Connection::Degraded { .. },
                    ..
                }
            );
        guard.set_link(linked, t);
        let keys = self.monitors.keys();
        guard.reconcile(me, &now, &keys, t);
        self.rescue_windows(guard, &now, t);
        // The built-in display after the external ones: what it does depends on which are on.
        let scene = self.state().scene;
        guard.reconcile_builtin(builtin_mode(&self.desk(), scene.as_deref(), me), t);
    }
}

/// The built-in display mode of `me` now (T-374): the one the active scene sets for this machine,
/// or the desk's when the scene sets none (or no scene is active).
pub(super) fn builtin_mode(desk: &Config, scene: Option<&str>, me: Machine) -> BuiltinMode {
    let active: Option<&Scene> = scene.and_then(|id| desk.scenes.iter().find(|s| s.id == id));
    active
        .and_then(|s| s.builtin_display.get(me))
        .unwrap_or_else(|| desk.builtin_display.of(me))
}

/// The orchestrator's view of the displays.
struct AgentDisplays {
    agent: Weak<Agent>,
}

impl DisplayWake for AgentDisplays {
    fn machine_on(&self, monitor: &str, input: MonitorInput) -> Option<Machine> {
        let agent = self.agent.upgrade()?;
        let views = agent.monitors();
        let view = views.iter().find(|v| v.id == monitor);
        inputs(&agent.desk(), monitor, view).machine_on(input)
    }

    fn display_on<'a>(&'a self, monitor: &'a str) -> StepFuture<'a> {
        let guard = self.agent.upgrade().and_then(|a| a.display_guard());
        let monitor = monitor.to_owned();
        Box::pin(async move {
            let Some(guard) = guard else { return Ok(()) };
            tokio::task::spawn_blocking(move || guard.wake(&monitor, Instant::now()))
                .await
                .map_err(|e| format!("the display change stopped: {e}"))?
        })
    }
}

/// Runs `f` off the runtime's threads (CoreGraphics, SetWindowPlacement can take a moment).
async fn blocking(agent: &Weak<Agent>, f: fn(&Agent, &DisplayGuard)) -> bool {
    let Some(a) = agent.upgrade() else {
        return false;
    };
    let Some(guard) = a.display_guard() else {
        return false;
    };
    let turn = tokio::task::spawn_blocking(move || f(&a, &guard));
    if let Err(e) = turn.await {
        tracing::warn!("the display turn stopped: {e}");
    }
    true
}

/// The turn after the system woke: the waits after a failure are forgotten first.
fn wake_turn(a: &Agent, guard: &DisplayGuard) {
    guard.on_wake();
    a.reconcile_displays(guard);
}

async fn displays_loop(agent: Weak<Agent>, wake: Option<Arc<dyn WakeEvents>>) {
    let Some(a) = agent.upgrade() else { return };
    let mut views = a.subscribe_monitors();
    let mut desk = a.subscribe_desk();
    let mut peer = a.subscribe_peer();
    let mut state = a.subscribe();
    let woke = Arc::new(tokio::sync::Notify::new());
    let _wake = wake.and_then(|events| {
        let n = woke.clone();
        match events.watch(Arc::new(move || n.notify_one())) {
            Ok(w) => Some(w),
            Err(e) => {
                tracing::warn!("the system waking is not followed: {e}");
                None
            }
        }
    });
    let rescues = a.display_guard().is_some_and(|g| g.rescues());
    drop(a);
    // Windows that appear, are restored or move get rescued at once, not at the next sweep
    // (T-370); a storm of events is one turn per WINDOW_SETTLE.
    let windows = Arc::new(tokio::sync::Notify::new());
    let _watch = if rescues {
        let n = windows.clone();
        tandem_input::rescue::system_window_watch(Arc::new(move || n.notify_one()))
    } else {
        None
    };
    let _cursor = rescues.then(|| AbortOnDrop(tokio::spawn(cursor_loop(agent.clone()))));
    loop {
        if !blocking(&agent, Agent::reconcile_displays).await {
            return;
        }
        let next = tokio::time::Instant::now() + DISPLAYS_EVERY;
        loop {
            tokio::select! {
                r = views.changed() => if r.is_err() { return } else { break },
                r = desk.changed() => if r.is_err() { return } else { break },
                r = peer.changed() => if r.is_err() { return } else { break },
                r = state.changed() => if r.is_err() { return } else { break },
                () = woke.notified() => {
                    tracing::info!("the system woke: looking at the displays again");
                    if !blocking(&agent, wake_turn).await {
                        return;
                    }
                    break;
                }
                () = tokio::time::sleep_until(next) => break,
                () = windows.notified() => {
                    if !blocking(&agent, Agent::rescue_turn).await {
                        return;
                    }
                    tokio::time::sleep(WINDOW_SETTLE).await;
                }
            }
        }
    }
}

/// How long the window events wait after a rescue turn: an animation is a burst of moves.
const WINDOW_SETTLE: Duration = Duration::from_millis(150);
/// How often the local cursor is checked (T-370): cheap, and a cursor nobody sees is lost.
const CURSOR_EVERY: Duration = Duration::from_millis(100);

struct AbortOnDrop(JoinHandle<()>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// The local cursor never stays on a screen nobody sees, unless the engine has the focus on
/// the other machine.
async fn cursor_loop(agent: Weak<Agent>) {
    let mut every = tokio::time::interval(CURSOR_EVERY);
    every.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        every.tick().await;
        let Some(a) = agent.upgrade() else { return };
        let Some(guard) = a.display_guard() else {
            return;
        };
        if let Some((x, y)) = guard.keep_cursor(!a.input_away()) {
            tracing::debug!(x, y, "the cursor left a screen nobody sees");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn desk() -> Config {
        let mut d = Config::default();
        let mut alone = Scene::new("alone", "Mac alone");
        alone.builtin_display.set(Machine::B, BuiltinMode::Extended);
        let mut work = Scene::new("work", "Work");
        work.builtin_display.set(Machine::A, BuiltinMode::Mirror);
        d.scenes = vec![alone, work];
        d
    }

    #[test]
    fn the_active_scene_overrides_the_desk_mode_of_this_machine_only() {
        let d = desk();
        let me = Machine::B;
        assert_eq!(builtin_mode(&d, None, me), BuiltinMode::ExternalOnly);
        assert_eq!(builtin_mode(&d, Some("alone"), me), BuiltinMode::Extended);
        // "Work" says nothing for this machine: the desk's mode.
        assert_eq!(
            builtin_mode(&d, Some("work"), me),
            BuiltinMode::ExternalOnly
        );
        assert_eq!(
            builtin_mode(&d, Some("work"), Machine::A),
            BuiltinMode::Mirror
        );
        // A scene that no longer exists is no scene.
        assert_eq!(
            builtin_mode(&d, Some("gone"), me),
            BuiltinMode::ExternalOnly
        );
    }

    #[test]
    fn a_scene_wins_over_a_desk_mode_that_was_chosen() {
        let mut d = desk();
        d.builtin_display.set(Machine::B, BuiltinMode::Mirror);
        assert_eq!(builtin_mode(&d, None, Machine::B), BuiltinMode::Mirror);
        assert_eq!(
            builtin_mode(&d, Some("alone"), Machine::B),
            BuiltinMode::Extended
        );
    }
}
