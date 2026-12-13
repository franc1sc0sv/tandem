//! T-347 (DESIGN §10): the 34" answers DDC/CI on its inactive input too, so with both cables in
//! both machines hold a channel whatever it shows. The election still gives it one owner, and
//! the other machine only probes (T-346): it never reads an event register, since the event
//! cursor is global to the monitor.

use std::time::Duration;

use monitor_ddc::fake::{BusOp, FakeMonitorConfig, Personality};
use monitor_ddc::{Input, VCP_LIVE, VCP_RING};
use tandem_core::{Machine, MonitorInput};
use tandem_proto::MonitorView;
use tandem_sim::{Desk, MonitorSpec, Outcome, SimMonitors};

const STD: usize = 0;

/// Everything the owner alone reads: the event records and their cursor.
const EVENT_REGISTERS: [u8; 4] = [0xEB, 0xEC, 0xED, 0xEF];

fn ms(n: u64) -> Duration {
    Duration::from_millis(n)
}

/// The 34" with the Mac (A) on HDMI and the PC (B) on DP, both answering; `owner` is the
/// faster one, so the election picks it.
async fn desk(owner: Machine) -> (Desk, SimMonitors, String) {
    let (a, b) = if owner == Machine::A {
        (ms(5), ms(30))
    } else {
        (ms(30), ms(5))
    };
    let d = Desk::builder()
        .monitors(vec![MonitorSpec {
            config: FakeMonitorConfig::new(Personality::Standard),
            cables: vec![(Machine::A, a), (Machine::B, b)],
            via: vec![
                (Machine::A, MonitorInput::Hdmi),
                (Machine::B, MonitorInput::DisplayPort),
            ],
        }])
        .build()
        .await
        .unwrap();
    let run = d.power_on(Machine::B).await.unwrap();
    assert_eq!(run.outcome(), Some(Outcome::Committed), "{:#?}", run.events);
    d.pc_agrees().await.unwrap();
    let sim = d.monitors().unwrap().clone();
    let id = sim.id(STD).to_owned();
    for m in Machine::ALL {
        d.wait_monitors(m, "the elected owner", |v| {
            view(v, &id).is_some_and(|m| m.owner == Some(owner))
        })
        .await
        .unwrap();
    }
    (d, sim, id)
}

fn view<'a>(views: &'a [MonitorView], id: &str) -> Option<&'a MonitorView> {
    views.iter().find(|v| v.id == id)
}

fn gets(sim: &SimMonitors, machine: Machine) -> Vec<u8> {
    sim.ops_for(sim.handle(STD))
        .into_iter()
        .filter(|(m, _)| *m == machine)
        .filter_map(|(_, op)| match op {
            BusOp::Get { code, .. } => Some(code),
            _ => None,
        })
        .collect()
}

fn sends_anything_but_gets(sim: &SimMonitors, machine: Machine) -> bool {
    sim.ops_for(sim.handle(STD))
        .into_iter()
        .any(|(m, op)| m == machine && !matches!(op, BusOp::Get { .. }))
}

/// The monitor shows A, then B. On each input both agents agree on the owner and its
/// reading, and the other machine only sends its channel probe.
async fn one_owner_on_both_inputs(owner: Machine) {
    let (d, sim, id) = desk(owner).await;
    let other = owner.other();
    sim.clear_ops();
    for (input, shown) in [
        (Input::Hdmi, MonitorInput::Hdmi),
        (Input::DisplayPort, MonitorInput::DisplayPort),
    ] {
        sim.fake().osd_switch(sim.handle(STD), input);
        for m in Machine::ALL {
            d.wait_monitors(m, "the owner's reading of the new input", |v| {
                view(v, &id).is_some_and(|m| {
                    m.owner == Some(owner) && m.report.as_ref().and_then(|r| r.input) == Some(shown)
                })
            })
            .await
            .unwrap();
        }
        // A few more polls on this input, so the other machine has its chances to talk.
        tokio::time::sleep(Duration::from_secs(6)).await;
        for m in Machine::ALL {
            let views = d
                .wait_monitors(m, "the monitor", |v| view(v, &id).is_some())
                .await
                .unwrap();
            let v = view(&views, &id).expect("the monitor is listed");
            assert_eq!(v.owner, Some(owner), "{m:?} on {shown:?}");
            assert!(v.seen_by.contains(&Machine::A) && v.seen_by.contains(&Machine::B));
        }
    }

    let theirs = gets(&sim, other);
    assert!(
        theirs.contains(&VCP_RING),
        "the other machine probes its channel on every scan: {theirs:?}"
    );
    assert!(
        theirs.iter().all(|c| *c == VCP_RING),
        "and sends nothing else, above all no event register: {theirs:?}"
    );
    assert!(!sends_anything_but_gets(&sim, other));
    let mine = gets(&sim, owner);
    assert!(mine.contains(&VCP_LIVE), "the owner reads the live state");
    assert!(
        mine.iter().any(|c| EVENT_REGISTERS.contains(c)),
        "and the events: {mine:?}"
    );
}

#[tokio::test(start_paused = true)]
async fn with_both_channels_the_pc_owns_it_on_either_input() {
    one_owner_on_both_inputs(Machine::B).await;
}

#[tokio::test(start_paused = true)]
async fn with_both_channels_the_mac_owns_it_on_either_input() {
    one_owner_on_both_inputs(Machine::A).await;
}
