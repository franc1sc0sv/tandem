//! Turns the agent's observable state into audit-journal records (T-376).
//!
//! The agent already publishes its state on watch channels (input, peer, power, monitors).
//! One task subscribes to all of them and writes a record for each transition, so the
//! transitions are in the journal without every writer of that state having to remember to
//! say so. What a channel cannot tell (why, with which epoch) is recorded where it happens
//! (`input::follow`, the transactions, the monitor switches); the two complement each other.
//!
//! The comparison is a pure function of two snapshots ([`transitions`]), tested without
//! an agent.

use std::collections::BTreeMap;
use std::sync::{Arc, Weak};

use serde_json::{Value, json};
use tandem_core::{Machine, State};
use tandem_proto::{InputStatus, MonitorView, PeerStatus, TxnEvent};
use tokio::sync::{broadcast, watch};

use crate::agent::Agent;

/// What the task compares between wake-ups.
#[derive(Debug, Clone, Default)]
pub struct Snapshot {
    pub input: Option<InputStatus>,
    pub peer: Option<PeerStatus>,
    pub state: Option<State>,
    pub monitors: Option<Vec<MonitorView>>,
}

/// One monitor's part that matters for an audit: who owns it, what it shows, what it reads.
fn monitor_facts(m: &MonitorView) -> Value {
    json!({
        "owner": m.owner,
        "link": serde_json::to_value(m.link).unwrap_or(Value::Null),
        "input": m.report.as_ref().and_then(|r| r.input).map(|i| i.to_string()),
        "power_on": m.report.as_ref().and_then(|r| r.power_on),
        "signal": m.report.as_ref().and_then(|r| r.signal),
    })
}

fn peer_facts(p: &PeerStatus) -> Value {
    match p {
        PeerStatus::Unpaired => json!({"paired": false}),
        PeerStatus::Paired {
            name,
            link,
            connection,
        } => json!({
            "paired": true,
            "name": name,
            "link": link.map(|l| format!("{l:?}")),
            "connection": serde_json::to_value(connection).unwrap_or(Value::Null),
        }),
    }
}

/// The records that tell how `old` became `new`. The first snapshot (`old` empty) yields the
/// initial state of everything, so a journal always says where each thing started.
pub fn transitions(old: &Snapshot, new: &Snapshot) -> Vec<(&'static str, Value)> {
    let mut out = Vec::new();

    if let Some(n) = &new.input {
        let o = old.input.as_ref();
        if o.is_none_or(|o| o.locked != n.locked) {
            out.push(("input.lock", json!({"locked": n.locked})));
        }
        if o.is_none_or(|o| o.missing != n.missing) {
            out.push((
                "permission.changed",
                json!({
                    "missing": n.missing.iter().map(|p| format!("{p:?}")).collect::<Vec<_>>(),
                }),
            ));
        }
        if o.is_none_or(|o| o.problem != n.problem) {
            out.push(("input.problem", json!({"problem": n.problem})));
        }
        if o.is_none_or(|o| o.hub_here != n.hub_here) {
            out.push(("hub.changed", json!({"hub_here": n.hub_here})));
        }
        if o.is_none_or(|o| o.session != n.session) {
            // The reason is recorded by the session itself (`input.session.end`); this is
            // the view the UI has, so a gap between the two shows a lagging status.
            out.push(("input.session.status", json!({"up": n.session})));
        }
    }

    if let Some(n) = &new.peer {
        let facts = peer_facts(n);
        if old.peer.as_ref().map(peer_facts).as_ref() != Some(&facts) {
            out.push(("peer.status", facts));
        }
    }

    if let Some(n) = &new.state {
        for m in [tandem_core::Machine::A, tandem_core::Machine::B] {
            let was = old.state.as_ref().map(|s| s.is_on(m));
            if was != Some(n.is_on(m)) {
                out.push(("peer.power", json!({"machine": m, "on": n.is_on(m)})));
            }
        }
        if old.state.as_ref().map(|s| &s.scene) != Some(&n.scene) {
            out.push(("scene.state", json!({"scene": n.scene})));
        }
    }

    if let Some(n) = &new.monitors {
        let before: BTreeMap<&str, Value> = old
            .monitors
            .iter()
            .flatten()
            .map(|m| (m.id.as_str(), monitor_facts(m)))
            .collect();
        for m in n {
            let facts = monitor_facts(m);
            if before.get(m.id.as_str()) != Some(&facts) {
                out.push((
                    "monitor.state",
                    json!({"monitor": m.id, "name": m.name, "state": facts}),
                ));
            }
        }
    }
    out
}

/// The steps of each running transaction, to name them when their events arrive.
#[derive(Debug, Default)]
pub struct TxnMemo(BTreeMap<u64, Vec<String>>);

impl TxnMemo {
    fn step(&self, txn: u64, index: u32) -> Option<&str> {
        self.0
            .get(&txn)
            .and_then(|s| s.get(index as usize))
            .map(String::as_str)
    }

    /// The record for a transaction's event: its start, each step's result (a monitor's
    /// input switch and its DDC outcome are steps), and its end.
    pub fn record(&mut self, e: &TxnEvent) -> (&'static str, Value) {
        match e {
            TxnEvent::Started { txn, steps } => {
                let names: Vec<String> = steps.iter().map(|s| format!("{s:?}")).collect();
                self.0.insert(*txn, names.clone());
                ("txn.started", json!({"txn": txn, "steps": names}))
            }
            TxnEvent::StepStarted { txn, index } => (
                "txn.step",
                json!({"txn": txn, "index": index, "step": self.step(*txn, *index), "result": "started"}),
            ),
            TxnEvent::StepDone { txn, index } => (
                "txn.step",
                json!({"txn": txn, "index": index, "step": self.step(*txn, *index), "result": "done"}),
            ),
            TxnEvent::StepFailed { txn, index, error } => (
                "txn.step",
                json!({"txn": txn, "index": index, "step": self.step(*txn, *index), "result": "failed", "error": error}),
            ),
            TxnEvent::StepUndone { txn, index } => (
                "txn.step",
                json!({"txn": txn, "index": index, "step": self.step(*txn, *index), "result": "undone"}),
            ),
            TxnEvent::Committed { txn, state } => {
                self.0.remove(txn);
                (
                    "txn.committed",
                    json!({"txn": txn, "scene": state.scene, "a_on": state.is_on(Machine::A), "b_on": state.is_on(Machine::B)}),
                )
            }
            TxnEvent::Failed { txn, state } => {
                self.0.remove(txn);
                (
                    "txn.failed",
                    json!({"txn": txn, "scene": state.scene, "a_on": state.is_on(Machine::A), "b_on": state.is_on(Machine::B)}),
                )
            }
        }
    }
}

/// Starts the task; it ends when the agent is dropped (it only holds a weak reference).
/// Nothing is spawned if there is no journal to write to.
pub fn spawn(agent: &Arc<Agent>) -> Option<tokio::task::JoinHandle<()>> {
    agent
        .has_journal()
        .then(|| tokio::spawn(run(Arc::downgrade(agent), Channels::of(agent))))
}

struct Channels {
    input: watch::Receiver<InputStatus>,
    peer: watch::Receiver<PeerStatus>,
    state: watch::Receiver<State>,
    monitors: watch::Receiver<Vec<MonitorView>>,
    desk: broadcast::Receiver<crate::agent::DeskChanged>,
    txns: broadcast::Receiver<TxnEvent>,
}

impl Channels {
    fn of(agent: &Agent) -> Self {
        Self {
            input: agent.subscribe_input(),
            peer: agent.subscribe_peer(),
            state: agent.subscribe(),
            monitors: agent.subscribe_monitors(),
            desk: agent.subscribe_desk_changes(),
            txns: agent.subscribe_txns(),
        }
    }
}

async fn run(agent: Weak<Agent>, mut ch: Channels) {
    let mut last = Snapshot::default();
    let mut memo = TxnMemo::default();
    loop {
        let now = Snapshot {
            input: Some(ch.input.borrow_and_update().clone()),
            peer: Some(ch.peer.borrow_and_update().clone()),
            state: Some(ch.state.borrow_and_update().clone()),
            monitors: Some(ch.monitors.borrow_and_update().clone()),
        };
        {
            let Some(agent) = agent.upgrade() else { return };
            for (event, fields) in transitions(&last, &now) {
                agent.audit(event, fields);
            }
        }
        last = now;
        tokio::select! {
            r = ch.input.changed() => if r.is_err() { return },
            r = ch.peer.changed() => if r.is_err() { return },
            r = ch.state.changed() => if r.is_err() { return },
            r = ch.monitors.changed() => if r.is_err() { return },
            r = ch.txns.recv() => {
                let Some(agent) = agent.upgrade() else { return };
                match r {
                    Ok(e) => {
                        let (event, fields) = memo.record(&e);
                        agent.audit(event, fields);
                    }
                    Err(broadcast::error::RecvError::Lagged(n)) => {
                        agent.audit("txn.lagged", json!({"lost": n}));
                    }
                    Err(broadcast::error::RecvError::Closed) => return,
                }
            }
            r = ch.desk.recv() => {
                let Some(agent) = agent.upgrade() else { return };
                match r {
                    Ok(c) => agent.audit("desk.changed", json!({
                        "by": c.by, "rev": c.rev, "summary": c.summary, "undo_to": c.undo_to,
                    })),
                    Err(broadcast::error::RecvError::Lagged(n)) => {
                        agent.audit("desk.changed", json!({"lagged": n}));
                    }
                    Err(broadcast::error::RecvError::Closed) => return,
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use tandem_core::Machine;
    use tandem_proto::{InputPermission, Link};

    use super::*;

    fn input() -> InputStatus {
        InputStatus::new(Machine::A)
    }

    fn events(old: &Snapshot, new: &Snapshot) -> Vec<&'static str> {
        transitions(old, new).into_iter().map(|(e, _)| e).collect()
    }

    #[test]
    fn the_first_snapshot_records_where_everything_starts() {
        let first = Snapshot {
            input: Some(input()),
            peer: Some(PeerStatus::Unpaired),
            state: Some(State::initial(Machine::A)),
            monitors: Some(Vec::new()),
        };
        let e = events(&Snapshot::default(), &first);
        for want in [
            "input.lock",
            "permission.changed",
            "input.problem",
            "peer.status",
            "peer.power",
        ] {
            assert!(e.contains(&want), "{want} missing in {e:?}");
        }
        // An unchanged snapshot says nothing.
        assert!(events(&first, &first).is_empty());
    }

    #[test]
    fn a_transaction_names_its_steps_and_their_results() {
        let mut memo = TxnMemo::default();
        let steps = vec![tandem_core::Step::PowerOff {
            machine: Machine::B,
        }];
        let (e, f) = memo.record(&TxnEvent::Started { txn: 7, steps });
        assert_eq!(e, "txn.started");
        assert_eq!(f["steps"].as_array().unwrap().len(), 1);
        let (e, f) = memo.record(&TxnEvent::StepFailed {
            txn: 7,
            index: 0,
            error: "DDC: no reply".into(),
        });
        assert_eq!(
            (e, f["result"].as_str(), f["error"].as_str()),
            ("txn.step", Some("failed"), Some("DDC: no reply"))
        );
        assert!(f["step"].as_str().unwrap().contains("PowerOff"));
        let (e, _) = memo.record(&TxnEvent::Committed {
            txn: 7,
            state: State::initial(Machine::A),
        });
        assert_eq!(e, "txn.committed");
        assert!(memo.0.is_empty(), "a finished transaction is forgotten");
    }

    #[test]
    fn each_change_yields_its_own_record() {
        let a = Snapshot {
            input: Some(input()),
            peer: Some(PeerStatus::paired("pc", Some(Link::Usb4))),
            state: Some(State::initial(Machine::A)),
            monitors: Some(Vec::new()),
        };
        let mut b = a.clone();
        b.input.as_mut().unwrap().locked = true;
        b.input.as_mut().unwrap().missing = vec![InputPermission::Accessibility];
        b.peer = Some(PeerStatus::paired("pc", Some(Link::Wifi)));
        b.state.as_mut().unwrap().on.set(Machine::B, true);
        let t = transitions(&a, &b);
        let names: Vec<_> = t.iter().map(|(e, _)| *e).collect();
        assert_eq!(
            names,
            [
                "input.lock",
                "permission.changed",
                "peer.status",
                "peer.power"
            ]
        );
        assert_eq!(t[3].1["machine"], "b");
        assert_eq!(t[3].1["on"], true);
        assert_eq!(t[2].1["link"], "Wifi");
    }
}
