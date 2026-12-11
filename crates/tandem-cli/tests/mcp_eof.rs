//! `tandem mcp` ends when its client closes stdin (T-368): a Claude session that ends must not
//! leave its server running.

use std::time::Duration;

use serde_json::Value;
use tandem_cli::api::{Api, Context};
use tandem_cli::mcp;
use tandem_core::Machine;
use tandem_proto::{ClientKind, Hello, Peer};
use tandemd::ipc::{Framed, IpcClient};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, DuplexStream};

/// An IPC client whose agent only answers the greeting: enough for the MCP's own methods.
async fn api() -> (Api<DuplexStream>, Framed<DuplexStream>) {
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
    let client = IpcClient::handshake_as(client, Peer::Client(ClientKind::Mcp))
        .await
        .unwrap();
    let ctx = Context {
        cwd: None,
        session: "eof".into(),
        log_dir: None,
    };
    (Api::new(client, ctx), greet.await.unwrap())
}

#[tokio::test]
async fn serve_returns_when_stdin_closes() {
    let (mut api, _agent) = api().await;
    let (to, server_in) = tokio::io::duplex(1 << 16);
    let (server_out, from) = tokio::io::duplex(1 << 16);
    let server =
        tokio::spawn(
            async move { mcp::serve(&mut api, BufReader::new(server_in), server_out).await },
        );

    let mut to = to;
    to.write_all(b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"ping\"}\n")
        .await
        .unwrap();
    let mut lines = BufReader::new(from).lines();
    let reply: Value = serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
    assert_eq!(reply["id"], 1);
    assert!(!server.is_finished(), "stdin is still open");

    drop(to);
    tokio::time::timeout(Duration::from_secs(5), server)
        .await
        .expect("serve ends on EOF")
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn serve_returns_at_once_on_an_empty_stdin() {
    let (mut api, _agent) = api().await;
    let (to, server_in) = tokio::io::duplex(64);
    drop(to);
    let out = tokio::io::sink();
    tokio::time::timeout(
        Duration::from_secs(5),
        mcp::serve(&mut api, BufReader::new(server_in), out),
    )
    .await
    .expect("serve ends on EOF")
    .unwrap();
}
