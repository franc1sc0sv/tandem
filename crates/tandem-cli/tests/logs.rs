//! `tandem logs` (T-376): reads the audit journal from disk, without asking the agent.

use serde_json::json;
use tandem_cli::api::{Api, Context};
use tandem_core::Machine;
use tandem_journal::{Config, Journal, bundle};
use tandem_proto::{ClientKind, Hello, Peer};
use tandemd::ipc::{Framed, IpcClient};
use tokio::io::DuplexStream;

async fn api(log_dir: std::path::PathBuf) -> (Api<DuplexStream>, Framed<DuplexStream>) {
    let (client, agent) = tokio::io::duplex(1 << 16);
    let greet = tokio::spawn(async move {
        let mut agent = Framed::new(agent);
        agent.recv_hello().await.unwrap();
        agent
            .send(&Hello::new(Peer::Agent(Machine::A)))
            .await
            .unwrap();
        agent
    });
    let client = IpcClient::handshake_as(client, Peer::Client(ClientKind::Cli))
        .await
        .unwrap();
    let ctx = Context {
        cwd: None,
        session: "logs".into(),
        log_dir: Some(log_dir),
    };
    (Api::new(client, ctx), greet.await.unwrap())
}

fn write_journal(logs: &std::path::Path) {
    let j = Journal::open(Config::new(logs.join("journal"), "A", "linux", "1.0")).unwrap();
    j.record("focus.changed", json!({"epoch": 1, "owner": "b"}));
    j.record("link.active", json!({"to": "usb4"}));
    j.record("focus.changed", json!({"epoch": 2, "owner": "a"}));
    j.flush();
}

#[tokio::test]
async fn it_queries_by_event_and_tail() {
    let dir = tempfile::tempdir().unwrap();
    write_journal(dir.path());
    let (mut api, _agent) = api(dir.path().to_owned()).await;
    let all = api.call("logs", &json!({})).await.unwrap();
    assert_eq!(all["count"], 3);
    let focus = api.call("logs", &json!({"event": "focus"})).await.unwrap();
    assert_eq!(focus["count"], 2);
    let last = api
        .call("logs", &json!({"event": "focus", "tail": 1}))
        .await
        .unwrap();
    assert_eq!(last["records"][0]["f"]["epoch"], 2);
    let bad = api.call("logs", &json!({"since": "yesterday"})).await;
    assert!(bad.is_err());
}

#[tokio::test]
async fn the_bundle_holds_a_manifest_the_journal_and_the_text_log() {
    let dir = tempfile::tempdir().unwrap();
    write_journal(dir.path());
    std::fs::write(
        dir.path().join("tandemd.log"),
        format!(
            "{}  INFO tandemd: hello\n",
            tandem_journal::clock::rfc3339(tandem_journal::clock::now_ms()).replace("Z", "000Z")
        ),
    )
    .unwrap();
    let out = dir.path().join("b.gz");
    let (mut api, _agent) = api(dir.path().to_owned()).await;
    let r = api
        .call(
            "logs",
            &json!({"bundle": true, "out": out.display().to_string(), "since": "1h"}),
        )
        .await
        .unwrap();
    assert_eq!(r["records"], 3);
    let names: Vec<String> = bundle::read(&out)
        .unwrap()
        .into_iter()
        .map(|s| s.name)
        .collect();
    assert_eq!(names, ["manifest", "local.journal", "local.text"]);
}
