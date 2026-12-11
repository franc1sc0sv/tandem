//! Multiple-link manager and plane policy (DESIGN §6).
//!
//! Each configured link (USB4, Ethernet, Wi-Fi) has its own connection
//! to the other agent and a health ping: every second on the backups and every
//! 200 ms on the active one, so a cut cable is noticed well inside DESIGN §6's
//! 1 s budget (T-310). The active link is the healthy one of highest priority.
//!
//! "Input should move" and "the link is dead" are two different things (T-365). A link
//! whose ping goes unanswered for [`HealthConfig::misses_to_drop`] windows in a row is
//! *suspect*: if another link answers steadily, input moves there at once, but the
//! suspect link's connection stays open and keeps being pinged, and with nowhere to go it
//! stays the active one. It is *dead* (its connection closed and dialled again) only when
//! it fails outright (the connection closed, the interface went away) or has not answered
//! for [`HealthConfig::dead_after`]. A latency spike or a stall of a few seconds (of the
//! peer, of the network or of this agent) therefore never closes a connection. Windows in
//! which this agent's own runtime was frozen do not count as misses. A backup is suspect
//! after [`HealthConfig::backup_patience`]: it carries nothing, and Wi-Fi's round trip
//! spikes now and then; a backup whose ping is late is not moved to, though. A new address
//! for a healthy link does not touch its connection: it is dialled once the link dies,
//! so a discovery that flickers never cuts a link that works. To go back to a
//! better link that already dropped, it has to have
//! [`HealthConfig::settle`] answering without cuts (hysteresis: a cable that
//! flickers does not drag traffic back and forth), and it does not go up while there is
//! a transaction in progress ([`LinkManager::hold`]). Every change comes out as a
//! [`LinkEvent`], in order.
//!
//! All traffic goes over the active one, data too (DECISIONS A2): what holds
//! it back on Wi-Fi to protect input is each connection's [`Qos`](crate::qos::Qos),
//! not the manager.

mod kind;
mod probe;
mod quic;
mod table;

use std::collections::BTreeMap;
use std::fmt;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use tokio::sync::{mpsc, watch};
use tokio::task::{AbortHandle, JoinHandle, JoinSet};
use tokio::time::{self, Instant};

pub use kind::{LinkCandidate, LinkKind};
pub use probe::Prober;
pub use quic::{QuicProber, QuicSession, answer_pings};
pub use table::{LinkEvent, LinkStatus};
// `LinkControl` and `ManagerGone` are defined below.

#[cfg(test)]
use table::MAX_SETTLE;
use table::{Added, LinkTable};

/// Health check timings.
///
/// A cut on the active link is noticed at most [`HealthConfig::worst_detection`]
/// after its last answer (200 ms + 2 × 200 ms = 600 ms by default), and the switch to
/// an already healthy backup is immediate: DESIGN §6 asks for under 1 s.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HealthConfig {
    /// How often each backup link is pinged (DESIGN §6: 1 s). Slow on purpose:
    /// it only has to know the backup is there, and it keeps Wi-Fi radios quiet.
    pub ping_interval: Duration,
    /// How often the active link is pinged: its cut has to be seen fast.
    pub active_ping_interval: Duration,
    /// One window of waiting for the Pong. A window without it is a missed probe.
    pub ping_timeout: Duration,
    /// Windows in a row without the Pong before the link counts as down. The
    /// control stream is reliable, so the next window keeps waiting for the same
    /// Pong: a single lost packet is retransmitted by QUIC and only costs one
    /// window, which does not switch (hysteresis on the way down).
    pub misses_to_drop: u32,
    /// Cap for opening the connection of a dropped link.
    pub connect_timeout: Duration,
    /// How long a link that already dropped before has to answer without cuts before
    /// going back to it. With 0 it goes back on the first good ping.
    pub settle: Duration,
    /// How long a backup's ping waits for its Pong before the backup is suspect. Longer
    /// than the active link's wait: a backup carries nothing, and Wi-Fi's round trip spikes
    /// to hundreds of milliseconds every few minutes (the Mac's radio). A backup late past
    /// [`HealthConfig::misses_to_drop`] windows is already not moved to.
    pub backup_patience: Duration,
    /// How long the *active* link's ping waits for its Pong before the link is suspect and
    /// input can move to another one (T-382). Longer than the two windows that used to decide
    /// it (400 ms): in the field 85 % of the late Pongs of the active link came back in under
    /// a second, and each one moved input to the other link and back. Never less than
    /// [`HealthConfig::misses_to_drop`] windows.
    pub active_patience: Duration,
    /// How long a link goes without any answer before it is dead: only then is its
    /// connection closed and dialled again (T-365). Like a heartbeat timeout, seconds and
    /// not windows: a stall of the peer, of the network or of this agent shorter than this
    /// keeps the same connections. Never less than the other waits.
    pub dead_after: Duration,
}

impl Default for HealthConfig {
    fn default() -> Self {
        Self {
            ping_interval: Duration::from_secs(1),
            active_ping_interval: Duration::from_millis(200),
            ping_timeout: Duration::from_millis(200),
            misses_to_drop: 2,
            connect_timeout: Duration::from_secs(1),
            settle: Duration::from_secs(3),
            backup_patience: Duration::from_secs(2),
            active_patience: Duration::from_millis(800),
            dead_after: Duration::from_secs(10),
        }
    }
}

impl HealthConfig {
    /// The longest a cut on the active link can go unnoticed: from its last answer
    /// to the next ping, plus every window that ping waits for its Pong.
    pub fn worst_detection(&self) -> Duration {
        self.active_ping_interval + self.active_suspect_after()
    }

    /// How long the active link's ping waits before the link is suspect.
    fn active_suspect_after(&self) -> Duration {
        self.active_patience.max(self.drop_after())
    }

    /// How long a ping waits for its Pong before the link is suspect.
    fn drop_after(&self) -> Duration {
        self.ping_timeout * self.misses_to_drop
    }

    /// How long a backup's ping waits before the backup is suspect.
    fn backup_suspect_after(&self) -> Duration {
        self.backup_patience.max(self.drop_after())
    }

    /// How long a session over these links (input, clipboard, T-366) waits without hearing
    /// the other side before it ends: the time this manager takes to declare a link dead
    /// plus a margin to dial it again (two backup pings and one connection timeout). Shorter,
    /// the session would end at the very moment the manager hands it the redialled path.
    pub fn session_grace(&self) -> Duration {
        self.dead_limit() + self.ping_interval * 2 + self.connect_timeout
    }

    /// How long a link goes without an answer before its connection is closed.
    fn dead_limit(&self) -> Duration {
        self.dead_after.max(self.backup_suspect_after())
    }
}

/// A window that ends this much later than it should was not the network: this agent's
/// runtime did not run (a blocking call, the machine under load or asleep). It is not
/// counted as a miss (T-365).
const LOCAL_STALL: Duration = Duration::from_secs(1);

/// What each ping task needs to know about the others to pick its pace.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
struct Cadence {
    active: Option<LinkKind>,
}

impl Cadence {
    fn of<H>(table: &LinkTable<H>) -> Self {
        Self {
            active: table.active().map(|(kind, _)| kind),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ManagerError {
    #[error("no link is configured")]
    NoCandidates,
    #[error("the link {0} is configured twice")]
    DuplicateLink(LinkKind),
    /// A timing or the miss count is 0.
    #[error("the health check timings cannot be 0")]
    ZeroDuration,
}

/// Active link and what is needed to send traffic over it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActiveLink<H> {
    pub kind: LinkKind,
    pub addr: SocketAddr,
    pub handle: H,
}

/// Snapshot of the manager; updated with every ping.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Snapshot<H> {
    pub active: Option<ActiveLink<H>>,
    /// All the configured links, in priority order.
    pub links: Vec<LinkStatus>,
    /// The connection of each live link (the active one and suspect ones included).
    pub handles: BTreeMap<LinkKind, H>,
}

impl<H> Snapshot<H> {
    /// Some link answers its pings on time (healthy and not suspect). The active link can
    /// still be `Some` without this: a suspect link keeps carrying input while it has
    /// nowhere to go (T-365).
    pub fn answering(&self) -> bool {
        self.links.iter().any(|l| l.rtt.is_some() && !l.suspect)
    }
}

/// Running manager. Dropping it stops the pings and closes the
/// connections of all the links.
pub struct LinkManager<H> {
    state: watch::Receiver<Snapshot<H>>,
    holds: Arc<watch::Sender<usize>>,
    control: LinkControl,
    task: JoinHandle<()>,
}

enum Command {
    Add(LinkCandidate),
    Remove(LinkKind),
}

/// To add and remove links with the manager running (T-094): a cable that appears or
/// is disconnected. Cheap to clone.
#[derive(Debug, Clone)]
pub struct LinkControl {
    tx: mpsc::UnboundedSender<Command>,
}

impl fmt::Debug for Command {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Command")
    }
}

/// The manager no longer exists.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("the link manager already ended")]
pub struct ManagerGone;

impl LinkControl {
    /// Adds a link and starts pinging it. If it was already there with that address nothing
    /// changes. If it came back after being removed healthy, it enters with the usual hysteresis.
    pub fn add(&self, link: LinkCandidate) -> Result<(), ManagerGone> {
        self.tx.send(Command::Add(link)).map_err(|_| ManagerGone)
    }

    /// Removes a link at once, without waiting for the ping: if it was the active one, input moves
    /// to the next.
    pub fn remove(&self, kind: LinkKind) -> Result<(), ManagerGone> {
        self.tx.send(Command::Remove(kind)).map_err(|_| ManagerGone)
    }
}

/// While it exists, the manager does not switch links unless the active one drops.
/// On dropping the last one, if a better link is already settled, it moves to it right away.
#[must_use = "the hold ends when it is dropped"]
pub struct LinkHold {
    holds: Arc<watch::Sender<usize>>,
}

impl fmt::Debug for LinkHold {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LinkHold").finish_non_exhaustive()
    }
}

impl Drop for LinkHold {
    fn drop(&mut self) {
        self.holds.send_modify(|n| *n = n.saturating_sub(1));
    }
}

/// What a ping task tells the manager.
enum Probe<H> {
    /// The result of a ping: `Some((handle, rtt))` if it answered, `None` if the link is
    /// dead (its connection failed or it did not answer for `dead_after`).
    Done(Option<(H, Duration)>),
    /// A backup's ping has gone past the active link's wait without its Pong: it stays
    /// healthy (a backup has more patience) but it is not steady enough to move to.
    Stalled,
    /// The ping is late past its windows: the link is suspect, its connection still open.
    Suspect,
}

type Report<H> = (LinkKind, Probe<H>);

impl<H: Clone + Send + Sync + 'static> LinkManager<H> {
    /// Starts one ping per link. It also returns the queue of
    /// [`LinkEvent`]s, which keeps the order and loses no events even if the
    /// consumer falls behind. It has to be called inside a tokio runtime.
    pub fn spawn<P: Prober<Handle = H>>(
        candidates: &[LinkCandidate],
        prober: P,
        config: HealthConfig,
    ) -> Result<(Self, mpsc::UnboundedReceiver<LinkEvent>), ManagerError> {
        if [
            config.ping_interval,
            config.active_ping_interval,
            config.ping_timeout,
            config.connect_timeout,
            config.backup_patience,
            config.dead_after,
        ]
        .contains(&Duration::ZERO)
            || config.misses_to_drop == 0
        {
            return Err(ManagerError::ZeroDuration);
        }
        let mut table = LinkTable::new(candidates, config.settle)?;
        let (state_tx, state) = watch::channel(Snapshot {
            active: None,
            links: table.statuses(),
            handles: BTreeMap::new(),
        });
        let (event_tx, events) = mpsc::unbounded_channel();
        let (report_tx, mut reports) = mpsc::unbounded_channel::<Report<H>>();
        let holds = Arc::new(watch::Sender::new(0usize));
        let mut held = holds.subscribe();
        // Each ping task looks at this to know whether it is the active link and
        // has to ping at the fast rate.
        let (active_tx, active_rx) = watch::channel(Cadence::default());

        let prober = Arc::new(prober);
        let mut links = JoinSet::new();
        let mut pingers: BTreeMap<LinkKind, AbortHandle> = BTreeMap::new();
        for c in table.candidates() {
            let kind = c.kind;
            let handle = links.spawn(run_link(
                prober.clone(),
                c,
                config,
                report_tx.clone(),
                active_rx.clone(),
            ));
            pingers.insert(kind, handle);
        }
        let (control_tx, mut commands) = mpsc::unbounded_channel::<Command>();

        // A single task applies the results: that way events come out in the
        // order in which the table changed. When it is aborted, `links` is dropped and
        // aborts the pings.
        let task = tokio::spawn(async move {
            let mut links = links;
            loop {
                let event = tokio::select! {
                    Some(command) = commands.recv() => match command {
                        Command::Add(c) => {
                            match table.add(c) {
                                Added::New => {
                                    if let Some(old) = pingers.remove(&c.kind) {
                                        old.abort();
                                    }
                                    let handle = links.spawn(run_link(
                                        prober.clone(),
                                        c,
                                        config,
                                        report_tx.clone(),
                                        active_rx.clone(),
                                    ));
                                    pingers.insert(c.kind, handle);
                                }
                                Added::Deferred => tracing::debug!(
                                    link = %c.kind,
                                    addr = %c.addr,
                                    "new address for a healthy link: used once it drops"
                                ),
                                Added::Unchanged => {}
                            }
                            // A link without a ping yet does not change the active one.
                            None
                        }
                        Command::Remove(kind) => {
                            if let Some(old) = pingers.remove(&kind) {
                                old.abort();
                            }
                            table.remove(kind, Instant::now())
                        }
                    },
                    report = reports.recv() => {
                        let Some((kind, probe)) = report else { return };
                        let held = *held.borrow_and_update() > 0;
                        let event = match probe {
                            Probe::Done(up) => table.report(kind, up, Instant::now(), held),
                            Probe::Stalled => {
                                table.stalled(kind, Instant::now());
                                None
                            }
                            Probe::Suspect => table.suspect(kind, Instant::now(), held),
                        };
                        // A link that died with a new address waiting: it is dialled there.
                        if let Some(c) = table.readdress(kind) {
                            tracing::info!(link = %c.kind, addr = %c.addr, "the link is dialled on its new address");
                            if let Some(old) = pingers.remove(&kind) {
                                old.abort();
                            }
                            let handle = links.spawn(run_link(
                                prober.clone(),
                                c,
                                config,
                                report_tx.clone(),
                                active_rx.clone(),
                            ));
                            pingers.insert(kind, handle);
                        }
                        event
                    }
                    Ok(()) = held.changed() => {
                        let held = *held.borrow_and_update() > 0;
                        table.reevaluate(Instant::now(), held)
                    }
                };
                // The snapshot first: whoever receives the event already sees the new state.
                state_tx.send_replace(snapshot(&table));
                let cadence = Cadence::of(&table);
                active_tx.send_if_modified(|c| {
                    let changed = *c != cadence;
                    *c = cadence;
                    changed
                });
                if let Some(e) = event {
                    tracing::info!(
                        from = ?e.from,
                        to = ?e.to,
                        "active link changed"
                    );
                    tandem_journal::record(
                        "link.active",
                        tandem_journal::json!({
                            "from": e.from.map(|k| k.to_string()),
                            "to": e.to.map(|k| k.to_string()),
                        }),
                    );
                    // If nobody listens to the events, the manager carries on the same.
                    let _ = event_tx.send(e);
                }
            }
        });
        Ok((
            Self {
                state,
                holds,
                control: LinkControl { tx: control_tx },
                task,
            },
            events,
        ))
    }
}

impl<H> LinkManager<H> {
    /// To add and remove links while running.
    pub fn control(&self) -> LinkControl {
        self.control.clone()
    }

    /// Holds the active link during a transaction: the steps of one
    /// change do not jump links midway unless the active one drops.
    pub fn hold(&self) -> LinkHold {
        self.holds.send_modify(|n| *n += 1);
        LinkHold {
            holds: self.holds.clone(),
        }
    }
}

impl<H: Clone> LinkManager<H> {
    pub fn snapshot(&self) -> Snapshot<H> {
        self.state.borrow().clone()
    }

    /// To follow the snapshot (the UI draws the links with this).
    pub fn watch(&self) -> watch::Receiver<Snapshot<H>> {
        self.state.clone()
    }

    pub fn active(&self) -> Option<ActiveLink<H>> {
        self.state.borrow().active.clone()
    }

    pub fn links(&self) -> Vec<LinkStatus> {
        self.state.borrow().links.clone()
    }
}

impl<H> Drop for LinkManager<H> {
    fn drop(&mut self) {
        self.task.abort();
    }
}

fn snapshot<H: Clone>(table: &LinkTable<H>) -> Snapshot<H> {
    let links = table.statuses();
    let active = table.active().and_then(|(kind, handle)| {
        let addr = links.iter().find(|l| l.kind == kind)?.addr;
        Some(ActiveLink {
            kind,
            addr,
            handle: handle.clone(),
        })
    });
    Snapshot {
        active,
        links,
        handles: table.handles(),
    }
}

enum Failure<E> {
    Connect(E),
    ConnectTimeout,
    Ping(E),
    /// No answer for this long (`dead_after`).
    PingTimeout(Duration),
}

impl<E: fmt::Display> fmt::Display for Failure<E> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Failure::Connect(e) => write!(f, "cannot connect: {e}"),
            Failure::ConnectTimeout => f.write_str("the connection did not answer in time"),
            Failure::Ping(e) => write!(f, "ping failed: {e}"),
            Failure::PingTimeout(waited) => {
                write!(f, "no answer for {} ms", waited.as_millis())
            }
        }
    }
}

async fn run_link<P: Prober>(
    prober: Arc<P>,
    link: LinkCandidate,
    config: HealthConfig,
    reports: mpsc::UnboundedSender<Report<P::Handle>>,
    mut active: watch::Receiver<Cadence>,
) {
    let mut session = None;
    let mut was_up = false;
    let mut last_start: Option<Instant> = None;
    loop {
        // The next ping is due one interval after the previous one started, and the
        // interval depends on whether this link is the active one. If it becomes the
        // active one while waiting, the wait is cut short. A probe slower than the
        // interval is followed by the next one right away, never by a burst.
        loop {
            let is_active = active.borrow_and_update().active == Some(link.kind);
            let every = if is_active {
                config.active_ping_interval
            } else {
                config.ping_interval
            };
            let Some(due) = last_start.map(|s| s + every) else {
                break;
            };
            tokio::select! {
                () = time::sleep_until(due) => break,
                changed = active.changed() => {
                    if changed.is_err() {
                        return;
                    }
                }
            }
        }
        last_start = Some(Instant::now());
        let tell = |probe: Probe<P::Handle>| {
            let _ = reports.send((link.kind, probe));
        };
        let up = match probe_once(&*prober, link, &mut session, &config, &active, tell).await {
            Ok((up, late)) => {
                if !was_up {
                    tracing::info!(link = %link.kind, addr = %link.addr, "healthy link");
                    tandem_journal::record(
                        "link.up",
                        tandem_journal::json!({
                            "link": link.kind.to_string(), "addr": link.addr.to_string(),
                            "rtt_us": up.1.as_micros() as u64,
                        }),
                    );
                } else if late {
                    tandem_journal::record(
                        "link.recovered",
                        tandem_journal::json!({
                            "link": link.kind.to_string(), "rtt_ms": up.1.as_millis() as u64,
                        }),
                    );
                    tracing::info!(
                        link = %link.kind,
                        rtt_ms = up.1.as_millis(),
                        "the suspect link answers again on the same connection"
                    );
                }
                Some(up)
            }
            Err(failure) => {
                if was_up {
                    tandem_journal::record(
                        "link.dead",
                        tandem_journal::json!({
                            "link": link.kind.to_string(), "addr": link.addr.to_string(),
                            "failure": failure.to_string(),
                        }),
                    );
                    tracing::warn!(link = %link.kind, addr = %link.addr, "link dead: {failure}");
                } else {
                    tracing::debug!(link = %link.kind, addr = %link.addr, "link dead: {failure}");
                }
                None
            }
        };
        was_up = up.is_some();
        if reports.send((link.kind, Probe::Done(up))).is_err() {
            return;
        }
    }
}

/// One ping. `Ok((handle and rtt, late))`, where `late` says it was suspect before its
/// Pong came. The session is only discarded when the link is dead.
async fn probe_once<P: Prober>(
    prober: &P,
    link: LinkCandidate,
    session: &mut Option<P::Session>,
    config: &HealthConfig,
    cadence: &watch::Receiver<Cadence>,
    tell: impl Fn(Probe<P::Handle>),
) -> Result<((P::Handle, Duration), bool), Failure<P::Error>> {
    let addr = link.addr;
    let s = match session {
        Some(s) => s,
        None => match time::timeout(config.connect_timeout, prober.connect(addr)).await {
            Ok(Ok(s)) => session.insert(s),
            Ok(Err(e)) => return Err(Failure::Connect(e)),
            Err(_) => return Err(Failure::ConnectTimeout),
        },
    };
    let start = Instant::now();
    let mut suspect_told = false;
    let result = {
        let ping = prober.ping(s);
        tokio::pin!(ping);
        // Time spent waiting in windows that count: those in which this agent ran.
        let mut waited = Duration::ZERO;
        let mut misses = 0u32;
        let mut stall_told = false;
        loop {
            let window = Instant::now();
            match time::timeout(config.ping_timeout, &mut ping).await {
                Ok(Ok(())) => break Ok(()),
                // An error (the connection closed, for example) is a death right away.
                Ok(Err(e)) => break Err(Failure::Ping(e)),
                Err(_) => {
                    let took = window.elapsed();
                    if took > config.ping_timeout + LOCAL_STALL {
                        // The timer fired late: this agent was frozen, not the link. The
                        // Pong may be waiting to be read; the window is not a miss.
                        tandem_journal::record(
                            "stall.local_ping",
                            tandem_journal::json!({
                                "link": link.kind.to_string(),
                                "stalled_ms": took.saturating_sub(config.ping_timeout).as_millis() as u64,
                            }),
                        );
                        tracing::warn!(
                            link = %link.kind,
                            stalled_ms = took.saturating_sub(config.ping_timeout).as_millis(),
                            "this agent did not run for a while: the ping window does not count"
                        );
                        continue;
                    }
                    waited += took;
                    misses += 1;
                    if waited >= config.dead_limit() {
                        break Err(Failure::PingTimeout(waited));
                    }
                    // Looked at on every window: the link may become the active one.
                    let active = cadence.borrow().active == Some(link.kind);
                    if !stall_told && waited >= config.drop_after() {
                        stall_told = true;
                        if !active {
                            tell(Probe::Stalled);
                        }
                    }
                    let suspect_after = if active {
                        config.active_suspect_after()
                    } else {
                        config.backup_suspect_after()
                    };
                    if !suspect_told && waited >= suspect_after {
                        suspect_told = true;
                        tandem_journal::record(
                            "link.suspect",
                            tandem_journal::json!({
                                "link": link.kind.to_string(),
                                "waited_ms": waited.as_millis() as u64,
                                "active": active,
                            }),
                        );
                        tracing::info!(
                            link = %link.kind,
                            waited_ms = waited.as_millis(),
                            active,
                            "suspect link: its Pong is late, the connection is kept"
                        );
                        tell(Probe::Suspect);
                    }
                    tracing::debug!(%addr, misses, "missed probe, still waiting for the Pong");
                }
            }
        }
    };
    match result {
        Ok(()) => Ok(((P::handle(s), start.elapsed()), suspect_told)),
        Err(failure) => {
            // Dead: the connection is closed and the next ping dials again.
            *session = None;
            Err(failure)
        }
    }
}

#[cfg(test)]
mod tests;
