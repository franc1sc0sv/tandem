//! T-381: "refresh the connection" and the per-scene sharing of the keyboard and mouse, with two
//! agents over real QUIC on loopback.
//!
//! A refresh lets go of the input first (keys released, cursor back here), then cuts every path,
//! forgets the discovered addresses and finds the other agent again; the pairing stays and the
//! cursor crosses again afterwards. It works on this machine alone: with the other agent gone it
//! only cleans what is local. A scene that does not share turns the crossing off for both
//! machines exactly as the desk's switch does; the next scene brings it back.

use std::time::Duration;

use tandem_core::{DeskPatch, Scene, SceneSharing};
use tandem_input::InputEvent;
use tandem_input::geometry::{LayoutOptions, Rect, Screen};
use tandem_input::session::{FollowConfig, SessionConfig};
use tandem_proto::{PeerStatus, Reply, UiCommand};
use tandem_sim::{InputPair, SimAgent};
use tandemd::input::InputOptions;
use tandemd::input::fake::CaptureCall;

const LIMIT: Duration = Duration::from_secs(30);

fn opts() -> InputOptions {
    InputOptions {
        session: SessionConfig {
            heartbeat_interval: Duration::from_millis(100),
            heartbeat_timeout: Duration::from_millis(3000),
            dead_after: Duration::from_millis(3000),
            latency_every: Duration::from_millis(500),
            ..SessionConfig::default()
        },
        layout: LayoutOptions { corner_margin: 0.0 },
        follow: FollowConfig::default(),
        report_every: Duration::from_millis(200),
        screens_every: Duration::from_millis(200),
        permissions_every: Duration::from_millis(200),
        retry: Duration::from_millis(100),
        ..InputOptions::default()
    }
}

fn screen() -> Vec<Screen> {
    vec![Screen::new("s".into(), Rect::new(0, 0, 1920, 1080), 1.0)]
}

fn push_at_the_edge(a: &SimAgent) {
    a.fake.capture(InputEvent::MotionAbsolute {
        x: 1919.0,
        y: 500.0,
    });
    a.fake
        .capture(InputEvent::MotionRelative { dx: 5.0, dy: 0.0 });
}

fn entered(b: &SimAgent, from: usize) -> bool {
    b.fake.timeline()[from..]
        .iter()
        .any(|(_, e)| matches!(e, InputEvent::MotionAbsolute { x, .. } if *x == 0.0))
}

/// Pushes against the edge until `b` is entered.
async fn crosses(a: &SimAgent, b: &SimAgent) -> bool {
    let from = b.fake.timeline().len();
    tokio::time::timeout(LIMIT, async {
        loop {
            push_at_the_edge(a);
            tokio::time::sleep(Duration::from_millis(50)).await;
            if entered(b, from) {
                return;
            }
        }
    })
    .await
    .is_ok()
}

/// Pushes for a while and says that nothing arrived.
async fn never_crosses(a: &SimAgent, b: &SimAgent) -> bool {
    let from = b.fake.timeline().len();
    for _ in 0..20 {
        push_at_the_edge(a);
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    b.fake.timeline()[from..].is_empty() && !a.input().session && !b.input().session
}

fn last_grab(a: &SimAgent) -> Option<CaptureCall> {
    a.fake
        .capture_calls()
        .borrow()
        .iter()
        .rev()
        .find(|c| matches!(c, CaptureCall::Grab(_)))
        .cloned()
}

fn paired_link(a: &SimAgent) -> bool {
    matches!(
        a.agent.peer_status(),
        PeerStatus::Paired { link: Some(_), .. }
    )
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn after_a_refresh_the_cursor_is_back_here_and_the_link_comes_back_and_crosses_again() {
    let pair = InputPair::start(screen(), screen(), opts()).await.unwrap();
    let (a, b) = (&pair.a, &pair.b);
    a.until_input(LIMIT, |s| s.session && s.server == a.machine())
        .await
        .unwrap();
    assert!(crosses(a, b).await, "before: the cursor crosses to B");
    let PeerStatus::Paired { name, .. } = a.agent.peer_status() else {
        panic!("A is paired");
    };

    assert_eq!(a.agent.handle(UiCommand::RefreshConnection), Reply::Done);

    // The input lets go before the link is cut: capture released and the cursor put back here.
    a.until_input(LIMIT, |s| !s.session).await.unwrap();
    assert!(
        matches!(last_grab(a), Some(CaptureCall::Grab(false))),
        "the local input is released: {:?}",
        a.fake.capture_calls().borrow()
    );
    // B is the client: it lets go of what it holds too.
    b.until_input(LIMIT, |s| !s.session).await.unwrap();

    // Everything comes back by itself: the link, the session, the crossing. Nothing was unpaired.
    tokio::time::timeout(LIMIT, async {
        while !(paired_link(a) && paired_link(b)) {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("the link comes back on both machines");
    let PeerStatus::Paired { name: again, .. } = a.agent.peer_status() else {
        panic!("A is still paired");
    };
    assert_eq!(name, again, "the pairing is the same");
    a.until_input(LIMIT, |s| s.session && s.server == a.machine())
        .await
        .unwrap();
    assert!(crosses(a, b).await, "after: the cursor crosses again");
    pair.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_refresh_works_with_the_other_agent_gone() {
    let InputPair { a, b } = InputPair::start(screen(), screen(), opts()).await.unwrap();
    a.until_input(LIMIT, |s| s.session && s.server == a.machine())
        .await
        .unwrap();
    // The other side does not answer any more: it is stopped.
    b.stop().await;

    assert_eq!(a.agent.handle(UiCommand::RefreshConnection), Reply::Done);
    a.until_input(LIMIT, |s| !s.session).await.unwrap();
    // It is still paired (nothing was forgotten) and it can be asked again without harm.
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(matches!(a.agent.peer_status(), PeerStatus::Paired { .. }));
    assert_eq!(a.agent.handle(UiCommand::RefreshConnection), Reply::Done);
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(matches!(a.agent.peer_status(), PeerStatus::Paired { .. }));
    a.stop().await;
}

fn scene(id: &str, sharing: SceneSharing) -> Scene {
    Scene {
        input_sharing: sharing,
        ..Scene::new(id, id)
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_scene_that_does_not_share_cuts_the_crossing_and_the_next_scene_brings_it_back() {
    let pair = InputPair::start(screen(), screen(), opts()).await.unwrap();
    let (a, b) = (&pair.a, &pair.b);
    a.agent
        .edit_desk(DeskPatch::Scenes(vec![
            scene("only-pc", SceneSharing::Stop),
            scene("both", SceneSharing::Desk),
        ]))
        .unwrap();
    tokio::time::timeout(LIMIT, async {
        while b.agent.desk().scenes.len() != 2 {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the scenes reach B");
    a.until_input(LIMIT, |s| s.session && s.server == a.machine())
        .await
        .unwrap();
    assert!(crosses(a, b).await, "before: the cursor crosses to B");

    // "Only PC" does not share: the one on B comes back at once, on both machines.
    let reply = a.agent.handle(UiCommand::ApplyScene {
        id: "only-pc".into(),
    });
    assert!(matches!(reply, Reply::Accepted { .. }), "{reply:?}");
    a.until_input(LIMIT, |s| !s.session).await.unwrap();
    b.until_input(LIMIT, |s| !s.session).await.unwrap();
    assert!(
        matches!(last_grab(a), Some(CaptureCall::Grab(false))),
        "the local input is released"
    );
    assert!(never_crosses(a, b).await, "with the scene, nothing crosses");
    assert!(paired_link(a) && paired_link(b), "the link stays up");

    // Another scene: the desk's switch (on) rules again and it crosses with no restart.
    let reply = a.agent.handle(UiCommand::ApplyScene { id: "both".into() });
    assert!(matches!(reply, Reply::Accepted { .. }), "{reply:?}");
    a.until_input(LIMIT, |s| s.session && s.server == a.machine())
        .await
        .unwrap();
    assert!(crosses(a, b).await, "after: the cursor crosses again");
    pair.stop().await;
}

/// The simulated desk (in-memory links): every connection dies with the refresh, the link manager
/// loses the other agent and finds it again, and steps work over the new connection.
#[tokio::test(start_paused = true)]
async fn the_simulated_links_drop_with_a_refresh_and_come_back() {
    use tandem_core::Machine;
    use tandem_sim::{Desk, Outcome};

    let d = Desk::new().await.unwrap();
    let run = d.power_on(Machine::B).await.unwrap();
    assert_eq!(run.outcome(), Some(Outcome::Committed), "{:#?}", run.events);
    d.pc_agrees().await.unwrap();
    let mac = d.agent(Machine::A);
    let before = mac.network_status().switches.len();

    assert_eq!(mac.handle(UiCommand::RefreshConnection), Reply::Done);
    tokio::time::sleep(Duration::from_secs(30)).await;
    // The old connections were noticed dead (a switch was recorded) and a new one carries the
    // steps: the other agent answers again.
    let after = mac.network_status();
    assert!(after.switches.len() > before, "{:?}", after.switches);
    assert!(d.active_link(Machine::A).is_some());
    d.check().await.unwrap();
    // The input gate is open again.
    assert!(mac.input_shared());
}
