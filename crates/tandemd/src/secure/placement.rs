//! Window placement by the helper (T-370): the rescue of T-360 cannot move the windows of an
//! elevated process (Task Manager, UIPI), and it left them on a screen nobody sees. The helper
//! runs as SYSTEM with UIAccess in the user's session, so a thread of it on the `Default`
//! desktop may place any of them.
//!
//! It is its own pipe (`\\.\pipe\tandem-secure-windows-<session>`, the same DACL and checks as
//! the input pipe), with its own hello: an agent newer than the installed service simply does
//! not find it and keeps rescuing what it can by itself.
//!
//! What a client may ask is deliberately small, because the helper acts with SYSTEM's rights:
//! "take this window to the screen this point area is on". The helper itself decides the
//! rectangle (the window's own restore rectangle taken to that screen's work area with
//! [`fit`], as the rescue does) and keeps the window's state; it never resizes a window beyond
//! its own size, never minimizes or maximizes it, and only touches a window that its own
//! listing of the `Default` desktop has (a user's top-level window): the windows of the secure
//! desktop (UAC, lock screen) are never on it. A client is served for at most
//! [`CLIENT_LIMIT`] and only if it is `tandemd.exe` in the same session.

use std::fmt;
use std::io::{self, Read, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError, mpsc};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use tandem_input::geometry::Rect;
use tandem_input::rescue::{
    MoveError, Placement, RescueScreen, ShowState, WindowId, WindowInfo, WindowMover, fit, home_of,
};

use super::protocol::{read_frame, write_frame};

pub const PLACEMENT_PROTOCOL: u32 = 2;

/// How long the agent waits before trying the pipe again when the helper is not there.
pub const RETRY: Duration = Duration::from_secs(2);
/// The longest the agent waits for the helper (connect, hello and one placement).
pub const CALL_TIMEOUT: Duration = Duration::from_secs(2);
/// The longest the helper serves one client: the agent connects for each placement, so a
/// client that stays longer is cut and cannot keep the pipe from the agent.
pub const CLIENT_LIMIT: Duration = Duration::from_secs(3);

/// The helper's placement pipe in session `session`.
pub fn placement_pipe_name(session: u32) -> String {
    format!(r"\\.\pipe\tandem-secure-windows-{session}")
}

/// The pipe's client is Tandem's agent: its image is `tandemd.exe` (the DACL already limits it
/// to elevated administrators; this keeps other admin tools from using the helper).
pub fn client_is_agent(image: &str) -> bool {
    image
        .rsplit(['\\', '/'])
        .next()
        .is_some_and(|exe| exe.eq_ignore_ascii_case("tandemd.exe"))
}

/// A client served since `since` is past its time at `now`.
pub fn client_overdue(since: Instant, now: Instant) -> bool {
    now.saturating_duration_since(since) >= CLIENT_LIMIT
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum WireState {
    Normal,
    Maximized,
    Minimized,
}

impl From<ShowState> for WireState {
    fn from(s: ShowState) -> Self {
        match s {
            ShowState::Normal => WireState::Normal,
            ShowState::Maximized => WireState::Maximized,
            ShowState::Minimized => WireState::Minimized,
        }
    }
}

impl From<WireState> for ShowState {
    fn from(s: WireState) -> Self {
        match s {
            WireState::Normal => ShowState::Normal,
            WireState::Maximized => ShowState::Maximized,
            WireState::Minimized => ShowState::Minimized,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum PlaceRequest {
    Hello {
        protocol: u32,
    },
    /// Take window `id` to the screen `toward` is on (its center, else most of it). Only the
    /// screen counts: the helper computes the rectangle.
    Place {
        id: WindowId,
        toward: Rect,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum PlaceReply {
    Ok,
    Placed {
        id: WindowId,
        rect: Rect,
        normal: Rect,
        state: WireState,
    },
    Denied,
    Gone,
    Busy,
    Failed(String),
    Version {
        protocol: u32,
    },
}

impl PlaceReply {
    fn from_result(r: Result<WindowInfo, MoveError>) -> Self {
        match r {
            Ok(w) => PlaceReply::Placed {
                id: w.id,
                rect: w.rect,
                normal: w.normal,
                state: w.state.into(),
            },
            Err(MoveError::Denied) => PlaceReply::Denied,
            Err(MoveError::Gone) => PlaceReply::Gone,
            Err(MoveError::Busy) => PlaceReply::Busy,
            Err(MoveError::Other(e)) => PlaceReply::Failed(e),
        }
    }

    fn into_result(self) -> Result<WindowInfo, MoveError> {
        match self {
            PlaceReply::Placed {
                id,
                rect,
                normal,
                state,
            } => Ok(WindowInfo {
                id,
                rect,
                normal,
                state: state.into(),
            }),
            PlaceReply::Denied => Err(MoveError::Denied),
            PlaceReply::Gone => Err(MoveError::Gone),
            PlaceReply::Busy => Err(MoveError::Busy),
            PlaceReply::Failed(e) => Err(MoveError::Other(e)),
            PlaceReply::Ok | PlaceReply::Version { .. } => {
                Err(MoveError::Other("unexpected reply from the helper".into()))
            }
        }
    }
}

/// The helper's side: places the windows of the desktop its thread is on (`Default`).
pub struct PlacementServer<M: WindowMover> {
    mover: M,
}

impl<M: WindowMover> PlacementServer<M> {
    pub fn new(mover: M) -> Self {
        PlacementServer { mover }
    }

    pub fn handle(&self, request: PlaceRequest) -> PlaceReply {
        match request {
            PlaceRequest::Hello { protocol } if protocol == PLACEMENT_PROTOCOL => PlaceReply::Ok,
            PlaceRequest::Hello { .. } => PlaceReply::Version {
                protocol: PLACEMENT_PROTOCOL,
            },
            PlaceRequest::Place { id, toward } => match self.placement(id, toward) {
                Ok(to) => PlaceReply::from_result(self.mover.place(id, to)),
                Err(reply) => reply,
            },
        }
    }

    /// Where window `id` goes, decided here from the helper's own listing and screens.
    fn placement(&self, id: WindowId, toward: Rect) -> Result<Placement, PlaceReply> {
        if toward.width == 0 || toward.height == 0 {
            return Err(PlaceReply::Denied);
        }
        // Only a user window of this desktop: never one of the secure desktop, the shell or a
        // tool window, whatever id the agent sends.
        let w = match self.mover.windows() {
            Ok(list) => list
                .into_iter()
                .find(|w| w.id == id)
                .ok_or(PlaceReply::Denied)?,
            Err(e) => return Err(PlaceReply::Failed(e)),
        };
        let screens: Vec<RescueScreen> = self.mover.screens().map_err(PlaceReply::Failed)?;
        let to = home_of(&toward, &screens).ok_or(PlaceReply::Denied)?;
        let basis = if w.state == ShowState::Minimized {
            w.normal
        } else {
            w.rect
        };
        let from = home_of(&basis, &screens).map_or(screens[to].rect, |i| screens[i].rect);
        Ok(Placement {
            normal: fit(w.normal, from, screens[to].work),
            state: w.state,
        })
    }

    /// Serves one client until it closes; nothing is placed before the hello.
    pub fn serve(&self, stream: &mut (impl Read + Write)) -> io::Result<()> {
        let mut greeted = false;
        while let Some(request) = read_frame::<PlaceRequest>(stream)? {
            let is_hello = matches!(request, PlaceRequest::Hello { .. });
            let reply = if greeted || is_hello {
                self.handle(request)
            } else {
                PlaceReply::Failed("the first request must be the hello".into())
            };
            greeted |= is_hello && reply == PlaceReply::Ok;
            write_frame(stream, &reply)?;
        }
        Ok(())
    }
}

/// One open connection to the placement pipe.
pub trait PlacementLink: Send {
    fn call(&mut self, request: &PlaceRequest) -> io::Result<PlaceReply>;
}

/// Frames over a byte stream (the pipe).
pub struct FramedPlacement<S: Read + Write + Send>(pub S);

impl<S: Read + Write + Send> PlacementLink for FramedPlacement<S> {
    fn call(&mut self, request: &PlaceRequest) -> io::Result<PlaceReply> {
        write_frame(&mut self.0, request)?;
        read_frame(&mut self.0)?.ok_or_else(|| io::Error::from(io::ErrorKind::UnexpectedEof))
    }
}

/// Opens the placement pipe of this session (checking its server is LocalSystem).
pub trait PlacementConnector: Send {
    fn connect(&mut self) -> Result<Box<dyn PlacementLink>, String>;
}

type SharedConnector = Arc<Mutex<Box<dyn PlacementConnector>>>;

/// Connects, says hello and sends `requests`; their replies, in order.
fn exchange(
    connector: &SharedConnector,
    requests: &[PlaceRequest],
) -> Result<Vec<PlaceReply>, String> {
    let mut link = connector
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .connect()?;
    match link.call(&PlaceRequest::Hello {
        protocol: PLACEMENT_PROTOCOL,
    }) {
        Ok(PlaceReply::Ok) => {}
        Ok(PlaceReply::Version { protocol }) => {
            return Err(format!("the helper speaks placement protocol {protocol}"));
        }
        Ok(other) => return Err(format!("unexpected hello reply: {other:?}")),
        Err(e) => return Err(e.to_string()),
    }
    requests
        .iter()
        .map(|r| link.call(r).map_err(|e| e.to_string()))
        .collect()
}

struct Client {
    connector: SharedConnector,
    /// A call is waiting for the helper: no second one piles up behind a hung helper.
    in_flight: Arc<AtomicBool>,
    timeout: Duration,
    up: bool,
    next_try: Option<Instant>,
    epoch: u64,
}

impl Client {
    /// [`exchange`] on its own thread: a helper that does not answer costs at most `timeout`.
    fn call(&self, requests: Vec<PlaceRequest>) -> Result<Vec<PlaceReply>, String> {
        if self.in_flight.swap(true, Ordering::SeqCst) {
            return Err("a previous call to the helper is still waiting".into());
        }
        let (tx, rx) = mpsc::channel();
        let connector = self.connector.clone();
        let flight = self.in_flight.clone();
        let spawned = std::thread::Builder::new()
            .name("tandem-placement-call".into())
            .spawn(move || {
                let r = exchange(&connector, &requests);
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

    fn down(&mut self, now: Instant, why: &str) {
        if self.up || self.next_try.is_none() {
            tracing::info!("window rescue without the helper (elevated windows stay): {why}");
        }
        self.up = false;
        self.next_try = Some(now + RETRY);
    }

    fn ensure(&mut self, now: Instant) {
        if self.up || self.next_try.is_some_and(|t| now < t) {
            return;
        }
        match self.call(Vec::new()) {
            Ok(_) => {
                tracing::info!("window rescue: the helper places the elevated windows");
                self.up = true;
                self.next_try = None;
                self.epoch = self.epoch.wrapping_add(1);
            }
            Err(e) => self.down(now, &e),
        }
    }
}

/// The agent's side: a [`WindowMover`] that asks the helper. It only places; the listing and
/// the screens come from the agent's own mover ([`tandem_input::rescue::EscalatingMover`]).
pub struct HelperWindowMover {
    client: Mutex<Client>,
}

impl fmt::Debug for HelperWindowMover {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("HelperWindowMover")
    }
}

impl HelperWindowMover {
    pub fn new(connector: Box<dyn PlacementConnector>) -> Self {
        Self::with_timeout(connector, CALL_TIMEOUT)
    }

    pub fn with_timeout(connector: Box<dyn PlacementConnector>, timeout: Duration) -> Self {
        HelperWindowMover {
            client: Mutex::new(Client {
                connector: Arc::new(Mutex::new(connector)),
                in_flight: Arc::new(AtomicBool::new(false)),
                timeout,
                up: false,
                next_try: None,
                epoch: 0,
            }),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Client> {
        self.client.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The epoch as of `now` (tries the pipe if it is time); for the tests.
    pub fn epoch_at(&self, now: Instant) -> u64 {
        let mut c = self.lock();
        c.ensure(now);
        c.epoch
    }

    pub fn place_at(
        &self,
        id: WindowId,
        to: Placement,
        now: Instant,
    ) -> Result<WindowInfo, MoveError> {
        let mut c = self.lock();
        c.ensure(now);
        if !c.up {
            return Err(MoveError::Other("the helper is not reachable".into()));
        }
        match c.call(vec![PlaceRequest::Place {
            id,
            toward: to.normal,
        }]) {
            Ok(replies) => replies.into_iter().next().map_or(
                Err(MoveError::Other("no reply".into())),
                PlaceReply::into_result,
            ),
            Err(e) => {
                c.down(now, &e);
                Err(MoveError::Other(format!("the helper: {e}")))
            }
        }
    }
}

impl WindowMover for HelperWindowMover {
    fn screens(&self) -> Result<Vec<RescueScreen>, String> {
        Err("the helper only places windows".into())
    }

    fn windows(&self) -> Result<Vec<WindowInfo>, String> {
        Err("the helper only places windows".into())
    }

    fn place(&self, id: WindowId, to: Placement) -> Result<WindowInfo, MoveError> {
        self.place_at(id, to, Instant::now())
    }

    fn epoch(&self) -> u64 {
        self.epoch_at(Instant::now())
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use tandem_core::DisplayKey;
    use tandem_input::rescue::{EscalatingMover, FakeElevatedMover, FakeWindowMover, WindowRescue};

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

    /// The helper in the same process: a link that calls the server directly.
    struct Direct(Arc<PlacementServer<FakeElevatedMover>>);

    impl PlacementLink for Direct {
        fn call(&mut self, request: &PlaceRequest) -> io::Result<PlaceReply> {
            Ok(self.0.handle(request.clone()))
        }
    }

    /// A helper that never answers.
    struct Hung(mpsc::Receiver<()>);

    impl PlacementLink for Hung {
        fn call(&mut self, _: &PlaceRequest) -> io::Result<PlaceReply> {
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
        server: Arc<PlacementServer<FakeElevatedMover>>,
        mode: Arc<Mutex<Mode>>,
        tries: Arc<Mutex<u32>>,
        /// Keeps the hung links blocked until the test ends.
        hold: Vec<mpsc::Sender<()>>,
    }

    impl PlacementConnector for Connector {
        fn connect(&mut self) -> Result<Box<dyn PlacementLink>, String> {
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

    struct Setup {
        /// What the agent's EnumWindows sees (the `Default` desktop).
        desk: Arc<FakeWindowMover>,
        server: Arc<PlacementServer<FakeElevatedMover>>,
        mode: Arc<Mutex<Mode>>,
        tries: Arc<Mutex<u32>>,
        helper: Arc<HelperWindowMover>,
    }

    fn setup(windows: Vec<WindowInfo>, mode: Mode) -> Setup {
        let desk = Arc::new(FakeWindowMover::new(screens(), windows));
        let server = Arc::new(PlacementServer::new(FakeElevatedMover::new(
            desk.clone(),
            true,
        )));
        let mode = Arc::new(Mutex::new(mode));
        let tries = Arc::new(Mutex::new(0));
        let helper = Arc::new(HelperWindowMover::with_timeout(
            Box::new(Connector {
                server: server.clone(),
                mode: mode.clone(),
                tries: tries.clone(),
                hold: Vec::new(),
            }),
            Duration::from_millis(200),
        ));
        Setup {
            desk,
            server,
            mode,
            tries,
            helper,
        }
    }

    #[test]
    fn an_elevated_window_is_rescued_through_the_helper() {
        // Task Manager on the 34" that shows the Mac: the agent's own call is refused.
        let s = setup(vec![win(1, Rect::new(1000, 100, 800, 600))], Mode::Up);
        s.desk.deny(1);
        let rescue = WindowRescue::new(Arc::new(EscalatingMover::new(
            s.desk.clone(),
            s.helper.clone(),
        )));
        rescue.reconcile(&BTreeSet::from([HIDDEN]));
        let now = s.desk.window(1).unwrap();
        assert!(
            now.rect.right() <= 0.0,
            "still on the hidden screen: {now:?}"
        );
        // And back when the 34" shows the PC again.
        rescue.reconcile(&BTreeSet::new());
        assert_eq!(s.desk.window(1).unwrap().rect.x, 1000);
    }

    #[test]
    fn a_secure_desktop_window_is_never_touched() {
        // The UAC prompt (consent.exe on Winlogon) is not on the helper's `Default` listing.
        let s = setup(vec![win(1, Rect::new(1000, 100, 800, 600))], Mode::Up);
        let t = Instant::now();
        let to = Placement {
            normal: Rect::new(-2000, 0, 800, 600),
            state: ShowState::Normal,
        };
        assert_eq!(s.helper.place_at(99, to, t), Err(MoveError::Denied));
        assert!(s.desk.calls().is_empty(), "nothing was placed");
        // A listed window is placed.
        assert!(s.helper.place_at(1, to, t).is_ok());
        assert_eq!(s.desk.calls().len(), 1);
    }

    fn place(s: &Setup, toward: Rect) -> PlaceReply {
        s.server.handle(PlaceRequest::Place { id: 1, toward })
    }

    #[test]
    fn the_helper_decides_the_rectangle_and_keeps_the_state() {
        let mut w = win(1, Rect::new(1000, 100, 800, 600));
        w.state = ShowState::Maximized;
        w.rect = Rect::new(0, 0, 3440, 1400);
        let s = setup(vec![w], Mode::Up);
        // A huge rectangle on the left screen: the window keeps its own size and state.
        let PlaceReply::Placed { normal, state, .. } =
            place(&s, Rect::new(-2560, -5000, 2560, 11_440))
        else {
            panic!("not placed");
        };
        assert_eq!((normal.width, normal.height), (800, 600));
        assert!(normal.x >= -2560 && normal.right() <= 0.0);
        assert_eq!(state, WireState::Maximized);
    }

    #[test]
    fn a_rectangle_off_every_screen_or_empty_is_refused() {
        let s = setup(vec![win(1, Rect::new(1000, 100, 800, 600))], Mode::Up);
        for toward in [
            Rect::new(-90_000, -90_000, 800, 600),
            Rect::new(10_000, 0, 800, 600),
            Rect::new(-1000, 100, 0, 600),
            Rect::new(-1000, 100, 800, 0),
        ] {
            assert_eq!(place(&s, toward), PlaceReply::Denied, "{toward:?}");
        }
        assert!(s.desk.calls().is_empty());
    }

    #[test]
    fn without_the_helper_it_retries_every_few_seconds_and_a_new_epoch_marks_it_up() {
        let s = setup(vec![], Mode::Down);
        let t = Instant::now();
        let e0 = s.helper.epoch_at(t);
        assert_eq!(s.helper.epoch_at(t + Duration::from_millis(500)), e0);
        assert_eq!(*s.tries.lock().unwrap(), 1, "not every turn");
        *s.mode.lock().unwrap() = Mode::Up;
        assert_ne!(s.helper.epoch_at(t + RETRY), e0);
        assert_eq!(*s.tries.lock().unwrap(), 2);
    }

    #[test]
    fn a_hung_helper_costs_a_timeout_and_never_piles_up_calls() {
        let s = setup(vec![win(1, Rect::new(1000, 100, 800, 600))], Mode::Up);
        let t = Instant::now();
        assert_eq!(s.helper.epoch_at(t), 1);
        *s.mode.lock().unwrap() = Mode::Hung;
        let to = Placement {
            normal: Rect::new(-2000, 0, 800, 600),
            state: ShowState::Normal,
        };
        let started = Instant::now();
        assert!(matches!(
            s.helper.place_at(1, to, t),
            Err(MoveError::Other(_))
        ));
        assert!(started.elapsed() < Duration::from_secs(2));
        // Down now: the next try waits for RETRY, and the hung call is not doubled.
        let tries = *s.tries.lock().unwrap();
        assert!(s.helper.place_at(1, to, t).is_err());
        assert_eq!(*s.tries.lock().unwrap(), tries);
        assert!(s.helper.place_at(1, to, t + RETRY).is_err());
        assert_eq!(*s.tries.lock().unwrap(), tries, "the hung call still waits");
    }

    /// A byte stream: what the client wrote, read by the server, and its replies.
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

    fn replies(requests: &[PlaceRequest], desk: &Arc<FakeWindowMover>) -> Vec<PlaceReply> {
        let mut input = Vec::new();
        for r in requests {
            write_frame(&mut input, r).unwrap();
        }
        let mut stream = Duplex {
            input: io::Cursor::new(input),
            output: Vec::new(),
        };
        PlacementServer::new(FakeElevatedMover::new(desk.clone(), true))
            .serve(&mut stream)
            .unwrap();
        let mut out = stream.output.as_slice();
        let mut got = Vec::new();
        while let Some(r) = read_frame::<PlaceReply>(&mut out).unwrap() {
            got.push(r);
        }
        got
    }

    #[test]
    fn nothing_is_placed_before_the_hello() {
        let desk = Arc::new(FakeWindowMover::new(
            screens(),
            vec![win(1, Rect::new(1000, 100, 800, 600))],
        ));
        let place = PlaceRequest::Place {
            id: 1,
            toward: Rect::new(-2000, 100, 800, 600),
        };
        let got = replies(
            &[
                place.clone(),
                PlaceRequest::Hello { protocol: 99 },
                PlaceRequest::Hello {
                    protocol: PLACEMENT_PROTOCOL,
                },
                place,
            ],
            &desk,
        );
        assert!(matches!(got[0], PlaceReply::Failed(_)));
        assert_eq!(
            got[1],
            PlaceReply::Version {
                protocol: PLACEMENT_PROTOCOL
            }
        );
        assert_eq!(got[2], PlaceReply::Ok);
        assert!(matches!(got[3], PlaceReply::Placed { id: 1, .. }));
        assert_eq!(desk.calls().len(), 1);
    }

    #[test]
    fn results_survive_the_reply() {
        let w = win(3, Rect::new(1, 2, 3, 4));
        for r in [
            Ok(w),
            Err(MoveError::Denied),
            Err(MoveError::Gone),
            Err(MoveError::Busy),
            Err(MoveError::Other("x".into())),
        ] {
            let mut buf = Vec::new();
            write_frame(&mut buf, &PlaceReply::from_result(r.clone())).unwrap();
            let back: PlaceReply = read_frame(&mut buf.as_slice()).unwrap().unwrap();
            assert_eq!(back.into_result(), r);
        }
    }

    #[test]
    fn only_the_agent_is_served_and_only_for_a_while() {
        assert!(client_is_agent(r"C:\Program Files\Tandem\tandemd.exe"));
        assert!(client_is_agent(r"C:\Program Files\Tandem\TANDEMD.EXE"));
        assert!(!client_is_agent(r"C:\Windows\System32\cmd.exe"));
        assert!(!client_is_agent(r"C:\x\tandemd.exe.evil"));
        let t = Instant::now();
        assert!(!client_overdue(
            t,
            t + CLIENT_LIMIT - Duration::from_millis(1)
        ));
        assert!(client_overdue(t, t + CLIENT_LIMIT));
    }

    #[test]
    fn the_pipe_name_is_per_session() {
        assert_eq!(placement_pipe_name(2), r"\\.\pipe\tandem-secure-windows-2");
    }
}
