//! Relays raw JSON-RPC between the IDE on stdio and one remote.
//!
//!   IDE --stdin-->  read loop --spawned send per request--> RemoteTransport
//!   IDE <--stdout-- writer task <-- events task <---------- remote events
//!
//! Text is forwarded as received; a copy is parsed only to read the few
//! fields the relay acts on, so unknown methods and fields pass untouched.

use crate::log_layer::{LogSink, WRITER_TARGET};
use crate::pending::Pending;
use crate::relay_error::{parse_error, remote_lost, send_failed, timed_out};
use mcp_client::remote::{Opener, RemoteEvent, RemoteTransport, SendError};
use serde_json::{json, Value};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::sync::mpsc;
use tracing::{debug, warn};

const INITIALIZE: &str = "initialize";
const INITIALIZED: &str = "notifications/initialized";
const INITIALIZED_LINE: &str = r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#;
const PING: &str = "ping";
const CANCELLED: &str = "notifications/cancelled";
const PROGRESS: &str = "notifications/progress";
const SET_LEVEL: &str = "logging/setLevel";

/// What the relay needs besides its streams and opener.
pub struct RelayOptions {
    /// Remote URL, named in sign in errors.
    pub url: String,
    /// Per request limit for remote replies; none by default.
    pub timeout: Option<Duration>,
    pub log: LogSink,
}

/// Why the relay stopped.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExitReason {
    Eof,
    Signal,
    RemoteLost(String),
}

#[derive(Debug, thiserror::Error)]
pub enum RelayError {
    #[error("IO: {0}")]
    Io(#[from] std::io::Error),
}

type Out = mpsc::UnboundedSender<String>;

/// Removes raw line breaks; in valid JSON they are only whitespace outside strings.
fn one_line(text: &str) -> String {
    text.replace(['\r', '\n'], "")
}

fn local_ping_reply(id: &Value) -> String {
    json!({"jsonrpc": "2.0", "id": id, "result": {}}).to_string()
}

fn cancel_line(id: &Value) -> String {
    json!({"jsonrpc": "2.0", "method": CANCELLED, "params": {"requestId": id, "reason": "timed out"}})
        .to_string()
}

fn method(message: &Value) -> Option<&str> {
    message.get("method").and_then(Value::as_str)
}

fn is_request(message: &Value) -> bool {
    method(message).is_some() && message.get("id").is_some()
}

/// The one task that writes stdout. Tasks keep clones of its sender, so it
/// stops on an explicit close, after writing what is already queued.
struct Writer {
    close: tokio::sync::oneshot::Sender<()>,
    task: tokio::task::JoinHandle<()>,
}

impl Writer {
    async fn finish(self) {
        let _ = self.close.send(());
        let _ = self.task.await;
    }
}

async fn write_line<W: AsyncWrite + Unpin>(stdout: &mut W, line: &str) -> std::io::Result<()> {
    stdout.write_all(line.as_bytes()).await?;
    stdout.write_all(b"\n").await?;
    stdout.flush().await
}

fn spawn_writer<W>(mut stdout: W) -> (Out, Writer)
where
    W: AsyncWrite + Unpin + Send + 'static,
{
    let (tx, mut rx) = mpsc::unbounded_channel::<String>();
    let (close, mut closed) = tokio::sync::oneshot::channel::<()>();
    let task = tokio::spawn(async move {
        loop {
            let line = tokio::select! {
                biased;
                Some(line) = rx.recv() => line,
                _ = &mut closed => break,
            };
            if let Err(e) = write_line(&mut stdout, &line).await {
                debug!(target: WRITER_TARGET, "stdout closed: {e}");
                return;
            }
        }
        while let Ok(line) = rx.try_recv() {
            if write_line(&mut stdout, &line).await.is_err() {
                return;
            }
        }
    });
    (tx, Writer { close, task })
}

/// Remote requests wait here until the IDE has sent `initialized`.
#[derive(Default)]
struct Held {
    ready: bool,
    lines: Vec<String>,
}

/// State shared by the read loop, request tasks and the events task.
struct Session {
    out: Out,
    remote: Arc<dyn RemoteTransport>,
    pending: Pending,
    held: Mutex<Held>,
    log: LogSink,
    url: String,
    timeout: Option<Duration>,
    /// The IDE's initialize, replayed when the remote drops the session.
    init_text: String,
    /// Restarts done so far; a failure from an older generation needs no new one.
    generation: tokio::sync::Mutex<u64>,
    lost: mpsc::UnboundedSender<String>,
    stopping: AtomicBool,
}

impl Session {
    fn write(&self, line: String) {
        let _ = self.out.send(line);
    }

    fn release_held(&self) {
        let mut held = self.held.lock().unwrap();
        held.ready = true;
        for line in held.lines.drain(..) {
            let _ = self.out.send(line);
        }
    }

    /// One new session for everyone who saw the old one expire.
    async fn restart(&self, seen: u64) -> Result<(), SendError> {
        let mut generation = self.generation.lock().await;
        if *generation != seen {
            return Ok(());
        }
        self.remote.send(&self.init_text).await?;
        self.remote.send(INITIALIZED_LINE).await?;
        *generation += 1;
        warn!("remote session expired; started a new one");
        Ok(())
    }

    /// Sends one message, restarting the session once if it expired.
    async fn deliver(&self, text: &str) -> Result<(), SendError> {
        let seen = *self.generation.lock().await;
        match self.remote.send(text).await {
            Err(SendError::SessionExpired) => {
                if let Err(e) = self.restart(seen).await {
                    let _ = self.lost.send(format!("session restart failed: {e}"));
                    return Err(e);
                }
                self.remote.send(text).await
            }
            other => other,
        }
    }
}

fn spawn_timer(session: &Arc<Session>, id: Value, touched: Arc<tokio::sync::Notify>, limit: Duration) {
    let session = Arc::clone(session);
    tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = tokio::time::sleep(limit) => break,
                _ = touched.notified() => continue,
            }
        }
        if !session.pending.take(&id) {
            return;
        }
        session.write(timed_out(&id, limit));
        let _ = session.remote.send(&cancel_line(&id)).await;
    });
}

fn spawn_request(session: &Arc<Session>, line: String, message: &Value) {
    let id = message["id"].clone();
    let token = message.pointer("/params/_meta/progressToken");
    let touched = session.pending.insert(&id, token);
    if let Some(limit) = session.timeout {
        spawn_timer(session, id.clone(), touched, limit);
    }

    let session = Arc::clone(session);
    tokio::spawn(async move {
        if let Err(e) = session.deliver(&line).await {
            if session.pending.take(&id) {
                session.write(send_failed(&id, &e, &session.url));
            }
        }
    });
}

/// Handles one line from the IDE once the remote is open.
async fn from_ide(session: &Arc<Session>, line: &str) {
    let Ok(message) = serde_json::from_str::<Value>(line) else {
        session.write(parse_error());
        return;
    };

    match method(&message) {
        Some(PING) if message.get("id").is_some() => {
            session.write(local_ping_reply(&message["id"]));
            return;
        }
        Some(SET_LEVEL) => {
            if let Some(level) = message.pointer("/params/level").and_then(Value::as_str) {
                session.log.set_level(level);
            }
        }
        Some(CANCELLED) => {
            if let Some(id) = message.pointer("/params/requestId") {
                session.pending.take(id);
            }
        }
        _ => {}
    }

    if is_request(&message) {
        spawn_request(session, line.to_string(), &message);
        return;
    }

    // Notifications, batches and the IDE's answers keep their order
    if let Err(e) = session.deliver(line).await {
        debug!("send failed: {e}");
    }
    if method(&message) == Some(INITIALIZED) {
        session.release_held();
    }
}

/// Handles one message from the remote.
async fn from_remote(session: &Arc<Session>, text: &str) {
    let line = one_line(text);
    let Ok(message) = serde_json::from_str::<Value>(&line) else {
        session.write(line);
        return;
    };

    match method(&message) {
        Some(PING) if message.get("id").is_some() => {
            let _ = session.remote.send(&local_ping_reply(&message["id"])).await;
        }
        Some(_) if is_request(&message) => {
            let mut held = session.held.lock().unwrap();
            if held.ready {
                let _ = session.out.send(line);
            } else {
                held.lines.push(line);
            }
        }
        Some(PROGRESS) => {
            if let Some(token) = message.pointer("/params/progressToken") {
                session.pending.touch(token);
            }
            session.write(line);
        }
        Some(_) => session.write(line),
        // A reply: forwarded only while its request still waits
        None => {
            if session.pending.take(&message["id"]) {
                session.write(line);
            }
        }
    }
}

fn spawn_events(session: &Arc<Session>, mut events: mpsc::Receiver<RemoteEvent>) {
    let session = Arc::clone(session);
    tokio::spawn(async move {
        while let Some(event) = events.recv().await {
            match event {
                RemoteEvent::Message(text) => from_remote(&session, &text).await,
                RemoteEvent::Lost(reason) => {
                    let _ = session.lost.send(reason);
                    return;
                }
            }
        }
        if !session.stopping.load(Ordering::Relaxed) {
            let _ = session.lost.send("remote closed".to_string());
        }
    });
}

fn spawn_log_drain(out: &Out, log: &mut LogSink) {
    let Some(mut lines) = log.take_lines() else {
        return;
    };
    let out = out.clone();
    tokio::spawn(async move {
        while let Some(line) = lines.recv().await {
            let _ = out.send(line);
        }
    });
}

async fn shutdown_signal() {
    #[cfg(unix)]
    {
        let mut term = match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(term) => term,
            Err(_) => return std::future::pending().await,
        };
        tokio::select! {
            _ = term.recv() => {}
            _ = tokio::signal::ctrl_c() => {}
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}

/// Answers every request still waiting, closes the remote, flushes stdout.
async fn stop(session: Arc<Session>, writer: Writer, reason: ExitReason) -> ExitReason {
    session.stopping.store(true, Ordering::Relaxed);
    let why = match &reason {
        ExitReason::RemoteLost(why) => why.clone(),
        _ => "shutting down".to_string(),
    };
    for id in session.pending.drain() {
        session.write(remote_lost(&id, &why));
    }
    session.remote.close().await;

    writer.finish().await;
    reason
}

/// Answers the lines that queued behind a failed open, then ends.
async fn fail_open(
    out: Out,
    writer: Writer,
    init_id: &Value,
    queued: Vec<String>,
    error: SendError,
    url: &str,
) -> ExitReason {
    let _ = out.send(send_failed(init_id, &error, url));
    for line in queued {
        if let Ok(message) = serde_json::from_str::<Value>(&line) {
            if is_request(&message) {
                let _ = out.send(remote_lost(&message["id"], "remote did not open"));
            }
        }
    }
    writer.finish().await;
    ExitReason::RemoteLost(error.to_string())
}

/// Runs the relay until stdin ends, a signal arrives, or the remote is lost.
pub async fn run<R, W>(
    stdin: R,
    stdout: W,
    opener: Arc<dyn Opener>,
    mut opts: RelayOptions,
) -> Result<ExitReason, RelayError>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin + Send + 'static,
{
    let mut lines = BufReader::new(stdin).lines();
    let (out, writer) = spawn_writer(stdout);
    spawn_log_drain(&out, &mut opts.log);

    // Nothing can be forwarded until the IDE's initialize has opened the remote
    let (init_text, init) = loop {
        let Some(line) = lines.next_line().await? else {
            writer.finish().await;
            return Ok(ExitReason::Eof);
        };
        let line = line.trim().to_string();
        if line.is_empty() {
            continue;
        }
        let Ok(message) = serde_json::from_str::<Value>(&line) else {
            let _ = out.send(parse_error());
            continue;
        };
        if method(&message) == Some(INITIALIZE) {
            break (line, message);
        }
        if is_request(&message) {
            let _ = out.send(remote_lost(&message["id"], "not initialized"));
        }
    };

    let mut queued = Vec::new();
    let opened = {
        let opening = opener.open(&init_text);
        tokio::pin!(opening);
        // Input already waiting is queued before the open result is looked at
        loop {
            tokio::select! {
                biased;
                line = lines.next_line() => match line? {
                    Some(line) if !line.trim().is_empty() => queued.push(line.trim().to_string()),
                    Some(_) => {}
                    None => break opening.await,
                },
                result = &mut opening => break result,
            }
        }
    };
    let opened = match opened {
        Ok(opened) => opened,
        Err(e) => return Ok(fail_open(out, writer, &init["id"], queued, e, &opts.url).await),
    };

    let reply = one_line(&opened.reply);
    if let Ok(reply_json) = serde_json::from_str::<Value>(&reply) {
        if let Some(version) = reply_json.pointer("/result/protocolVersion").and_then(Value::as_str) {
            opened.transport.set_protocol_version(version);
        }
        if reply_json.pointer("/result/capabilities/logging").is_some() {
            opts.log.enable();
        }
    }
    let _ = out.send(reply);

    let (lost_tx, mut lost_rx) = mpsc::unbounded_channel();
    let session = Arc::new(Session {
        out,
        remote: opened.transport,
        pending: Pending::default(),
        held: Mutex::new(Held::default()),
        log: opts.log,
        url: opts.url,
        timeout: opts.timeout,
        init_text,
        generation: tokio::sync::Mutex::new(0),
        lost: lost_tx,
        stopping: AtomicBool::new(false),
    });
    spawn_events(&session, opened.events);

    // `initialized` must reach the remote before anything the IDE sent after it
    let (first, rest): (Vec<_>, Vec<_>) = queued.into_iter().partition(|line| {
        serde_json::from_str::<Value>(line).is_ok_and(|m| method(&m) == Some(INITIALIZED))
    });
    for line in first.iter().chain(rest.iter()) {
        from_ide(&session, line).await;
    }

    let signal = shutdown_signal();
    tokio::pin!(signal);
    let reason = loop {
        tokio::select! {
            line = lines.next_line() => match line? {
                Some(line) if !line.trim().is_empty() => from_ide(&session, line.trim()).await,
                Some(_) => {}
                None => break ExitReason::Eof,
            },
            Some(reason) = lost_rx.recv() => break ExitReason::RemoteLost(reason),
            _ = &mut signal => break ExitReason::Signal,
        }
    };

    Ok(stop(session, writer, reason).await)
}
