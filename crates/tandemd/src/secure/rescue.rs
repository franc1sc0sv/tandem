//! The helper's window rescue (T-370): the rescue of T-360 runs in the session agent, which on
//! the real install is a per-user, unelevated process; UIPI keeps it away from the windows of
//! elevated processes (Task Manager), which then stayed on a screen nobody sees. The input
//! helper runs as SYSTEM with UIAccess in the user's session, so it runs a rescue of its own
//! (the same portable [`WindowRescue`], with the Win32 mover, on the `Default` desktop).
//!
//! The initiative is the helper's: the agent only tells it which monitors show the other
//! machine, as EDID identities ([`HiddenRequest::SetHidden`]), never rectangles or windows. That
//! message moves nothing by itself; the helper decides from its own screens and windows, and a
//! window only ever goes to a screen that is not hidden. So the pipe can be open to the
//! session's user at medium integrity (the agent is not elevated), unlike the input pipe.
//!
//! Who owns which window: while the helper takes the hidden set, it rescues every new window and
//! the agent stops sweeping; each rescue still takes back only the windows it moved itself. A
//! hidden set the agent stops refreshing expires after [`HIDDEN_TTL`], so the windows come back
//! if the agent dies.

use std::collections::BTreeSet;
use std::fmt;
use std::io::{self, Read, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError, mpsc};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use tandem_core::DisplayKey;
use tandem_input::rescue::{WindowMover, WindowRescue};

use super::protocol::{read_frame, write_frame};

pub const RESCUE_PROTOCOL: u32 = 1;
/// A hidden set older than this is ignored: the agent sends it every turn (1 s).
pub const HIDDEN_TTL: Duration = Duration::from_secs(5);
/// More monitors than any desk has: a bigger set is refused.
pub const MAX_KEYS: usize = 32;
/// How long the agent waits before trying the pipe again when the helper is not there.
pub const RETRY: Duration = Duration::from_secs(2);
/// The longest the agent waits for the helper (connect, hello and the set).
pub const CALL_TIMEOUT: Duration = Duration::from_secs(2);
/// The longest the helper serves one client: the agent connects for each set, so a client that
/// stays longer is cut and cannot keep the pipe from the agent.
pub const CLIENT_LIMIT: Duration = Duration::from_secs(3);
/// The same set is not sent again within this time (window events can come in bursts).
pub const RESEND: Duration = Duration::from_secs(1);

/// The helper's hidden-screens pipe in session `session`.
pub fn hidden_pipe_name(session: u32) -> String {
    format!(r"\\.\pipe\tandem-secure-hidden-{session}")
}

/// The pipe's security: SYSTEM, and the session's user to read and write, at medium integrity
/// (a low-integrity process of the user, a sandboxed browser for instance, cannot write).
pub fn hidden_pipe_sddl(user_sid: &str) -> String {
    format!("D:P(A;;GA;;;SY)(A;;GRGW;;;{user_sid})S:(ML;;NW;;;ME)")
}

/// A [`DisplayKey`] on the wire.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct WireKey {
    pub vendor: u16,
    pub product: u16,
    pub serial: u32,
}

impl From<DisplayKey> for WireKey {
    fn from(k: DisplayKey) -> Self {
        WireKey {
            vendor: k.vendor,
            product: k.product,
            serial: k.serial,
        }
    }
}

impl From<WireKey> for DisplayKey {
    fn from(k: WireKey) -> Self {
        DisplayKey {
            vendor: k.vendor,
            product: k.product,
            serial: k.serial,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum HiddenRequest {
    Hello {
        protocol: u32,
    },
    /// The monitors that show the other machine now (all of them; an empty set brings the
    /// windows back).
    SetHidden(Vec<WireKey>),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum HiddenReply {
    Ok,
    Failed(String),
    Version { protocol: u32 },
}

/// The helper's rescue: the hidden set the agent sent, and the rescue that acts on it.
pub struct HelperRescue {
    rescue: WindowRescue,
    hidden: Mutex<Option<(BTreeSet<DisplayKey>, Instant)>>,
}

impl HelperRescue {
    pub fn new(mover: Arc<dyn WindowMover>) -> Self {
        HelperRescue {
            rescue: WindowRescue::new(mover),
            hidden: Mutex::new(None),
        }
    }

    pub fn set_hidden(&self, keys: BTreeSet<DisplayKey>, now: Instant) {
        *self.hidden.lock().unwrap_or_else(PoisonError::into_inner) = Some((keys, now));
    }

    /// The hidden set as of `now`: empty if the agent stopped sending it.
    pub fn hidden(&self, now: Instant) -> BTreeSet<DisplayKey> {
        match &*self.hidden.lock().unwrap_or_else(PoisonError::into_inner) {
            Some((keys, at)) if now.saturating_duration_since(*at) < HIDDEN_TTL => keys.clone(),
            _ => BTreeSet::new(),
        }
    }

    /// One rescue turn (on a set, a window event or the 1 s sweep).
    pub fn turn(&self, now: Instant) {
        let hidden = self.hidden(now);
        self.rescue.reconcile_at(&hidden, now);
    }
}

/// The helper's side of the pipe: it takes hidden sets and wakes the rescue.
pub struct HiddenServer {
    on_hidden: Box<dyn Fn(BTreeSet<DisplayKey>) + Send + Sync>,
}

impl HiddenServer {
    pub fn new(on_hidden: Box<dyn Fn(BTreeSet<DisplayKey>) + Send + Sync>) -> Self {
        HiddenServer { on_hidden }
    }

    pub fn handle(&self, request: HiddenRequest) -> HiddenReply {
        match request {
            HiddenRequest::Hello { protocol } if protocol == RESCUE_PROTOCOL => HiddenReply::Ok,
            HiddenRequest::Hello { .. } => HiddenReply::Version {
                protocol: RESCUE_PROTOCOL,
            },
            HiddenRequest::SetHidden(keys) if keys.len() > MAX_KEYS => {
                HiddenReply::Failed(format!("{} monitors", keys.len()))
            }
            HiddenRequest::SetHidden(keys) => {
                (self.on_hidden)(keys.into_iter().map(DisplayKey::from).collect());
                HiddenReply::Ok
            }
        }
    }

    /// Serves one client until it closes; nothing is taken before the hello.
    pub fn serve(&self, stream: &mut (impl Read + Write)) -> io::Result<()> {
        let mut greeted = false;
        while let Some(request) = read_frame::<HiddenRequest>(stream)? {
            let is_hello = matches!(request, HiddenRequest::Hello { .. });
            let reply = if greeted || is_hello {
                self.handle(request)
            } else {
                HiddenReply::Failed("the first request must be the hello".into())
            };
            greeted |= is_hello && reply == HiddenReply::Ok;
            write_frame(stream, &reply)?;
        }
        Ok(())
    }
}

/// When the helper started serving its current client, numbered: the watchdog only cuts the
/// client it saw overdue, never the next one or the wait for it (a cancel that arrives late
/// would otherwise abort them).
#[derive(Debug, Default)]
pub struct ClientClock {
    inner: Mutex<(u64, Option<Instant>)>,
}

impl ClientClock {
    fn lock(&self) -> std::sync::MutexGuard<'_, (u64, Option<Instant>)> {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// A client starts being served.
    pub fn start(&self, now: Instant) -> u64 {
        let mut c = self.lock();
        c.0 = c.0.wrapping_add(1);
        c.1 = Some(now);
        c.0
    }

    pub fn end(&self) {
        self.lock().1 = None;
    }

    /// The client being served past [`CLIENT_LIMIT`], if any, by number.
    pub fn overdue(&self, now: Instant) -> Option<u64> {
        self.overdue_after(now, CLIENT_LIMIT)
    }

    /// The client silent for `limit` or more since its start or its last [`ClientClock::touch`].
    pub fn overdue_after(&self, now: Instant, limit: Duration) -> Option<u64> {
        let c = self.lock();
        c.1.filter(|s| now.saturating_duration_since(*s) >= limit)
            .map(|_| c.0)
    }

    /// The client being served did something at `now` (same number: a cancel already decided
    /// for it still applies only to it).
    pub fn touch(&self, now: Instant) {
        let mut c = self.lock();
        if c.1.is_some() {
            c.1 = Some(now);
        }
    }

    /// Calls `cancel` while still serving client `generation`, under the clock's lock: the
    /// serving thread cannot move on to another client in between.
    pub fn cancel_if(&self, generation: u64, cancel: impl FnOnce()) -> bool {
        let c = self.lock();
        if c.0 == generation && c.1.is_some() {
            cancel();
            true
        } else {
            false
        }
    }
}

/// One open connection to the hidden-screens pipe.
pub trait HiddenLink: Send {
    fn call(&mut self, request: &HiddenRequest) -> io::Result<HiddenReply>;
}

/// Frames over a byte stream (the pipe).
pub struct FramedHidden<S: Read + Write + Send>(pub S);

impl<S: Read + Write + Send> HiddenLink for FramedHidden<S> {
    fn call(&mut self, request: &HiddenRequest) -> io::Result<HiddenReply> {
        write_frame(&mut self.0, request)?;
        read_frame(&mut self.0)?.ok_or_else(|| io::Error::from(io::ErrorKind::UnexpectedEof))
    }
}

/// Opens the hidden-screens pipe of this session (checking its server is LocalSystem).
pub trait HiddenConnector: Send {
    fn connect(&mut self) -> Result<Box<dyn HiddenLink>, String>;
}

/// The agent's view of the helper: `true` when the helper took the set, and so it rescues the
/// new windows (the agent stops sweeping).
pub trait HiddenSink: Send + Sync + fmt::Debug {
    fn set_hidden(&self, keys: &BTreeSet<DisplayKey>, now: Instant) -> bool;
}

type SharedConnector = Arc<Mutex<Box<dyn HiddenConnector>>>;

fn exchange(connector: &SharedConnector, keys: Vec<WireKey>) -> Result<(), String> {
    let mut link = connector
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .connect()?;
    match link.call(&HiddenRequest::Hello {
        protocol: RESCUE_PROTOCOL,
    }) {
        Ok(HiddenReply::Ok) => {}
        Ok(HiddenReply::Version { protocol }) => {
            return Err(format!("the helper speaks rescue protocol {protocol}"));
        }
        Ok(other) => return Err(format!("unexpected hello reply: {other:?}")),
        Err(e) => return Err(e.to_string()),
    }
    match link.call(&HiddenRequest::SetHidden(keys)) {
        Ok(HiddenReply::Ok) => Ok(()),
        Ok(other) => Err(format!("the helper refused the screens: {other:?}")),
        Err(e) => Err(e.to_string()),
    }
}

struct Client {
    connector: SharedConnector,
    /// A call is waiting for the helper: no second one piles up behind a hung helper.
    in_flight: Arc<AtomicBool>,
    timeout: Duration,
    up: bool,
    next_try: Option<Instant>,
    /// The last set the helper took, and when.
    sent: Option<(BTreeSet<DisplayKey>, Instant)>,
}

impl Client {
    /// [`exchange`] on its own thread: a helper that does not answer costs at most `timeout`.
    fn call(&self, keys: Vec<WireKey>) -> Result<(), String> {
        if self.in_flight.swap(true, Ordering::SeqCst) {
            return Err("a previous call to the helper is still waiting".into());
        }
        let (tx, rx) = mpsc::channel();
        let connector = self.connector.clone();
        let flight = self.in_flight.clone();
        let spawned = std::thread::Builder::new()
            .name("tandem-hidden-call".into())
            .spawn(move || {
                let r = exchange(&connector, keys);
                flight.store(false, Ordering::SeqCst);
                let _ = tx.send(r);
            });
        if let Err(e) = spawned {
            self.in_flight.store(false, Ordering::SeqCst);
            return Err(e.to_string());
        }
        rx.recv_timeout(self.timeout)
            .map_err(|_| "the helper does not answer".to_owned())?
    }

    fn set(&mut self, keys: &BTreeSet<DisplayKey>, now: Instant) -> bool {
        if self.up
            && self
                .sent
                .as_ref()
                .is_some_and(|(k, at)| k == keys && now.saturating_duration_since(*at) < RESEND)
        {
            return true;
        }
        if !self.up && self.next_try.is_some_and(|t| now < t) {
            return false;
        }
        match self.call(keys.iter().copied().map(WireKey::from).collect()) {
            Ok(()) => {
                if !self.up {
                    tracing::info!("window rescue: the helper rescues the windows (elevated too)");
                }
                self.up = true;
                self.next_try = None;
                self.sent = Some((keys.clone(), now));
                true
            }
            Err(e) => {
                if self.up || self.next_try.is_none() {
                    tracing::info!("window rescue without the helper (elevated windows stay): {e}");
                }
                self.up = false;
                self.sent = None;
                self.next_try = Some(now + RETRY);
                false
            }
        }
    }
}

/// The agent's [`HiddenSink`] over the helper's pipe.
pub struct HelperHidden {
    client: Mutex<Client>,
}

impl fmt::Debug for HelperHidden {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("HelperHidden")
    }
}

impl HelperHidden {
    pub fn new(connector: Box<dyn HiddenConnector>) -> Self {
        Self::with_timeout(connector, CALL_TIMEOUT)
    }

    pub fn with_timeout(connector: Box<dyn HiddenConnector>, timeout: Duration) -> Self {
        HelperHidden {
            client: Mutex::new(Client {
                connector: Arc::new(Mutex::new(connector)),
                in_flight: Arc::new(AtomicBool::new(false)),
                timeout,
                up: false,
                next_try: None,
                sent: None,
            }),
        }
    }
}

impl HiddenSink for HelperHidden {
    fn set_hidden(&self, keys: &BTreeSet<DisplayKey>, now: Instant) -> bool {
        self.client
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .set(keys, now)
    }
}

#[cfg(test)]
mod tests {
    use tandem_input::geometry::Rect;
    use tandem_input::rescue::{
        FakeElevatedMover, FakeWindowMover, RescueScreen, ShowState, WindowInfo,
    };

    use super::*;

    const HIDDEN: DisplayKey = DisplayKey {
        vendor: 2,
        product: 2,
        serial: 2,
    };

    fn screens() -> Vec<RescueScreen> {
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
                key: Some(HIDDEN),
                primary: true,
            },
        ]
    }

    fn win(id: u64, r: Rect) -> WindowInfo {
        WindowInfo {
            id,
            rect: r,
            normal: r,
            state: ShowState::Normal,
        }
    }

    /// The helper in the same process: a link that hands the set to the server directly.
    struct Direct(Arc<HiddenServer>);

    impl HiddenLink for Direct {
        fn call(&mut self, request: &HiddenRequest) -> io::Result<HiddenReply> {
            Ok(self.0.handle(request.clone()))
        }
    }

    /// A helper that never answers.
    struct Hung(mpsc::Receiver<()>);

    impl HiddenLink for Hung {
        fn call(&mut self, _: &HiddenRequest) -> io::Result<HiddenReply> {
            let _ = self.0.recv();
            Err(io::Error::from(io::ErrorKind::BrokenPipe))
        }
    }

    #[derive(Clone, Copy, PartialEq)]
    enum Mode {
        Down,
        Up,
        Hung,
    }

    struct Connector {
        server: Arc<HiddenServer>,
        mode: Arc<Mutex<Mode>>,
        tries: Arc<Mutex<u32>>,
        hold: Vec<mpsc::Sender<()>>,
    }

    impl HiddenConnector for Connector {
        fn connect(&mut self) -> Result<Box<dyn HiddenLink>, String> {
            *self.tries.lock().unwrap() += 1;
            match *self.mode.lock().unwrap() {
                Mode::Up => Ok(Box::new(Direct(self.server.clone()))),
                Mode::Down => Err("the pipe does not exist".into()),
                Mode::Hung => {
                    let (tx, rx) = mpsc::channel();
                    self.hold.push(tx);
                    Ok(Box::new(Hung(rx)))
                }
            }
        }
    }

    /// The desk: one desktop, the agent's rescue over its own (denied) rights, the helper's
    /// over SYSTEM's, and the pipe between them.
    struct Desk {
        desktop: Arc<FakeWindowMover>,
        agent: WindowRescue,
        helper: Arc<HelperRescue>,
        sink: HelperHidden,
        mode: Arc<Mutex<Mode>>,
        tries: Arc<Mutex<u32>>,
    }

    fn desk(windows: Vec<WindowInfo>, mode: Mode) -> Desk {
        let desktop = Arc::new(FakeWindowMover::new(screens(), windows));
        let helper = Arc::new(HelperRescue::new(Arc::new(FakeElevatedMover::new(
            desktop.clone(),
            true,
        ))));
        let server = {
            let helper = helper.clone();
            Arc::new(HiddenServer::new(Box::new(move |keys| {
                // The helper's thread: the set, then a turn.
                let now = Instant::now();
                helper.set_hidden(keys, now);
                helper.turn(now);
            })))
        };
        let mode = Arc::new(Mutex::new(mode));
        let tries = Arc::new(Mutex::new(0));
        let sink = HelperHidden::with_timeout(
            Box::new(Connector {
                server,
                mode: mode.clone(),
                tries: tries.clone(),
                hold: Vec::new(),
            }),
            Duration::from_millis(200),
        );
        Desk {
            agent: WindowRescue::new(desktop.clone()),
            desktop,
            helper,
            sink,
            mode,
            tries,
        }
    }

    /// One agent turn as `DisplayGuard::rescue_windows` does it.
    fn agent_turn(d: &Desk, hidden: &BTreeSet<DisplayKey>, now: Instant) {
        let delegated = d.sink.set_hidden(hidden, now);
        d.agent.reconcile_with(hidden, now, !delegated);
    }

    #[test]
    fn an_elevated_window_is_rescued_by_the_helper_from_the_hidden_set_alone() {
        // Task Manager on the 34" that shows the Mac; the agent may not move it.
        let d = desk(vec![win(1, Rect::new(1000, 100, 800, 600))], Mode::Up);
        d.desktop.deny(1);
        let t = Instant::now();
        agent_turn(&d, &BTreeSet::from([HIDDEN]), t);
        let now = d.desktop.window(1).unwrap();
        assert!(
            now.rect.right() <= 0.0,
            "still on the hidden screen: {now:?}"
        );
        // The 34" shows the PC again: the empty set brings it back.
        agent_turn(&d, &BTreeSet::new(), t + Duration::from_secs(1));
        assert_eq!(d.desktop.window(1).unwrap().rect.x, 1000);
    }

    #[test]
    fn with_the_helper_up_each_window_has_one_owner() {
        // The agent rescued window 1 before the helper was there.
        let d = desk(vec![win(1, Rect::new(1000, 100, 800, 600))], Mode::Down);
        let t = Instant::now();
        agent_turn(&d, &BTreeSet::from([HIDDEN]), t);
        assert!(d.desktop.window(1).unwrap().rect.right() <= 0.0);
        assert_eq!(d.desktop.calls().len(), 1);
        // The helper comes up and a new window appears on the hidden screen.
        *d.mode.lock().unwrap() = Mode::Up;
        d.desktop.add(win(2, Rect::new(2000, 100, 800, 600)));
        agent_turn(&d, &BTreeSet::from([HIDDEN]), t + RETRY);
        assert!(d.desktop.window(2).unwrap().rect.right() <= 0.0);
        // Window 1 was not touched again; window 2 was moved once.
        assert_eq!(d.desktop.calls().len(), 2);
        // Back: each one takes back its own, once.
        agent_turn(&d, &BTreeSet::new(), t + RETRY * 2);
        assert_eq!(d.desktop.window(1).unwrap().rect.x, 1000);
        assert_eq!(d.desktop.window(2).unwrap().rect.x, 2000);
        assert_eq!(d.desktop.calls().len(), 4);
    }

    #[test]
    fn a_set_the_agent_stops_sending_expires() {
        let d = desk(vec![win(1, Rect::new(1000, 100, 800, 600))], Mode::Up);
        let t = Instant::now();
        d.helper.set_hidden(BTreeSet::from([HIDDEN]), t);
        d.helper.turn(t);
        assert!(d.desktop.window(1).unwrap().rect.right() <= 0.0);
        assert_eq!(d.helper.hidden(t + HIDDEN_TTL), BTreeSet::new());
        // The agent died: its windows come back.
        d.helper.turn(t + HIDDEN_TTL);
        assert_eq!(d.desktop.window(1).unwrap().rect.x, 1000);
    }

    #[test]
    fn without_the_helper_the_agent_sweeps_and_retries_every_few_seconds() {
        let d = desk(vec![win(1, Rect::new(1000, 100, 800, 600))], Mode::Down);
        let t = Instant::now();
        assert!(!d.sink.set_hidden(&BTreeSet::from([HIDDEN]), t));
        assert!(!d.sink.set_hidden(&BTreeSet::from([HIDDEN]), t + RETRY / 2));
        assert_eq!(*d.tries.lock().unwrap(), 1, "not every turn");
        agent_turn(&d, &BTreeSet::from([HIDDEN]), t + RETRY / 2);
        assert!(d.desktop.window(1).unwrap().rect.right() <= 0.0);
    }

    #[test]
    fn the_same_set_is_not_sent_again_right_away() {
        let d = desk(vec![], Mode::Up);
        let t = Instant::now();
        let keys = BTreeSet::from([HIDDEN]);
        assert!(d.sink.set_hidden(&keys, t));
        assert!(d.sink.set_hidden(&keys, t + Duration::from_millis(300)));
        assert_eq!(*d.tries.lock().unwrap(), 1);
        assert!(
            d.sink
                .set_hidden(&BTreeSet::new(), t + Duration::from_millis(400))
        );
        assert!(
            d.sink
                .set_hidden(&BTreeSet::new(), t + Duration::from_millis(400) + RESEND)
        );
        assert_eq!(*d.tries.lock().unwrap(), 3);
    }

    #[test]
    fn a_hung_helper_costs_a_timeout_and_never_piles_up_calls() {
        let d = desk(vec![], Mode::Hung);
        let t = Instant::now();
        let started = Instant::now();
        assert!(!d.sink.set_hidden(&BTreeSet::from([HIDDEN]), t));
        assert!(started.elapsed() < Duration::from_secs(2));
        assert!(!d.sink.set_hidden(&BTreeSet::from([HIDDEN]), t + RETRY));
        assert_eq!(*d.tries.lock().unwrap(), 1, "the hung call still waits");
    }

    #[test]
    fn the_server_takes_sets_only_after_the_hello_and_refuses_huge_ones() {
        let got = Arc::new(Mutex::new(Vec::new()));
        let server = {
            let got = got.clone();
            HiddenServer::new(Box::new(move |k| got.lock().unwrap().push(k)))
        };
        let set = HiddenRequest::SetHidden(vec![HIDDEN.into()]);
        let mut input = Vec::new();
        for r in [
            set.clone(),
            HiddenRequest::Hello { protocol: 99 },
            HiddenRequest::Hello {
                protocol: RESCUE_PROTOCOL,
            },
            set,
            HiddenRequest::SetHidden(vec![HIDDEN.into(); MAX_KEYS + 1]),
        ] {
            write_frame(&mut input, &r).unwrap();
        }
        let mut stream = Duplex {
            input: io::Cursor::new(input),
            output: Vec::new(),
        };
        server.serve(&mut stream).unwrap();
        let mut out = stream.output.as_slice();
        let mut replies = Vec::new();
        while let Some(r) = read_frame::<HiddenReply>(&mut out).unwrap() {
            replies.push(r);
        }
        assert!(matches!(replies[0], HiddenReply::Failed(_)));
        assert_eq!(
            replies[1],
            HiddenReply::Version {
                protocol: RESCUE_PROTOCOL
            }
        );
        assert_eq!(replies[2], HiddenReply::Ok);
        assert_eq!(replies[3], HiddenReply::Ok);
        assert!(matches!(replies[4], HiddenReply::Failed(_)));
        assert_eq!(*got.lock().unwrap(), vec![BTreeSet::from([HIDDEN])]);
    }

    struct Duplex {
        input: io::Cursor<Vec<u8>>,
        output: Vec<u8>,
    }

    impl Read for Duplex {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            self.input.read(buf)
        }
    }

    impl Write for Duplex {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.output.write(buf)
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn the_watchdog_only_cuts_the_client_it_saw_overdue() {
        let clock = ClientClock::default();
        let t = Instant::now();
        assert_eq!(clock.overdue(t), None, "waiting for a client is never cut");
        let first = clock.start(t);
        assert_eq!(clock.overdue(t + CLIENT_LIMIT / 2), None);
        let late = clock.overdue(t + CLIENT_LIMIT).unwrap();
        assert_eq!(late, first);
        // The client ended and another one started before the cancel.
        clock.end();
        let second = clock.start(t + CLIENT_LIMIT);
        let mut cancelled = false;
        assert!(!clock.cancel_if(late, || cancelled = true));
        assert!(!cancelled);
        assert!(clock.cancel_if(second, || cancelled = true));
        assert!(cancelled);
        clock.end();
        assert!(!clock.cancel_if(second, || {}), "nothing being served");
    }

    #[test]
    fn activity_moves_the_deadline_of_the_same_client() {
        let clock = ClientClock::default();
        let t = Instant::now();
        clock.touch(t);
        assert_eq!(
            clock.overdue_after(t + CLIENT_LIMIT * 10, CLIENT_LIMIT),
            None
        );
        let id = clock.start(t);
        clock.touch(t + CLIENT_LIMIT);
        assert_eq!(clock.overdue_after(t + CLIENT_LIMIT, CLIENT_LIMIT), None);
        assert_eq!(
            clock.overdue_after(t + CLIENT_LIMIT * 2, CLIENT_LIMIT),
            Some(id)
        );
    }

    #[test]
    fn the_pipe_is_per_session_and_open_to_the_user_at_medium_integrity() {
        assert_eq!(hidden_pipe_name(1), r"\\.\pipe\tandem-secure-hidden-1");
        let sddl = hidden_pipe_sddl("S-1-5-21-1-2-3-1001");
        assert_eq!(
            sddl,
            "D:P(A;;GA;;;SY)(A;;GRGW;;;S-1-5-21-1-2-3-1001)S:(ML;;NW;;;ME)"
        );
        assert!(!sddl.contains(";BA)"), "not for administrators as such");
    }
}
