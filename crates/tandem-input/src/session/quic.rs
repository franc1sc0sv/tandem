//! Drivers: connect the state machines to `tandem-link` connections.
//!
//! The server opens a stream of its own over a connection (with its `Hello` exchange)
//! and the client accepts it; datagrams go over the same connection. With
//! [`ServerDriver::run_paths`] / [`ClientDriver::run_paths`] a session outlives its
//! connection (T-366): each new path (a link switch, a reconnect) gets a new stream that
//! starts with [`Attach`] and replays what the client had not confirmed, and the session
//! carries on without releasing anything. Without a path it pauses for up to
//! [`SessionConfig::dead_after`]. It ends after that, after that much silence, when the server
//! says `Bye` or when `stop` is met; then the server gives the focus back to its machine and the
//! client releases everything. `run` / `run_with` serve a single path: the session ends with it.
//!
//! Measurement (T-093): the server stamps each event on taking it out of the capture; heartbeats
//! carry a stamp and echo to estimate the clock offset; the client measures on injecting and
//! every [`SessionConfig::latency_every`] publishes p50/p99/max, records it and sends it
//! to the server, which also publishes it.

use std::future::Future;
use std::time::Duration;

use bytes::Bytes;
use tandem_link::transport::{Connection, ControlStream, TransportError};
use tandem_proto::{Hello, InputLatency};
use tokio::sync::{mpsc, watch};
use tokio::time::{self, Instant, MissedTickBehavior};

use super::client::PathError;
use super::cursor::{CursorFeed, CursorTap, sleep_until_opt};
use super::latency::{Beats, Captured, Histogram, now_us};
use super::msg::{Attach, Datagram, Joined, MotionDatagram, StreamMsg};
use super::path::{NoPaths, Path, Paths};
use super::replay::Outbox;
use super::{Capture, ClientSession, Injector, ServerOutput, ServerSession, SessionConfig};
use crate::event::InputEvent;
use crate::geometry::{Layout, Screen};

/// Why a session ended.
#[derive(Debug, thiserror::Error)]
pub enum SessionEnd {
    #[error("stopped on purpose (role change, sharing off or the agent quitting), not a lost link")]
    Stopped,
    #[error("the other side stopped giving signs of life")]
    Silent,
    #[error("link: {0}")]
    Link(#[from] TransportError),
    #[error("the capture closed")]
    CaptureClosed,
    #[error("the input stream could not be opened: {0}")]
    Open(String),
    #[error("input stream: {0}")]
    Path(#[from] PathError),
}

/// Server: this machine's capture and its state machine.
pub struct ServerDriver<C> {
    session: ServerSession,
    capture: C,
    events: mpsc::UnboundedReceiver<Captured>,
    layouts: Option<watch::Receiver<Layout>>,
    active: watch::Sender<bool>,
    remote: watch::Sender<bool>,
    locked: watch::Sender<bool>,
    /// Some mouse button pressed (T-121: cancel the copy of a drag if it is released).
    held: watch::Sender<bool>,
    /// Lock requests from outside the keyboard (the UI, T-129).
    lock_tx: mpsc::UnboundedSender<bool>,
    lock_rx: mpsc::UnboundedReceiver<bool>,
    activity: watch::Sender<Option<Instant>>,
    latency: watch::Sender<Option<InputLatency>>,
    /// The live cursor, if someone asks for it (T-128).
    cursor: Option<CursorFeed>,
    cfg: SessionConfig,
}

/// At most how often physical input is reported: arbitration (D7) works in
/// tens of milliseconds and so the hot path does not wake anyone per event.
const ACTIVITY_EVERY: Duration = Duration::from_millis(5);

fn touch(activity: &watch::Sender<Option<Instant>>) {
    let now = Instant::now();
    activity.send_if_modified(|last| {
        let due = last.is_none_or(|t| now.saturating_duration_since(t) >= ACTIVITY_EVERY);
        if due {
            *last = Some(now);
        }
        due
    });
}

impl<C: Capture> ServerDriver<C> {
    /// `events` is where the capture sends what it captures; it is kept between
    /// sessions (a new link continues with the same capture). What arrives without a
    /// session only updates what is pressed and the local cursor
    /// ([`ServerSession::catch_up`]); while there is no link, [`Self::idle`]
    /// consumes it so that it does not pile up.
    pub fn new(
        session: ServerSession,
        capture: C,
        events: mpsc::UnboundedReceiver<Captured>,
        cfg: SessionConfig,
    ) -> Self {
        let (lock_tx, lock_rx) = mpsc::unbounded_channel();
        Self {
            session,
            capture,
            events,
            layouts: None,
            active: watch::Sender::new(false),
            remote: watch::Sender::new(false),
            locked: watch::Sender::new(false),
            held: watch::Sender::new(false),
            lock_tx,
            lock_rx,
            activity: watch::Sender::new(None),
            latency: watch::Sender::new(None),
            cursor: None,
            cfg,
        }
    }

    /// Publishes the cursor and the crossings through `tap` while its switch is on
    /// (T-128). Off, the only cost is reading it.
    pub fn with_cursor(mut self, tap: CursorTap) -> Self {
        let machine = self.session.machine();
        self.cursor = Some(CursorFeed::new(tap, machine));
        self
    }

    /// When the last physical input of this machine arrived (with or without a session): the
    /// capture only sees the physical, what is injected does not reach it.
    pub fn activity(&self) -> watch::Receiver<Option<Instant>> {
        self.activity.subscribe()
    }

    /// The latency the client reports every [`SessionConfig::latency_every`].
    pub fn latency(&self) -> watch::Receiver<Option<InputLatency>> {
        self.latency.subscribe()
    }

    /// `true` while the focus is on the other machine.
    pub fn remote(&self) -> watch::Receiver<bool> {
        self.remote.subscribe()
    }

    /// `true` while the cursor is locked on its machine ([`ServerSession::is_locked`]).
    pub fn locked(&self) -> watch::Receiver<bool> {
        self.locked.subscribe()
    }

    /// `true` while a mouse button is pressed.
    pub fn buttons(&self) -> watch::Receiver<bool> {
        self.held.subscribe()
    }

    /// Where to ask to lock (`true`) or release (`false`) the cursor without the shortcut: the same
    /// effect as [`ServerSession::set_locked`], inside the loop that owns the session.
    /// It stops working when the driver is dropped.
    pub fn lock_control(&self) -> mpsc::UnboundedSender<bool> {
        self.lock_tx.clone()
    }

    /// Updates [`Self::remote`] and [`Self::locked`] with the session.
    fn publish(&self) {
        publish(&self.remote, self.session.is_remote());
        publish(&self.locked, self.session.is_locked());
        publish(&self.held, self.session.button_held());
    }

    /// `true` from when the session is established (stream open and the old stuff
    /// discarded) until it ends: what is captured from then on does count.
    pub fn active(&self) -> watch::Receiver<bool> {
        self.active.subscribe()
    }

    /// Hot geometry: every new value is applied at once.
    pub fn with_layouts(mut self, layouts: watch::Receiver<Layout>) -> Self {
        self.layouts = Some(layouts);
        self
    }

    pub fn session(&self) -> &ServerSession {
        &self.session
    }

    pub fn capture(&self) -> &C {
        &self.capture
    }

    /// Without a link: consumes what is captured until `until` is met, without crossing
    /// or accumulating anything. Returns `Err` if the capture closed.
    pub async fn idle(&mut self, until: impl Future<Output = ()>) -> Result<(), SessionEnd> {
        tokio::pin!(until);
        loop {
            tokio::select! {
                biased;
                () = &mut until => return Ok(()),
                Some(on) = self.lock_rx.recv() => {
                    self.session.set_locked(on);
                    self.publish();
                }
                ev = self.events.recv() => match ev {
                    Some(ev) => {
                        touch(&self.activity);
                        self.session.catch_up(ev.event);
                        self.publish();
                        publish_cursor(&mut self.cursor, &mut self.session);
                    }
                    None => return Err(SessionEnd::CaptureClosed),
                },
                () = sleep_until_opt(self.cursor.as_ref().and_then(CursorFeed::next_due)) => {
                    flush_cursor(&mut self.cursor, &self.session);
                }
            }
        }
    }

    /// A session over `conn`: opens the input stream with the exchange of
    /// [`Hello`] and serves it until it ends.
    pub async fn run(
        &mut self,
        conn: &Connection,
        hello: &Hello,
        stop: impl Future<Output = ()>,
    ) -> SessionEnd {
        let open = async {
            conn.open_control(hello)
                .await
                .map(|(stream, _)| stream)
                .map_err(SessionEnd::from)
        };
        self.run_with(conn, open, stop).await
    }

    /// Like [`Self::run`], with the stream opened by `open` (the agent opens it with its
    /// own greeting, to tell it apart from the connection's other streams).
    /// `open` has [`SessionConfig::heartbeat_timeout`] to finish. A single path: the
    /// session ends with it.
    pub async fn run_with(
        &mut self,
        conn: &Connection,
        open: impl Future<Output = Result<ControlStream, SessionEnd>>,
        stop: impl Future<Output = ()>,
    ) -> SessionEnd {
        tokio::pin!(stop);
        catch_up(&mut self.session, &mut self.events, &self.activity);
        let opened = tokio::select! {
            () = &mut stop => Err(SessionEnd::Stopped),
            r = time::timeout(self.cfg.heartbeat_timeout, open) => match r {
                Ok(r) => r,
                Err(_) => Err(SessionEnd::Silent),
            },
        };
        let end = match opened {
            Ok(stream) => {
                let first = Path {
                    conn: conn.clone(),
                    stream,
                };
                let grace = Grace::single(&self.cfg);
                self.serve(first, &mut NoPaths, grace, stop).await
            }
            Err(e) => e,
        };
        self.finish(end)
    }

    /// A session that survives its paths (T-366): it starts on the first one `paths`
    /// delivers (within [`SessionConfig::heartbeat_timeout`]) and moves to each new one
    /// keeping the focus, the cursor and what is held. Without a path it pauses (what is
    /// captured keeps being tracked and the keys wait) for up to
    /// [`SessionConfig::dead_after`]; only then, or after that much silence, does it end.
    pub async fn run_paths(
        &mut self,
        paths: &mut impl Paths,
        stop: impl Future<Output = ()>,
    ) -> SessionEnd {
        tokio::pin!(stop);
        catch_up(&mut self.session, &mut self.events, &self.activity);
        let first = tokio::select! {
            () = &mut stop => Err(SessionEnd::Stopped),
            r = time::timeout(self.cfg.heartbeat_timeout, paths.next_path()) => match r {
                Ok(Some(p)) => Ok(p),
                Ok(None) => Err(SessionEnd::Stopped),
                Err(_) => Err(SessionEnd::Silent),
            },
        };
        let end = match first {
            Ok(first) => {
                let grace = Grace::paths(&self.cfg);
                self.serve(first, paths, grace, stop).await
            }
            Err(e) => e,
        };
        self.finish(end)
    }

    fn finish(&mut self, end: SessionEnd) -> SessionEnd {
        self.active.send_replace(false);
        for out in self.session.link_lost() {
            let _ = apply_local(&mut self.capture, out);
        }
        journal_focus(&mut self.session);
        self.publish();
        tracing::info!("input session (with the keyboard) ended: {end}");
        tandem_journal::record(
            "input.session.end",
            tandem_journal::json!({"role": "server", "reason": end.to_string()}),
        );
        end
    }

    /// Serves the session and, however it ends, tells the client if a path is left: a client
    /// that only saw the stream go quiet would keep what is held until its grace runs out.
    async fn serve(
        &mut self,
        first: Path,
        paths: &mut impl Paths,
        grace: Grace,
        stop: impl Future<Output = ()>,
    ) -> SessionEnd {
        tandem_journal::record(
            "input.session.start",
            tandem_journal::json!({"role": "server"}),
        );
        let mut wire = Wire::new(grace);
        let end = self.serve_on(&mut wire, first, paths, grace, stop).await;
        wire.bye().await;
        end
    }

    async fn serve_on(
        &mut self,
        wire: &mut Wire,
        first: Path,
        paths: &mut impl Paths,
        grace: Grace,
        stop: impl Future<Output = ()>,
    ) -> SessionEnd {
        let Self {
            session,
            capture,
            events,
            layouts,
            active,
            remote,
            locked,
            held,
            lock_rx,
            activity,
            latency,
            cursor,
            cfg,
            ..
        } = self;
        tokio::pin!(stop);
        // What was captured without a session is not replayed: it would cross by itself.
        catch_up(session, events, activity);
        let sync = |session: &ServerSession| {
            publish(remote, session.is_remote());
            publish(locked, session.is_locked());
            publish(held, session.button_held());
        };
        // The first path, before anything goes out: the client learns the session from it.
        if let Err(e) = wire.attach(first, session).await {
            return e;
        }
        active.send_replace(true);
        // The geometry changed while this driver idled (it only follows it in a session): the
        // session starts with the current one, not the one it had when it stopped serving.
        // With the old one a machine whose scene had changed "settled" onto the other machine
        // and froze its own cursor.
        let mut outs = Vec::new();
        if let Some(rx) = layouts.as_mut()
            && rx.has_changed().unwrap_or(false)
        {
            outs = session.set_layout(rx.borrow_and_update().clone());
        }
        outs.extend(session.start());
        apply(session, capture, wire, outs).await;
        sync(session);
        publish_cursor(cursor, session);

        let mut beats = Beats::new();
        // Where the time goes on this side: capture -> datagram handed to QUIC.
        let mut send_hist = Histogram::new();
        let mut heartbeat = time::interval(cfg.heartbeat_interval);
        heartbeat.set_missed_tick_behavior(MissedTickBehavior::Delay);
        let silence = time::sleep(grace.silence);
        let resync = time::sleep(cfg.resync_idle);
        tokio::pin!(silence, resync);
        // `false` once whoever hands out the paths will not hand out any more.
        let mut more = true;

        loop {
            if let Some(end) = wire.over(more) {
                return end;
            }
            if wire.outbox.len() > OUTBOX_MAX {
                tracing::warn!(kept = wire.outbox.len(), "the client confirms nothing");
                return SessionEnd::Silent;
            }
            tokio::select! {
                biased;
                () = &mut stop => return SessionEnd::Stopped,
                Some(on) = lock_rx.recv() => {
                    session.set_locked(on);
                    sync(session);
                }
                ev = events.recv() => {
                    let Some(ev) = ev else { return SessionEnd::CaptureClosed };
                    touch(activity);
                    // It is sent right away; only what arrived while the
                    // previous one was being sent is gathered (it is in the channel): that way
                    // movement is coalesced without waiting for anyone. Every event carries the stamp of when
                    // it was captured: the wait in the channel counts toward latency.
                    let mut outs = session.handle_at(ev.event, ev.t_us);
                    while let Ok(ev) = events.try_recv() {
                        outs.extend(session.handle_at(ev.event, ev.t_us));
                    }
                    outs.extend(session.flush().map(ServerOutput::Datagram));
                    for o in &outs {
                        if let ServerOutput::Datagram(d) = o {
                            send_hist.record(now_us().saturating_sub(d.t_us));
                        }
                    }
                    apply(session, capture, wire, outs).await;
                    sync(session);
                    publish_cursor(cursor, session);
                    resync.as_mut().reset(Instant::now() + cfg.resync_idle);
                }
                path = paths.next_path(), if more => match path {
                    Some(path) => match wire.attach(path, session).await {
                        Ok(()) => {
                            silence.as_mut().reset(Instant::now() + grace.silence);
                            // What went out over the old path as movement may not have arrived.
                            let outs = session.resync();
                            apply(session, capture, wire, outs).await;
                        }
                        Err(e) => tracing::warn!("input: the new path failed at once: {e}"),
                    },
                    None => more = false,
                },
                msg = wire.recv() => match msg {
                    // Heartbeats and the latency it measures come from the client.
                    Ok(Some(msg)) => {
                        silence.as_mut().reset(Instant::now() + grace.silence);
                        match msg {
                            StreamMsg::Heartbeat(b) => beats.incoming(b, now_us()),
                            StreamMsg::Ack(n) => wire.outbox.ack(n),
                            StreamMsg::Joined(j) if wire.restarted(&j) => {
                                tracing::warn!(
                                    epoch = j.epoch,
                                    "the client of the input session is a new process"
                                );
                                let outs = session.peer_restarted();
                                apply(session, capture, wire, outs).await;
                                sync(session);
                                publish_cursor(cursor, session);
                            }
                            // The client ended on purpose (its role changed, the agent quits).
                            StreamMsg::Bye => return TransportError::ControlClosed.into(),
                            StreamMsg::Latency(l) => {
                                let send = send_hist.take();
                                tracing::info!(
                                    n = l.count,
                                    p50_us = l.p50_us,
                                    p99_us = l.p99_us,
                                    max_us = l.max_us,
                                    send_p50_us = send.map(|s| s.p50_us),
                                    send_p99_us = send.map(|s| s.p99_us),
                                    send_max_us = send.map(|s| s.max_us),
                                    "input latency reported by the other machine (send: capture → handed to QUIC here)"
                                );
                                latency.send_replace(Some(l));
                            }
                            _ => {}
                        }
                    }
                    // A stream closed cleanly is the client going away, not a broken path: the
                    // client never closes the stream of the path the server is on otherwise.
                    Ok(None) => return TransportError::ControlClosed.into(),
                    Err(e) => wire.lose(e.into()),
                },
                _ = heartbeat.tick() => {
                    let beat = StreamMsg::Heartbeat(beats.outgoing(now_us()));
                    wire.send_unnumbered(&beat).await;
                }
                // Nothing heard for the whole grace, with or without a path.
                () = &mut silence => return wire.lost.take().unwrap_or(SessionEnd::Silent),
                () = &mut resync, if session.needs_resync() => {
                    let outs = session.resync();
                    apply(session, capture, wire, outs).await;
                }
                () = sleep_until_opt(cursor.as_ref().and_then(CursorFeed::next_due)) => {
                    flush_cursor(cursor, session);
                }
                layout = next_layout(layouts) => match layout {
                    Some(l) => {
                        let outs = session.set_layout(l);
                        apply(session, capture, wire, outs).await;
                        sync(session);
                        publish_cursor(cursor, session);
                    }
                    // Nobody else publishes geometry: it continues with the last one.
                    None => *layouts = None,
                },
            }
        }
    }
}

/// Messages kept for a client that confirms nothing: far more than a `dead_after` of typing.
const OUTBOX_MAX: usize = 65_536;

/// How long a session waits.
#[derive(Debug, Clone, Copy)]
struct Grace {
    /// Silence from the other side that ends the session.
    silence: Duration,
    /// Time without any path that ends it. Zero: the session ends with its path.
    pathless: Duration,
}

impl Grace {
    fn single(cfg: &SessionConfig) -> Self {
        Self {
            silence: cfg.heartbeat_timeout,
            pathless: Duration::ZERO,
        }
    }

    /// A stall shorter than `dead_after` (a frozen machine, a Wi-Fi spike) only pauses.
    fn paths(cfg: &SessionConfig) -> Self {
        Self {
            silence: cfg.dead_after.max(cfg.heartbeat_timeout),
            pathless: cfg.dead_after,
        }
    }
}

/// A random session id: the client tells a new session from a new path of the one it
/// follows. Uniqueness is all it needs.
fn session_id() -> u64 {
    use std::hash::{BuildHasher, Hasher};
    let mut h = std::collections::hash_map::RandomState::new().build_hasher();
    h.write_u64(now_us());
    h.finish()
}

/// The server's side of the session's paths: the current one, what the client has not
/// confirmed yet and, without a path, why it was lost and until when another is waited for.
struct Wire {
    grace: Grace,
    id: u64,
    /// The epoch of the next path.
    epoch: u32,
    path: Option<Path>,
    /// The previous path, open until the next switch.
    retired: Option<Path>,
    outbox: Outbox,
    lost: Option<SessionEnd>,
}

impl Wire {
    fn new(grace: Grace) -> Self {
        Self {
            grace,
            id: session_id(),
            epoch: 0,
            path: None,
            retired: None,
            outbox: Outbox::default(),
            lost: None,
        }
    }

    /// Moves the session to `path`: its `Attach` and everything not confirmed. The old path
    /// is dropped only once the new one carried it all.
    async fn attach(&mut self, mut path: Path, session: &ServerSession) -> Result<(), SessionEnd> {
        let attach = StreamMsg::Attach(Attach {
            session: self.id,
            epoch: self.epoch,
            first: self.outbox.first(),
            next: self.outbox.next(),
            remote: session.remote_state(),
        });
        path.stream.send(&attach).await?;
        for msg in self.outbox.pending() {
            path.stream.send(msg).await?;
        }
        if self.epoch > 0 {
            tracing::info!(
                epoch = self.epoch,
                replayed = self.outbox.len(),
                "input session moved to another path"
            );
        }
        self.epoch += 1;
        // The old one stays open until the next switch: the client may still be reading it.
        self.retired = self.path.replace(path);
        self.lost = None;
        Ok(())
    }

    /// The client's answer to the `Attach` of the current path says that it starts over on a
    /// session already in progress: it is not the process that held the focus. Answers to
    /// older paths and the first path (the session just began) do not count.
    fn restarted(&self, j: &Joined) -> bool {
        !j.continued && j.session == self.id && j.epoch > 0 && j.epoch + 1 == self.epoch
    }

    /// The current path failed: the session waits for another one.
    fn lose(&mut self, why: SessionEnd) {
        if self.path.take().is_none() {
            return;
        }
        if !self.grace.pathless.is_zero() {
            tracing::warn!(
                "input path lost ({why}): the session waits up to {:?} for another one",
                self.grace.pathless
            );
        }
        self.lost = Some(why);
    }

    /// The end, if without a path there is nothing to wait for.
    fn over(&mut self, more: bool) -> Option<SessionEnd> {
        if self.path.is_some() || (more && !self.grace.pathless.is_zero()) {
            return None;
        }
        Some(self.lost.take().unwrap_or(SessionEnd::Silent))
    }

    /// A message that changes the client: it is kept until confirmed.
    async fn send(&mut self, msg: StreamMsg) {
        self.outbox.push(msg);
        self.send_unnumbered(&msg).await;
    }

    async fn send_unnumbered(&mut self, msg: &StreamMsg) {
        let Some(path) = self.path.as_mut() else {
            return;
        };
        if let Err(e) = path.stream.send(msg).await {
            self.lose(e.into());
        }
    }

    /// Movement without a path is lost: the exact position goes when the path returns.
    fn datagram(&mut self, d: MotionDatagram) {
        let Some(path) = self.path.as_ref() else {
            return;
        };
        let sent = Datagram::Motion(d)
            .encode()
            .map_err(TransportError::from)
            .and_then(|bytes| path.conn.send_datagram(Bytes::from(bytes)));
        if let Err(e) = sent {
            self.lose(e.into());
        }
    }

    async fn recv(&mut self) -> Result<Option<StreamMsg>, TransportError> {
        match self.path.as_mut() {
            Some(path) => path.stream.recv::<StreamMsg>().await,
            None => std::future::pending().await,
        }
    }

    /// Ends the session on purpose: the client releases everything at once instead of
    /// waiting for another path.
    async fn bye(&mut self) {
        if let Some(path) = self.path.as_mut() {
            let _ = time::timeout(BYE_WAIT, path.stream.send(&StreamMsg::Bye)).await;
            let _ = path.stream.finish();
        }
    }
}

/// How long the `Bye` may take: on a dead path it is not waited for.
const BYE_WAIT: Duration = Duration::from_millis(100);

fn publish(tx: &watch::Sender<bool>, value: bool) {
    tx.send_if_modified(|v| {
        let changed = *v != value;
        *v = value;
        changed
    });
}

/// The server's live cursor (T-128): its crossings and, while the cursor is on its
/// screen, its position. If it is on the other machine, the sample is published by the client, which
/// is the one with the focus. Crossings are always collected so that they do not pile up.
fn publish_cursor(cursor: &mut Option<CursorFeed>, session: &mut ServerSession) {
    let crossings = session.take_crossings();
    let Some(feed) = cursor.as_mut() else { return };
    if !feed.active() {
        return;
    }
    for c in crossings {
        feed.crossed(c);
    }
    if session.is_remote() {
        feed.discard();
    } else {
        feed.observe(session.local_cursor(), |p| session.screen_id(p));
    }
}

fn flush_cursor(cursor: &mut Option<CursorFeed>, session: &ServerSession) {
    let Some(feed) = cursor else { return };
    if !feed.active() {
        return;
    }
    // The focus may have gone to the other machine while the sample waited.
    if session.is_remote() {
        feed.discard();
    } else {
        feed.flush(|p| session.screen_id(p));
    }
}

/// Empties what is already in the channel without waiting.
fn catch_up(
    session: &mut ServerSession,
    events: &mut mpsc::UnboundedReceiver<Captured>,
    activity: &watch::Sender<Option<Instant>>,
) {
    while let Ok(ev) = events.try_recv() {
        touch(activity);
        session.catch_up(ev.event);
    }
}

async fn next_layout(layouts: &mut Option<watch::Receiver<Layout>>) -> Option<Layout> {
    next_value(layouts).await
}

/// The next value of an optional `watch`; `None` if it closed, and without a receiver never.
async fn next_value<T: Clone>(rx: &mut Option<watch::Receiver<T>>) -> Option<T> {
    match rx {
        Some(rx) => match rx.changed().await {
            Ok(()) => Some(rx.borrow_and_update().clone()),
            Err(_) => None,
        },
        None => std::future::pending().await,
    }
}

/// Executes the session's outputs in order. A path that fails does not stop the rest: what
/// is local (giving the input back) always happens and the messages wait for the next path.
async fn apply<C: Capture>(
    session: &mut ServerSession,
    capture: &mut C,
    wire: &mut Wire,
    mut outs: Vec<ServerOutput>,
) {
    // A refused grab (Secure Event Input) turns into a return to local; that return can
    // not be refused, so it takes one more round at most.
    while !outs.is_empty() {
        let mut refused = false;
        for out in outs {
            match out {
                ServerOutput::Stream(msg) => wire.send(msg).await,
                ServerOutput::Datagram(d) => wire.datagram(d),
                local => refused |= !apply_local(capture, local),
            }
        }
        outs = if refused {
            session.grab_refused()
        } else {
            Vec::new()
        };
    }
    journal_focus(session);
}

/// Writes the focus changes to the audit journal (T-385): `tandem logs --event input.focus`
/// shows them. Without this a cursor stuck on the other machine left no trace.
fn journal_focus(session: &mut ServerSession) {
    for t in session.take_transitions() {
        let event = if t.entered {
            "input.focus.enter"
        } else {
            "input.focus.leave"
        };
        tandem_journal::record(
            event,
            tandem_journal::json!({
                "cause": t.cause.as_str(),
                "edge": t.edge.map(|e| format!("{e:?}").to_lowercase()),
                "local_screens": t.local_screens,
                "remote_screens": t.remote_screens,
            }),
        );
    }
}

/// A capture failure does not cut the session: it is logged and it goes on, so as not to
/// leave the user without a keyboard because of a system error. `false` if taking the
/// input was refused: the session must not believe the focus is on the other machine.
fn apply_local<C: Capture>(capture: &mut C, out: ServerOutput) -> bool {
    let (result, is_grab) = match out {
        ServerOutput::Grab(grab) => (capture.set_grab(grab), grab),
        ServerOutput::Warp(pos) => (capture.warp(pos), false),
        ServerOutput::Stream(_) | ServerOutput::Datagram(_) => return true,
    };
    match result {
        Ok(()) => true,
        Err(e) => {
            tracing::error!("capture: {e}");
            !is_grab
        }
    }
}

/// Client: this machine's injection and its state machine.
pub struct ClientDriver<I> {
    session: ClientSession,
    injector: I,
    here: watch::Sender<bool>,
    screens: Option<watch::Receiver<Vec<Screen>>>,
    /// What the system really reports as screens (not the declared ones): a change makes
    /// the injector read them again.
    displays: Option<watch::Receiver<Vec<Screen>>>,
    latency: watch::Sender<Option<InputLatency>>,
    /// Each measured latency, in addition to the window (the data guardian, T-101).
    on_sample: Option<Box<dyn FnMut(Duration) + Send>>,
    /// The live cursor, if someone asks for it (T-128).
    cursor: Option<CursorFeed>,
    cfg: SessionConfig,
}

impl<I: Injector> ClientDriver<I> {
    pub fn new(session: ClientSession, injector: I, cfg: SessionConfig) -> Self {
        Self {
            session,
            injector,
            here: watch::Sender::new(false),
            screens: None,
            displays: None,
            latency: watch::Sender::new(None),
            on_sample: None,
            cursor: None,
            cfg,
        }
    }

    /// Publishes through `tap` the cursor of `machine` (this driver's) while the cursor
    /// is here and the tap's switch is on (T-128).
    pub fn with_cursor(mut self, tap: CursorTap, machine: tandem_core::Machine) -> Self {
        self.cursor = Some(CursorFeed::new(tap, machine));
        self
    }

    /// The latency measured here in the last window ([`SessionConfig::latency_every`]).
    pub fn latency(&self) -> watch::Receiver<Option<InputLatency>> {
        self.latency.subscribe()
    }

    /// Calls `f` with each measured latency (capture → injection).
    pub fn on_latency_sample(mut self, f: impl FnMut(Duration) + Send + 'static) -> Self {
        self.on_sample = Some(Box::new(f));
        self
    }

    /// This machine's hot screens: every new value goes to the session and
    /// the injector reads them again.
    pub fn with_screens(mut self, mut screens: watch::Receiver<Vec<Screen>>) -> Self {
        self.session
            .set_screens(screens.borrow_and_update().clone());
        self.screens = Some(screens);
        self
    }

    /// The screens the system reports. The geometry (`with_screens`) can come from the desk's
    /// declared screens and not change when macOS reconfigures its displays (a monitor
    /// that comes back, a different resolution): without this the injector kept clamping the
    /// cursor to the old screens and it ended up on a part nobody sees.
    pub fn with_display_changes(mut self, mut displays: watch::Receiver<Vec<Screen>>) -> Self {
        displays.borrow_and_update();
        self.displays = Some(displays);
        self
    }

    /// `true` while the cursor is on this machine.
    pub fn here(&self) -> watch::Receiver<bool> {
        self.here.subscribe()
    }

    pub fn session(&self) -> &ClientSession {
        &self.session
    }

    pub fn session_mut(&mut self) -> &mut ClientSession {
        &mut self.session
    }

    pub fn injector(&self) -> &I {
        &self.injector
    }

    /// A session over `conn`: accepts the input stream the server opens.
    pub async fn run(
        &mut self,
        conn: &Connection,
        hello: &Hello,
        stop: impl Future<Output = ()>,
    ) -> SessionEnd {
        let accept = async {
            conn.accept_control(hello)
                .await
                .map(|(stream, _)| stream)
                .map_err(SessionEnd::from)
        };
        self.run_with(conn, accept, stop).await
    }

    /// Like [`Self::run`], with the stream that `accept` delivers (the agent accepts the
    /// connection's streams and passes this one). `accept` has
    /// [`SessionConfig::heartbeat_timeout`] to finish. A single path: the session ends
    /// with it.
    pub async fn run_with(
        &mut self,
        conn: &Connection,
        accept: impl Future<Output = Result<ControlStream, SessionEnd>>,
        stop: impl Future<Output = ()>,
    ) -> SessionEnd {
        tokio::pin!(stop);
        self.between_sessions();
        let accepted = tokio::select! {
            () = &mut stop => Err(SessionEnd::Stopped),
            r = time::timeout(self.cfg.heartbeat_timeout, accept) => match r {
                Ok(r) => r,
                Err(_) => Err(SessionEnd::Silent),
            },
        };
        let end = match accepted {
            Ok(stream) => {
                let first = Path {
                    conn: conn.clone(),
                    stream,
                };
                let grace = Grace::single(&self.cfg);
                self.serve(first, &mut NoPaths, grace, stop).await
            }
            Err(e) => e,
        };
        self.finish(end)
    }

    /// A session that survives its paths (T-366): it starts on `first` (or on the first
    /// one `paths` delivers) and each new path continues it, without releasing anything. Without
    /// a path it waits up to [`SessionConfig::dead_after`] with what is held; only then, after
    /// that much silence or the server's `Bye`, does it end and release everything.
    pub async fn run_paths(
        &mut self,
        first: Option<Path>,
        paths: &mut impl Paths,
        stop: impl Future<Output = ()>,
    ) -> SessionEnd {
        tokio::pin!(stop);
        self.between_sessions();
        let first = match first {
            Some(p) => Some(p),
            None => tokio::select! {
                () = &mut stop => None,
                p = paths.next_path() => p,
            },
        };
        let end = match first {
            Some(first) => {
                let grace = Grace::paths(&self.cfg);
                self.serve(first, paths, grace, stop).await
            }
            None => SessionEnd::Stopped,
        };
        self.finish(end)
    }

    /// What changed between sessions.
    fn between_sessions(&mut self) {
        if let Some(rx) = self.screens.as_mut()
            && rx.has_changed().unwrap_or(false)
        {
            let list = rx.borrow_and_update().clone();
            set_screens(&mut self.session, &mut self.injector, list);
        }
        if let Some(rx) = self.displays.as_mut()
            && rx.has_changed().unwrap_or(false)
        {
            rx.borrow_and_update();
            reread(&mut self.injector);
        }
    }

    fn finish(&mut self, end: SessionEnd) -> SessionEnd {
        // Whatever happens with the link, nothing is left pressed.
        let release = self.session.link_lost();
        inject(&mut self.injector, release);
        focus(&mut self.injector, &self.here, false);
        tracing::info!("input session (without the keyboard) ended: {end}");
        tandem_journal::record(
            "input.session.end",
            tandem_journal::json!({"role": "client", "reason": end.to_string()}),
        );
        end
    }

    /// Serves the session and, however it ends, tells the server if a path is left: otherwise
    /// it would keep the keyboard and mouse captured for the other machine until its grace ran out.
    async fn serve(
        &mut self,
        first: Path,
        paths: &mut impl Paths,
        grace: Grace,
        stop: impl Future<Output = ()>,
    ) -> SessionEnd {
        tandem_journal::record(
            "input.session.start",
            tandem_journal::json!({"role": "client"}),
        );
        let mut wire = ClientWire::new(grace, first);
        let end = self.serve_on(&mut wire, paths, grace, stop).await;
        wire.bye().await;
        end
    }

    async fn serve_on(
        &mut self,
        wire: &mut ClientWire,
        paths: &mut impl Paths,
        grace: Grace,
        stop: impl Future<Output = ()>,
    ) -> SessionEnd {
        let Self {
            session,
            injector,
            here,
            screens,
            displays,
            latency,
            on_sample,
            cursor,
            cfg,
        } = self;
        tokio::pin!(stop);
        session.new_path();
        let mut more = true;
        let mut acked = 0u64;

        let mut beats = Beats::new();
        let mut hist = Histogram::new();
        let mut rollup = tandem_journal::rollup::Rollup::new(std::time::Instant::now());
        // Where the time goes: capture -> datagram read here, and how long injecting takes.
        let mut recv_hist = Histogram::new();
        let mut inject_hist = Histogram::new();
        let mut measure = |t_us: u64, beats: &Beats, hist: &mut Histogram| {
            if let Some(us) = beats.sync().elapsed_since(t_us, now_us()) {
                hist.record(us);
                if let Some(f) = on_sample.as_mut() {
                    f(Duration::from_micros(us));
                }
            }
        };
        let mut heartbeat = time::interval(cfg.heartbeat_interval);
        heartbeat.set_missed_tick_behavior(MissedTickBehavior::Delay);
        let mut report = time::interval_at(Instant::now() + cfg.latency_every, cfg.latency_every);
        report.set_missed_tick_behavior(MissedTickBehavior::Delay);
        let silence = time::sleep(grace.silence);
        tokio::pin!(silence);

        loop {
            if let Some(end) = wire.over(more) {
                return end;
            }
            tokio::select! {
                biased;
                () = &mut stop => return SessionEnd::Stopped,
                p = paths.next_path(), if more => match p {
                    Some(p) => {
                        // The old path is dropped: its late datagrams are not read any more.
                        wire.set(p);
                        session.new_path();
                        silence.as_mut().reset(Instant::now() + grace.silence);
                    }
                    None => more = false,
                },
                msg = recv(&mut wire.stream) => match msg {
                    Ok(Some(StreamMsg::Bye)) => return TransportError::ControlClosed.into(),
                    Ok(Some(msg)) => {
                        silence.as_mut().reset(Instant::now() + grace.silence);
                        if let StreamMsg::Heartbeat(b) = msg {
                            beats.incoming(b, now_us());
                        }
                        let attach = matches!(msg, StreamMsg::Attach(_));
                        match session.on_message(msg) {
                            Ok(events) => {
                                let injected = !events.is_empty();
                                inject(injector, events);
                                if let (true, StreamMsg::Key { t_us, .. } | StreamMsg::Button { t_us, .. }) = (injected, msg) {
                                    measure(t_us, &beats, &mut hist);
                                }
                                focus(injector, here, session.is_active());
                                client_cursor(cursor, session);
                            }
                            Err(e) => wire.lose(e.into()),
                        }
                        // The server learns whether this is the session it knows or a new
                        // process: with the focus on this machine, a new one cannot keep it.
                        if attach && let Some(j) = session.take_joined() {
                            wire.send(&StreamMsg::Joined(j)).await;
                        }
                        // Confirmed often enough that the server keeps little.
                        if session.received().saturating_sub(acked) >= ACK_EVERY {
                            acked = session.received();
                            wire.send(&StreamMsg::Ack(acked)).await;
                        }
                    }
                    Ok(None) => wire.lose(TransportError::ControlClosed.into()),
                    Err(e) => wire.lose(e.into()),
                },
                dg = read_datagram(&wire.conn) => match dg {
                    Ok(bytes) => {
                        silence.as_mut().reset(Instant::now() + grace.silence);
                        match Datagram::decode(&bytes) {
                            Ok(Datagram::Motion(d)) => {
                                if let Some(us) = beats.sync().elapsed_since(d.t_us, now_us()) {
                                    recv_hist.record(us);
                                }
                                let events = session.on_datagram(d);
                                if !events.is_empty() {
                                    let t0 = now_us();
                                    inject(injector, events);
                                    inject_hist.record(now_us().saturating_sub(t0));
                                    measure(d.t_us, &beats, &mut hist);
                                    client_cursor(cursor, session);
                                }
                            }
                            // A broken one is lost like any datagram.
                            Err(e) => tracing::warn!("datagram discarded: {e}"),
                        }
                    }
                    Err(e) => wire.lose(e.into()),
                },
                _ = heartbeat.tick() => {
                    let beat = StreamMsg::Heartbeat(beats.outgoing(now_us()));
                    wire.send(&beat).await;
                    if session.received() != acked {
                        acked = session.received();
                        wire.send(&StreamMsg::Ack(acked)).await;
                    }
                }
                _ = report.tick() => {
                    if let Some(l) = hist.take() {
                        let (recv, inj) = (recv_hist.take(), inject_hist.take());
                        let verdict = rollup.add(
                            std::time::Instant::now(),
                            tandem_journal::rollup::Window {
                                count: l.count,
                                p50_us: l.p50_us,
                                p99_us: l.p99_us,
                                max_us: l.max_us,
                            },
                        );
                        // Steady-state windows are a line a minute; slow ones always (T-376).
                        macro_rules! window_line {
                            ($level:ident) => {
                                tracing::$level!(
                                    n = l.count,
                                    p50_us = l.p50_us,
                                    p99_us = l.p99_us,
                                    max_us = l.max_us,
                                    recv_p50_us = recv.map(|r| r.p50_us),
                                    recv_p99_us = recv.map(|r| r.p99_us),
                                    inject_p50_us = inj.map(|r| r.p50_us),
                                    inject_p99_us = inj.map(|r| r.p99_us),
                                    inject_max_us = inj.map(|r| r.max_us),
                                    "input latency (capture → injection; recv: capture → datagram read)"
                                )
                            };
                        }
                        if verdict.log_info {
                            window_line!(info);
                        } else {
                            window_line!(debug);
                        }
                        if (tandem_journal::rollup::Window {
                            count: l.count,
                            p50_us: l.p50_us,
                            p99_us: l.p99_us,
                            max_us: l.max_us,
                        })
                        .is_slow()
                        {
                            tandem_journal::record(
                                "latency.slow",
                                tandem_journal::json!({
                                    "what": "input", "events": l.count, "p50_us": l.p50_us,
                                    "p99_us": l.p99_us, "max_us": l.max_us,
                                    "recv_p99_us": recv.map(|r| r.p99_us),
                                    "inject_p99_us": inj.map(|r| r.p99_us),
                                }),
                            );
                        }
                        if let Some(summary) = verdict.summary {
                            tandem_journal::record("latency.summary", summary.fields("input"));
                            // The clock offset between the machines, so the two journals can
                            // be put on one timeline.
                            if let Some(off) = beats.sync().offset_us() {
                                tandem_journal::record(
                                    "link.clock",
                                    tandem_journal::json!({
                                        "offset_us": off,
                                        "rtt_us": beats.sync().rtt_us(),
                                        "meaning": "peer clock minus own clock",
                                    }),
                                );
                            }
                        }
                        latency.send_replace(Some(l));
                        wire.send(&StreamMsg::Latency(l)).await;
                    }
                }
                // Nothing heard for the whole grace, with or without a path.
                () = &mut silence => return wire.lost.take().unwrap_or(SessionEnd::Silent),
                () = sleep_until_opt(cursor.as_ref().and_then(CursorFeed::next_due)) => {
                    flush_client_cursor(cursor, session);
                }
                list = next_value(screens) => match list {
                    Some(list) => set_screens(session, injector, list),
                    None => *screens = None,
                },
                real = next_value(displays) => match real {
                    Some(_) => reread(injector),
                    None => *displays = None,
                },
            }
        }
    }
}

/// How many applied messages the client lets pass between two confirmations (besides
/// the one with each heartbeat).
const ACK_EVERY: u64 = 256;

async fn recv(stream: &mut Option<ControlStream>) -> Result<Option<StreamMsg>, TransportError> {
    match stream.as_mut() {
        Some(s) => s.recv::<StreamMsg>().await,
        None => std::future::pending().await,
    }
}

/// Only the current path's: what the old one still brings is not read.
async fn read_datagram(conn: &Option<Connection>) -> Result<Bytes, TransportError> {
    match conn.as_ref() {
        Some(c) => c.read_datagram().await,
        None => std::future::pending().await,
    }
}

/// The client's side of the session's paths. The stream and the connection go apart so
/// that the stream and the datagrams are read at the same time.
struct ClientWire {
    grace: Grace,
    stream: Option<ControlStream>,
    conn: Option<Connection>,
    /// The previous path's stream, open until the next switch.
    retired: Option<ControlStream>,
    lost: Option<SessionEnd>,
}

impl ClientWire {
    fn new(grace: Grace, first: Path) -> Self {
        Self {
            grace,
            stream: Some(first.stream),
            conn: Some(first.conn),
            retired: None,
            lost: None,
        }
    }

    fn set(&mut self, path: Path) {
        // The old stream is kept, not closed: a clean close is how the client says it left,
        // and the server may still be reading it until it handles its own switch.
        self.retired = self.stream.replace(path.stream);
        self.conn = Some(path.conn);
        self.lost = None;
    }

    /// The current path broke: the session waits for another one.
    fn lose(&mut self, why: SessionEnd) {
        self.conn = None;
        if self.stream.take().is_none() {
            return;
        }
        if !self.grace.pathless.is_zero() {
            tracing::warn!(
                "input path lost ({why}): the session waits up to {:?} for another one",
                self.grace.pathless
            );
        }
        self.lost = Some(why);
    }

    fn over(&mut self, more: bool) -> Option<SessionEnd> {
        if self.stream.is_some() || (more && !self.grace.pathless.is_zero()) {
            return None;
        }
        Some(self.lost.take().unwrap_or(SessionEnd::Silent))
    }

    async fn send(&mut self, msg: &StreamMsg) {
        let Some(stream) = self.stream.as_mut() else {
            return;
        };
        if let Err(e) = stream.send(msg).await {
            self.lose(e.into());
        }
    }

    /// The client ends on purpose: the server gives the input back at once.
    async fn bye(&mut self) {
        if let Some(stream) = self.stream.as_mut() {
            let _ = time::timeout(BYE_WAIT, stream.send(&StreamMsg::Bye)).await;
            let _ = stream.finish();
        }
    }
}

/// The client's live cursor (T-128): its position while the focus is here.
fn client_cursor(cursor: &mut Option<CursorFeed>, session: &ClientSession) {
    let Some(feed) = cursor.as_mut() else { return };
    if !feed.active() {
        return;
    }
    match session.cursor() {
        Some(p) => feed.observe(p, |p| session.screen_id(p)),
        None => feed.discard(),
    }
}

fn flush_client_cursor(cursor: &mut Option<CursorFeed>, session: &ClientSession) {
    let Some(feed) = cursor else { return };
    if !feed.active() {
        return;
    }
    if session.is_active() {
        feed.flush(|p| session.screen_id(p));
    } else {
        feed.discard();
    }
}

fn set_screens<I: Injector>(session: &mut ClientSession, injector: &mut I, screens: Vec<Screen>) {
    session.set_screens(screens);
    reread(injector);
}

fn reread<I: Injector>(injector: &mut I) {
    if let Err(e) = injector.refresh() {
        tracing::warn!("injection: the screens could not be reread: {e}");
    }
}

/// Tells the injector and whoever watches when the cursor arrives or leaves; only on changes.
fn focus<I: Injector>(injector: &mut I, here: &watch::Sender<bool>, active: bool) {
    if *here.borrow() == active {
        return;
    }
    if let Err(e) = injector.set_focus(active) {
        tracing::warn!("injection: {e}");
    }
    publish(here, active);
}

fn inject<I: Injector>(injector: &mut I, events: Vec<InputEvent>) {
    for e in events {
        if let Err(err) = injector.inject(&e) {
            tracing::error!(event = ?e, "injection: {err}");
        }
    }
}
