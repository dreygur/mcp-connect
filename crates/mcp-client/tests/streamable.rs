//! Streamable HTTP transport against a local mock remote.

use mcp_client::remote::{Opened, Opener, RemoteEvent, SendError};
use mcp_client::remote_options::RemoteOptions;
use mcp_client::streamable::HttpOpener;
use mcp_client::test_support::HttpMock;
use std::time::Duration;

const WAIT: Duration = Duration::from_secs(3);
const INITIALIZE: &str = r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"t","version":"1"}}}"#;
const INITIALIZED: &str = r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#;

async fn open(options: RemoteOptions) -> Result<Opened, SendError> {
    HttpOpener::new(options, None).open(INITIALIZE).await
}

async fn next(opened: &mut Opened) -> String {
    match tokio::time::timeout(WAIT, opened.events.recv()).await {
        Ok(Some(RemoteEvent::Message(text))) => text,
        other => panic!("expected a message, got {other:?}"),
    }
}

fn call(id: u32, tool: &str) -> String {
    format!(r#"{{"jsonrpc":"2.0","id":{id},"method":"tools/call","params":{{"name":"{tool}"}}}}"#)
}

#[tokio::test]
async fn test_post_replies() {
    let mock = HttpMock::start().await;
    let progress = r#"{"jsonrpc":"2.0","method":"notifications/progress","params":{"progressToken":"p","progress":1}}"#;
    let ask = r#"{"jsonrpc":"2.0","id":"e1","method":"elicitation/create","params":{}}"#;
    mock.sse_reply("tools/call", vec![progress.to_string(), ask.to_string()]);

    let mut opened = open(mock.options()).await.unwrap();
    assert!(opened.reply.contains(r#""serverInfo""#));
    opened.transport.set_protocol_version("2025-06-18");

    opened.transport.send(&call(2, "x")).await.unwrap();
    assert_eq!(next(&mut opened).await, progress);
    assert_eq!(next(&mut opened).await, ask);
    assert!(next(&mut opened).await.contains(r#""id":2"#));

    // A notification is accepted with 202 and yields nothing
    opened.transport.send(INITIALIZED).await.unwrap();
    let post = mock.requests().into_iter().filter(|r| r.method == "POST").nth(1).unwrap();
    assert_eq!(post.headers["mcp-session-id"], "s1");
    assert_eq!(post.headers["mcp-protocol-version"], "2025-06-18");
}

#[tokio::test]
async fn test_session_expiry() {
    let mock = HttpMock::start().await;
    let opened = open(mock.options()).await.unwrap();

    mock.expire_sessions();
    assert_eq!(opened.transport.send(&call(2, "x")).await, Err(SendError::SessionExpired));

    let retry = opened.transport.send(&call(3, "x")).await;
    assert!(matches!(retry, Err(SendError::Status(404, _))));
    let last = mock.requests().pop().unwrap();
    assert!(!last.headers.contains_key("mcp-session-id"));
}

#[tokio::test]
async fn test_server_stream() {
    let mock = HttpMock::start().await;
    let options = RemoteOptions { headers: vec![("X-Test".to_string(), "1".to_string())], ..mock.options() };
    let mut opened = open(options).await.unwrap();

    opened.transport.send(INITIALIZED).await.unwrap();
    mock.wait_for("GET", 1).await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    mock.push_event(r#"{"jsonrpc":"2.0","method":"notifications/tools/list_changed"}"#);
    assert!(next(&mut opened).await.contains("list_changed"));

    mock.drop_stream();
    let gets = mock.wait_for("GET", 2).await;
    assert_eq!(gets[1].headers["last-event-id"], "e1");
    assert!(mock.requests().iter().all(|r| r.headers.get("x-test").map(String::as_str) == Some("1")));

    opened.transport.close().await;
    let delete = mock.wait_for("DELETE", 1).await;
    assert_eq!(delete[0].headers["mcp-session-id"], "s1");
}

#[tokio::test]
async fn test_no_server_stream() {
    let mock = HttpMock::start().await;
    mock.no_get_stream();
    let opened = open(mock.options()).await.unwrap();

    opened.transport.send(INITIALIZED).await.unwrap();
    mock.wait_for("GET", 1).await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(mock.requests().iter().filter(|r| r.method == "GET").count(), 1);
}

// A message that may have reached the remote is never sent twice
#[tokio::test]
async fn test_failures() {
    let mock = HttpMock::start().await;
    mock.close_after_read("tools/call");
    mock.sse_without_reply("prompts/list", vec![]);
    let opened = open(mock.options()).await.unwrap();

    assert!(matches!(opened.transport.send(&call(2, "x")).await, Err(SendError::Other(_))));
    let calls = mock.requests().iter().filter(|r| r.rpc_method().as_deref() == Some("tools/call")).count();
    assert_eq!(calls, 1);

    let list = r#"{"jsonrpc":"2.0","id":3,"method":"prompts/list"}"#;
    let ended = opened.transport.send(list).await;
    assert_eq!(ended, Err(SendError::Other("stream ended before reply".to_string())));

    let refused = RemoteOptions { url: "http://127.0.0.1:1/mcp".to_string(), ..RemoteOptions::default() };
    assert!(matches!(open(refused).await, Err(SendError::NeverSent(_))));
}

// A web page behind a wrong URL must not end up whole in the IDE's error
#[tokio::test]
async fn test_error_body_is_short() {
    let mock = HttpMock::start().await;
    let page = format!(
        "<!doctype html><html><head><title>Not Found</title><style>body{{margin:0}}</style></head><body>{}</body></html>",
        "x".repeat(5000)
    );
    mock.initialize_error_page(404, &page);
    let options = RemoteOptions { transport: mcp_client::remote_options::TransportOrder::HttpOnly, ..mock.options() };

    let Err(SendError::Status(404, detail)) = open(options).await else { panic!("expected HTTP 404") };
    assert!(detail.len() <= 200, "{} bytes: {detail}", detail.len());
    assert!(!detail.contains('<') && !detail.contains('{'), "{detail}");
    assert!(detail.starts_with("Not Found"));
}

// Headers must never follow a redirect to another host
#[tokio::test]
async fn test_cross_host_redirect() {
    let other = HttpMock::start().await;
    let first = HttpMock::start().await;
    let other_url = other.url().replace("127.0.0.1", "localhost");
    let options = RemoteOptions { url: first.hop_url(&other_url), ..RemoteOptions::default() };

    assert!(open(options).await.is_err());
    assert!(other.requests().is_empty());
}
