//! T-366: the keyboard and mouse session survives link switches and short outages.
//!
//! Two agents in the same process (the PC with the keyboard, server; the Mac, client) joined
//! by two real QUIC links on loopback, "USB4" and "Wi-Fi", each behind a relay that can be
//! unplugged. The server follows the active link exactly as `tandemd` does
//! ([`tandemd::input::paths::follow_links`]); the client receives each input stream the other
//! side opens, like the agent's inbox.

use std::collections::BTreeSet;
use std::net::{Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

use bytes::Bytes;
use tandem_core::Machine;
use tandem_input::event::KeyState;
use tandem_input::geometry::{Arrangement, Layout, LayoutOptions, Point, Rect, Screen, Side};
use tandem_input::session::fake::{CaptureCall, FakeCapture, FakeInjector};
use tandem_input::session::{
    Captured, ClientDriver, ClientSession, Datagram, MotionDatagram, Path, Paths, ServerDriver,
    ServerSession, SessionConfig, SessionEnd,
};
use tandem_input::{Button, HidUsage, InputEvent};
use tandem_link::identity::{Identity, PublicKey};
use tandem_link::transport::{Connection, Endpoint, PeerTrust};
use tandem_proto::{Hello, Peer};
use tandemd::input::paths::follow_links;
use tokio::net::UdpSocket;
use tokio::sync::{mpsc, oneshot, watch};
use tokio::task::JoinHandle;

const LOOPBACK: SocketAddr = SocketAddr::new(std::net::IpAddr::V4(Ipv4Addr::LOCALHOST), 0);
const TIMEOUT: Duration = Duration::from_secs(10);

struct Only(PublicKey);

impl PeerTrust for Only {
    fn is_trusted(&self, key: &PublicKey) -> bool {
        *key == self.0
    }
}

/// The real grace (`HealthConfig::session_grace`, 13 s): the outage tests use the desk's times.
fn cfg() -> SessionConfig {
    SessionConfig {
        heartbeat_interval: Duration::from_millis(50),
        heartbeat_timeout: Duration::from_millis(400),
        resync_idle: Duration::from_millis(20),
        resync_every: 8,
        latency_every: Duration::from_millis(250),
        // The real one: the link manager's `dead_after` plus a redial.
        dead_after: SessionConfig::default().dead_after,
    }
}

fn mac_screens() -> Vec<Screen> {
    vec![Screen::new(
        "m32".into(),
        Rect::new(3440, 0, 1920, 1080),
        1.0,
    )]
}

fn layout() -> Layout {
    let pc = vec![Screen::new("m34".into(), Rect::new(0, 0, 3440, 1440), 1.0)];
    let arr = Arrangement {
        a: mac_screens(),
        b: pc,
        a_side: Side::Right,
        align: None,
        order: Vec::new(),
    };
    Layout::compute(&arr, LayoutOptions { corner_margin: 0.0 }).unwrap()
}

async fn within<F: Future>(f: F) -> F::Output {
    tokio::time::timeout(TIMEOUT, f)
        .await
        .expect("the test exceeded the maximum time")
}

/// UDP relay in front of the client: unplugging it drops every packet, with no notice.
struct Relay {
    addr: SocketAddr,
    plugged: Arc<AtomicBool>,
    task: JoinHandle<()>,
}

impl Relay {
    async fn new(target: SocketAddr) -> Self {
        let front = UdpSocket::bind(LOOPBACK).await.unwrap();
        let back = UdpSocket::bind(LOOPBACK).await.unwrap();
        back.connect(target).await.unwrap();
        let addr = front.local_addr().unwrap();
        let plugged = Arc::new(AtomicBool::new(true));
        let flag = plugged.clone();
        let task = tokio::spawn(async move {
            let mut peer = None;
            let (mut up, mut down) = (vec![0u8; 65536], vec![0u8; 65536]);
            loop {
                tokio::select! {
                    Ok((n, from)) = front.recv_from(&mut up) => {
                        peer = Some(from);
                        if flag.load(Ordering::SeqCst) {
                            let _ = back.send(&up[..n]).await;
                        }
                    }
                    Ok(n) = back.recv(&mut down) => {
                        if let (true, Some(p)) = (flag.load(Ordering::SeqCst), peer) {
                            let _ = front.send_to(&down[..n], p).await;
                        }
                    }
                }
            }
        });
        Self {
            addr,
            plugged,
            task,
        }
    }

    fn set(&self, plugged: bool) {
        self.plugged.store(plugged, Ordering::SeqCst);
    }
}

impl Drop for Relay {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// One physical link: a QUIC connection between both agents through its relay.
struct Link {
    _server_ep: Endpoint,
    _client_ep: Endpoint,
    relay: Relay,
    server: Connection,
    client: Connection,
}

async fn link() -> Link {
    let pc = Identity::from_seed([2; 32]);
    let mac = Identity::from_seed([1; 32]);
    let server_ep = Endpoint::bind(LOOPBACK, &pc, Arc::new(Only(mac.public_key()))).unwrap();
    let client_ep = Endpoint::bind(LOOPBACK, &mac, Arc::new(Only(pc.public_key()))).unwrap();
    let relay = Relay::new(client_ep.local_addr().unwrap()).await;
    let (s, c) =
        within(async { tokio::join!(server_ep.connect(relay.addr), client_ep.accept()) }).await;
    Link {
        _server_ep: server_ep,
        _client_ep: client_ep,
        relay,
        server: s.unwrap(),
        client: c.unwrap().unwrap(),
    }
}

/// The client's inbox, shareable so that a client that dies hard leaves the paths for the
/// process that replaces it (the agent's inbox outlives the driver, T-385).
#[derive(Clone)]
struct Shared(Arc<tokio::sync::Mutex<mpsc::UnboundedReceiver<Path>>>);

impl Paths for Shared {
    fn next_path(&mut self) -> impl Future<Output = Option<Path>> + Send {
        let rx = self.0.clone();
        async move { rx.lock().await.recv().await }
    }
}

/// A client driver (the Mac's agent) on the shared inbox: what it injects, its focus, how
/// to stop it and its task.
struct Client {
    injected: watch::Receiver<Vec<InputEvent>>,
    focus: watch::Receiver<Vec<bool>>,
    stop: oneshot::Sender<()>,
    task: JoinHandle<(ClientDriver<FakeInjector>, SessionEnd)>,
}

fn spawn_client(mut inbox: Shared) -> Client {
    let injector = FakeInjector::new();
    let injected = injector.events();
    let focus = injector.focus();
    let mut client = ClientDriver::new(ClientSession::new(mac_screens()), injector, cfg());
    let (stop, client_stopped) = oneshot::channel::<()>();
    let task = tokio::spawn(async move {
        let end = client
            .run_paths(None, &mut inbox, async {
                let _ = client_stopped.await;
            })
            .await;
        (client, end)
    });
    Client {
        injected,
        focus,
        stop,
        task,
    }
}

/// The active link the server's link manager announces: its name and its connection.
#[derive(Clone)]
struct Active(&'static str, Connection);

struct Desk {
    /// What the link manager says is active (`None`: the real manager drives it).
    active: Option<watch::Sender<Option<Active>>>,
    events: mpsc::UnboundedSender<Captured>,
    injected: watch::Receiver<Vec<InputEvent>>,
    focus: watch::Receiver<Vec<bool>>,
    grabs: watch::Receiver<Vec<CaptureCall>>,
    /// The server's session is up: what is captured from then on counts.
    up: watch::Receiver<bool>,
    /// The focus is on the other machine, as the server sees it.
    remote: watch::Receiver<bool>,
    inbox: Shared,
    /// Input streams the client accepted (one per path).
    accepted: Arc<AtomicUsize>,
    stop_server: oneshot::Sender<()>,
    stop_client: oneshot::Sender<()>,
    server: JoinHandle<(ServerDriver<FakeCapture>, SessionEnd)>,
    client: JoinHandle<(ClientDriver<FakeInjector>, SessionEnd)>,
    _tasks: Vec<JoinHandle<()>>,
}

/// Both agents, with `links` available and the first one active.
fn desk(links: &[(&'static str, &Link)]) -> Desk {
    let (active, active_rx) = watch::channel(Some(Active(links[0].0, links[0].1.server.clone())));
    // The client's inbox: every input stream any link brings.
    let (inbox_tx, inbox) = mpsc::unbounded_channel();
    let accepted = Arc::new(AtomicUsize::new(0));
    let mut tasks = Vec::new();
    for (_, l) in links {
        let (conn, tx, n) = (l.client.clone(), inbox_tx.clone(), accepted.clone());
        tasks.push(tokio::spawn(async move {
            let hello = Hello::new(Peer::Agent(Machine::A));
            while let Ok((stream, _)) = conn.accept_control(&hello).await {
                n.fetch_add(1, Ordering::SeqCst);
                let path = Path {
                    conn: conn.clone(),
                    stream,
                };
                if tx.send(path).is_err() {
                    return;
                }
            }
        }));
    }
    agents(Some(active), active_rx, inbox, accepted, tasks)
}

/// The two drivers: the server follows `active_rx` like `tandemd`; the client takes each
/// stream from `inbox`.
fn agents(
    active: Option<watch::Sender<Option<Active>>>,
    active_rx: watch::Receiver<Option<Active>>,
    inbox: mpsc::UnboundedReceiver<Path>,
    accepted: Arc<AtomicUsize>,
    mut tasks: Vec<JoinHandle<()>>,
) -> Desk {
    let (paths_tx, mut paths) = mpsc::unbounded_channel();
    let hello = Hello::new(Peer::Agent(Machine::B));
    let follower = tokio::spawn(follow_links(
        active_rx,
        |a: &Active, b: &Active| a.0 == b.0 && a.1.id() == b.1.id(),
        move |l: Active| {
            let hello = hello.clone();
            async move {
                l.1.open_control(&hello)
                    .await
                    .map(|(stream, _)| Path { conn: l.1, stream })
            }
        },
        paths_tx,
        Duration::from_millis(100),
        Duration::from_secs(1),
    ));
    tasks.push(follower);

    let capture = FakeCapture::new();
    let grabs = capture.calls();
    let (events, rx) = mpsc::unbounded_channel();
    let session = ServerSession::new(Machine::B, layout(), Point::new(3400.0, 720.0), 8);
    let mut server = ServerDriver::new(session, capture, rx, cfg());
    let up = server.active();
    let remote = server.remote();
    let (stop_server, stopped) = oneshot::channel::<()>();
    let server = tokio::spawn(async move {
        let end = server
            .run_paths(&mut paths, async {
                let _ = stopped.await;
            })
            .await;
        (server, end)
    });

    let inbox = Shared(Arc::new(tokio::sync::Mutex::new(inbox)));
    let Client {
        injected,
        focus,
        stop: stop_client,
        task: client,
    } = spawn_client(inbox.clone());
    Desk {
        inbox,
        remote,
        active,
        events,
        injected,
        focus,
        grabs,
        up,
        accepted,
        stop_server,
        stop_client,
        server,
        client,
        _tasks: tasks,
    }
}

impl Desk {
    fn send(&self, e: InputEvent) {
        self.events.send(Captured::now(e)).unwrap();
    }

    async fn injected_until(&mut self, f: impl Fn(&[InputEvent]) -> bool) {
        within(self.injected.wait_for(|ev| f(ev))).await.unwrap();
    }

    /// Switches the active link and waits for the client to get the new path.
    async fn switch(&mut self, name: &'static str, l: &Link) {
        let before = self.accepted.load(Ordering::SeqCst);
        if let Some(active) = &self.active {
            active.send_replace(Some(Active(name, l.server.clone())));
        }
        within(async {
            while self.accepted.load(Ordering::SeqCst) == before {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await;
        // The client reads the Attach and the replay.
        tokio::time::sleep(Duration::from_millis(100)).await;
    }

    /// Moves to the Mac, holds Ctrl+S and the left button. Returns where the cursor is.
    async fn cross_and_hold(&mut self) -> Point {
        within(self.up.wait_for(|a| *a)).await.unwrap();
        self.send(rel(60.0, 0.0));
        self.injected_until(|ev| last_position(ev).is_some()).await;
        self.send(key(0x16, KeyState::Pressed));
        self.send(button(KeyState::Pressed));
        self.injected_until(|ev| ev.contains(&button(KeyState::Pressed)))
            .await;
        // The exact position arrives once the mouse is still.
        tokio::time::sleep(Duration::from_millis(100)).await;
        last_position(&self.injected.borrow()).unwrap()
    }

    /// The Mac's agent dies and a new one starts: the old driver goes without a goodbye (a
    /// kill, not a quit), the new one is a process with no memory of the session.
    fn restart_client(&mut self) {
        self.client.abort();
        let Client {
            injected,
            focus,
            stop,
            task,
        } = spawn_client(self.inbox.clone());
        self.injected = injected;
        self.focus = focus;
        self.stop_client = stop;
        self.client = task;
    }

    fn running(&self) -> bool {
        !self.server.is_finished() && !self.client.is_finished()
    }
}

fn key(id: u16, state: KeyState) -> InputEvent {
    InputEvent::Key {
        usage: HidUsage::key(id),
        state,
    }
}

fn button(state: KeyState) -> InputEvent {
    InputEvent::Button {
        button: Button::Left,
        state,
    }
}

fn rel(dx: f64, dy: f64) -> InputEvent {
    InputEvent::MotionRelative { dx, dy }
}

fn last_position(events: &[InputEvent]) -> Option<Point> {
    events.iter().rev().find_map(|e| match *e {
        InputEvent::MotionAbsolute { x, y } => Some(Point::new(x, y)),
        _ => None,
    })
}

fn count(events: &[InputEvent], e: InputEvent) -> usize {
    events.iter().filter(|x| **x == e).count()
}

/// What was left pressed according to what was injected.
fn held(events: &[InputEvent]) -> BTreeSet<String> {
    let mut held = BTreeSet::new();
    for e in events {
        match *e {
            InputEvent::Key { usage, state } => {
                let k = format!("{usage:?}");
                match state {
                    KeyState::Pressed => held.insert(k),
                    KeyState::Released => held.remove(&k),
                };
            }
            InputEvent::Button { button, state } => {
                let k = format!("{button:?}");
                match state {
                    KeyState::Pressed => held.insert(k),
                    KeyState::Released => held.remove(&k),
                };
            }
            _ => {}
        }
    }
    held
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_link_switch_keeps_the_session_the_cursor_and_what_is_held() {
    let usb4 = link().await;
    let wifi = link().await;
    let mut d = desk(&[("usb4", &usb4), ("wifi", &wifi)]);
    let at = d.cross_and_hold().await;
    assert_eq!(held(&d.injected.borrow()).len(), 2);

    // USB4 -> Wi-Fi, and USB4 goes silent: whatever still travels over it is lost.
    d.switch("wifi", &wifi).await;
    usb4.relay.set(false);
    assert!(d.running(), "the session ended on the switch");
    assert_eq!(last_position(&d.injected.borrow()), Some(at));
    // The movement now goes over Wi-Fi.
    d.send(rel(0.0, 10.0));
    let below = Point::new(at.x, at.y + 10.0);
    d.injected_until(|ev| last_position(ev) == Some(below))
        .await;

    // Wi-Fi -> USB4 again (the cable is back, same connection).
    usb4.relay.set(true);
    d.switch("usb4", &usb4).await;
    wifi.relay.set(false);
    assert!(d.running(), "the session ended on the second switch");
    d.send(rel(0.0, 10.0));
    let lower = Point::new(at.x, at.y + 20.0);
    d.injected_until(|ev| last_position(ev) == Some(lower))
        .await;

    // Still held; released exactly once afterwards.
    assert_eq!(held(&d.injected.borrow()).len(), 2);
    d.send(key(0x16, KeyState::Released));
    d.send(button(KeyState::Released));
    d.injected_until(|ev| held(ev).is_empty()).await;

    let _ = d.stop_server.send(());
    let (server, end) = within(d.server).await.unwrap();
    assert!(matches!(end, SessionEnd::Stopped), "{end}");
    // The server's Bye ends the client at once.
    let (_, end) = within(d.client).await.unwrap();
    assert!(matches!(end, SessionEnd::Link(_)), "{end}");
    let events = d.injected.borrow().clone();
    assert_eq!(
        count(&events, key(0x16, KeyState::Pressed)),
        1,
        "{events:?}"
    );
    assert_eq!(
        count(&events, key(0x16, KeyState::Released)),
        1,
        "{events:?}"
    );
    assert_eq!(count(&events, button(KeyState::Pressed)), 1, "{events:?}");
    assert_eq!(count(&events, button(KeyState::Released)), 1, "{events:?}");
    // No Leave/Enter round trip and a single grab for the whole visit.
    assert_eq!(*d.focus.borrow(), vec![true, false]);
    let grabs: Vec<_> = d
        .grabs
        .borrow()
        .iter()
        .filter(|c| matches!(c, CaptureCall::Grab(true)))
        .cloned()
        .collect();
    assert_eq!(grabs.len(), 1);
    assert!(!server.capture().grabbed());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_3_s_outage_pauses_and_a_15_s_one_ends_releasing_once() {
    let usb4 = link().await;
    let mut d = desk(&[("usb4", &usb4)]);
    d.cross_and_hold().await;

    // Every path silent for 3 s: the session waits, nothing is released.
    usb4.relay.set(false);
    // A key typed blind during the outage arrives when the path comes back.
    d.send(key(0x04, KeyState::Pressed));
    d.send(key(0x04, KeyState::Released));
    tokio::time::sleep(Duration::from_secs(3)).await;
    assert!(d.running(), "the session ended during a short outage");
    usb4.relay.set(true);
    d.injected_until(|ev| ev.contains(&key(0x04, KeyState::Released)))
        .await;
    assert!(d.running());
    assert_eq!(held(&d.injected.borrow()).len(), 2);
    assert_eq!(count(&d.injected.borrow(), key(0x04, KeyState::Pressed)), 1);

    // 15 s: past `dead_after` the session ends on both sides and releases everything once.
    usb4.relay.set(false);
    let (server, end) = tokio::time::timeout(Duration::from_secs(15), d.server)
        .await
        .expect("the server waited past dead_after")
        .unwrap();
    assert!(matches!(end, SessionEnd::Silent), "{end}");
    assert!(!server.capture().grabbed());
    let (client, end) = within(d.client).await.unwrap();
    assert!(matches!(end, SessionEnd::Silent), "{end}");
    assert!(client.session().pressed().is_empty());
    let events = d.injected.borrow().clone();
    assert!(held(&events).is_empty(), "{events:?}");
    assert_eq!(count(&events, key(0x16, KeyState::Released)), 1);
    assert_eq!(count(&events, button(KeyState::Released)), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn datagrams_from_the_old_path_are_dropped_after_the_switch() {
    let usb4 = link().await;
    let wifi = link().await;
    let mut d = desk(&[("usb4", &usb4), ("wifi", &wifi)]);
    let mut at = d.cross_and_hold().await;
    // Movement over USB4: the datagrams' sequence goes up to 3.
    for _ in 0..3 {
        d.send(rel(1.0, 0.0));
        at = Point::new(at.x + 1.0, at.y);
        let to = at;
        d.injected_until(|ev| last_position(ev) == Some(to)).await;
    }
    d.switch("wifi", &wifi).await;
    let n = d.injected.borrow().len();

    // Late movement from before the switch, over the old path and over the new one:
    // neither moves the cursor (an old sequence, or a path no longer read).
    let late = |seq| {
        Bytes::from(
            Datagram::Motion(MotionDatagram {
                seq,
                dx: -500.0,
                dy: 0.0,
                scroll: None,
                resync: Some(Point::new(3500.0, 10.0)),
                t_us: 0,
            })
            .encode()
            .unwrap(),
        )
    };
    usb4.server.send_datagram(late(u64::MAX)).unwrap();
    wifi.server.send_datagram(late(2)).unwrap();
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(
        d.injected.borrow().len(),
        n,
        "{:?}",
        &d.injected.borrow()[n..]
    );
    assert_eq!(last_position(&d.injected.borrow()), Some(at));

    // The new path's own movement keeps working.
    d.send(rel(5.0, 0.0));
    let right = Point::new(at.x + 5.0, at.y);
    d.injected_until(|ev| last_position(ev) == Some(right))
        .await;
    let _ = d.stop_server.send(());
    let _ = within(d.server).await;
}

/// Review of #238: a server session that ends for any reason (here the capture closes) says
/// `Bye`, and the client releases at once instead of keeping the key for the whole grace.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_server_that_ends_makes_the_client_release_at_once() {
    let usb4 = link().await;
    let mut d = desk(&[("usb4", &usb4)]);
    d.cross_and_hold().await;
    drop(std::mem::replace(
        &mut d.events,
        mpsc::unbounded_channel().0,
    ));
    let t0 = std::time::Instant::now();
    let Desk {
        server,
        client,
        injected,
        ..
    } = d;
    let (_, end) = within(server).await.unwrap();
    assert!(matches!(end, SessionEnd::CaptureClosed), "{end}");
    let (_, end) = within(client).await.unwrap();
    assert!(matches!(end, SessionEnd::Link(_)), "{end}");
    assert!(t0.elapsed() < Duration::from_secs(2), "{:?}", t0.elapsed());
    let events = injected.borrow().clone();
    assert!(held(&events).is_empty(), "{events:?}");
    assert_eq!(count(&events, key(0x16, KeyState::Released)), 1);
    assert_eq!(count(&events, button(KeyState::Released)), 1);
}

/// Review of #238: a client that ends on purpose says `Bye`; the server gives the keyboard and
/// mouse back at once instead of keeping them captured for the whole grace.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_client_that_ends_gives_the_input_back_at_once() {
    let usb4 = link().await;
    let mut d = desk(&[("usb4", &usb4)]);
    d.cross_and_hold().await;
    let t0 = std::time::Instant::now();
    let _ = d.stop_client.send(());
    let (server, end) = within(d.server).await.unwrap();
    assert!(matches!(end, SessionEnd::Link(_)), "{end}");
    assert!(t0.elapsed() < Duration::from_secs(2), "{:?}", t0.elapsed());
    assert!(!server.capture().grabbed());
    let (_, end) = within(d.client).await.unwrap();
    assert!(matches!(end, SessionEnd::Stopped), "{end}");
    assert!(held(&d.injected.borrow()).is_empty());
}

/// Review of #238, with develop's real link manager (T-365): the only link goes silent. While
/// it is suspect the manager keeps its connection and the session stays on it (no new path);
/// at `dead_after` the manager closes it and dials again, and the session, whose grace is
/// longer, moves to the redialled connection with the key and the button still held.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_session_survives_the_managers_dead_link_and_redial() {
    use tandem_link::manager::{HealthConfig, LinkCandidate, LinkKind, LinkManager, QuicProber};
    use tandem_proto::ControlMsg;

    let pc = Identity::from_seed([2; 32]);
    let mac = Identity::from_seed([1; 32]);
    let pc_ep = Arc::new(Endpoint::bind(LOOPBACK, &pc, Arc::new(Only(mac.public_key()))).unwrap());
    let mac_ep = Endpoint::bind(LOOPBACK, &mac, Arc::new(Only(pc.public_key()))).unwrap();
    let relay = Relay::new(mac_ep.local_addr().unwrap()).await;

    // The Mac: answers the manager's pings (greeted as `Ui` in this test) and hands every
    // input stream to the client.
    let (inbox_tx, inbox) = mpsc::unbounded_channel();
    let accepted = Arc::new(AtomicUsize::new(0));
    let n = accepted.clone();
    let mac_task = tokio::spawn(async move {
        // A dial that fails halfway (sent while the cable was out) does not stop the rest.
        while let Some(conn) = mac_ep.accept().await {
            let Ok(conn) = conn else { continue };
            let (tx, n) = (inbox_tx.clone(), n.clone());
            tokio::spawn(async move {
                let hello = Hello::new(Peer::Agent(Machine::A));
                while let Ok((mut stream, theirs)) = conn.accept_control(&hello).await {
                    if theirs.peer == Peer::Ui {
                        tokio::spawn(async move {
                            while let Ok(Some(ControlMsg::Ping { nonce })) =
                                stream.recv::<ControlMsg>().await
                            {
                                if stream.send(&ControlMsg::Pong { nonce }).await.is_err() {
                                    return;
                                }
                            }
                        });
                    } else {
                        n.fetch_add(1, Ordering::SeqCst);
                        let path = Path {
                            conn: conn.clone(),
                            stream,
                        };
                        if tx.send(path).is_err() {
                            return;
                        }
                    }
                }
            });
        }
    });

    // The PC: the real manager over the relay, and its active link as `tandemd` sees it.
    let health = HealthConfig::default();
    assert!(cfg().dead_after > health.dead_after + health.ping_interval);
    let prober = QuicProber::new(pc_ep.clone(), Hello::new(Peer::Ui));
    let candidates = [LinkCandidate {
        kind: LinkKind::Usb4,
        addr: relay.addr,
    }];
    let (manager, _events) = LinkManager::spawn(&candidates, prober, health).unwrap();
    let mut snapshots = manager.watch();
    let (active_tx, active_rx) = watch::channel::<Option<Active>>(None);
    let forward = tokio::spawn(async move {
        loop {
            let active = snapshots
                .borrow_and_update()
                .active
                .clone()
                .map(|l| Active("usb4", l.handle));
            active_tx.send_if_modified(|cur| {
                let same = match (cur.as_ref(), active.as_ref()) {
                    (Some(a), Some(b)) => a.1.id() == b.1.id(),
                    (None, None) => true,
                    _ => false,
                };
                if !same {
                    *cur = active;
                }
                !same
            });
            if snapshots.changed().await.is_err() {
                return;
            }
        }
    });
    let mut wait_active = active_rx.clone();
    within(wait_active.wait_for(|a| a.is_some())).await.unwrap();

    let mut d = agents(None, active_rx, inbox, accepted, vec![mac_task, forward]);
    d.cross_and_hold().await;
    assert_eq!(d.accepted.load(Ordering::SeqCst), 1);

    // Silence: suspect first (same connection, same path), dead at `dead_after`.
    relay.set(false);
    let unplugged = std::time::Instant::now();
    // Dead: the manager drops the link and has nothing to offer until it dials again.
    tokio::time::timeout(
        Duration::from_secs(15),
        wait_active.wait_for(|a| a.is_none()),
    )
    .await
    .expect("the manager never declared the link dead")
    .unwrap();
    assert_eq!(
        d.accepted.load(Ordering::SeqCst),
        1,
        "a suspect link is not a new path"
    );
    assert!(
        d.running(),
        "the session ended with the manager's dead link"
    );

    // The cable comes back: the manager dials again and the session moves to it.
    println!("dead after {:?}", unplugged.elapsed());
    relay.set(true);
    within(async {
        while d.accepted.load(Ordering::SeqCst) < 2 {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await;
    println!("new path {:?} after the cable was cut", unplugged.elapsed());
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(d.running(), "the session ended before the redialled path");
    assert_eq!(held(&d.injected.borrow()).len(), 2);

    d.send(key(0x16, KeyState::Released));
    d.send(button(KeyState::Released));
    d.injected_until(|ev| held(ev).is_empty()).await;
    let events = d.injected.borrow().clone();
    assert_eq!(count(&events, key(0x16, KeyState::Released)), 1);
    assert_eq!(count(&events, button(KeyState::Released)), 1);
    let _ = d.stop_server.send(());
    let _ = within(d.server).await;
    drop(manager);
}

/// T-385 (the incident: the PC kept the focus on the Mac for 15 minutes): the Mac's agent
/// restarts while the PC has the focus on it. The new process takes the session over from
/// the next path and knows nothing of the epoch: the PC takes the focus back, grabs nothing
/// and the new client ends up released.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_restarted_client_gets_the_focus_back_on_the_server() {
    let usb4 = link().await;
    let wifi = link().await;
    let mut d = desk(&[("usb4", &usb4), ("wifi", &wifi)]);
    d.cross_and_hold().await;
    assert!(*d.remote.borrow());

    // A killed process says nothing: its close never reaches the PC.
    usb4.relay.set(false);
    d.restart_client();
    // The next path (the link manager reconnects) reaches the new process.
    d.switch("wifi", &wifi).await;
    within(d.remote.wait_for(|r| !*r)).await.unwrap();

    assert!(
        d.running(),
        "the session does not end: only the focus changes (server over: {}, client over: {})",
        d.server.is_finished(),
        d.client.is_finished()
    );
    let grabs = d.grabs.borrow().clone();
    assert!(grabs.contains(&CaptureCall::Grab(false)), "{grabs:?}");
    assert!(
        matches!(grabs.last(), Some(CaptureCall::Warp(_))),
        "the cursor is put back on the PC: {grabs:?}"
    );
    // The new client was told to leave: whatever it restored is released.
    within(d.focus.wait_for(|f| f.last() == Some(&false)))
        .await
        .unwrap();
    // And the mouse works here again: nothing travels to the Mac.
    let before = d.injected.borrow().len();
    d.send(rel(5.0, 0.0));
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert_eq!(d.injected.borrow().len(), before);
}

/// The counterpart: a path switch of the same process keeps the focus (T-366), so the answer
/// "I continue" must not take it back.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_client_that_continues_keeps_the_focus() {
    let usb4 = link().await;
    let wifi = link().await;
    let mut d = desk(&[("usb4", &usb4), ("wifi", &wifi)]);
    d.cross_and_hold().await;
    d.switch("wifi", &wifi).await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(*d.remote.borrow());
    assert!(d.running());
}
