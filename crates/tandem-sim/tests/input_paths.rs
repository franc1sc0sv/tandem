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
    Captured, ClientDriver, ClientSession, Datagram, MotionDatagram, Path, ServerDriver,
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

/// The real `dead_after` (10 s): the outage tests use the same times as the desk.
fn cfg() -> SessionConfig {
    SessionConfig {
        heartbeat_interval: Duration::from_millis(50),
        heartbeat_timeout: Duration::from_millis(400),
        resync_idle: Duration::from_millis(20),
        resync_every: 8,
        latency_every: Duration::from_millis(250),
        dead_after: Duration::from_secs(10),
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

/// The active link the server's link manager announces: its name and its connection.
#[derive(Clone)]
struct Active(&'static str, Connection);

struct Desk {
    /// What the link manager says is active.
    active: watch::Sender<Option<Active>>,
    events: mpsc::UnboundedSender<Captured>,
    injected: watch::Receiver<Vec<InputEvent>>,
    focus: watch::Receiver<Vec<bool>>,
    grabs: watch::Receiver<Vec<CaptureCall>>,
    /// The server's session is up: what is captured from then on counts.
    up: watch::Receiver<bool>,
    /// Input streams the client accepted (one per path).
    accepted: Arc<AtomicUsize>,
    stop_server: oneshot::Sender<()>,
    server: JoinHandle<(ServerDriver<FakeCapture>, SessionEnd)>,
    client: JoinHandle<(ClientDriver<FakeInjector>, SessionEnd)>,
    _tasks: Vec<JoinHandle<()>>,
}

/// Both agents, with `links` available and the first one active.
fn desk(links: &[(&'static str, &Link)]) -> Desk {
    let (active, active_rx) = watch::channel(Some(Active(links[0].0, links[0].1.server.clone())));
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
    // The client's inbox: every input stream any link brings.
    let (inbox_tx, mut inbox) = mpsc::unbounded_channel();
    let accepted = Arc::new(AtomicUsize::new(0));
    let mut tasks = vec![follower];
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

    let capture = FakeCapture::new();
    let grabs = capture.calls();
    let (events, rx) = mpsc::unbounded_channel();
    let session = ServerSession::new(Machine::B, layout(), Point::new(3400.0, 720.0), 8);
    let mut server = ServerDriver::new(session, capture, rx, cfg());
    let up = server.active();
    let (stop_server, stopped) = oneshot::channel::<()>();
    let server = tokio::spawn(async move {
        let end = server
            .run_paths(&mut paths, async {
                let _ = stopped.await;
            })
            .await;
        (server, end)
    });

    let injector = FakeInjector::new();
    let injected = injector.events();
    let focus = injector.focus();
    let mut client = ClientDriver::new(ClientSession::new(mac_screens()), injector, cfg());
    let client = tokio::spawn(async move {
        let end = client
            .run_paths(None, &mut inbox, std::future::pending())
            .await;
        (client, end)
    });
    Desk {
        active,
        events,
        injected,
        focus,
        grabs,
        up,
        accepted,
        stop_server,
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
        self.active
            .send_replace(Some(Active(name, l.server.clone())));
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
