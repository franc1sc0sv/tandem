//! Window placement by the helper (T-370): the rescue of T-360 cannot move the windows of an
//! elevated process (Task Manager, UIPI), and it left them on a screen nobody sees. The helper
//! runs as SYSTEM with UIAccess in the user's session, so a thread of it on the `Default`
//! desktop may place any of them.
//!
//! It is its own pipe (`\\.\pipe\tandem-secure-windows-<session>`, the same DACL and checks as
//! the input pipe), with its own hello: an agent newer than the installed service simply does
//! not find it and keeps rescuing what it can by itself. The helper only places a window that
//! its own listing of the `Default` desktop has (a user's top-level window): the windows of the
//! secure desktop (UAC, lock screen) are never on it, and neither is anything that is not a
//! normal application window.

use std::fmt;
use std::io::{self, Read, Write};
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use tandem_input::geometry::Rect;
use tandem_input::rescue::{
    MoveError, Placement, RescueScreen, ShowState, WindowId, WindowInfo, WindowMover,
};

use super::protocol::{read_frame, write_frame};

pub const PLACEMENT_PROTOCOL: u32 = 1;

/// How long the agent waits before trying the pipe again when the helper is not there.
pub const RETRY: Duration = Duration::from_secs(2);

/// The helper's placement pipe in session `session`.
pub fn placement_pipe_name(session: u32) -> String {
    format!(r"\\.\pipe\tandem-secure-windows-{session}")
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
    Place {
        id: WindowId,
        normal: Rect,
        state: WireState,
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
            PlaceRequest::Place { id, normal, state } => {
                // Only a user window of this desktop: never one of the secure desktop, the
                // shell or a tool window, whatever id the agent sends.
                match self.mover.windows() {
                    Ok(list) if list.iter().any(|w| w.id == id) => {}
                    Ok(_) => return PlaceReply::Denied,
                    Err(e) => return PlaceReply::Failed(e),
                }
                let to = Placement {
                    normal,
                    state: state.into(),
                };
                PlaceReply::from_result(self.mover.place(id, to))
            }
        }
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

struct Client {
    connector: Box<dyn PlacementConnector>,
    link: Option<Box<dyn PlacementLink>>,
    next_try: Option<Instant>,
    epoch: u64,
}

impl Client {
    fn ensure(&mut self, now: Instant) {
        if self.link.is_some() || self.next_try.is_some_and(|t| now < t) {
            return;
        }
        let greeted = self.connector.connect().and_then(|mut link| {
            match link.call(&PlaceRequest::Hello {
                protocol: PLACEMENT_PROTOCOL,
            }) {
                Ok(PlaceReply::Ok) => Ok(link),
                Ok(PlaceReply::Version { protocol }) => {
                    Err(format!("the helper speaks placement protocol {protocol}"))
                }
                Ok(other) => Err(format!("unexpected hello reply: {other:?}")),
                Err(e) => Err(e.to_string()),
            }
        });
        match greeted {
            Ok(link) => {
                tracing::info!("window rescue: the helper places the elevated windows");
                self.link = Some(link);
                self.next_try = None;
                self.epoch = self.epoch.wrapping_add(1);
            }
            Err(e) => {
                if self.next_try.is_none() {
                    tracing::info!("window rescue without the helper (elevated windows stay): {e}");
                }
                self.next_try = Some(now + RETRY);
            }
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
        HelperWindowMover {
            client: Mutex::new(Client {
                connector,
                link: None,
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
        let Some(link) = c.link.as_mut() else {
            return Err(MoveError::Other("the helper is not reachable".into()));
        };
        let request = PlaceRequest::Place {
            id,
            normal: to.normal,
            state: to.state.into(),
        };
        match link.call(&request) {
            Ok(reply) => reply.into_result(),
            Err(e) => {
                // A helper that went away: the next turn tries the pipe again.
                c.link = None;
                Err(MoveError::Other(format!("the helper's pipe broke: {e}")))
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
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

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

    struct Connector {
        server: Arc<PlacementServer<FakeElevatedMover>>,
        up: Arc<AtomicBool>,
        tries: Arc<Mutex<u32>>,
    }

    impl PlacementConnector for Connector {
        fn connect(&mut self) -> Result<Box<dyn PlacementLink>, String> {
            *self.tries.lock().unwrap() += 1;
            if self.up.load(Ordering::SeqCst) {
                Ok(Box::new(Direct(self.server.clone())))
            } else {
                Err("the pipe does not exist".into())
            }
        }
    }

    struct Setup {
        /// What the agent's EnumWindows sees (the `Default` desktop).
        desk: Arc<FakeWindowMover>,
        up: Arc<AtomicBool>,
        tries: Arc<Mutex<u32>>,
        helper: Arc<HelperWindowMover>,
    }

    fn setup(windows: Vec<WindowInfo>, up: bool) -> Setup {
        let desk = Arc::new(FakeWindowMover::new(screens(), windows));
        let server = Arc::new(PlacementServer::new(FakeElevatedMover::new(
            desk.clone(),
            true,
        )));
        let up = Arc::new(AtomicBool::new(up));
        let tries = Arc::new(Mutex::new(0));
        let helper = Arc::new(HelperWindowMover::new(Box::new(Connector {
            server,
            up: up.clone(),
            tries: tries.clone(),
        })));
        Setup {
            desk,
            up,
            tries,
            helper,
        }
    }

    #[test]
    fn an_elevated_window_is_rescued_through_the_helper() {
        // Task Manager on the 34" that shows the Mac: the agent's own call is refused.
        let s = setup(vec![win(1, Rect::new(1000, 100, 800, 600))], true);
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
        let s = setup(vec![win(1, Rect::new(1000, 100, 800, 600))], true);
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

    #[test]
    fn without_the_helper_it_retries_every_few_seconds_and_a_new_epoch_marks_it_up() {
        let s = setup(vec![], false);
        let t = Instant::now();
        let e0 = s.helper.epoch_at(t);
        assert_eq!(s.helper.epoch_at(t + Duration::from_millis(500)), e0);
        assert_eq!(*s.tries.lock().unwrap(), 1, "not every turn");
        s.up.store(true, Ordering::SeqCst);
        assert_ne!(s.helper.epoch_at(t + RETRY), e0);
        assert_eq!(*s.tries.lock().unwrap(), 2);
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
            normal: Rect::new(-2000, 100, 800, 600),
            state: WireState::Normal,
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
    fn the_pipe_name_is_per_session() {
        assert_eq!(placement_pipe_name(2), r"\\.\pipe\tandem-secure-windows-2");
    }
}
