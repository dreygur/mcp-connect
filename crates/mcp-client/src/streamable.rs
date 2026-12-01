//! Streamable HTTP transport (MCP 2025-06-18), passing JSON text untouched.
//!
//! Every message is its own POST. Whatever the remote streams back, replies,
//! progress, requests to the client, all of it becomes a `RemoteEvent`.

use crate::oauth::OAuthSession;
use crate::remote::{Opened, Opener, RemoteEvent, RemoteTransport, SendError};
use crate::remote_options::{RemoteOptions, TransportOrder};
use async_trait::async_trait;
use futures::StreamExt;
use reqwest::header::{ACCEPT, CONTENT_TYPE, USER_AGENT};
use reqwest::{Client, RequestBuilder, Response, StatusCode};
use serde_json::Value;
use sse_stream::SseByteStream;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::mpsc;
use tracing::debug;

const SESSION_HEADER: &str = "Mcp-Session-Id";
const VERSION_HEADER: &str = "MCP-Protocol-Version";
const LAST_EVENT_HEADER: &str = "Last-Event-ID";
const JSON: &str = "application/json";
const EVENT_STREAM: &str = "text/event-stream";
const POST_ACCEPT: &str = "application/json, text/event-stream";
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_REDIRECTS: usize = 10;
/// Attempts for a message whose connection never opened.
const SEND_ATTEMPTS: usize = 3;
const STREAM_RETRY: Duration = Duration::from_secs(1);
const EVENT_BUFFER: usize = 256;
const INITIALIZED: &str = "notifications/initialized";
const NO_INIT_REPLY: &str = "no reply to initialize";
/// Bytes of a remote's error body kept in an error message.
const MAX_ERROR_BODY: usize = 200;
const TRUNCATED: &str = " (truncated)";

/// Adds the current OAuth token, when the remote uses OAuth and has one.
pub(crate) async fn with_token(request: RequestBuilder, oauth: Option<&Arc<OAuthSession>>) -> RequestBuilder {
    let Some(oauth) = oauth else { return request };
    match oauth.token().await {
        Some(token) => request.bearer_auth(token),
        None => request,
    }
}

/// Static headers and the user agent, for both transports.
pub(crate) fn with_static_headers(mut request: RequestBuilder, options: &RemoteOptions) -> RequestBuilder {
    for (name, value) in &options.headers {
        request = request.header(name, value);
    }
    if let Some(agent) = &options.user_agent {
        request = request.header(USER_AGENT, agent);
    }
    request
}

/// Removes every `<tag ...>...</tag>` block; their text is CSS or code, not words.
fn drop_blocks(html: &str, tag: &str) -> String {
    let lower = html.to_ascii_lowercase();
    let (open, close) = (format!("<{tag}"), format!("</{tag}>"));
    let mut out = String::new();
    let mut at = 0;
    while let Some(start) = lower[at..].find(&open).map(|i| at + i) {
        out.push_str(&html[at..start]);
        at = match lower[start..].find(&close) {
            Some(end) => start + end + close.len(),
            None => html.len(),
        };
    }
    out.push_str(&html[at..]);
    out
}

/// A short, tag free excerpt of an error body. A wrong URL often answers
/// with a whole web page, which would otherwise land in the IDE's error.
pub(crate) fn body_excerpt(body: &str) -> String {
    let body = drop_blocks(body, "style");
    let body = drop_blocks(&body, "script");
    let mut text = String::new();
    let mut in_tag = false;
    for c in body.chars() {
        match c {
            '<' => in_tag = true,
            '>' => {
                in_tag = false;
                text.push(' ');
            }
            _ if !in_tag => text.push(c),
            _ => {}
        }
    }

    let words = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if words.len() <= MAX_ERROR_BODY {
        return words;
    }
    let mut cut = MAX_ERROR_BODY - TRUNCATED.len();
    while !words.is_char_boundary(cut) {
        cut -= 1;
    }
    format!("{}{TRUNCATED}", &words[..cut])
}

pub(crate) fn same_origin(a: &reqwest::Url, b: &reqwest::Url) -> bool {
    a.scheme() == b.scheme() && a.host_str() == b.host_str() && a.port_or_known_default() == b.port_or_known_default()
}

/// Redirects that change origin are refused, so headers never reach another host.
pub(crate) fn http_client() -> Result<Client, SendError> {
    let policy = reqwest::redirect::Policy::custom(|attempt| {
        let first = attempt.previous().first().cloned();
        match first {
            Some(first) if !same_origin(&first, attempt.url()) => attempt.stop(),
            _ if attempt.previous().len() >= MAX_REDIRECTS => attempt.stop(),
            _ => attempt.follow(),
        }
    });
    Client::builder()
        .connect_timeout(CONNECT_TIMEOUT)
        .redirect(policy)
        .build()
        .map_err(|e| SendError::Other(format!("HTTP client: {e}")))
}

pub(crate) fn request_id(text: &str) -> Option<Value> {
    let message: Value = serde_json::from_str(text).ok()?;
    message.get("method")?;
    message.get("id").cloned()
}

pub(crate) fn is_reply_to(text: &str, id: &Value) -> bool {
    serde_json::from_str::<Value>(text)
        .map(|m| m.get("method").is_none() && m.get("id") == Some(id))
        .unwrap_or(false)
}

fn is_initialized(text: &str) -> bool {
    serde_json::from_str::<Value>(text)
        .map(|m| m["method"] == INITIALIZED)
        .unwrap_or(false)
}

pub(crate) fn content_type(response: &Response) -> String {
    response
        .headers()
        .get(CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default()
        .to_string()
}

/// One streamable HTTP session with a remote.
pub struct StreamableHttp {
    client: Client,
    options: RemoteOptions,
    session: Mutex<Option<String>>,
    version: Mutex<Option<String>>,
    last_event_id: Mutex<Option<String>>,
    events: mpsc::Sender<RemoteEvent>,
    stream_started: AtomicBool,
    closed: AtomicBool,
    oauth: Option<Arc<OAuthSession>>,
}

impl StreamableHttp {
    async fn authorize(&self, request: RequestBuilder) -> RequestBuilder {
        with_token(request, self.oauth.as_ref()).await
    }

    /// The 401 rule: refresh once and retry; if that fails, sign in and retry.
    async fn post(&self, text: &str, sink: &mpsc::Sender<RemoteEvent>) -> Result<(), SendError> {
        let first = self.post_unauthorized(text, sink).await;
        let (Err(SendError::Unauthorized(_)), Some(oauth)) = (&first, &self.oauth) else {
            return first;
        };

        if oauth.refresh().await {
            match self.post_unauthorized(text, sink).await {
                Err(SendError::Unauthorized(_)) => {}
                other => return other,
            }
        }
        oauth.sign_in().await.map_err(SendError::Unauthorized)?;
        self.post_unauthorized(text, sink).await
    }

    fn with_headers(&self, request: RequestBuilder) -> RequestBuilder {
        let mut request = with_static_headers(request, &self.options);
        if let Some(session) = self.session.lock().unwrap().clone() {
            request = request.header(SESSION_HEADER, session);
        }
        if let Some(version) = self.version.lock().unwrap().clone() {
            request = request.header(VERSION_HEADER, version);
        }
        request
    }

    /// POSTs once more only while the connection never opened.
    async fn post_once(&self, text: &str) -> Result<Response, SendError> {
        let mut last_error = String::new();
        for _ in 0..SEND_ATTEMPTS {
            let request = self
                .with_headers(self.client.post(&self.options.url))
                .header(CONTENT_TYPE, JSON)
                .header(ACCEPT, POST_ACCEPT)
                .body(text.to_string());
            let request = self.authorize(request).await;
            match request.send().await {
                Ok(response) => return Ok(response),
                Err(e) if e.is_connect() => last_error = e.to_string(),
                Err(e) => return Err(SendError::Other(e.to_string())),
            }
        }
        Err(SendError::NeverSent(last_error))
    }

    async fn check_status(&self, response: Response) -> Result<Response, SendError> {
        let status = response.status();
        if status.is_success() {
            return Ok(response);
        }
        if status == StatusCode::NOT_FOUND && self.session.lock().unwrap().take().is_some() {
            return Err(SendError::SessionExpired);
        }
        if status == StatusCode::UNAUTHORIZED {
            return Err(SendError::Unauthorized("the remote requires sign in".to_string()));
        }
        let body = response.text().await.unwrap_or_default();
        Err(SendError::Status(status.as_u16(), body_excerpt(&body)))
    }

    /// POSTs one message and hands every message that comes back to `sink`.
    async fn post_unauthorized(&self, text: &str, sink: &mpsc::Sender<RemoteEvent>) -> Result<(), SendError> {
        let response = self.check_status(self.post_once(text).await?).await?;
        if let Some(session) = response.headers().get(SESSION_HEADER).and_then(|v| v.to_str().ok()) {
            *self.session.lock().unwrap() = Some(session.to_string());
        }
        if response.status() == StatusCode::ACCEPTED {
            return Ok(());
        }

        let expected = request_id(text);
        if !content_type(&response).starts_with(EVENT_STREAM) {
            let body = response.text().await.map_err(|e| SendError::Other(e.to_string()))?;
            if !body.trim().is_empty() {
                let _ = sink.send(RemoteEvent::Message(body)).await;
            }
            return Ok(());
        }

        let mut replied = expected.is_none();
        let mut stream = SseByteStream::new(response.bytes_stream());
        while let Some(event) = stream.next().await {
            let Ok(event) = event else { break };
            let Some(data) = event.data else { continue };
            if let Some(id) = &expected {
                replied |= is_reply_to(&data, id);
            }
            let _ = sink.send(RemoteEvent::Message(data)).await;
        }
        if replied {
            Ok(())
        } else {
            Err(SendError::Other("stream ended before reply".to_string()))
        }
    }

    async fn open_stream(&self) -> Option<Response> {
        let request = self.with_headers(self.client.get(&self.options.url)).header(ACCEPT, EVENT_STREAM);
        let mut request = self.authorize(request).await;
        if let Some(last) = self.last_event_id.lock().unwrap().clone() {
            request = request.header(LAST_EVENT_HEADER, last);
        }
        let response = request.send().await.ok()?;
        if !response.status().is_success() || !content_type(&response).starts_with(EVENT_STREAM) {
            debug!("no server stream: HTTP {}", response.status());
            return None;
        }
        Some(response)
    }

    /// Reads the GET stream for messages the remote sends on its own; reopens it
    /// with `Last-Event-ID` when it ends. A 405 means the server has none.
    fn spawn_server_stream(self: &Arc<Self>) {
        if self.stream_started.swap(true, Ordering::SeqCst) {
            return;
        }
        let this = Arc::clone(self);
        tokio::spawn(async move {
            while !this.closed.load(Ordering::Relaxed) {
                let Some(response) = this.open_stream().await else { return };
                let mut stream = SseByteStream::new(response.bytes_stream());
                while let Some(Ok(event)) = stream.next().await {
                    if let Some(id) = event.id {
                        *this.last_event_id.lock().unwrap() = Some(id);
                    }
                    if let Some(data) = event.data {
                        let _ = this.events.send(RemoteEvent::Message(data)).await;
                    }
                }
                tokio::time::sleep(STREAM_RETRY).await;
            }
        });
    }
}

/// The handle the relay holds; the server stream needs its own `Arc`.
struct Handle(Arc<StreamableHttp>);

#[async_trait]
impl RemoteTransport for Handle {
    async fn send(&self, text: &str) -> Result<(), SendError> {
        self.0.post(text, &self.0.events).await?;
        if is_initialized(text) {
            self.0.spawn_server_stream();
        }
        Ok(())
    }

    fn set_protocol_version(&self, version: &str) {
        *self.0.version.lock().unwrap() = Some(version.to_string());
    }

    async fn close(&self) {
        self.0.closed.store(true, Ordering::Relaxed);
        let Some(session) = self.0.session.lock().unwrap().take() else { return };
        let request = self.0.client.delete(&self.0.options.url).header(SESSION_HEADER, session);
        if let Err(e) = self.0.with_headers(request).send().await {
            debug!("session DELETE failed: {e}");
        }
    }
}

/// Opens remotes over streamable HTTP.
pub struct HttpOpener {
    options: RemoteOptions,
    oauth: Option<Arc<OAuthSession>>,
}

impl HttpOpener {
    /// `oauth` is `None` when the remote takes static headers or no auth.
    pub fn new(options: RemoteOptions, oauth: Option<Arc<OAuthSession>>) -> Self {
        Self { options, oauth }
    }
}

async fn open_streamable(
    options: &RemoteOptions,
    oauth: Option<Arc<OAuthSession>>,
    initialize: &str,
) -> Result<Opened, SendError> {
    let (events_tx, events) = mpsc::channel(EVENT_BUFFER);
    let transport = Arc::new(StreamableHttp {
        client: http_client()?,
        options: options.clone(),
        session: Mutex::new(None),
        version: Mutex::new(None),
        last_event_id: Mutex::new(None),
        events: events_tx.clone(),
        stream_started: AtomicBool::new(false),
        closed: AtomicBool::new(false),
        oauth,
    });

    // The initialize reply is returned, not queued; anything before it is an event
    let (init_tx, mut init_rx) = mpsc::channel(EVENT_BUFFER);
    transport.post(initialize, &init_tx).await?;
    drop(init_tx);

    let id = request_id(initialize).unwrap_or(Value::Null);
    let mut reply = None;
    while let Some(RemoteEvent::Message(text)) = init_rx.recv().await {
        if reply.is_none() && is_reply_to(&text, &id) {
            reply = Some(text);
        } else {
            let _ = events_tx.send(RemoteEvent::Message(text)).await;
        }
    }
    let reply = reply.ok_or_else(|| SendError::Other(NO_INIT_REPLY.to_string()))?;

    Ok(Opened { transport: Arc::new(Handle(transport)), events, reply })
}

/// The spec's backwards compatibility rule: a 4xx other than 401 and 403
/// (typically 404 or 405), or a body that is neither JSON nor SSE, means the
/// remote may speak the legacy transport. Throttling and auth errors do not.
fn may_be_other_transport(error: &SendError) -> bool {
    match error {
        SendError::Status(code, _) => (400..500).contains(code) && ![403, 429].contains(code),
        SendError::Other(reason) => reason == NO_INIT_REPLY || reason == crate::legacy_sse::NOT_EVENT_STREAM,
        _ => false,
    }
}

#[async_trait]
impl Opener for HttpOpener {
    async fn open(&self, initialize: &str) -> Result<Opened, SendError> {
        let streamable = || open_streamable(&self.options, self.oauth.clone(), initialize);
        let legacy = || crate::legacy_sse::open_legacy(&self.options, self.oauth.clone(), initialize);

        match self.options.transport {
            TransportOrder::HttpOnly => streamable().await,
            TransportOrder::SseOnly => legacy().await,
            TransportOrder::HttpFirst => match streamable().await {
                Err(e) if may_be_other_transport(&e) => {
                    debug!("streamable HTTP refused ({e}); trying legacy SSE");
                    legacy().await
                }
                other => other,
            },
            TransportOrder::SseFirst => match legacy().await {
                Err(e) if may_be_other_transport(&e) => {
                    debug!("legacy SSE refused ({e}); trying streamable HTTP");
                    streamable().await
                }
                other => other,
            },
        }
    }
}
