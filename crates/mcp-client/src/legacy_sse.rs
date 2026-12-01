//! The 2024-11-05 HTTP+SSE transport, for remotes that speak nothing newer.
//!
//!   GET  <url>       event stream: `endpoint` first, then one `message` per JSON-RPC message
//!   POST <endpoint>  each outgoing message; the answer comes on the stream
//!
//! The endpoint must share the URL's origin, so credentials never go elsewhere.

use crate::oauth::OAuthSession;
use crate::remote::{Opened, RemoteEvent, RemoteTransport, SendError};
use crate::remote_options::RemoteOptions;
use crate::streamable::{
    body_excerpt, content_type, http_client, is_reply_to, request_id, same_origin, with_static_headers,
    with_token,
};
use async_trait::async_trait;
use futures::StreamExt;
use reqwest::header::{ACCEPT, CONTENT_TYPE};
use reqwest::{Client, RequestBuilder, Response, StatusCode, Url};
use serde_json::Value;
use sse_stream::SseByteStream;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

const EVENT_STREAM: &str = "text/event-stream";
const JSON: &str = "application/json";
const ENDPOINT_EVENT: &str = "endpoint";
const MESSAGE_EVENT: &str = "message";
/// Wait for the endpoint event and the initialize reply when `--timeout` is unset.
const DEFAULT_CONNECT_WAIT: Duration = Duration::from_secs(30);
const EVENT_BUFFER: usize = 256;
pub(crate) const NOT_EVENT_STREAM: &str = "not an event stream";

struct LegacySse {
    client: Client,
    options: RemoteOptions,
    endpoint: Url,
    oauth: Option<Arc<OAuthSession>>,
    reader: Mutex<Option<JoinHandle<()>>>,
}

/// Sends a request, applying the 401 rule once: refresh, else sign in.
async fn send_authorized(
    oauth: Option<&Arc<OAuthSession>>,
    build: impl Fn() -> RequestBuilder,
) -> Result<Response, SendError> {
    let response = with_token(build(), oauth).await.send().await.map_err(|e| SendError::Other(e.to_string()))?;
    let (StatusCode::UNAUTHORIZED, Some(oauth)) = (response.status(), oauth) else {
        return Ok(response);
    };
    if !oauth.refresh().await {
        oauth.sign_in().await.map_err(SendError::Unauthorized)?;
    }
    with_token(build(), Some(oauth)).await.send().await.map_err(|e| SendError::Other(e.to_string()))
}

async fn check(response: Response) -> Result<Response, SendError> {
    let status = response.status();
    if status.is_success() {
        return Ok(response);
    }
    if status == StatusCode::UNAUTHORIZED {
        return Err(SendError::Unauthorized("the remote requires sign in".to_string()));
    }
    let body = response.text().await.unwrap_or_default();
    Err(SendError::Status(status.as_u16(), body_excerpt(&body)))
}

/// The POST URL from the `endpoint` event, refused if it leaves the origin.
fn resolve_endpoint(base: &Url, data: &str) -> Result<Url, SendError> {
    let endpoint = base.join(data.trim()).map_err(|e| SendError::Other(format!("bad endpoint {data:?}: {e}")))?;
    if !same_origin(base, &endpoint) {
        return Err(SendError::Other(format!(
            "endpoint {endpoint} is on another origin than {base}; refusing to send credentials there"
        )));
    }
    Ok(endpoint)
}

#[async_trait]
impl RemoteTransport for LegacySse {
    async fn send(&self, text: &str) -> Result<(), SendError> {
        let build = || {
            with_static_headers(self.client.post(self.endpoint.clone()), &self.options)
                .header(CONTENT_TYPE, JSON)
                .body(text.to_string())
        };
        check(send_authorized(self.oauth.as_ref(), build).await?).await.map(|_| ())
    }

    // The legacy transport has no version header
    fn set_protocol_version(&self, _version: &str) {}

    async fn close(&self) {
        if let Some(reader) = self.reader.lock().unwrap().take() {
            reader.abort();
        }
    }
}

/// Opens the stream, waits for its endpoint, sends the initialize and waits for the reply.
pub(crate) async fn open_legacy(
    options: &RemoteOptions,
    oauth: Option<Arc<OAuthSession>>,
    initialize: &str,
) -> Result<Opened, SendError> {
    let client = http_client()?;
    let base = Url::parse(&options.url).map_err(|e| SendError::Other(format!("bad URL: {e}")))?;
    let wait = options.timeout.unwrap_or(DEFAULT_CONNECT_WAIT);

    let get = || with_static_headers(client.get(base.clone()), options).header(ACCEPT, EVENT_STREAM);
    let response = check(send_authorized(oauth.as_ref(), get).await?).await?;
    if !content_type(&response).starts_with(EVENT_STREAM) {
        return Err(SendError::Other(NOT_EVENT_STREAM.to_string()));
    }

    let mut stream = SseByteStream::new(response.bytes_stream());
    let endpoint = tokio::time::timeout(wait, async {
        while let Some(Ok(event)) = stream.next().await {
            if event.event.as_deref() == Some(ENDPOINT_EVENT) {
                return event.data;
            }
        }
        None
    })
    .await
    .ok()
    .flatten()
    .ok_or_else(|| SendError::Other("no endpoint event from the legacy SSE stream".to_string()))?;
    let endpoint = resolve_endpoint(&base, &endpoint)?;

    // Every message event, in order, until the stream ends
    let (raw_tx, mut raw_rx) = mpsc::channel(EVENT_BUFFER);
    let reader = tokio::spawn(async move {
        while let Some(Ok(event)) = stream.next().await {
            let is_message = event.event.as_deref().is_none_or(|e| e == MESSAGE_EVENT);
            if let (true, Some(data)) = (is_message, event.data) {
                if raw_tx.send(RemoteEvent::Message(data)).await.is_err() {
                    return;
                }
            }
        }
        let _ = raw_tx.send(RemoteEvent::Lost("legacy SSE stream ended".to_string())).await;
    });

    let transport = Arc::new(LegacySse { client, options: options.clone(), endpoint, oauth, reader: Mutex::new(Some(reader)) });
    transport.send(initialize).await?;

    let id = request_id(initialize).unwrap_or(Value::Null);
    let mut early = Vec::new();
    let reply = tokio::time::timeout(wait, async {
        while let Some(event) = raw_rx.recv().await {
            match event {
                RemoteEvent::Message(text) if is_reply_to(&text, &id) => return Some(text),
                other => early.push(other),
            }
        }
        None
    })
    .await
    .ok()
    .flatten()
    .ok_or_else(|| SendError::Other("no reply to initialize on the legacy SSE stream".to_string()))?;

    let (events_tx, events) = mpsc::channel(EVENT_BUFFER);
    tokio::spawn(async move {
        for event in early {
            let _ = events_tx.send(event).await;
        }
        while let Some(event) = raw_rx.recv().await {
            if events_tx.send(event).await.is_err() {
                return;
            }
        }
    });

    Ok(Opened { transport, events, reply })
}
