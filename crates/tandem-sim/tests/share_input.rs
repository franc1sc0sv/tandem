//! T-380: the "share keyboard and mouse" switch, with two agents over real QUIC on loopback.
//!
//! Off, the cursor does not cross the edge (by mouse or by a scene), the one that was on the
//! other machine comes back at once with the capture released, and the link stays up. On again,
//! with no restart, it crosses as before. Either machine can flip it and both follow.

use std::time::Duration;

use tandem_core::{DeskPatch, InputPrefs};
use tandem_input::InputEvent;
use tandem_input::geometry::{LayoutOptions, Rect, Screen};
use tandem_input::session::{FollowConfig, SessionConfig};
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

/// Pushes the cursor of `a` against its right edge and says whether `b` got it.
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

/// Retries the push until `b` is entered (its screens may not have reached `a` yet).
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

fn set_sharing(agent: &SimAgent, on: bool) {
    let mut prefs = agent.agent.desk().prefs;
    prefs.share_input = on;
    agent
        .agent
        .edit_desk(DeskPatch::Prefs(InputPrefs { ..prefs }))
        .unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn off_the_cursor_does_not_cross_and_on_it_does_again() {
    let pair = InputPair::start(screen(), screen(), opts()).await.unwrap();
    let (a, b) = (&pair.a, &pair.b);
    a.until_input(LIMIT, |s| s.session && s.server == a.machine())
        .await
        .unwrap();
    assert!(crosses(a, b).await, "sharing on: the cursor crosses to B");

    // Turned off from A while the cursor is on B: it comes back at once, nothing is captured.
    set_sharing(a, false);
    a.until_input(LIMIT, |s| !s.session).await.unwrap();
    b.until_input(LIMIT, |s| !s.session).await.unwrap();
    let calls = a.fake.capture_calls().borrow().clone();
    assert!(
        matches!(
            calls
                .iter()
                .rev()
                .find(|c| matches!(c, CaptureCall::Grab(_))),
            Some(CaptureCall::Grab(false))
        ),
        "the local input is released: {calls:?}"
    );
    assert!(
        matches!(calls.last(), Some(CaptureCall::Warp(_))),
        "the cursor is put back here: {calls:?}"
    );
    // The other machine learned it through the desk: nobody shares.
    tokio::time::timeout(LIMIT, async {
        while b.agent.desk().prefs.share_input {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the switch reaches B");

    // Pushing against the edge, from either machine, crosses nothing.
    let from = b.fake.timeline().len();
    let back = a.fake.capture_calls().borrow().len();
    for _ in 0..20 {
        push_at_the_edge(a);
        b.fake
            .capture(InputEvent::MotionAbsolute { x: 0.0, y: 500.0 });
        b.fake
            .capture(InputEvent::MotionRelative { dx: -5.0, dy: 0.0 });
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(
        b.fake.timeline()[from..].is_empty(),
        "with sharing off, B injects nothing: {:?}",
        &b.fake.timeline()[from..]
    );
    assert_eq!(
        a.fake.capture_calls().borrow().len(),
        back,
        "with sharing off, A never grabs the input"
    );
    assert!(!a.input().session && !b.input().session);

    // The link is still there: the desk and the state keep traveling.
    for s in [a, b] {
        assert!(
            matches!(
                s.agent.peer_status(),
                tandem_proto::PeerStatus::Paired { link: Some(_), .. }
            ),
            "the link stays up"
        );
    }

    // On again, from the other machine, with no restart: it crosses as before.
    set_sharing(b, true);
    tokio::time::timeout(LIMIT, async {
        while !a.agent.desk().prefs.share_input {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the switch reaches A");
    a.until_input(LIMIT, |s| s.session && s.server == a.machine())
        .await
        .unwrap();
    assert!(crosses(a, b).await, "sharing on again: the cursor crosses");
    pair.stop().await;
}
