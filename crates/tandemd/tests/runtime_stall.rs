//! T-367: a call that blocks the agent's main runtime for seconds (a DDC read done in place,
//! a hung system API) does not hold back the link's pings. Two `tandemd`s built with
//! [`daemon::start`]: the PC puts its network on a [`LinkRuntime`], as the binary does, and
//! the test's runtime plays its main one; the Mac runs on a runtime of its own, as another
//! process would. The PC's main runtime is blocked for 5 s and the Mac watches the link:
//! as on the real desk, a PC that stops answering is dropped by the Mac within 400 ms.

use std::net::{Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::time::{Duration, Instant};

use tandem_core::{Machine, Step};
use tandem_link::identity::{Identity, PublicKey, TrustStore, TrustedPeer};
use tandem_link::manager::HealthConfig;
use tandem_proto::{Hello, Link, Peer, PeerStatus};
use tandemd::daemon::{self, Backends, Daemon};
use tandemd::network::NetOptions;
use tandemd::orchestrator::{LocalSteps, StepFuture};
use tandemd::paths::Paths;
use tandemd::stall::LinkRuntime;
use tandemd::test_ports::{PortTaken, port_taken};
use tandemd::{Agent, AgentConfig};
use tokio::runtime::Handle;

const TIMEOUT: Duration = Duration::from_secs(30);
/// How long the main runtime is blocked.
const BLOCK: Duration = Duration::from_secs(5);
/// What a ping may take on loopback, with margin for a shared CI runner.
const MAX_RTT: Duration = Duration::from_millis(50);

struct Nothing;

impl LocalSteps for Nothing {
    fn execute<'a>(&'a self, _: &'a Step) -> StepFuture<'a> {
        Box::pin(async { Ok(()) })
    }
}

struct Running {
    daemon: Daemon,
    _dir: tempfile::TempDir,
}

impl Running {
    async fn stop(self) {
        self.daemon.network.shutdown().await;
    }
}

fn loopback(port: u16) -> SocketAddr {
    SocketAddr::from((Ipv4Addr::LOCALHOST, port))
}

fn sides(x: Identity, y: Identity) -> (Identity, Identity) {
    if x.public_key().as_bytes() < y.public_key().as_bytes() {
        (x, y)
    } else {
        (y, x)
    }
}

async fn start(
    machine: Machine,
    identity: Identity,
    port: u16,
    peer: (PublicKey, u16),
    runtime: Option<Handle>,
) -> Result<Running, PortTaken> {
    let dir = tempfile::tempdir().unwrap();
    let paths = Paths {
        config: dir.path().join("tandem.toml"),
        data_dir: dir.path().to_owned(),
    };
    identity.save(&paths.identity_file()).unwrap();
    let mut trust = TrustStore::open(paths.trust_file()).unwrap();
    trust
        .add_and_save(TrustedPeer {
            public_key: peer.0,
            name: machine.other().to_string(),
        })
        .unwrap();
    let text = format!(
        "machine = \"{machine}\"\n[network]\nport = {port}\npeers = [{{ kind = \"usb4\", addr = \"{}\" }}]\n",
        loopback(peer.1)
    );
    std::fs::write(&paths.config, &text).unwrap();
    let cfg = AgentConfig::from_toml(&text).unwrap();
    let started = daemon::start(
        cfg,
        &paths,
        Backends::Custom {
            local: Arc::new(Nothing),
            input: None,
            env: None,
        },
        NetOptions {
            bind: Some(loopback(port)),
            mdns: false,
            fallback_ports: Vec::new(),
            // The production windows (2 × 200 ms): a ping held back by the block would
            // drop the link. Only the handshake gets more room on a slow runner.
            health: HealthConfig {
                connect_timeout: Duration::from_secs(5),
                ..HealthConfig::default()
            },
            runtime,
            ..NetOptions::default()
        },
    );
    Ok(Running {
        daemon: port_taken(started).unwrap()?,
        _dir: dir,
    })
}

async fn until_linked(agent: &Agent, name: &str) {
    let want = PeerStatus::Paired {
        name: name.into(),
        link: Some(Link::Usb4),
    };
    let mut rx = agent.subscribe_peer();
    tokio::time::timeout(TIMEOUT, rx.wait_for(|s| *s == want))
        .await
        .expect("the agents did not link")
        .unwrap();
}

/// What the Mac saw while the PC's main runtime was blocked.
#[derive(Debug, Default)]
struct Seen {
    samples: u32,
    worst_rtt: Duration,
    unanswered: u32,
    /// Slowest answer of the PC's agent to a new stream (its Hello), as a ping gets.
    worst_answer: Duration,
    /// Streams the PC did not answer within [`MAX_RTT`].
    late: u32,
}

#[tokio::test(flavor = "current_thread")]
async fn a_blocked_main_runtime_does_not_delay_the_pings() {
    let link = LinkRuntime::start().unwrap();
    let mac_rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    let on_mac = mac_rt.handle().clone();
    let (mac_id, pc_id) = sides(Identity::from_seed([7; 32]), Identity::from_seed([8; 32]));
    let (mac, pc) = tandemd::start_pair!(
        |mac_port, pc_port| async {
            on_mac
                .spawn(start(
                    Machine::A,
                    mac_id.clone(),
                    mac_port,
                    (pc_id.public_key(), pc_port),
                    None,
                ))
                .await
                .unwrap()
        },
        start(
            Machine::B,
            pc_id.clone(),
            pc_port,
            (mac_id.public_key(), mac_port),
            Some(link.handle()),
        )
    );
    until_linked(&mac.daemon.agent, "B").await;
    until_linked(&pc.daemon.agent, "A").await;
    // Settled: a first ping has measured the path on both sides.
    tokio::time::sleep(Duration::from_secs(1)).await;
    let switches = |a: &Agent| a.net_metrics().status().switches.len();
    let before = switches(&mac.daemon.agent);

    // The Mac keeps sampling its view of the link during the block.
    let agent = mac.daemon.agent.clone();
    let conn = mac
        .daemon
        .network
        .active_link()
        .borrow()
        .clone()
        .expect("the Mac has an active link")
        .handle
        .conn;
    let probe = on_mac.spawn(async move {
        let mut seen = Seen::default();
        let hello = Hello::new(Peer::Agent(Machine::A));
        let until = Instant::now() + BLOCK + Duration::from_millis(500);
        while Instant::now() < until {
            // What a ping needs from the PC: its network has to answer a new stream. The
            // link's health (T-365) tolerates a late Pong, so this is measured directly.
            let asked = Instant::now();
            match tokio::time::timeout(Duration::from_secs(1), conn.open_control(&hello)).await {
                Ok(Ok(_stream)) => {
                    let took = asked.elapsed();
                    seen.worst_answer = seen.worst_answer.max(took);
                    if took >= MAX_RTT {
                        seen.late += 1;
                    }
                }
                _ => seen.late += 1,
            }
            let status = agent.net_metrics().status();
            let usb4 = status.paths.iter().find(|p| p.link == Link::Usb4);
            match usb4.and_then(|p| p.rtt_us) {
                Some(us) => seen.worst_rtt = seen.worst_rtt.max(Duration::from_micros(us.into())),
                None => seen.unanswered += 1,
            }
            seen.samples += 1;
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        seen
    });
    // A blocking call done in place on the PC's main runtime: nothing else of it runs.
    std::thread::sleep(BLOCK);
    let seen = probe.await.unwrap();

    assert!(seen.samples > 100, "{seen:?}");
    assert_eq!(seen.unanswered, 0, "the PC stopped answering: {seen:?}");
    assert!(seen.worst_rtt < MAX_RTT, "{seen:?}");
    assert_eq!(seen.late, 0, "the PC answered late: {seen:?}");
    assert!(seen.worst_answer < MAX_RTT, "{seen:?}");
    assert_eq!(
        before,
        switches(&mac.daemon.agent),
        "the active link changed during the block"
    );
    for (a, name) in [(&mac.daemon.agent, "B"), (&pc.daemon.agent, "A")] {
        assert_eq!(
            a.peer_status(),
            PeerStatus::Paired {
                name: name.into(),
                link: Some(Link::Usb4),
            }
        );
    }
    pc.stop().await;
    on_mac.spawn(mac.stop()).await.unwrap();
    // The runtimes are shut down off the async context.
    tokio::task::spawn_blocking(move || {
        drop(link);
        drop(mac_rt);
    })
    .await
    .unwrap();
}
