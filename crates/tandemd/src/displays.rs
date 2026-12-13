//! No phantom display (T-341, DESIGN §10): while a monitor shows the other machine, this machine
//! turns off its own display of that monitor, so its trackpad and its windows do not go into a
//! screen nobody sees. It turns it back on when the monitor shows this machine again, before a
//! switch to this machine's input ([`DisplayGuard::wake`]), when the agent exits and at start-up.
//!
//! What it turned off is written to a file next to the state before each change, so a restart
//! after a crash turns it back on ([`DisplayGuard::restore_saved`]).
//!
//! Safety rules: it never turns off the last screen, nor one that is not the last in the order
//! the input engine numbers screens (`screen-N`): turning it off would renumber the others, and
//! the cables would then name the wrong screen. A monitor whose input stops being known is turned
//! back on after [`UNKNOWN_GRACE`].

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, TryLockError, Weak};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use tandem_core::{BuiltinMode, DisplayKey, Machine};
use tandem_input::displays::{BuiltinState, DisplayControl, DisplayPower, SystemDisplay};
use tandem_input::rescue::cursor::CursorMover;
use tandem_input::rescue::{WindowMover, WindowRescue};

use crate::secure::rescue::HiddenSink;

/// How long a monitor's input can be unknown (the other agent left, the owner changes) before its
/// display is turned back on: shorter would turn it on and off during a normal owner handover.
pub const UNKNOWN_GRACE: Duration = Duration::from_secs(15);

/// How long a display woken for a switch stays on while the monitor does not show this machine
/// yet: the switch's maximum time with room. If the switch failed, it goes off again after this.
pub const WAKE_HOLD: Duration = Duration::from_secs(30);

/// The first wait before trying again to turn a display back on after a failure; it doubles up to
/// [`RETRY_MAX`]. macOS refuses (`CGCompleteDisplayConfiguration` 1001) while the display is not
/// there to take the change, for example while the monitor's input is on the other machine or the
/// id it had is gone, so retrying every turn only fills the log.
pub const RETRY_FIRST: Duration = Duration::from_secs(1);
pub const RETRY_MAX: Duration = Duration::from_secs(60);

/// The built-in display is tried again at a shorter cap (T-381): a Mac whose screen stays black
/// after waking is a Mac nobody can use, so it keeps trying every few seconds until it lands.
pub const BUILTIN_RETRY_MAX: Duration = Duration::from_secs(5);

/// How long there must be no link with the other machine before the built-in display comes on
/// whatever its mode says (T-381): long enough for a blip not to flash it, short enough that a
/// Mac that lost the PC shows its own screen at once.
pub const NO_LINK_GRACE: Duration = Duration::from_secs(2);

/// How often the built-in display is looked at when nothing changed (T-374): the system's
/// display queries are not free and a window server that is busy should not be asked every second.
/// A change of mode or of which monitors show this machine is looked at at once.
pub const BUILTIN_TICK: Duration = Duration::from_secs(5);

/// How long the same external screens must be seen, unbroken, before the panel goes off (T-379).
/// Just after the panel comes on macOS reconfigures and a display that is already gone can still
/// be listed for a moment; going off on that reading leaves the Mac with no screen at all.
pub const OFF_SETTLE: Duration = Duration::from_secs(4);

/// While the panel is off it is looked at this often: losing the externals must bring it back
/// within a second, not at the slow tick.
pub const OFF_WATCH: Duration = Duration::from_secs(1);

/// When the next try of a display that failed to come back is due, and how many failed.
#[derive(Debug, Clone, Copy)]
struct Retry {
    at: Instant,
    wait: Duration,
    failures: u32,
}

impl Retry {
    fn first(now: Instant) -> Self {
        Retry {
            at: now + RETRY_FIRST,
            wait: RETRY_FIRST,
            failures: 1,
        }
    }

    fn next(self, now: Instant) -> Self {
        self.next_capped(now, RETRY_MAX)
    }

    fn next_capped(self, now: Instant, max: Duration) -> Self {
        let wait = (self.wait * 2).min(max);
        Retry {
            at: now + wait,
            wait,
            failures: self.failures + 1,
        }
    }
}

/// What the built-in display was before this machine changed it for its mode (T-353), to put it
/// back at exit and after a crash.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
struct SavedBuiltin {
    id: u32,
    /// It was on (a screen of its own or a mirror).
    on: bool,
    /// The display it mirrored.
    mirror_of: Option<u32>,
}

/// A display this machine turned off: the monitor it is, its system id and its EDID identity.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
struct OffDisplay {
    id: u32,
    vendor: u16,
    product: u16,
    serial: u32,
}

impl OffDisplay {
    fn key(self) -> DisplayKey {
        DisplayKey {
            vendor: self.vendor,
            product: self.product,
            serial: self.serial,
        }
    }
}

#[derive(Debug, Default)]
struct Inner {
    /// Monitor id → its display that this machine turned off.
    off: BTreeMap<String, OffDisplay>,
    /// Monitors woken for a switch to this machine: kept on until then.
    holds: BTreeMap<String, Instant>,
    /// Since when the input of a monitor whose display is off is not known.
    unknown_since: BTreeMap<String, Instant>,
    /// Why each monitor that shows the other was left on, so it is logged once.
    skipped: BTreeMap<String, String>,
    /// Displays that failed to come back: when to try again (T-353).
    retry: BTreeMap<String, Retry>,
    /// The built-in display as it was before its mode changed it (T-353).
    builtin: Option<SavedBuiltin>,
    /// When the built-in display was last looked at, and with which mode and `away` set.
    builtin_looked: Option<(Instant, BuiltinMode, BTreeSet<DisplayKey>)>,
    /// The last state the built-in display was set to, and the next try after a failure.
    builtin_set: Option<BuiltinState>,
    builtin_retry: Option<Retry>,
    /// Since when there is no link with the other machine; `None`: there is one (or nobody has
    /// said otherwise).
    unlinked_since: Option<Instant>,
    /// The last reading of "no link for long enough", to look again when it changes.
    builtin_no_link: bool,
    /// The ids of the external screens that count for the panel, and since when exactly that set
    /// has been seen without a break. Empty readings and any change restart it (T-379).
    externals_seen: Option<(BTreeSet<u32>, Instant)>,
    /// The panel wants to go off but is waiting for the externals to settle: look again soon.
    builtin_settling: bool,
    /// The EDID identity of every external display whose monitor does not show this machine (or
    /// whose input has been unknown for [`UNKNOWN_GRACE`]): nobody sees this machine on them, so
    /// the built-in display does not count them as a screen (T-374).
    away: BTreeSet<DisplayKey>,
    /// Since when the input of each monitor is unknown, by display, for `away`.
    unknown_keys: BTreeMap<DisplayKey, Instant>,
    /// The agent is exiting: nothing goes off any more.
    stopped: bool,
    /// When each screen was last known to show the other machine, for the window rescue: an
    /// input that is briefly unknown (a DDC read that failed) does not bring the windows back.
    hidden_at: BTreeMap<DisplayKey, Instant>,
}

/// This machine's display control in the agent.
#[derive(Debug)]
pub struct DisplayGuard {
    power: Arc<dyn DisplayPower>,
    /// Where the displays turned off are saved; `None` keeps them in memory (tests).
    file: Option<PathBuf>,
    inner: Mutex<Inner>,
    /// Moves the windows off a screen nobody sees where the display cannot be turned off
    /// (Windows, T-360).
    rescue: Option<WindowRescue>,
    /// Takes the local cursor off a screen nobody sees (T-370).
    cursor: Option<Arc<dyn CursorMover>>,
    /// The helper that rescues the windows this agent may not move (T-370).
    helper: Option<Arc<dyn HiddenSink>>,
    /// How often the built-in display is looked at with nothing changed ([`BUILTIN_TICK`]).
    builtin_tick: Duration,
    off_settle: Duration,
}

/// The helper's rescue of this system (T-370): on Windows, the input helper's hidden-screens
/// pipe; none elsewhere.
pub fn system_hidden_sink() -> Option<Arc<dyn HiddenSink>> {
    #[cfg(windows)]
    {
        Some(Arc::new(crate::secure::rescue::HelperHidden::new(
            Box::new(crate::secure::windows::HiddenPipe::new()),
        )))
    }
    #[cfg(not(windows))]
    {
        None
    }
}

fn lock(m: &Mutex<Inner>) -> MutexGuard<'_, Inner> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

impl DisplayGuard {
    pub fn new(power: Arc<dyn DisplayPower>, file: Option<PathBuf>) -> Self {
        DisplayGuard {
            power,
            file,
            inner: Mutex::new(Inner::default()),
            rescue: None,
            cursor: None,
            helper: None,
            builtin_tick: BUILTIN_TICK,
            off_settle: OFF_SETTLE,
        }
    }

    /// Another settle time before the panel goes off (tests on a paused clock, where `Instant`
    /// does not move).
    #[must_use]
    pub fn with_off_settle(mut self, settle: Duration) -> Self {
        self.off_settle = settle;
        self
    }

    /// Another slow tick for the built-in display (tests that run on a paused clock).
    #[must_use]
    pub fn with_builtin_tick(mut self, tick: Duration) -> Self {
        self.builtin_tick = tick;
        self
    }

    /// With the window rescue of this system, if it has one.
    #[must_use]
    pub fn with_rescue(mut self, mover: Option<Arc<dyn WindowMover>>) -> Self {
        self.rescue = mover.map(WindowRescue::new);
        self
    }

    /// With the cursor rescue of this system, if it has one (T-370).
    #[must_use]
    pub fn with_cursor(mut self, cursor: Option<Arc<dyn CursorMover>>) -> Self {
        self.cursor = cursor;
        self
    }

    /// With the helper's rescue, if this system has one (T-370): while it takes the hidden
    /// screens, it rescues the new windows and this agent only takes back the ones it moved.
    #[must_use]
    pub fn with_helper(mut self, helper: Option<Arc<dyn HiddenSink>>) -> Self {
        self.helper = helper;
        self
    }

    /// There is a window rescue: worth listening to window events.
    pub fn rescues(&self) -> bool {
        self.rescue.is_some()
    }

    /// The rescue has nothing hidden and nothing moved: a window event has nothing to do
    /// (the 1 s turn notices a screen that becomes hidden).
    pub fn rescue_idle(&self) -> bool {
        self.rescue.as_ref().is_none_or(WindowRescue::idle)
    }

    /// The cursor leaves a hidden screen of the last rescue turn, unless the input focus is on
    /// the other machine (`focus_here` false). Returns where it went.
    ///
    /// The screens are those of the last rescue turn: after a change of the screens they can be
    /// up to one turn (1 s) old, which only delays the check.
    pub fn keep_cursor(&self, focus_here: bool) -> Option<(i32, i32)> {
        let (Some(r), Some(c)) = (&self.rescue, &self.cursor) else {
            return None;
        };
        tandem_input::rescue::cursor::keep_cursor(c.as_ref(), &r.screens_seen(), focus_here)
    }

    /// Moves the windows off the screens of the monitors in `hidden` (those that show the other
    /// machine) and puts them back when they are seen again (`shown`, they show this one). A
    /// screen in neither, whose input is not known, stays hidden for [`UNKNOWN_GRACE`].
    pub fn rescue_windows(
        &self,
        hidden: &BTreeSet<DisplayKey>,
        shown: &BTreeSet<DisplayKey>,
        now: Instant,
    ) {
        let Some(r) = &self.rescue else { return };
        let effective = {
            let mut inner = lock(&self.inner);
            for k in hidden {
                inner.hidden_at.insert(*k, now);
            }
            inner.hidden_at.retain(|k, at| {
                !shown.contains(k) && now.saturating_duration_since(*at) < UNKNOWN_GRACE
            });
            inner.hidden_at.keys().copied().collect::<BTreeSet<_>>()
        };
        let delegated = self
            .helper
            .as_ref()
            .is_some_and(|h| h.set_hidden(&effective, now));
        r.reconcile_with(&effective, now, !delegated);
    }

    pub fn control(&self) -> DisplayControl {
        self.power.control()
    }

    /// The monitors whose display this machine has off now.
    pub fn off(&self) -> Vec<String> {
        lock(&self.inner).off.keys().cloned().collect()
    }

    /// Start-up: what a previous run left off (it crashed or was killed) is turned back on.
    pub fn restore_saved(&self) {
        if let Some(b) = self.builtin_file().as_deref().and_then(load_builtin) {
            tandem_journal::record(
                "display.builtin",
                tandem_journal::json!({"cause": "restore_after_previous_run"}),
            );
            tracing::info!("putting the built-in display back as a previous run found it");
            lock(&self.inner).builtin = Some(b);
            self.restore_builtin();
        }
        let saved = self.file.as_deref().map(load).unwrap_or_default();
        if saved.is_empty() {
            return;
        }
        tracing::info!(
            monitors = ?saved.keys().collect::<Vec<_>>(),
            "turning back on the displays a previous run left off"
        );
        lock(&self.inner).off.extend(saved);
        self.restore_all();
    }

    /// Turns every display this machine turned off back on: at exit, on a panic and at start-up.
    /// The ones that fail stay recorded, so the next turn tries again.
    pub fn restore_all(&self) {
        let mut inner = lock(&self.inner);
        let off = std::mem::take(&mut inner.off);
        for (monitor, d) in off {
            if let Err(e) = self.enable(d) {
                tracing::warn!("could not turn the display of {monitor} back on: {e}");
                inner.off.insert(monitor, d);
            }
        }
        inner.holds.clear();
        inner.unknown_since.clear();
        inner.retry.clear();
        self.save(&inner);
        drop(inner);
        self.restore_builtin();
    }

    /// Turns `d` back on: by the id it had or, if macOS refuses it, by the id the system now gives
    /// a display with its EDID identity. `Ok` also when it is already on.
    fn enable(&self, d: OffDisplay) -> Result<(), String> {
        let first = match self.power.set_enabled(d.id, true) {
            Ok(()) => return Ok(()),
            Err(e) => e.to_string(),
        };
        if self.already_on(d) {
            return Ok(());
        }
        let key = d.key();
        let online = self.power.online().unwrap_or_default();
        match online.iter().find(|s| s.key == Some(key)) {
            Some(s) if s.id != d.id => self
                .power
                .set_enabled(s.id, true)
                .map_err(|e| format!("{first}; with its new id {}: {e}", s.id)),
            Some(_) => Err(first),
            None if online.is_empty() => Err(first),
            None => Err(format!("{first} (the system does not list it now)")),
        }
    }

    /// From the panic hook: the panic may have happened with the lock held on this very thread,
    /// so it never waits for it. Without the lock, it turns on what the file says and leaves the
    /// record as it is.
    pub fn restore_on_panic(&self) {
        match self.inner.try_lock() {
            Ok(inner) => {
                drop(inner);
                self.restore_all();
            }
            Err(TryLockError::Poisoned(p)) => {
                drop(p);
                self.restore_all();
            }
            Err(TryLockError::WouldBlock) => {
                for d in self.file.as_deref().map(load).unwrap_or_default().values() {
                    let _ = self.power.set_enabled(d.id, true);
                }
                if let Some(b) = self.builtin_file().as_deref().and_then(load_builtin)
                    && b.on
                {
                    let _ = self.power.set_builtin(b.id, BuiltinState::Own);
                }
            }
        }
    }

    /// Exit: everything goes back on and nothing goes off again, whatever the loop still sees.
    pub fn shut_down(&self) {
        lock(&self.inner).stopped = true;
        self.restore_all();
    }

    /// Before a switch to this machine's input of `monitor`: its display goes back on now, so the
    /// monitor never shows a black input, and stays on for [`WAKE_HOLD`] while the switch lands.
    pub fn wake(&self, monitor: &str, now: Instant) -> Result<(), String> {
        let mut inner = lock(&self.inner);
        inner.holds.insert(monitor.to_owned(), now + WAKE_HOLD);
        let Some(d) = inner.off.get(monitor).copied() else {
            return Ok(());
        };
        self.power
            .set_enabled(d.id, true)
            .map_err(|e| format!("turn the display of {monitor} back on: {e}"))?;
        tracing::info!(monitor, "display back on before the switch to this machine");
        inner.off.remove(monitor);
        inner.unknown_since.remove(monitor);
        self.save(&inner);
        Ok(())
    }

    /// Follows what each monitor shows (`shows`, from the owner's real input) with this machine's
    /// displays: off while the monitor shows the other machine, on otherwise. `keys` is the EDID
    /// identity of each monitor this machine sees.
    pub fn reconcile(
        &self,
        me: Machine,
        shows: &BTreeMap<String, Machine>,
        keys: &BTreeMap<String, DisplayKey>,
        now: Instant,
    ) {
        let mut inner = lock(&self.inner);
        inner
            .holds
            .retain(|m, until| now < *until && shows.get(m) != Some(&me));
        Self::follow_away(&mut inner, me, shows, keys, now);
        self.turn_on_shown(&mut inner, me, shows, now);
        if inner.stopped || self.power.control() != DisplayControl::Available {
            return;
        }
        for (monitor, key) in keys {
            let away = shows.get(monitor) == Some(&me.other());
            if !away || inner.off.contains_key(monitor) || inner.holds.contains_key(monitor) {
                inner.skipped.remove(monitor);
                continue;
            }
            match self.turn_off(&mut inner, monitor, *key) {
                Ok(()) => {
                    inner.skipped.remove(monitor);
                }
                Err(why) => {
                    if inner.skipped.get(monitor) != Some(&why) {
                        tracing::info!(monitor, "its display stays on: {why}");
                        inner.skipped.insert(monitor.clone(), why);
                    }
                }
            }
        }
    }

    /// Which external displays show nothing of this machine (T-374): their monitor shows the other
    /// machine, or its input is not known for the grace (a lost link must not leave a Mac with its
    /// built-in display off and every other screen on the PC's input).
    fn follow_away(
        inner: &mut Inner,
        me: Machine,
        shows: &BTreeMap<String, Machine>,
        keys: &BTreeMap<String, DisplayKey>,
        now: Instant,
    ) {
        let mut away = BTreeSet::new();
        let mut unknown = BTreeMap::new();
        for (monitor, key) in keys {
            match shows.get(monitor) {
                Some(m) if *m == me => {}
                Some(_) => {
                    away.insert(*key);
                }
                None => {
                    let since = inner.unknown_keys.get(key).copied().unwrap_or(now);
                    unknown.insert(*key, since);
                    if now.saturating_duration_since(since) >= UNKNOWN_GRACE {
                        away.insert(*key);
                    }
                }
            }
        }
        inner.away = away;
        inner.unknown_keys = unknown;
    }

    /// The displays off whose monitor shows this machine again, or whose input has not been known
    /// for [`UNKNOWN_GRACE`], go back on.
    fn turn_on_shown(
        &self,
        inner: &mut Inner,
        me: Machine,
        shows: &BTreeMap<String, Machine>,
        now: Instant,
    ) {
        let mut changed = false;
        for (monitor, d) in inner.off.clone() {
            let back = match shows.get(&monitor) {
                Some(m) if *m == me.other() => {
                    inner.unknown_since.remove(&monitor);
                    false
                }
                Some(_) => true,
                None => {
                    let since = *inner.unknown_since.entry(monitor.clone()).or_insert(now);
                    now.saturating_duration_since(since) >= UNKNOWN_GRACE
                }
            };
            if !back {
                inner.retry.remove(&monitor);
                continue;
            }
            let retry = inner.retry.get(&monitor).copied();
            if retry.is_some_and(|r| now < r.at) {
                continue;
            }
            match self.enable(d) {
                Ok(()) => {
                    tandem_journal::record(
                        "display.state",
                        tandem_journal::json!({
                            "monitor": monitor, "on": true, "cause": "monitor_shows_this_machine",
                            "failures": retry.map(|r| r.failures),
                        }),
                    );
                    match retry {
                        Some(r) => tracing::info!(
                            monitor,
                            failures = r.failures,
                            "display back on after failing"
                        ),
                        None => tracing::info!(monitor, "display back on"),
                    }
                    inner.off.remove(&monitor);
                    inner.unknown_since.remove(&monitor);
                    inner.retry.remove(&monitor);
                    changed = true;
                }
                Err(e) => {
                    // Reported once; then tried again less and less often, without a word.
                    let next = match retry {
                        None => {
                            tracing::warn!(
                                "could not turn the display of {monitor} back on, trying again: {e}"
                            );
                            Retry::first(now)
                        }
                        Some(r) => {
                            tracing::debug!(monitor, failures = r.failures + 1, "still off: {e}");
                            r.next(now)
                        }
                    };
                    inner.retry.insert(monitor, next);
                }
            }
        }
        if changed {
            self.save(inner);
        }
    }

    /// The system lists a screen with the identity of `d` again: it is on (the id it had may
    /// not exist after a restart of the session).
    fn already_on(&self, d: OffDisplay) -> bool {
        let key = d.key();
        self.power
            .active()
            .is_ok_and(|a| a.iter().any(|s| s.key == Some(key)))
    }

    fn turn_off(&self, inner: &mut Inner, monitor: &str, key: DisplayKey) -> Result<(), String> {
        let active = self.power.active().map_err(|e| e.to_string())?;
        let mut found = active
            .iter()
            .enumerate()
            .filter(|(_, d)| d.key == Some(key));
        let (index, display) = match (found.next(), found.next()) {
            (Some(one), None) => one,
            (None, _) => return Err("the system does not list a screen with its EDID".into()),
            (Some(_), Some(_)) => return Err("two screens have its EDID".into()),
        };
        if active.len() < 2 {
            return Err("it is the only screen".into());
        }
        if index + 1 != active.len() {
            return Err(
                "it is not the last screen: turning it off would renumber the others (make another screen the main one)"
                    .into(),
            );
        }
        let entry = OffDisplay {
            id: display.id,
            vendor: key.vendor,
            product: key.product,
            serial: key.serial,
        };
        // Saved first: a crash right after the change still turns it back on at start-up.
        inner.off.insert(monitor.to_owned(), entry);
        self.save(inner);
        if let Err(e) = self.power.set_enabled(display.id, false) {
            inner.off.remove(monitor);
            self.save(inner);
            return Err(format!("could not turn it off: {e}"));
        }
        tandem_journal::record(
            "display.state",
            tandem_journal::json!({
                "monitor": monitor, "on": false, "cause": "monitor_shows_the_other_machine",
            }),
        );
        tracing::info!(monitor, "display off: the monitor shows the other machine");
        Ok(())
    }

    /// Whether there is a link with the other machine now (T-381). Without one for
    /// [`NO_LINK_GRACE`] the built-in display is on, whatever the mode: nobody else shows this
    /// machine's screens. The agent says it every turn, from its first one, so a Mac that never
    /// connected since start-up has its screen too.
    pub fn set_link(&self, linked: bool, now: Instant) {
        let mut inner = lock(&self.inner);
        if linked {
            inner.unlinked_since = None;
        } else if inner.unlinked_since.is_none() {
            inner.unlinked_since = Some(now);
        }
    }

    /// The system woke up (T-381): the displays were reconfigured and what failed before may work
    /// now, so the waits end and the next turn looks at everything again.
    pub fn on_wake(&self) {
        let mut inner = lock(&self.inner);
        inner.builtin_retry = None;
        inner.builtin_looked = None;
        inner.builtin_set = None;
        inner.externals_seen = None;
        inner.retry.clear();
    }

    /// The built-in display follows `mode` (T-353): off, mirroring the main external display or
    /// on its own while an external display is active; on and on its own when none is. In
    /// `Extended` mode only what this machine changed is undone: macOS's own settings stay.
    /// With the lid closed it is never touched.
    pub fn reconcile_builtin(&self, mode: BuiltinMode, now: Instant) {
        let mut inner = lock(&self.inner);
        if inner.stopped
            || self.power.control() != DisplayControl::Available
            || self.power.lid_closed()
        {
            return;
        }
        // After a failure the system is not even asked until the wait is over.
        if inner.builtin_retry.is_some_and(|r| now < r.at) {
            return;
        }
        let no_link = inner
            .unlinked_since
            .is_some_and(|since| now.saturating_duration_since(since) >= NO_LINK_GRACE);
        if no_link != inner.builtin_no_link {
            inner.builtin_no_link = no_link;
            inner.builtin_looked = None;
        }
        let held = self.hold_active();
        let seen = (mode, inner.away.clone());
        // Off or about to be: watched closely, since losing the externals must turn it on.
        let tick = if inner.builtin_settling || inner.builtin_set == Some(BuiltinState::Off) {
            self.builtin_tick.min(OFF_WATCH)
        } else {
            self.builtin_tick
        };
        if let Some((at, m, a)) = &inner.builtin_looked
            && (*m, a) == (seen.0, &seen.1)
            && inner.builtin_retry.is_none()
            && !held
            && now.saturating_duration_since(*at) < tick
        {
            return;
        }
        inner.builtin_looked = Some((now, seen.0, seen.1));
        let Ok(online) = self.power.online() else {
            return;
        };
        let Some(builtin) = online.iter().find(|d| d.builtin).copied() else {
            return;
        };
        // The same screens, unbroken: any change (or none at all) restarts the count.
        let counted: BTreeSet<u32> = counting_externals(&online, &inner.away)
            .iter()
            .map(|d| d.id)
            .collect();
        inner.externals_seen = match inner.externals_seen.take() {
            _ if counted.is_empty() => None,
            Some((ids, since)) if ids == counted => Some((ids, since)),
            _ => Some((counted, now)),
        };
        let settled = inner
            .externals_seen
            .as_ref()
            .is_some_and(|(_, since)| now.saturating_duration_since(*since) >= self.off_settle);
        inner.builtin_settling = false;
        let want = if held {
            // The manual escape (T-374): on, whatever the mode says.
            Some(match current_state(&builtin) {
                BuiltinState::Off => BuiltinState::Own,
                s => s,
            })
        } else if no_link {
            // Nobody else is showing this machine: its own screen is on, in any mode.
            Some(BuiltinState::Own)
        } else {
            builtin_target(mode, &online, inner.builtin, &inner.away)
        };
        let Some(want) = want else {
            inner.builtin_retry = None;
            return;
        };
        // Off only on externals confirmed over time; until then the panel stays as it is.
        if want == BuiltinState::Off && current_state(&builtin) != BuiltinState::Off && !settled {
            inner.builtin_settling = true;
            return;
        }
        if current_state(&builtin) == want {
            inner.builtin_set = Some(want);
            inner.builtin_retry = None;
            if inner.builtin.is_some_and(|b| restored(b, &builtin)) {
                inner.builtin = None;
                self.save_builtin(&inner);
            }
            return;
        }
        if inner.builtin_retry.is_some_and(|r| now < r.at) {
            return;
        }
        if inner.builtin.is_none() {
            // Saved first: a crash right after the change still puts it back at start-up.
            inner.builtin = Some(SavedBuiltin {
                id: builtin.id,
                on: builtin.enabled,
                mirror_of: builtin.mirror_of,
            });
            self.save_builtin(&inner);
        }
        match self.power.set_builtin(builtin.id, want) {
            Ok(()) => {
                if inner.builtin_set != Some(want) {
                    tandem_journal::record(
                        "display.builtin",
                        tandem_journal::json!({
                            "mode": mode.as_str(), "state": format!("{want:?}"), "id": builtin.id,
                        }),
                    );
                    tracing::info!(mode = mode.as_str(), state = ?want, "built-in display set");
                }
                inner.builtin_set = Some(want);
                inner.builtin_retry = None;
                // The system reconfigures after a change: what it lists now proves nothing.
                inner.externals_seen = None;
                let back = SystemDisplay {
                    enabled: want != BuiltinState::Off,
                    mirror_of: match want {
                        BuiltinState::Mirror(of) => Some(of),
                        _ => None,
                    },
                    ..builtin
                };
                if inner.builtin.is_some_and(|b| restored(b, &back)) {
                    inner.builtin = None;
                    self.save_builtin(&inner);
                }
            }
            Err(e) => {
                inner.builtin_retry = Some(match inner.builtin_retry {
                    None => {
                        tracing::warn!(
                            "could not set the built-in display ({want:?}), trying again: {e}"
                        );
                        Retry::first(now)
                    }
                    Some(r) => r.next_capped(now, BUILTIN_RETRY_MAX),
                });
            }
        }
    }

    /// At exit and at start-up: the built-in display goes back to how this machine found it. One
    /// that was off is left as it is: turning it off again could leave no display at all.
    fn restore_builtin(&self) {
        let mut inner = lock(&self.inner);
        if self.power.control() != DisplayControl::Available || self.power.lid_closed() {
            return;
        }
        let online = self.power.online().unwrap_or_default();
        let now = online.iter().find(|d| d.builtin).copied();
        // Without a record, a panel found on is left alone; one found off still comes back
        // (T-374): the Mac is never left without its screen when Tandem is not managing it.
        let Some(saved) = inner.builtin.or_else(|| {
            now.filter(|d| !d.enabled).map(|d| SavedBuiltin {
                id: d.id,
                on: true,
                mirror_of: None,
            })
        }) else {
            return;
        };
        let id = now.map_or(saved.id, |d| d.id);
        let off = now.is_none_or(|d| !d.enabled);
        if off || (saved.on && now.is_none_or(|d| !restored(saved, &d))) {
            let state = match saved.mirror_of {
                Some(of) if online.iter().any(|d| d.id == of && d.enabled) => {
                    BuiltinState::Mirror(of)
                }
                _ => BuiltinState::Own,
            };
            if let Err(e) = self.power.set_builtin(id, state) {
                tracing::warn!("could not put the built-in display back: {e}");
                return;
            }
            tracing::info!(?state, "the built-in display is on");
        }
        inner.builtin = None;
        inner.builtin_set = None;
        inner.builtin_retry = None;
        self.save_builtin(&inner);
    }

    /// The manual escape (`tandemd --builtin-on`, the tray) asked to keep the panel on and the
    /// request has not expired.
    fn hold_active(&self) -> bool {
        self.file
            .as_deref()
            .and_then(Path::parent)
            .is_some_and(|dir| hold_until(dir).is_some_and(|until| SystemTime::now() < until))
    }

    fn builtin_file(&self) -> Option<PathBuf> {
        self.file
            .as_ref()
            .map(|f| f.with_file_name("builtin-display.json"))
    }

    fn save_builtin(&self, inner: &Inner) {
        let Some(file) = self.builtin_file() else {
            return;
        };
        let result = match inner.builtin {
            Some(b) => serde_json::to_vec_pretty(&b)
                .map_err(std::io::Error::other)
                .and_then(|bytes| write_atomic(&file, &bytes)),
            None => match std::fs::remove_file(&file) {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
                _ => Ok(()),
            },
        };
        if let Err(e) = result {
            tracing::warn!("could not save the built-in display state: {e}");
        }
    }

    fn save(&self, inner: &Inner) {
        let Some(file) = &self.file else { return };
        if let Err(e) = save(file, &inner.off) {
            tracing::warn!("could not save the displays turned off: {e}");
        }
    }
}

/// The agent's guard, for an exit that does not go back through the agent: on macOS AppKit ends
/// the process itself at the end of the session (T-333, T-334).
static AT_PROCESS_EXIT: Mutex<Option<Weak<DisplayGuard>>> = Mutex::new(None);

impl DisplayGuard {
    /// Makes this guard the one [`restore_at_process_exit`] turns back on.
    pub fn register_for_process_exit(self: &Arc<Self>) {
        *AT_PROCESS_EXIT
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(Arc::downgrade(self));
    }
}

/// Right before the process ends outside the agent's shutdown: the displays this machine turned
/// off go back on. It runs on AppKit's main thread, so like a panic it never waits for the
/// guard's lock ([`DisplayGuard::restore_on_panic`]).
pub fn restore_at_process_exit() {
    let guard = AT_PROCESS_EXIT
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .as_ref()
        .and_then(Weak::upgrade);
    if let Some(guard) = guard {
        guard.restore_on_panic();
    }
}

fn current_state(d: &SystemDisplay) -> BuiltinState {
    match (d.enabled, d.mirror_of) {
        (false, _) => BuiltinState::Off,
        (true, Some(of)) => BuiltinState::Mirror(of),
        (true, None) => BuiltinState::Own,
    }
}

/// The built-in display is as it was saved.
fn restored(saved: SavedBuiltin, now: &SystemDisplay) -> bool {
    now.enabled == saved.on && (!saved.on || now.mirror_of == saved.mirror_of)
}

/// The external displays that are a screen for the Mac's user: on, not mirrored and not showing
/// the other machine (T-374).
fn counting_externals<'a>(
    online: &'a [SystemDisplay],
    away: &BTreeSet<DisplayKey>,
) -> Vec<&'a SystemDisplay> {
    online
        .iter()
        .filter(|d| !d.builtin && d.enabled && d.mirror_of.is_none())
        .filter(|d| !d.key.is_some_and(|k| away.contains(&k)))
        .collect()
}

/// What the built-in display should be, or `None` to leave it as it is. Without an active external
/// display it is always on: the user is never left without a screen.
fn builtin_target(
    mode: BuiltinMode,
    online: &[SystemDisplay],
    saved: Option<SavedBuiltin>,
    away: &BTreeSet<DisplayKey>,
) -> Option<BuiltinState> {
    // An external display that shows nothing of this machine is not a screen (T-374).
    let externals = counting_externals(online, away);
    let Some(first) = externals.first() else {
        // A mirror of a display nobody sees would be black as well: on its own.
        return Some(BuiltinState::Own);
    };
    match mode {
        BuiltinMode::ExternalOnly => Some(BuiltinState::Off),
        BuiltinMode::Mirror => {
            let main = externals.iter().find(|d| d.main).unwrap_or(first);
            Some(BuiltinState::Mirror(main.id))
        }
        BuiltinMode::Extended => match saved {
            Some(s) => Some(match (s.on, s.mirror_of) {
                (true, Some(of)) if externals.iter().any(|d| d.id == of) => {
                    BuiltinState::Mirror(of)
                }
                _ => BuiltinState::Own,
            }),
            // Nothing of Tandem's to undo, but "on" means on: a panel left off (by an older
            // version, or by hand) comes back. One the user mirrors is left as it is.
            None => online
                .iter()
                .any(|d| d.builtin && !d.enabled)
                .then_some(BuiltinState::Own),
        },
    }
}

/// The file of the manual escape, next to the other state files.
const HOLD_FILE: &str = "builtin-hold";

/// How long the manual escape keeps the panel on.
pub const BUILTIN_HOLD: Duration = Duration::from_secs(3600);

/// Until when the manual escape holds the panel on, if it was asked.
fn hold_until(dir: &Path) -> Option<SystemTime> {
    let text = std::fs::read_to_string(dir.join(HOLD_FILE)).ok()?;
    let secs: u64 = text.trim().parse().ok()?;
    Some(UNIX_EPOCH + Duration::from_secs(secs))
}

/// Writes the escape: the running agent leaves the panel on until `until`.
pub fn hold_builtin_on(dir: &Path, until: SystemTime) -> std::io::Result<()> {
    let secs = until
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    write_atomic(&dir.join(HOLD_FILE), secs.to_string().as_bytes())
}

/// The manual escape (T-374): turns the built-in display on from this process, without the
/// agent, and asks a running agent to leave it on for [`BUILTIN_HOLD`]. Says what it did.
pub fn builtin_on(power: &dyn DisplayPower, dir: &Path, now: SystemTime) -> Result<String, String> {
    if let DisplayControl::Unavailable(why) = power.control() {
        return Err(format!("display control is not available: {why}"));
    }
    let online = power.online().map_err(|e| e.to_string())?;
    let Some(panel) = online.iter().find(|d| d.builtin).copied() else {
        return Err("this machine has no built-in display".into());
    };
    hold_builtin_on(dir, now + BUILTIN_HOLD)
        .map_err(|e| format!("could not write the hold: {e}"))?;
    if power.lid_closed() {
        return Ok("the lid is closed: the built-in display comes on when it opens".into());
    }
    if panel.enabled {
        return Ok(
            "the built-in display is already on; Tandem will leave it on for an hour".into(),
        );
    }
    power
        .set_builtin(panel.id, BuiltinState::Own)
        .map_err(|e| format!("could not turn the built-in display on: {e}"))?;
    Ok("the built-in display is on; Tandem will leave it on for an hour".into())
}

/// [`builtin_on`] with this system's display control: for the command line and the tray.
pub fn builtin_on_here(dir: &Path) -> Result<String, String> {
    let power = tandem_input::displays::system_display_power();
    builtin_on(power.as_ref(), dir, SystemTime::now())
}

fn load_builtin(file: &Path) -> Option<SavedBuiltin> {
    let bytes = match std::fs::read(file) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return None,
        Err(e) => {
            tracing::warn!("could not read {}: {e}", file.display());
            return None;
        }
    };
    serde_json::from_slice(&bytes)
        .map_err(|e| tracing::warn!("{} is unreadable, ignored: {e}", file.display()))
        .ok()
}

fn write_atomic(file: &Path, bytes: &[u8]) -> std::io::Result<()> {
    if let Some(dir) = file.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let tmp = file.with_extension("json.tmp");
    std::fs::write(&tmp, bytes)?;
    std::fs::rename(&tmp, file)
}

fn load(file: &Path) -> BTreeMap<String, OffDisplay> {
    match std::fs::read(file) {
        Ok(bytes) => serde_json::from_slice(&bytes).unwrap_or_else(|e| {
            tracing::warn!("{} is unreadable, ignored: {e}", file.display());
            BTreeMap::new()
        }),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => BTreeMap::new(),
        Err(e) => {
            tracing::warn!("could not read {}: {e}", file.display());
            BTreeMap::new()
        }
    }
}

/// Empty, the file goes away; otherwise it is replaced in one step (temporary file + rename).
fn save(file: &Path, off: &BTreeMap<String, OffDisplay>) -> std::io::Result<()> {
    if off.is_empty() {
        return match std::fs::remove_file(file) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
            _ => Ok(()),
        };
    }
    let bytes = serde_json::to_vec_pretty(off).map_err(std::io::Error::other)?;
    write_atomic(file, &bytes)
}

#[cfg(test)]
mod tests {
    use tandem_input::displays::{FakeDisplayPower, PowerDisplay};

    use super::*;

    #[test]
    fn extended_turns_on_a_panel_left_off_without_a_record_but_keeps_a_users_mirror() {
        let panel = |enabled: bool, mirror_of: Option<u32>| SystemDisplay {
            id: 1,
            key: None,
            builtin: true,
            enabled,
            mirror_of,
            main: false,
        };
        let external = SystemDisplay {
            id: 2,
            key: None,
            builtin: false,
            enabled: true,
            mirror_of: None,
            main: true,
        };
        let none = BTreeSet::new();
        let off = [panel(false, None), external];
        assert_eq!(
            builtin_target(BuiltinMode::Extended, &off, None, &none),
            Some(BuiltinState::Own)
        );
        let mirrored = [panel(true, Some(2)), external];
        assert_eq!(
            builtin_target(BuiltinMode::Extended, &mirrored, None, &none),
            None
        );
        let own = [panel(true, None), external];
        assert_eq!(
            builtin_target(BuiltinMode::Extended, &own, None, &none),
            None
        );
    }

    const MONITOR: &str = "lc34g55t-0a1b2c3d";
    const BUILTIN: u32 = 1;
    const HDMI: u32 = 7;

    fn key() -> DisplayKey {
        DisplayKey {
            vendor: 0x4C2D,
            product: 0x7105,
            serial: 9,
        }
    }

    #[test]
    fn the_guard_rescues_windows_only_with_a_mover() {
        use tandem_input::geometry::Rect;
        use tandem_input::rescue::{
            FakeWindowMover, RescueScreen, ShowState, WindowInfo, WindowMover,
        };
        let key = DisplayKey {
            vendor: 9,
            product: 9,
            serial: 9,
        };
        let r = Rect::new(-1000, 0, 500, 500);
        let fake = Arc::new(FakeWindowMover::new(
            vec![
                RescueScreen {
                    rect: Rect::new(-2560, 0, 2560, 1440),
                    work: Rect::new(-2560, 0, 2560, 1400),
                    key: Some(key),
                    primary: false,
                },
                RescueScreen {
                    rect: Rect::new(0, 0, 1920, 1080),
                    work: Rect::new(0, 0, 1920, 1040),
                    key: None,
                    primary: true,
                },
            ],
            vec![WindowInfo {
                id: 1,
                rect: r,
                normal: r,
                state: ShowState::Normal,
            }],
        ));
        let mover: Arc<dyn WindowMover> = fake.clone();
        let g = DisplayGuard::new(Arc::new(FakeDisplayPower::unavailable("x")), None)
            .with_rescue(Some(mover));
        let t = Instant::now();
        let none = BTreeSet::new();
        g.rescue_windows(&BTreeSet::from([key]), &none, t);
        assert!(fake.window(1).unwrap().rect.x >= 0);
        // Its input unknown for less than the grace: the windows stay where they were moved.
        g.rescue_windows(&none, &none, t + UNKNOWN_GRACE - Duration::from_secs(1));
        assert!(fake.window(1).unwrap().rect.x >= 0);
        // Unknown for longer: they go back.
        g.rescue_windows(&none, &none, t + UNKNOWN_GRACE);
        assert_eq!(fake.window(1).unwrap().rect.x, -1000);
        // Shown again on this machine: back at once.
        g.rescue_windows(&BTreeSet::from([key]), &none, t + UNKNOWN_GRACE * 2);
        assert!(fake.window(1).unwrap().rect.x >= 0);
        g.rescue_windows(&none, &BTreeSet::from([key]), t + UNKNOWN_GRACE * 2);
        assert_eq!(fake.window(1).unwrap().rect.x, -1000);
        // Without a mover (macOS) it does nothing.
        DisplayGuard::new(Arc::new(FakeDisplayPower::unavailable("x")), None).rescue_windows(
            &BTreeSet::from([key]),
            &none,
            t,
        );
    }

    #[test]
    fn the_guard_takes_the_cursor_off_a_hidden_screen_only_with_the_focus_here() {
        use tandem_input::geometry::Rect;
        use tandem_input::rescue::cursor::{CursorMover, FakeCursor};
        use tandem_input::rescue::{FakeWindowMover, RescueScreen, WindowMover};
        let key = DisplayKey {
            vendor: 9,
            product: 9,
            serial: 9,
        };
        let fake = Arc::new(FakeWindowMover::new(
            vec![
                RescueScreen {
                    rect: Rect::new(-2560, 0, 2560, 1440),
                    work: Rect::new(-2560, 0, 2560, 1400),
                    key: None,
                    primary: false,
                },
                RescueScreen {
                    rect: Rect::new(0, 0, 3440, 1440),
                    work: Rect::new(0, 0, 3440, 1400),
                    key: Some(key),
                    primary: true,
                },
            ],
            vec![],
        ));
        let cursor = Arc::new(FakeCursor::at(1200, 300));
        let mover: Arc<dyn WindowMover> = fake;
        let c: Arc<dyn CursorMover> = cursor.clone();
        let g = DisplayGuard::new(Arc::new(FakeDisplayPower::unavailable("x")), None)
            .with_rescue(Some(mover))
            .with_cursor(Some(c));
        // Nothing hidden yet: it stays.
        assert_eq!(g.keep_cursor(true), None);
        g.rescue_windows(&BTreeSet::from([key]), &BTreeSet::new(), Instant::now());
        // The engine has the focus on the other machine: the cursor here is its.
        assert_eq!(g.keep_cursor(false), None);
        assert!(cursor.moves().is_empty());
        assert_eq!(g.keep_cursor(true), Some((-1, 300)));
    }

    fn mac() -> Arc<FakeDisplayPower> {
        Arc::new(FakeDisplayPower::new([
            PowerDisplay {
                id: BUILTIN,
                key: None,
            },
            PowerDisplay {
                id: HDMI,
                key: Some(key()),
            },
        ]))
    }

    fn keys() -> BTreeMap<String, DisplayKey> {
        BTreeMap::from([(MONITOR.to_owned(), key())])
    }

    fn shows(machine: Machine) -> BTreeMap<String, Machine> {
        BTreeMap::from([(MONITOR.to_owned(), machine)])
    }

    // The Mac is B; the PC is A.
    const ME: Machine = Machine::B;

    #[test]
    fn off_while_the_monitor_shows_the_other_and_on_when_it_comes_back() {
        let fake = mac();
        let g = DisplayGuard::new(fake.clone(), None);
        let t = Instant::now();
        g.reconcile(ME, &shows(ME), &keys(), t);
        assert!(fake.calls().is_empty(), "it shows the Mac: nothing to do");
        g.reconcile(ME, &shows(Machine::A), &keys(), t);
        assert!(!fake.is_on(HDMI));
        assert_eq!(g.off(), [MONITOR]);
        g.reconcile(ME, &shows(Machine::A), &keys(), t);
        assert_eq!(fake.calls(), [(HDMI, false)], "once");
        g.reconcile(ME, &shows(ME), &keys(), t);
        assert!(fake.is_on(HDMI));
        assert!(g.off().is_empty());
    }

    /// The switch back to the Mac: the display is on before the switch is done, and the next turns
    /// do not turn it off again while the monitor still shows the PC.
    #[test]
    fn woken_before_the_switch_back_and_kept_on_while_it_lands() {
        let fake = mac();
        let g = DisplayGuard::new(fake.clone(), None);
        let t = Instant::now();
        g.reconcile(ME, &shows(Machine::A), &keys(), t);
        g.wake(MONITOR, t).unwrap();
        assert!(fake.is_on(HDMI));
        g.reconcile(ME, &shows(Machine::A), &keys(), t + Duration::from_secs(5));
        assert!(fake.is_on(HDMI), "the switch has not landed yet");
        g.reconcile(ME, &shows(ME), &keys(), t + Duration::from_secs(6));
        // The switch failed and the monitor stayed on the PC: it goes off after the hold.
        g.reconcile(ME, &shows(Machine::A), &keys(), t + Duration::from_secs(7));
        assert!(!fake.is_on(HDMI), "the hold ended when it showed the Mac");
        g.wake(MONITOR, t).unwrap();
        g.reconcile(ME, &shows(Machine::A), &keys(), t + WAKE_HOLD);
        assert!(!fake.is_on(HDMI), "after the hold it goes off again");
    }

    #[test]
    fn waking_a_display_that_is_on_changes_nothing() {
        let fake = mac();
        let g = DisplayGuard::new(fake.clone(), None);
        g.wake(MONITOR, Instant::now()).unwrap();
        assert!(fake.calls().is_empty());
    }

    #[test]
    fn exit_turns_everything_back_on() {
        let fake = mac();
        let g = DisplayGuard::new(fake.clone(), None);
        g.reconcile(ME, &shows(Machine::A), &keys(), Instant::now());
        g.restore_all();
        assert!(fake.is_on(HDMI));
        assert!(g.off().is_empty());
    }

    /// A crash with the display off: the file says so, and the next start turns it on.
    #[test]
    fn after_the_exit_nothing_goes_off_again() {
        let fake = mac();
        let g = DisplayGuard::new(fake.clone(), None);
        let t = Instant::now();
        g.reconcile(ME, &shows(Machine::A), &keys(), t);
        g.shut_down();
        g.reconcile(ME, &shows(Machine::A), &keys(), t);
        assert!(fake.is_on(HDMI));
        assert_eq!(fake.calls(), [(HDMI, false), (HDMI, true)]);
    }

    /// AppKit's exit at the end of the session (T-333) skips the agent's shutdown: the registered
    /// guard still turns its displays back on.
    #[test]
    fn the_process_exit_outside_the_agent_turns_the_displays_on() {
        let fake = mac();
        let g = Arc::new(DisplayGuard::new(fake.clone(), None));
        g.register_for_process_exit();
        g.reconcile(ME, &shows(Machine::A), &keys(), Instant::now());
        assert!(!fake.is_on(HDMI));
        restore_at_process_exit();
        assert!(fake.is_on(HDMI));
        assert!(g.off().is_empty());
        drop(g);
        restore_at_process_exit();
    }

    #[test]
    fn start_up_after_a_crash_turns_the_saved_displays_on() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("displays-off.json");
        let fake = mac();
        let crashed = DisplayGuard::new(fake.clone(), Some(file.clone()));
        crashed.reconcile(ME, &shows(Machine::A), &keys(), Instant::now());
        assert!(file.exists());
        drop(crashed);
        assert!(!fake.is_on(HDMI));
        let next = DisplayGuard::new(fake.clone(), Some(file.clone()));
        next.restore_saved();
        assert!(fake.is_on(HDMI));
        assert!(!file.exists(), "nothing left off");
    }

    #[test]
    fn the_file_is_written_before_the_display_goes_off() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("displays-off.json");
        let fake = mac();
        fake.set_failing(true);
        let g = DisplayGuard::new(fake.clone(), Some(file.clone()));
        g.reconcile(ME, &shows(Machine::A), &keys(), Instant::now());
        assert!(g.off().is_empty(), "a failed change is not recorded");
        assert!(!file.exists());
    }

    #[test]
    fn a_display_that_fails_to_come_back_is_tried_again() {
        let fake = mac();
        let g = DisplayGuard::new(fake.clone(), None);
        g.reconcile(ME, &shows(Machine::A), &keys(), Instant::now());
        fake.set_failing(true);
        g.restore_all();
        assert_eq!(g.off(), [MONITOR]);
        fake.set_failing(false);
        g.restore_all();
        assert!(fake.is_on(HDMI));
    }

    #[test]
    fn an_unknown_input_turns_it_back_on_after_the_grace() {
        let fake = mac();
        let g = DisplayGuard::new(fake.clone(), None);
        let t = Instant::now();
        g.reconcile(ME, &shows(Machine::A), &keys(), t);
        let none = BTreeMap::new();
        g.reconcile(ME, &none, &keys(), t + Duration::from_secs(1));
        g.reconcile(ME, &none, &keys(), t + Duration::from_secs(10));
        assert!(!fake.is_on(HDMI), "a short gap keeps it off");
        g.reconcile(ME, &shows(Machine::A), &keys(), t + Duration::from_secs(12));
        g.reconcile(ME, &none, &keys(), t + Duration::from_secs(20));
        assert!(!fake.is_on(HDMI), "the gap counts again from zero");
        g.reconcile(
            ME,
            &none,
            &BTreeMap::new(),
            t + Duration::from_secs(20) + UNKNOWN_GRACE,
        );
        assert!(fake.is_on(HDMI));
    }

    #[test]
    fn never_the_only_screen_nor_one_that_would_renumber_the_others() {
        let only = Arc::new(FakeDisplayPower::new([PowerDisplay {
            id: HDMI,
            key: Some(key()),
        }]));
        let g = DisplayGuard::new(only.clone(), None);
        g.reconcile(ME, &shows(Machine::A), &keys(), Instant::now());
        assert!(
            only.calls().is_empty(),
            "the lid is closed: it is the only screen"
        );

        let main = Arc::new(FakeDisplayPower::new([
            PowerDisplay {
                id: HDMI,
                key: Some(key()),
            },
            PowerDisplay {
                id: BUILTIN,
                key: None,
            },
        ]));
        let g = DisplayGuard::new(main.clone(), None);
        g.reconcile(ME, &shows(Machine::A), &keys(), Instant::now());
        assert!(
            main.calls().is_empty(),
            "it is screen-1: the built-in would become it"
        );
    }

    #[test]
    fn without_the_call_it_only_reports() {
        let fake = Arc::new(FakeDisplayPower::unavailable("no symbol"));
        let g = DisplayGuard::new(fake.clone(), None);
        assert!(matches!(g.control(), DisplayControl::Unavailable(_)));
        g.reconcile(ME, &shows(Machine::A), &keys(), Instant::now());
        assert!(g.off().is_empty());
        g.wake(MONITOR, Instant::now()).unwrap();
        g.restore_all();
    }

    /// The id saved belongs to a display that is already back (the session restarted).
    #[test]
    fn a_saved_display_that_is_already_on_is_forgotten() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("displays-off.json");
        let fake = mac();
        let g = DisplayGuard::new(fake.clone(), Some(file.clone()));
        g.reconcile(ME, &shows(Machine::A), &keys(), Instant::now());
        fake.force(HDMI, true);
        fake.set_failing(true);
        let next = DisplayGuard::new(fake.clone(), Some(file.clone()));
        next.restore_saved();
        assert!(next.off().is_empty());
        assert!(!file.exists());
    }

    #[test]
    fn an_unreadable_file_is_ignored() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("displays-off.json");
        std::fs::write(&file, b"not json").unwrap();
        let fake = mac();
        DisplayGuard::new(fake.clone(), Some(file)).restore_saved();
        assert!(fake.calls().is_empty());
    }

    /// The T-341 log: macOS refused to turn the display back on every second for minutes while the
    /// monitor was on the other machine. It is reported once and tried less and less often.
    #[test]
    fn a_refused_display_is_tried_again_with_a_growing_wait() {
        let fake = mac();
        let g = DisplayGuard::new(fake.clone(), None);
        let t = Instant::now();
        g.reconcile(ME, &shows(Machine::A), &keys(), t);
        fake.unplug(HDMI, true);
        let tries = || fake.calls().iter().filter(|c| **c == (HDMI, true)).count();
        let mut at = t;
        for _ in 0..40 {
            at += Duration::from_secs(1);
            g.reconcile(ME, &shows(ME), &keys(), at);
        }
        assert_eq!(g.off(), [MONITOR], "still off: the display is not there");
        assert_eq!(tries(), 0, "a refused change is not recorded by the double");
        let retry = lock(&g.inner).retry.get(MONITOR).copied().unwrap();
        assert!(retry.failures <= 6, "{} tries in 40 s", retry.failures);
        assert!(retry.wait >= Duration::from_secs(16));
        fake.unplug(HDMI, false);
        g.reconcile(ME, &shows(ME), &keys(), retry.at);
        assert!(fake.is_on(HDMI));
        assert!(g.off().is_empty());
        assert!(lock(&g.inner).retry.is_empty());
    }

    #[test]
    fn the_wait_is_capped() {
        let t = Instant::now();
        let mut r = Retry::first(t);
        for _ in 0..20 {
            r = r.next(t);
        }
        assert_eq!(r.wait, RETRY_MAX);
    }

    /// The display came back with another id (a new session, a reconnection): it is found by its
    /// EDID identity and turned on with the new one.
    #[test]
    fn a_display_with_a_new_id_is_turned_on_by_its_edid() {
        let fake = mac();
        let g = DisplayGuard::new(fake.clone(), None);
        let t = Instant::now();
        g.reconcile(ME, &shows(Machine::A), &keys(), t);
        fake.renumber(HDMI, 9);
        g.reconcile(ME, &shows(ME), &keys(), t);
        assert!(fake.is_on(9));
        assert!(g.off().is_empty());
    }

    const PANEL: u32 = 1;

    fn panel_key() -> DisplayKey {
        DisplayKey {
            vendor: 0x0610,
            product: 0xA061,
            serial: 1,
        }
    }

    /// The panel goes off only after the externals were seen for [`OFF_SETTLE`] (T-379): look
    /// now and again once settled; returns that later instant.
    fn settle(g: &DisplayGuard, mode: BuiltinMode, t: Instant) -> Instant {
        g.reconcile_builtin(mode, t);
        g.reconcile_builtin(mode, t + OFF_SETTLE);
        t + OFF_SETTLE
    }

    /// The Mac with its panel, the G5 (main) and the 34".
    fn macbook() -> Arc<FakeDisplayPower> {
        Arc::new(
            FakeDisplayPower::new([
                PowerDisplay {
                    id: 3,
                    key: Some(DisplayKey {
                        vendor: 0x4C2D,
                        product: 0x748A,
                        serial: 5,
                    }),
                },
                PowerDisplay {
                    id: PANEL,
                    key: Some(panel_key()),
                },
                PowerDisplay {
                    id: HDMI,
                    key: Some(key()),
                },
            ])
            .with_builtin(PANEL),
        )
    }

    #[test]
    fn external_only_turns_the_panel_off_while_an_external_display_is_on() {
        let fake = macbook();
        let g = DisplayGuard::new(fake.clone(), None);
        let t = Instant::now();
        g.reconcile_builtin(BuiltinMode::ExternalOnly, t);
        assert!(fake.is_on(PANEL), "not before the externals settle");
        let t = settle(&g, BuiltinMode::ExternalOnly, t);
        assert!(!fake.is_on(PANEL));
        g.reconcile_builtin(BuiltinMode::ExternalOnly, t);
        assert_eq!(fake.builtin_calls(), [(PANEL, BuiltinState::Off)], "once");
        // Both external displays unplugged: the panel comes back, never no screen at all.
        fake.unplug(3, true);
        fake.unplug(HDMI, true);
        g.reconcile_builtin(BuiltinMode::ExternalOnly, t + OFF_WATCH);
        assert!(fake.is_on(PANEL));
        assert_eq!(fake.active().unwrap().len(), 1);
    }

    #[test]
    fn mirror_mirrors_the_main_external_display() {
        let fake = macbook();
        let g = DisplayGuard::new(fake.clone(), None);
        g.reconcile_builtin(BuiltinMode::Mirror, Instant::now());
        assert_eq!(fake.mirror_of(PANEL), Some(3));
        assert!(fake.is_on(PANEL));
        // The main display leaves: it mirrors the other one.
        fake.unplug(3, true);
        g.reconcile_builtin(BuiltinMode::Mirror, Instant::now() + BUILTIN_TICK);
        assert_eq!(fake.mirror_of(PANEL), Some(HDMI));
    }

    /// Extended undoes what Tandem did and leaves alone what macOS (or the user) set.
    #[test]
    fn extended_only_undoes_what_tandem_changed() {
        let fake = macbook();
        let g = DisplayGuard::new(fake.clone(), None);
        let t = Instant::now();
        g.reconcile_builtin(BuiltinMode::Extended, t);
        assert!(fake.builtin_calls().is_empty());
        g.reconcile_builtin(BuiltinMode::ExternalOnly, t);
        g.reconcile_builtin(BuiltinMode::Extended, t);
        assert!(fake.is_on(PANEL));
        assert_eq!(fake.mirror_of(PANEL), None);
        assert!(lock(&g.inner).builtin.is_none(), "nothing left to put back");
    }

    #[test]
    fn with_the_lid_closed_the_panel_is_never_touched() {
        let fake = macbook();
        fake.set_lid_closed(true);
        let g = DisplayGuard::new(fake.clone(), None);
        g.reconcile_builtin(BuiltinMode::Mirror, Instant::now());
        g.reconcile_builtin(BuiltinMode::ExternalOnly, Instant::now());
        assert!(fake.builtin_calls().is_empty());
    }

    #[test]
    fn the_panel_is_put_back_at_exit_and_after_a_crash() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("displays-off.json");
        let fake = macbook();
        let g = DisplayGuard::new(fake.clone(), Some(file.clone()));
        settle(&g, BuiltinMode::ExternalOnly, Instant::now());
        assert!(dir.path().join("builtin-display.json").exists());
        g.shut_down();
        assert!(fake.is_on(PANEL));
        assert!(!dir.path().join("builtin-display.json").exists());
        g.reconcile_builtin(BuiltinMode::ExternalOnly, Instant::now());
        assert!(fake.is_on(PANEL), "nothing changes after the exit");

        let crashed = DisplayGuard::new(fake.clone(), Some(file.clone()));
        crashed.reconcile_builtin(BuiltinMode::Mirror, Instant::now());
        drop(crashed);
        let next = DisplayGuard::new(fake.clone(), Some(file));
        next.restore_saved();
        assert_eq!(
            fake.mirror_of(PANEL),
            None,
            "back as it was found: on its own"
        );
        assert!(fake.is_on(PANEL));
    }

    #[test]
    fn a_failed_panel_change_waits_before_trying_again() {
        let fake = macbook();
        let g = DisplayGuard::new(fake.clone(), None);
        let t = Instant::now();
        g.reconcile_builtin(BuiltinMode::ExternalOnly, t);
        fake.fail_next(1);
        let t = t + OFF_SETTLE;
        g.reconcile_builtin(BuiltinMode::ExternalOnly, t);
        assert!(fake.is_on(PANEL));
        g.reconcile_builtin(BuiltinMode::ExternalOnly, t + Duration::from_millis(500));
        assert!(fake.is_on(PANEL), "too soon");
        g.reconcile_builtin(BuiltinMode::ExternalOnly, t + RETRY_FIRST);
        assert!(!fake.is_on(PANEL));
    }

    /// The panel off and T-341 together: the agent never leaves the Mac without a screen.
    #[test]
    fn external_only_and_the_phantom_display_rule_leave_a_screen() {
        let fake = macbook();
        let g = DisplayGuard::new(fake.clone(), None);
        let t = Instant::now();
        let g5 = DisplayKey {
            vendor: 0x4C2D,
            product: 0x748A,
            serial: 5,
        };
        let keys = BTreeMap::from([(MONITOR.to_owned(), key()), ("odyssey-g5".to_owned(), g5)]);
        let away = BTreeMap::from([
            (MONITOR.to_owned(), Machine::A),
            ("odyssey-g5".to_owned(), Machine::A),
        ]);
        for _ in 0..3 {
            g.reconcile(ME, &away, &keys, t);
            g.reconcile_builtin(BuiltinMode::ExternalOnly, t);
        }
        assert!(!fake.active().unwrap().is_empty());
    }

    /// T-374: a panel found off (a crash of an old version, a failed restore) is on after the
    /// exit, whatever the mode and whatever was saved: the Mac is never left without its screen.
    #[test]
    fn the_exit_turns_on_a_panel_that_was_already_off() {
        let fake = macbook();
        fake.force(PANEL, false);
        let g = DisplayGuard::new(fake.clone(), None);
        g.reconcile_builtin(BuiltinMode::ExternalOnly, Instant::now());
        assert!(!fake.is_on(PANEL), "off, and nothing to change");
        g.shut_down();
        assert!(fake.is_on(PANEL));
        g.shut_down();
        assert_eq!(fake.builtin_calls().len(), 1, "once");
    }

    #[test]
    fn the_exit_with_the_lid_closed_leaves_the_panel_alone() {
        let fake = macbook();
        fake.force(PANEL, false);
        fake.set_lid_closed(true);
        let g = DisplayGuard::new(fake.clone(), None);
        g.shut_down();
        assert!(fake.builtin_calls().is_empty());
    }

    /// The panel that could not be turned on at exit is still recorded for the next start.
    #[test]
    fn a_panel_that_fails_to_come_back_at_exit_is_tried_at_start_up() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("displays-off.json");
        let fake = macbook();
        let g = DisplayGuard::new(fake.clone(), Some(file.clone()));
        settle(&g, BuiltinMode::ExternalOnly, Instant::now());
        fake.fail_next(1);
        g.shut_down();
        assert!(!fake.is_on(PANEL));
        assert!(dir.path().join("builtin-display.json").exists());
        let next = DisplayGuard::new(fake.clone(), Some(file));
        next.restore_saved();
        assert!(fake.is_on(PANEL));
    }

    fn g5() -> DisplayKey {
        DisplayKey {
            vendor: 0x4C2D,
            product: 0x748A,
            serial: 5,
        }
    }

    fn both_monitors() -> BTreeMap<String, DisplayKey> {
        BTreeMap::from([(MONITOR.to_owned(), key()), ("odyssey-g5".to_owned(), g5())])
    }

    fn inputs(a: Option<Machine>, b: Option<Machine>) -> BTreeMap<String, Machine> {
        let mut m = BTreeMap::new();
        if let Some(a) = a {
            m.insert(MONITOR.to_owned(), a);
        }
        if let Some(b) = b {
            m.insert("odyssey-g5".to_owned(), b);
        }
        m
    }

    /// T-374: an external display that shows the PC is not a screen for the Mac's user.
    #[test]
    fn the_panel_is_on_while_every_external_monitor_shows_the_other_machine() {
        let fake = macbook();
        let g = DisplayGuard::new(fake.clone(), None);
        let t = Instant::now();
        let keys = both_monitors();
        let here = inputs(Some(ME), Some(ME));
        g.reconcile(ME, &here, &keys, t);
        let t = settle(&g, BuiltinMode::ExternalOnly, t);
        assert!(!fake.is_on(PANEL), "externals show the Mac: panel off");
        let away = inputs(Some(ME.other()), Some(ME.other()));
        g.reconcile(ME, &away, &keys, t);
        g.reconcile_builtin(BuiltinMode::ExternalOnly, t);
        assert!(fake.is_on(PANEL), "nothing of the Mac to see: panel on");
        // One monitor shows the Mac again: the panel goes off again, once that has settled.
        let one = inputs(Some(ME.other()), Some(ME));
        g.reconcile(ME, &one, &keys, t);
        settle(&g, BuiltinMode::ExternalOnly, t);
        assert!(!fake.is_on(PANEL));
    }

    /// A DDC read that fails for a moment does not make the panel blink; a lost link does.
    #[test]
    fn an_unknown_input_turns_the_panel_on_only_after_the_grace() {
        let fake = macbook();
        let g = DisplayGuard::new(fake.clone(), None);
        let t = Instant::now();
        let keys = both_monitors();
        g.reconcile(ME, &inputs(Some(ME), Some(ME)), &keys, t);
        let t = settle(&g, BuiltinMode::ExternalOnly, t);
        assert!(!fake.is_on(PANEL));
        let unknown = inputs(None, None);
        let soon = t + Duration::from_secs(1);
        g.reconcile(ME, &unknown, &keys, soon);
        g.reconcile_builtin(BuiltinMode::ExternalOnly, soon);
        assert!(!fake.is_on(PANEL), "within the grace");
        let later = soon + UNKNOWN_GRACE;
        g.reconcile(ME, &unknown, &keys, later);
        g.reconcile_builtin(BuiltinMode::ExternalOnly, later);
        assert!(fake.is_on(PANEL));
    }

    #[test]
    fn the_hold_keeps_the_panel_on_whatever_the_mode_says() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("displays-off.json");
        let fake = macbook();
        let g = DisplayGuard::new(fake.clone(), Some(file));
        let t = Instant::now();
        let t = settle(&g, BuiltinMode::ExternalOnly, t);
        assert!(!fake.is_on(PANEL));
        hold_builtin_on(dir.path(), SystemTime::now() + Duration::from_secs(60)).unwrap();
        g.reconcile_builtin(BuiltinMode::ExternalOnly, t);
        assert!(fake.is_on(PANEL), "the hold turns it on");
        g.reconcile_builtin(BuiltinMode::Mirror, t);
        assert!(fake.is_on(PANEL));
        assert_eq!(fake.mirror_of(PANEL), None);
        // Expired: the mode is back.
        hold_builtin_on(dir.path(), SystemTime::now() - Duration::from_secs(1)).unwrap();
        settle(&g, BuiltinMode::ExternalOnly, t);
        assert!(!fake.is_on(PANEL));
    }

    #[test]
    fn the_manual_command_turns_the_panel_on_without_the_agent() {
        let dir = tempfile::tempdir().unwrap();
        let fake = macbook();
        let g = DisplayGuard::new(fake.clone(), Some(dir.path().join("displays-off.json")));
        settle(&g, BuiltinMode::ExternalOnly, Instant::now());
        assert!(!fake.is_on(PANEL));
        let said = builtin_on(fake.as_ref(), dir.path(), SystemTime::now()).unwrap();
        assert!(fake.is_on(PANEL), "{said}");
        // The running agent does not turn it off again.
        g.reconcile_builtin(BuiltinMode::ExternalOnly, Instant::now());
        assert!(fake.is_on(PANEL));
    }

    #[test]
    fn the_manual_command_reports_a_system_without_control() {
        let dir = tempfile::tempdir().unwrap();
        let fake = FakeDisplayPower::unavailable("no call");
        assert!(builtin_on(&fake, dir.path(), SystemTime::now()).is_err());
        let none = FakeDisplayPower::new([]);
        assert!(builtin_on(&none, dir.path(), SystemTime::now()).is_err());
    }

    /// T-374: with nothing changed the system is not asked every second.
    #[test]
    fn the_panel_is_looked_at_only_on_a_change_or_the_slow_tick() {
        let fake = macbook();
        let g = DisplayGuard::new(fake.clone(), None);
        let t = Instant::now();
        g.reconcile_builtin(BuiltinMode::Mirror, t);
        let asked = fake.online_calls();
        for s in 1..5 {
            g.reconcile_builtin(BuiltinMode::Mirror, t + Duration::from_secs(s));
        }
        assert_eq!(fake.online_calls(), asked, "quiet within the tick");
        // A new mode is looked at at once.
        g.reconcile_builtin(
            BuiltinMode::Extended,
            t + Duration::from_secs(5) - Duration::from_millis(1),
        );
        assert!(fake.online_calls() > asked);
        let asked = fake.online_calls();
        g.reconcile_builtin(BuiltinMode::Extended, t + Duration::from_secs(20));
        assert!(fake.online_calls() > asked, "the safety tick");
    }

    /// T-379 (real log): the monitors were unplugged, the panel came on and 1.4 s later went off
    /// again because the system still listed an external display for a moment. It must stay on.
    #[test]
    fn the_panel_stays_on_when_a_gone_external_is_listed_again_for_a_moment() {
        let fake = macbook();
        let g = DisplayGuard::new(fake.clone(), None);
        let t = settle(&g, BuiltinMode::ExternalOnly, Instant::now());
        assert!(!fake.is_on(PANEL));
        fake.unplug(3, true);
        fake.unplug(HDMI, true);
        g.reconcile_builtin(BuiltinMode::ExternalOnly, t + OFF_WATCH);
        assert!(fake.is_on(PANEL), "lost the externals: on within a second");
        // The reconfiguration lists the dead display again.
        fake.unplug(HDMI, false);
        let blip = t + OFF_WATCH + Duration::from_millis(1400);
        g.reconcile_builtin(BuiltinMode::ExternalOnly, blip);
        assert!(
            fake.is_on(PANEL),
            "a listing that has not settled proves nothing"
        );
        // It goes away for good, and it is never off in between.
        fake.unplug(HDMI, true);
        for ms in (0..10_000).step_by(500) {
            g.reconcile_builtin(BuiltinMode::ExternalOnly, blip + Duration::from_millis(ms));
            assert!(fake.is_on(PANEL), "off at +{ms} ms");
        }
    }

    /// T-379: a display that really stays is trusted once it has been seen for the settle time.
    #[test]
    fn the_panel_goes_off_only_after_the_externals_stay_listed() {
        let fake = macbook();
        let g = DisplayGuard::new(fake.clone(), None);
        let t = Instant::now();
        g.reconcile_builtin(BuiltinMode::ExternalOnly, t);
        // A listing that changes restarts the count.
        fake.unplug(HDMI, true);
        g.reconcile_builtin(BuiltinMode::ExternalOnly, t + OFF_SETTLE - OFF_WATCH);
        fake.unplug(HDMI, false);
        g.reconcile_builtin(BuiltinMode::ExternalOnly, t + OFF_SETTLE);
        assert!(fake.is_on(PANEL));
        g.reconcile_builtin(BuiltinMode::ExternalOnly, t + OFF_SETTLE * 2);
        assert!(!fake.is_on(PANEL));
    }

    proptest::proptest! {
        /// T-379, the invariant: whatever the externals do (listed, gone, back), the panel is
        /// never off in a turn where no external display is listed (the agent turns every second).
        #[test]
        fn the_panel_is_never_off_without_an_external_screen(
            steps in proptest::collection::vec((1000u64..3000, 0u8..4), 1..60),
        ) {
            let fake = macbook();
            let g = DisplayGuard::new(fake.clone(), None);
            let mut t = Instant::now();
            for (ms, what) in steps {
                t += Duration::from_millis(ms);
                match what {
                    0 => { fake.unplug(3, true); fake.unplug(HDMI, true); }
                    1 => { fake.unplug(3, false); fake.unplug(HDMI, false); }
                    2 => fake.unplug(HDMI, true),
                    _ => {}
                }
                g.reconcile_builtin(BuiltinMode::ExternalOnly, t);
                let listed = fake.online().unwrap().iter().any(|d| !d.builtin && d.enabled);
                let on = fake.is_on(PANEL);
                if !listed {
                    proptest::prop_assert!(on, "no external listed and the panel is off");
                }
            }
        }
    }

    /// T-374: after failures the panel is tried less and less often, never every second.
    #[test]
    fn a_failing_panel_backs_off_hard() {
        let fake = macbook();
        let g = DisplayGuard::new(fake.clone(), None);
        let t = Instant::now();
        fake.set_failing(true);
        let mut s = 0;
        while s < 60 {
            g.reconcile_builtin(BuiltinMode::ExternalOnly, t + Duration::from_secs(s));
            s += 1;
        }
        // Four looks while the externals settle, then tries at 4, 5, 7, 11, 16, 21 s and so on at
        // the 5 s cap (T-381): about eighteen, not sixty.
        assert!(fake.online_calls() <= 20, "{}", fake.online_calls());
    }

    /// T-381: with no link to the other machine the panel is on, whatever the mode says.
    #[test]
    fn without_a_link_the_panel_comes_on_in_any_mode_and_goes_back_with_it() {
        for mode in [BuiltinMode::ExternalOnly, BuiltinMode::Mirror] {
            let fake = macbook();
            let g = DisplayGuard::new(fake.clone(), None);
            g.set_link(true, Instant::now());
            let t = settle(&g, mode, Instant::now());
            assert!(
                !fake.is_on(PANEL) || fake.mirror_of(PANEL).is_some(),
                "{mode:?}"
            );
            // The link goes: a blip shorter than the grace changes nothing...
            g.set_link(false, t);
            g.reconcile_builtin(mode, t + NO_LINK_GRACE - Duration::from_millis(1));
            assert_ne!(
                fake.builtin_calls().last().map(|c| c.1),
                Some(BuiltinState::Own)
            );
            // ...and past it the panel is on its own, with the externals still there.
            g.reconcile_builtin(mode, t + NO_LINK_GRACE);
            assert!(fake.is_on(PANEL), "{mode:?}");
            assert_eq!(fake.mirror_of(PANEL), None, "{mode:?}");
            assert_eq!(
                fake.builtin_calls().last().map(|c| c.1),
                Some(BuiltinState::Own)
            );
            // Linked again: the mode applies once more (the externals settle first).
            let t = t + NO_LINK_GRACE;
            g.set_link(true, t);
            let t = settle(&g, mode, t);
            assert!(
                !fake.is_on(PANEL) || fake.mirror_of(PANEL).is_some(),
                "{mode:?} at {t:?}"
            );
        }
    }

    /// T-381: a Mac that has never seen the other machine since it started shows its panel too,
    /// even if the first thing the agent knows is that there is no link.
    #[test]
    fn a_panel_found_off_comes_on_when_there_was_never_a_link() {
        let fake = macbook();
        let g = DisplayGuard::new(fake.clone(), None);
        // Left off by a previous run (or by hand), then the agent starts without a link.
        fake.set_builtin(PANEL, BuiltinState::Off).unwrap();
        let t = Instant::now();
        g.set_link(false, t);
        g.reconcile_builtin(BuiltinMode::ExternalOnly, t);
        g.reconcile_builtin(BuiltinMode::ExternalOnly, t + NO_LINK_GRACE);
        assert!(fake.is_on(PANEL));
    }

    /// T-381: after a refused change (1001) or a call that did not answer, the panel is tried
    /// again at a short interval until it lands.
    #[test]
    fn a_refused_panel_is_tried_again_every_few_seconds_until_it_lands() {
        let fake = macbook();
        let g = DisplayGuard::new(fake.clone(), None);
        let t = Instant::now();
        g.set_link(true, t);
        let t = settle(&g, BuiltinMode::ExternalOnly, t);
        assert!(!fake.is_on(PANEL));
        g.set_link(false, t);
        fake.fail_next(6);
        let mut tries = Vec::new();
        for ms in (0..40_000).step_by(100) {
            let at = t + NO_LINK_GRACE + Duration::from_millis(ms);
            let before = fake.online_calls();
            g.reconcile_builtin(BuiltinMode::ExternalOnly, at);
            if fake.online_calls() > before {
                tries.push(ms);
            }
            if fake.is_on(PANEL) {
                break;
            }
        }
        assert!(fake.is_on(PANEL), "never landed: {tries:?}");
        // 0, then 1, 2, 4, 5, 5 s later: the wait doubles and stops at the cap.
        assert_eq!(
            tries,
            [0, 1000, 3000, 7000, 12000, 17000, 22000],
            "{tries:?}"
        );
    }

    /// T-381: the system waking ends the wait and looks at the panel at once.
    #[test]
    fn a_wake_ends_the_wait_after_a_failure() {
        let fake = macbook();
        let g = DisplayGuard::new(fake.clone(), None);
        let t = Instant::now();
        g.set_link(true, t);
        let t = settle(&g, BuiltinMode::ExternalOnly, t);
        g.set_link(false, t);
        fake.set_failing(true);
        let t = t + NO_LINK_GRACE;
        g.reconcile_builtin(BuiltinMode::ExternalOnly, t);
        assert!(!fake.is_on(PANEL));
        fake.set_failing(false);
        // The retry is not due, so nothing happens...
        g.reconcile_builtin(BuiltinMode::ExternalOnly, t + Duration::from_millis(100));
        assert!(!fake.is_on(PANEL));
        // ...until the system says it woke.
        g.on_wake();
        g.reconcile_builtin(BuiltinMode::ExternalOnly, t + Duration::from_millis(200));
        assert!(fake.is_on(PANEL));
    }

    /// T-381: after waking with no external screen showing the Mac the panel is on, whatever
    /// the link says and even if the system forgot the state this agent had set.
    #[test]
    fn a_wake_with_no_external_screen_for_this_machine_leaves_the_panel_on() {
        let fake = macbook();
        let g = DisplayGuard::new(fake.clone(), None);
        let t = Instant::now();
        g.set_link(true, t);
        let t = settle(&g, BuiltinMode::ExternalOnly, t);
        assert!(!fake.is_on(PANEL));
        // The monitors were unplugged (or went to the PC) while the Mac slept.
        fake.unplug(3, true);
        fake.unplug(HDMI, true);
        g.on_wake();
        g.reconcile_builtin(BuiltinMode::ExternalOnly, t + Duration::from_millis(10));
        assert!(fake.is_on(PANEL));
    }
}
