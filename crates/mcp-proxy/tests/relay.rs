//! Relay behavior against an in memory remote.

use mcp_client::remote::SendError;
use mcp_client::test_support::{MockOpener, MockRemote};
use mcp_proxy::log_layer::ide_log_layer;
use mcp_proxy::relay::{run, ExitReason, RelayOptions};
use serde_json::{json, Value};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, DuplexStream, Lines};
use tokio::task::JoinHandle;
use tracing_subscriber::layer::SubscriberExt;

const WAIT: Duration = Duration::from_secs(2);
const QUIET: Duration = Duration::from_millis(150);
const INITIALIZE: &str = r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"ide","version":"1"}}}"#;
const INITIALIZED: &str = r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#;

struct Ide {
    input: Option<DuplexStream>,
    output: Lines<BufReader<DuplexStream>>,
}

impl Ide {
    async fn send(&mut self, text: &str) {
        let input = self.input.as_mut().unwrap();
        input.write_all(format!("{text}\n").as_bytes()).await.unwrap();
    }

    async fn line(&mut self) -> String {
        tokio::time::timeout(WAIT, self.output.next_line())
            .await
            .expect("no message from the relay")
            .unwrap()
            .expect("relay closed stdout")
    }

    async fn recv(&mut self) -> Value {
        serde_json::from_str(&self.line().await).unwrap()
    }

    async fn silent(&mut self) {
        let next = tokio::time::timeout(QUIET, self.output.next_line()).await;
        assert!(next.is_err(), "unexpected message: {next:?}");
    }

    async fn handshake(&mut self) {
        self.send(INITIALIZE).await;
        assert_eq!(self.recv().await["id"], 1);
        self.send(INITIALIZED).await;
    }
}

fn options(timeout: Option<Duration>) -> RelayOptions {
    let (_layer, log) = ide_log_layer();
    RelayOptions { url: "https://remote.example/mcp".to_string(), timeout, log }
}

fn start(opts: RelayOptions) -> (Ide, MockRemote, JoinHandle<ExitReason>) {
    let (opener, remote) = MockOpener::new();
    let (ide_in, relay_in) = tokio::io::duplex(1 << 16);
    let (relay_out, ide_out) = tokio::io::duplex(1 << 16);

    let relay = tokio::spawn(async move {
        run(relay_in, relay_out, Arc::new(opener), opts).await.unwrap()
    });
    let ide = Ide { input: Some(ide_in), output: BufReader::new(ide_out).lines() };
    (ide, remote, relay)
}

fn parsed(sent: &[String]) -> Vec<Value> {
    sent.iter().map(|s| serde_json::from_str(s).unwrap()).collect()
}

#[tokio::test]
async fn test_both_directions() {
    let (mut ide, remote, _relay) = start(options(None));
    ide.handshake().await;

    let from_remote = [
        json!({"jsonrpc":"2.0","method":"notifications/progress","params":{"progressToken":"p","progress":1}}),
        json!({"jsonrpc":"2.0","id":"e1","method":"elicitation/create","params":{}}),
        json!({"jsonrpc":"2.0","method":"notifications/tools/list_changed"}),
        json!({"jsonrpc":"2.0","id":"s1","method":"sampling/createMessage","params":{}}),
        json!({"jsonrpc":"2.0","id":"r1","method":"roots/list"}),
    ];
    for message in &from_remote {
        remote.push(&message.to_string()).await;
    }
    for message in &from_remote {
        assert_eq!(&ide.recv().await, message);
    }

    let answer = r#"{"jsonrpc":"2.0","id":"e1","result":{"action":"accept"}}"#;
    ide.send(answer).await;
    assert_eq!(remote.wait_sent(3).await[2], answer);
}

// A slow call must not block a fast one, and a cancelled call's late reply is dropped
#[tokio::test]
async fn test_concurrency_and_cancel() {
    let (mut ide, remote, _relay) = start(options(None));
    ide.handshake().await;

    ide.send(r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"slow"}}"#).await;
    ide.send(r#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"fast"}}"#).await;
    remote.wait_sent(4).await;
    remote.push(r#"{"jsonrpc":"2.0","id":3,"result":{}}"#).await;
    assert_eq!(ide.recv().await["id"], 3);

    let cancel = r#"{"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":2}}"#;
    ide.send(cancel).await;
    assert_eq!(remote.wait_sent(5).await[4], cancel);

    remote.push(r#"{"jsonrpc":"2.0","id":2,"result":{}}"#).await;
    ide.silent().await;
}

// Fields no model knows must survive untouched, in both directions
#[tokio::test]
async fn test_fidelity() {
    let (mut ide, remote, _relay) = start(options(None));
    ide.handshake().await;

    let request = r#"{"jsonrpc":"2.0", "id":4,"method":"x/unknown","params":{"zeta":1,"alpha":[1.50,2]}}"#;
    ide.send(request).await;
    assert_eq!(remote.wait_sent(3).await[2], request);

    let pretty = "{\r\n  \"jsonrpc\": \"2.0\",\n  \"id\": 4,\n  \"result\": {\"vendor_extra\": 1.0}\n}";
    remote.push(pretty).await;
    assert_eq!(ide.line().await, pretty.replace(['\r', '\n'], ""));
}

#[tokio::test]
async fn test_ordering() {
    let (mut ide, remote, _relay) = start(options(None));

    remote.gate_open();
    ide.send(INITIALIZE).await;
    ide.send(r#"{"jsonrpc":"2.0","id":2,"method":"tools/list"}"#).await;
    ide.send(INITIALIZED).await;
    remote.release_open();
    assert_eq!(ide.recv().await["id"], 1);
    let methods: Vec<Value> = parsed(&remote.wait_sent(3).await).iter().map(|m| m["method"].clone()).collect();
    assert_eq!(methods, ["initialize", "notifications/initialized", "tools/list"]);

    ide.send(r#"{"jsonrpc":"2.0","id":9,"method":"ping"}"#).await;
    assert_eq!(ide.recv().await, json!({"jsonrpc":"2.0","id":9,"result":{}}));
    assert_eq!(remote.sent().len(), 3);
}

// The remote may not reach the IDE before the IDE says it is initialized
#[tokio::test]
async fn test_early_remote_request_held() {
    let (mut ide, remote, _relay) = start(options(None));
    ide.send(INITIALIZE).await;
    ide.recv().await;

    remote.push(r#"{"jsonrpc":"2.0","id":"r","method":"roots/list"}"#).await;
    ide.silent().await;
    ide.send(INITIALIZED).await;
    assert_eq!(ide.recv().await["id"], "r");
}

#[tokio::test]
async fn test_timeout() {
    let (mut ide, remote, _relay) = start(options(Some(Duration::from_millis(300))));
    ide.handshake().await;

    ide.send(r#"{"jsonrpc":"2.0","id":5,"method":"tools/call","params":{"_meta":{"progressToken":"p"}}}"#).await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    remote.push(r#"{"jsonrpc":"2.0","method":"notifications/progress","params":{"progressToken":"p","progress":1}}"#).await;
    assert_eq!(ide.recv().await["method"], "notifications/progress");
    ide.silent().await;

    let error = ide.recv().await;
    assert_eq!(error["id"], 5);
    assert_eq!(error["error"]["code"], -32001);
    let cancel = parsed(&remote.wait_sent(4).await).pop().unwrap();
    assert_eq!(cancel["method"], "notifications/cancelled");
    assert_eq!(cancel["params"]["requestId"], 5);

    remote.push(r#"{"jsonrpc":"2.0","id":5,"result":{}}"#).await;
    ide.silent().await;
}

// Two messages hit an expired session together: one restart, both resent
#[tokio::test]
async fn test_session_expired() {
    let (mut ide, remote, _relay) = start(options(None));
    ide.handshake().await;
    remote.wait_sent(2).await;

    remote.expire_session();
    ide.send(r#"{"jsonrpc":"2.0","id":6,"method":"tools/list"}"#).await;
    ide.send(r#"{"jsonrpc":"2.0","id":7,"method":"prompts/list"}"#).await;

    let sent = parsed(&remote.wait_sent(6).await);
    let methods: Vec<&str> = sent.iter().filter_map(|m| m["method"].as_str()).collect();
    assert_eq!(methods.iter().filter(|m| **m == "initialize").count(), 2);
    assert_eq!(&methods[2..4], ["initialize", "notifications/initialized"]);
    assert!(methods[4..].contains(&"tools/list") && methods[4..].contains(&"prompts/list"));

    // The replayed initialize's reply carries the IDE's id 1, already answered
    remote.push(r#"{"jsonrpc":"2.0","id":1,"result":{}}"#).await;
    ide.silent().await;
}

#[tokio::test]
async fn test_shutdown_and_bad_input() {
    let (mut ide, remote, relay) = start(options(None));
    ide.handshake().await;

    ide.send("{bad").await;
    let error = ide.recv().await;
    assert_eq!((error["id"].clone(), error["error"]["code"].clone()), (Value::Null, json!(-32700)));

    let batch = r#"[{"jsonrpc":"2.0","method":"x/one"}]"#;
    ide.send(batch).await;
    ide.send(r#"{"jsonrpc":"2.0","id":8,"method":"tools/list"}"#).await;
    let sent = remote.wait_sent(4).await;
    assert_eq!(sent[2], batch);

    ide.input = None;
    let error = ide.recv().await;
    assert_eq!((error["id"].clone(), error["error"]["code"].clone()), (json!(8), json!(-32003)));
    assert_eq!(relay.await.unwrap(), ExitReason::Eof);
    assert!(remote.closed());
}

#[tokio::test]
async fn test_open_failure() {
    let (mut ide, remote, relay) = start(options(None));

    remote.gate_open();
    remote.fail_next(SendError::Status(403, "forbidden".to_string()));
    ide.send(INITIALIZE).await;
    ide.send(r#"{"jsonrpc":"2.0","id":2,"method":"tools/list"}"#).await;
    remote.release_open();

    assert_eq!(ide.recv().await["error"]["code"], -32004);
    assert_eq!(ide.recv().await["error"]["code"], -32003);
    assert!(matches!(relay.await.unwrap(), ExitReason::RemoteLost(_)));
}

#[tokio::test]
async fn test_logs_reach_ide() {
    let (layer, log) = ide_log_layer();
    let _guard = tracing::subscriber::set_default(tracing_subscriber::registry().with(layer));
    let opts = RelayOptions { url: "https://remote.example/mcp".to_string(), timeout: None, log };
    let (mut ide, remote, _relay) = start(opts);

    tracing::info!("before handshake");
    remote.reply_to_initialize(
        r#"{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":"2025-06-18","capabilities":{"logging":{}},"serverInfo":{"name":"mock","version":"1"}}}"#,
    );
    ide.handshake().await;
    tracing::info!("after handshake");

    let log_line = ide.recv().await;
    assert_eq!(log_line["method"], "notifications/message");
    assert_eq!(log_line["params"]["logger"], "mcp-connect");
    assert_eq!(log_line["params"]["data"], "after handshake");

    ide.send(r#"{"jsonrpc":"2.0","id":3,"method":"logging/setLevel","params":{"level":"error"}}"#).await;
    remote.wait_sent(3).await;
    tracing::info!("filtered");
    tracing::info!(target: "mcp_proxy::relay::writer", "writer noise");
    ide.silent().await;
}

#[tokio::test]
async fn test_no_logs_without_capability() {
    let (layer, log) = ide_log_layer();
    let _guard = tracing::subscriber::set_default(tracing_subscriber::registry().with(layer));
    let opts = RelayOptions { url: "https://remote.example/mcp".to_string(), timeout: None, log };
    let (mut ide, _remote, _relay) = start(opts);

    ide.handshake().await;
    tracing::warn!("not for the IDE");
    ide.silent().await;
}
