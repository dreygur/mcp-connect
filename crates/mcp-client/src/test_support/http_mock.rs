//! A streamable HTTP MCP remote for transport tests.
//!
//! Tracks sessions like a real server: initialize opens one, an unknown
//! session gets 404, DELETE ends it. The GET stream stays open until the test
//! drops it, so reconnects and `Last-Event-ID` can be checked.

use crate::remote_options::RemoteOptions;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;

const PATH: &str = "/mcp";
const HOP_PATH: &str = "/hop";
const SESSION_HEADER: &str = "mcp-session-id";
const POLL: Duration = Duration::from_millis(10);

/// One HTTP request as the mock saw it; header names are lower case.
#[derive(Debug, Clone)]
pub struct Recorded {
    pub method: String,
    pub path: String,
    pub headers: HashMap<String, String>,
    pub body: String,
}

impl Recorded {
    /// The JSON-RPC method in the body, if any.
    pub fn rpc_method(&self) -> Option<String> {
        let body: Value = serde_json::from_str(&self.body).ok()?;
        body["method"].as_str().map(str::to_string)
    }
}

#[derive(Default)]
struct State {
    requests: Vec<Recorded>,
    sessions: HashSet<String>,
    next_session: u32,
    sse_extra: HashMap<String, Vec<String>>,
    sse_without_reply: HashSet<String>,
    close_after_read: HashSet<String>,
    no_get_stream: bool,
    stream: Option<mpsc::UnboundedSender<Option<String>>>,
    next_event: u32,
    hop_to: Option<String>,
    oauth: Option<OAuthState>,
    legacy: Option<Legacy>,
    init_status: Option<u16>,
    /// Body sent with `init_status`.
    init_page: Option<String>,
    init_html: bool,
}

/// The 2024-11-05 HTTP+SSE transport: GET opens the stream, POSTs go to `/messages`.
struct Legacy {
    /// The `endpoint` event's data; `None` sends no endpoint event.
    endpoint: Option<String>,
    post_status: Option<u16>,
}

const LEGACY_POST_PATH: &str = "/messages";

fn status_only(code: u16) -> String {
    response(&format!("{code} Mock"), &[], "")
}

fn init_result(message: &Value) -> Value {
    json!({
        "protocolVersion": message["params"]["protocolVersion"],
        "capabilities": {"tools": {}},
        "serverInfo": {"name": "mock", "version": "1"}
    })
}

/// Legacy POSTs are accepted with 202; replies go out on the open stream.
fn answer_legacy_post(state: &mut State, request: &Recorded) -> String {
    if let Some(code) = state.legacy.as_ref().and_then(|l| l.post_status) {
        return status_only(code);
    }
    let message: Value = serde_json::from_str(&request.body).unwrap_or(Value::Null);
    if let (Some(id), Some(method)) = (message.get("id"), message["method"].as_str()) {
        let result = if method == "initialize" { init_result(&message) } else { json!({}) };
        if let Some(stream) = &state.stream {
            let _ = stream.send(Some(format!("event: message\ndata: {}\n\n", reply(id, result))));
        }
    }
    response("202 Accepted", &[], "")
}

/// An authorization server living next to the MCP endpoint.
#[derive(Default)]
struct OAuthState {
    access: HashSet<String>,
    refresh: HashSet<String>,
    issued: u32,
    /// `grant_type` of every token request, in order.
    grants: Vec<String>,
    /// Refresh requests answered with invalid_grant.
    rejected: u32,
    reject_all_refreshes: bool,
}

impl OAuthState {
    fn issue(&mut self) -> Value {
        self.issued += 1;
        let access = format!("a{}", self.issued);
        let refresh = format!("r{}", self.issued);
        self.access.insert(access.clone());
        self.refresh.insert(refresh.clone());
        json!({"access_token": access, "token_type": "Bearer", "expires_in": 3600, "refresh_token": refresh})
    }
}

fn form(body: &str) -> HashMap<String, String> {
    url::form_urlencoded::parse(body.as_bytes()).into_owned().collect()
}

fn json_response(status: &str, body: &Value) -> String {
    response(status, &[("content-type", "application/json".to_string())], &body.to_string())
}

/// Discovery, registration and token answers; `None` when `request` is for the MCP endpoint.
fn answer_oauth(state: &mut State, base: &str, request: &Recorded) -> Option<String> {
    let oauth = state.oauth.as_mut()?;
    let path = request.path.split('?').next().unwrap_or_default();
    if path.starts_with("/.well-known/oauth-protected-resource") {
        let body = json!({"resource": format!("{base}{PATH}"), "authorization_servers": [base]});
        return Some(json_response("200 OK", &body));
    }
    if path.starts_with("/.well-known/oauth-authorization-server") || path.starts_with("/.well-known/openid-configuration") {
        let body = json!({
            "issuer": base,
            "authorization_endpoint": format!("{base}/authorize"),
            "token_endpoint": format!("{base}/token"),
            "registration_endpoint": format!("{base}/register"),
            "response_types_supported": ["code"],
            "code_challenge_methods_supported": ["S256"],
            "grant_types_supported": ["authorization_code", "refresh_token"],
            "token_endpoint_auth_methods_supported": ["none", "client_secret_post"]
        });
        return Some(json_response("200 OK", &body));
    }
    if path == "/register" {
        let mut client: Value = serde_json::from_str(&request.body).unwrap_or(json!({}));
        client["client_id"] = json!("registered-client");
        return Some(json_response("201 Created", &client));
    }
    if path == "/token" {
        let params = form(&request.body);
        let grant = params.get("grant_type").cloned().unwrap_or_default();
        oauth.grants.push(grant.clone());
        let stale = grant == "refresh_token"
            && (oauth.reject_all_refreshes || !params.get("refresh_token").is_some_and(|r| oauth.refresh.remove(r)));
        if stale {
            oauth.rejected += 1;
            return Some(json_response("400 Bad Request", &json!({"error": "invalid_grant"})));
        }
        return Some(json_response("200 OK", &oauth.issue()));
    }

    let bearer = request.headers.get("authorization").and_then(|v| v.strip_prefix("Bearer "));
    if bearer.is_some_and(|token| oauth.access.contains(token)) {
        return None;
    }
    let challenge = format!(r#"Bearer resource_metadata="{base}/.well-known/oauth-protected-resource""#);
    Some(response("401 Unauthorized", &[("www-authenticate", challenge)], ""))
}

type Shared = Arc<Mutex<State>>;

pub struct HttpMock {
    addr: SocketAddr,
    state: Shared,
}

fn response(status: &str, headers: &[(&str, String)], body: &str) -> String {
    let mut out = format!("HTTP/1.1 {status}\r\ncontent-length: {}\r\n", body.len());
    for (name, value) in headers {
        out.push_str(&format!("{name}: {value}\r\n"));
    }
    out.push_str("\r\n");
    out.push_str(body);
    out
}

fn sse_head() -> &'static str {
    "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nconnection: close\r\n\r\n"
}

fn reply(id: &Value, result: Value) -> String {
    json!({"jsonrpc": "2.0", "id": id, "result": result}).to_string()
}

async fn read_request(reader: &mut BufReader<TcpStream>) -> Option<Recorded> {
    let mut line = String::new();
    if reader.read_line(&mut line).await.ok()? == 0 {
        return None;
    }
    let mut parts = line.split_whitespace();
    let method = parts.next()?.to_string();
    let path = parts.next()?.to_string();

    let mut headers = HashMap::new();
    loop {
        let mut header = String::new();
        reader.read_line(&mut header).await.ok()?;
        if header == "\r\n" || header.is_empty() {
            break;
        }
        if let Some((name, value)) = header.split_once(':') {
            headers.insert(name.trim().to_ascii_lowercase(), value.trim().to_string());
        }
    }

    let len = headers.get("content-length").and_then(|v| v.parse().ok()).unwrap_or(0);
    let mut body = vec![0; len];
    reader.read_exact(&mut body).await.ok()?;
    Some(Recorded { method, path, headers, body: String::from_utf8_lossy(&body).into_owned() })
}

/// Holds a GET open and writes pushed events until the test drops it.
async fn serve_stream(reader: &mut BufReader<TcpStream>, state: &Shared) {
    let (tx, mut rx) = mpsc::unbounded_channel();
    let endpoint = {
        let mut state = state.lock().unwrap();
        state.stream = Some(tx);
        state.legacy.as_ref().and_then(|l| l.endpoint.clone())
    };
    let stream = reader.get_mut();
    let mut head = sse_head().to_string();
    if let Some(endpoint) = endpoint {
        head.push_str(&format!("event: endpoint\ndata: {endpoint}\n\n"));
    }
    if stream.write_all(head.as_bytes()).await.is_err() {
        return;
    }
    while let Some(Some(event)) = rx.recv().await {
        if stream.write_all(event.as_bytes()).await.is_err() {
            return;
        }
    }
}

/// The answer to a POST; `None` means drop the connection without one.
fn answer_post(state: &Shared, request: &Recorded) -> Option<(String, bool)> {
    let mut state = state.lock().unwrap();
    if request.path == HOP_PATH {
        let to = state.hop_to.clone().unwrap_or_default();
        return Some((response("307 Temporary Redirect", &[("location", to)], ""), false));
    }
    if request.path.starts_with(LEGACY_POST_PATH) {
        return Some((answer_legacy_post(&mut state, request), false));
    }

    let message: Value = serde_json::from_str(&request.body).unwrap_or(Value::Null);
    let rpc = message["method"].as_str().unwrap_or_default().to_string();
    if rpc == "initialize" {
        if let Some(code) = state.init_status {
            let page = state.init_page.clone().unwrap_or_default();
            let headers = [("content-type", "text/html".to_string())];
            return Some((response(&format!("{code} Mock"), &headers, &page), false));
        }
        if state.init_html {
            let headers = [("content-type", "text/html".to_string())];
            return Some((response("200 OK", &headers, "<html>not mcp</html>"), false));
        }
        state.next_session += 1;
        let session = format!("s{}", state.next_session);
        state.sessions.insert(session.clone());
        let headers = [("content-type", "application/json".to_string()), (SESSION_HEADER, session)];
        return Some((response("200 OK", &headers, &reply(&message["id"], init_result(&message))), false));
    }

    let session = request.headers.get(SESSION_HEADER).cloned().unwrap_or_default();
    if !state.sessions.contains(&session) {
        return Some((response("404 Not Found", &[], ""), false));
    }
    if state.close_after_read.contains(&rpc) {
        return None;
    }
    let Some(id) = message.get("id") else {
        return Some((response("202 Accepted", &[], ""), false));
    };

    let final_reply = reply(id, json!({}));
    let mut events: Vec<String> = state.sse_extra.get(&rpc).cloned().unwrap_or_default();
    if state.sse_without_reply.contains(&rpc) {
        return Some((sse_body(&events), true));
    }
    if !events.is_empty() {
        events.push(final_reply);
        return Some((sse_body(&events), true));
    }
    let headers = [("content-type", "application/json".to_string())];
    Some((response("200 OK", &headers, &final_reply), false))
}

fn sse_body(messages: &[String]) -> String {
    let mut out = sse_head().to_string();
    for message in messages {
        out.push_str(&format!("event: message\ndata: {message}\n\n"));
    }
    out
}

async fn serve_conn(stream: TcpStream, state: Shared, base: String) {
    let mut reader = BufReader::new(stream);
    while let Some(request) = read_request(&mut reader).await {
        state.lock().unwrap().requests.push(request.clone());

        let oauth = answer_oauth(&mut state.lock().unwrap(), &base, &request);
        if let Some(text) = oauth {
            if reader.get_mut().write_all(text.as_bytes()).await.is_err() {
                return;
            }
            continue;
        }

        let out = match request.method.as_str() {
            "GET" if state.lock().unwrap().no_get_stream => (response("405 Method Not Allowed", &[], ""), false),
            "GET" => return serve_stream(&mut reader, &state).await,
            "DELETE" => {
                let session = request.headers.get(SESSION_HEADER).cloned().unwrap_or_default();
                state.lock().unwrap().sessions.remove(&session);
                (response("200 OK", &[], ""), false)
            }
            _ => match answer_post(&state, &request) {
                Some(out) => out,
                None => return,
            },
        };

        let (text, close) = out;
        if reader.get_mut().write_all(text.as_bytes()).await.is_err() || close {
            return;
        }
    }
}

impl HttpMock {
    /// Starts the mock on a free local port.
    pub async fn start() -> HttpMock {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind mock");
        let addr = listener.local_addr().expect("mock address");
        let state: Shared = Default::default();
        let accept_state = Arc::clone(&state);
        let base = format!("http://{addr}");
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                tokio::spawn(serve_conn(stream, Arc::clone(&accept_state), base.clone()));
            }
        });
        HttpMock { addr, state }
    }

    pub fn url(&self) -> String {
        format!("http://{}{PATH}", self.addr)
    }

    /// A URL on this mock that redirects to `to`.
    pub fn hop_url(&self, to: &str) -> String {
        self.state.lock().unwrap().hop_to = Some(to.to_string());
        format!("http://{}{HOP_PATH}", self.addr)
    }

    pub fn options(&self) -> RemoteOptions {
        RemoteOptions { url: self.url(), ..RemoteOptions::default() }
    }

    pub fn requests(&self) -> Vec<Recorded> {
        self.state.lock().unwrap().requests.clone()
    }

    /// Waits until `count` requests with HTTP method `method` arrived.
    pub async fn wait_for(&self, method: &str, count: usize) -> Vec<Recorded> {
        loop {
            let seen: Vec<_> = self.requests().into_iter().filter(|r| r.method == method).collect();
            if seen.len() >= count {
                return seen;
            }
            tokio::time::sleep(POLL).await;
        }
    }

    /// Replies to `rpc` with an SSE body: `extra` messages, then the reply.
    pub fn sse_reply(&self, rpc: &str, extra: Vec<String>) {
        self.state.lock().unwrap().sse_extra.insert(rpc.to_string(), extra);
    }

    /// Replies to `rpc` with an SSE body that ends before the reply.
    pub fn sse_without_reply(&self, rpc: &str, extra: Vec<String>) {
        let mut state = self.state.lock().unwrap();
        state.sse_extra.insert(rpc.to_string(), extra);
        state.sse_without_reply.insert(rpc.to_string());
    }

    /// Reads a request for `rpc`, then closes the connection without answering.
    pub fn close_after_read(&self, rpc: &str) {
        self.state.lock().unwrap().close_after_read.insert(rpc.to_string());
    }

    pub fn no_get_stream(&self) {
        self.state.lock().unwrap().no_get_stream = true;
    }

    /// Sends a message on the open GET stream, with the next event id.
    pub fn push_event(&self, data: &str) {
        let mut state = self.state.lock().unwrap();
        state.next_event += 1;
        let event = format!("id: e{}\ndata: {data}\n\n", state.next_event);
        if let Some(stream) = &state.stream {
            let _ = stream.send(Some(event));
        }
    }

    /// Closes the GET stream, as an idle proxy would.
    pub fn drop_stream(&self) {
        if let Some(stream) = self.state.lock().unwrap().stream.take() {
            let _ = stream.send(None);
        }
    }

    /// Forgets every session, so the next request gets 404.
    pub fn expire_sessions(&self) {
        self.state.lock().unwrap().sessions.clear();
    }

    /// Speaks only the legacy transport: the streamable initialize gets 405.
    pub fn legacy_mode(&self) {
        let mut state = self.state.lock().unwrap();
        state.legacy = Some(Legacy { endpoint: Some(format!("{LEGACY_POST_PATH}?sessionId=l1")), post_status: None });
        state.init_status = Some(405);
    }

    /// Sets the legacy `endpoint` event's data; `None` sends none.
    pub fn legacy_endpoint(&self, endpoint: Option<&str>) {
        if let Some(legacy) = self.state.lock().unwrap().legacy.as_mut() {
            legacy.endpoint = endpoint.map(str::to_string);
        }
    }

    /// Every legacy POST gets this status.
    pub fn legacy_post_status(&self, code: u16) {
        if let Some(legacy) = self.state.lock().unwrap().legacy.as_mut() {
            legacy.post_status = Some(code);
        }
    }

    /// The streamable initialize gets this status.
    pub fn initialize_status(&self, code: u16) {
        self.state.lock().unwrap().init_status = Some(code);
    }

    /// The streamable initialize gets `code` with `page` as its body.
    pub fn initialize_error_page(&self, code: u16, page: &str) {
        let mut state = self.state.lock().unwrap();
        state.init_status = Some(code);
        state.init_page = Some(page.to_string());
    }

    /// The streamable initialize gets an HTML page.
    pub fn initialize_html(&self) {
        let mut state = self.state.lock().unwrap();
        state.init_html = true;
        state.init_status = None;
    }

    /// Requires a bearer token, served by an authorization server on this mock.
    pub fn require_oauth(&self) {
        self.state.lock().unwrap().oauth = Some(OAuthState::default());
    }

    /// Revokes every access token, so the next request gets 401.
    pub fn expire_tokens(&self) {
        if let Some(oauth) = self.state.lock().unwrap().oauth.as_mut() {
            oauth.access.clear();
        }
    }

    /// Answers every refresh with invalid_grant, so only a sign in helps.
    pub fn reject_refreshes(&self) {
        if let Some(oauth) = self.state.lock().unwrap().oauth.as_mut() {
            oauth.reject_all_refreshes = true;
        }
    }

    /// Refresh requests answered with invalid_grant so far.
    pub fn rejected_refreshes(&self) -> u32 {
        self.state.lock().unwrap().oauth.as_ref().map_or(0, |o| o.rejected)
    }

    /// `grant_type` of every token request so far.
    pub fn token_grants(&self) -> Vec<String> {
        self.state.lock().unwrap().oauth.as_ref().map(|o| o.grants.clone()).unwrap_or_default()
    }
}

/// Completes sign in the way a user would: follows the authorize URL's redirect.
#[derive(Default)]
pub struct MockBrowser {
    opened: Mutex<Vec<String>>,
}

impl MockBrowser {
    /// Every authorize URL opened so far.
    pub fn opened(&self) -> Vec<String> {
        self.opened.lock().unwrap().clone()
    }
}

impl crate::oauth::BrowserOpener for MockBrowser {
    fn open(&self, url: &str) {
        self.opened.lock().unwrap().push(url.to_string());
        let parsed = url::Url::parse(url).expect("authorize URL");
        let query: HashMap<String, String> = parsed.query_pairs().into_owned().collect();
        let callback = format!("{}?code=code1&state={}", query["redirect_uri"], query["state"]);
        tokio::spawn(async move {
            tokio::time::sleep(POLL).await;
            let _ = reqwest::get(callback).await;
        });
    }
}
