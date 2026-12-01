//! Legacy HTTP+SSE transport and the fallback rule, against a local mock.

use mcp_client::remote::{Opened, Opener, RemoteEvent, SendError};
use mcp_client::remote_options::{RemoteOptions, TransportOrder};
use mcp_client::streamable::HttpOpener;
use mcp_client::test_support::HttpMock;
use std::time::Duration;

const WAIT: Duration = Duration::from_secs(3);
const INITIALIZE: &str = r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2024-11-05","capabilities":{},"clientInfo":{"name":"t","version":"1"}}}"#;
const CALL: &str = r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"x"}}"#;

async fn open(mock: &HttpMock, transport: TransportOrder) -> Result<Opened, SendError> {
    let options = RemoteOptions { transport, timeout: Some(Duration::from_millis(500)), ..mock.options() };
    HttpOpener::new(options, None).open(INITIALIZE).await
}

async fn next(opened: &mut Opened) -> RemoteEvent {
    tokio::time::timeout(WAIT, opened.events.recv()).await.expect("no event").expect("events closed")
}

fn gets(mock: &HttpMock) -> usize {
    mock.requests().iter().filter(|r| r.method == "GET").count()
}

#[tokio::test]
async fn test_falls_back_on_4xx_and_non_json() {
    for setup in [|m: &HttpMock| m.initialize_status(404), |m: &HttpMock| m.initialize_status(405), |m: &HttpMock| m.initialize_html()] {
        let mock = HttpMock::start().await;
        mock.legacy_mode();
        setup(&mock);

        let mut opened = open(&mock, TransportOrder::HttpFirst).await.unwrap();
        assert!(opened.reply.contains("serverInfo"));
        opened.transport.send(CALL).await.unwrap();
        assert!(matches!(next(&mut opened).await, RemoteEvent::Message(m) if m.contains(r#""id":2"#)));
    }
}

#[tokio::test]
async fn test_no_fallback_on_auth_throttle_or_server_error() {
    for code in [401, 403, 429, 503] {
        let mock = HttpMock::start().await;
        mock.legacy_mode();
        mock.initialize_status(code);

        assert!(open(&mock, TransportOrder::HttpFirst).await.is_err(), "HTTP {code}");
        assert_eq!(gets(&mock), 0, "HTTP {code} fell back");
    }
}

// Credentials must never be POSTed to another origin
#[tokio::test]
async fn test_cross_origin_endpoint_refused() {
    let mock = HttpMock::start().await;
    mock.legacy_mode();
    mock.legacy_endpoint(Some("http://evil.example/messages"));

    let error = open(&mock, TransportOrder::SseOnly).await.err().unwrap();
    assert!(error.to_string().contains("another origin"));
}

#[tokio::test]
async fn test_legacy_failures() {
    let silent = HttpMock::start().await;
    silent.legacy_mode();
    silent.legacy_endpoint(None);
    assert!(open(&silent, TransportOrder::SseOnly).await.is_err());

    let mock = HttpMock::start().await;
    mock.legacy_mode();
    let mut opened = open(&mock, TransportOrder::SseOnly).await.unwrap();
    mock.legacy_post_status(500);
    assert!(matches!(opened.transport.send(CALL).await, Err(SendError::Status(500, _))));

    mock.drop_stream();
    assert!(matches!(next(&mut opened).await, RemoteEvent::Lost(_)));
}

#[tokio::test]
async fn test_transport_order() {
    let legacy = HttpMock::start().await;
    legacy.legacy_mode();
    open(&legacy, TransportOrder::SseFirst).await.unwrap();
    assert!(legacy.requests().iter().all(|r| r.path != "/mcp" || r.method == "GET"));
    assert!(open(&legacy, TransportOrder::HttpOnly).await.is_err());

    let streamable = HttpMock::start().await;
    streamable.no_get_stream();
    open(&streamable, TransportOrder::SseFirst).await.unwrap();
    assert!(open(&streamable, TransportOrder::SseOnly).await.is_err());
}
