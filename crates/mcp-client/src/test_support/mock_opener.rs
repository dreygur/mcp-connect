//! An in memory remote for relay tests.

use crate::remote::{Opened, Opener, RemoteEvent, RemoteTransport, SendError};
use async_trait::async_trait;
use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use tokio::sync::{mpsc, Notify};

const EVENT_BUFFER: usize = 64;

const DEFAULT_INIT_REPLY: &str =
    r#"{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":"2025-06-18","capabilities":{},"serverInfo":{"name":"mock","version":"1"}}}"#;

#[derive(Default)]
struct State {
    sent: Vec<String>,
    failures: VecDeque<SendError>,
    init_reply: Option<String>,
    protocol_version: Option<String>,
    events: Option<mpsc::Sender<RemoteEvent>>,
    closed: bool,
    gate: Option<Arc<Notify>>,
    /// Every send fails with `SessionExpired` until an initialize arrives.
    expired: bool,
}

type Shared = Arc<(Mutex<State>, Notify)>;

/// The test's side of the mock: what the relay sent, and what the remote says.
#[derive(Clone)]
pub struct MockRemote {
    shared: Shared,
}

impl MockRemote {
    /// Sends a message from the remote to the relay.
    pub async fn push(&self, text: &str) {
        self.event(RemoteEvent::Message(text.to_string())).await;
    }

    /// Ends the link, as a dropped stream would.
    pub async fn lose(&self, reason: &str) {
        self.event(RemoteEvent::Lost(reason.to_string())).await;
    }

    async fn event(&self, event: RemoteEvent) {
        let tx = self.shared.0.lock().unwrap().events.clone();
        let tx = tx.expect("relay has not opened the remote yet");
        tx.send(event).await.expect("relay dropped its events");
    }

    /// Everything the relay sent, the initialize first.
    pub fn sent(&self) -> Vec<String> {
        self.shared.0.lock().unwrap().sent.clone()
    }

    /// Waits until the relay has sent `count` messages, then returns them.
    pub async fn wait_sent(&self, count: usize) -> Vec<String> {
        loop {
            let notified = self.shared.1.notified();
            let sent = self.sent();
            if sent.len() >= count {
                return sent;
            }
            notified.await;
        }
    }

    /// Makes the next send fail with `error`; queued in order.
    pub fn fail_next(&self, error: SendError) {
        self.shared.0.lock().unwrap().failures.push_back(error);
    }

    /// Sets the remote's reply to the initialize; by default a plain legacy reply.
    pub fn reply_to_initialize(&self, text: &str) {
        self.shared.0.lock().unwrap().init_reply = Some(text.to_string());
    }

    /// Holds the next `open` until `release_open`, so tests can queue IDE messages.
    pub fn gate_open(&self) {
        self.shared.0.lock().unwrap().gate = Some(Arc::new(Notify::new()));
    }

    pub fn release_open(&self) {
        if let Some(gate) = self.shared.0.lock().unwrap().gate.take() {
            gate.notify_one();
        }
    }

    /// Drops the session: sends fail with `SessionExpired` until a new initialize.
    pub fn expire_session(&self) {
        self.shared.0.lock().unwrap().expired = true;
    }

    pub fn protocol_version(&self) -> Option<String> {
        self.shared.0.lock().unwrap().protocol_version.clone()
    }

    pub fn closed(&self) -> bool {
        self.shared.0.lock().unwrap().closed
    }
}

/// An `Opener` whose remote is a `MockRemote`.
pub struct MockOpener {
    shared: Shared,
}

impl MockOpener {
    pub fn new() -> (MockOpener, MockRemote) {
        let shared: Shared = Arc::new((Mutex::new(State::default()), Notify::new()));
        (MockOpener { shared: Arc::clone(&shared) }, MockRemote { shared })
    }
}

struct MockTransport {
    shared: Shared,
}

fn is_initialize(text: &str) -> bool {
    serde_json::from_str::<serde_json::Value>(text)
        .map(|v| v["method"] == "initialize")
        .unwrap_or(false)
}

fn record(shared: &Shared, text: &str) -> Result<(), SendError> {
    let mut state = shared.0.lock().unwrap();
    if let Some(error) = state.failures.pop_front() {
        return Err(error);
    }
    if state.expired && !is_initialize(text) {
        return Err(SendError::SessionExpired);
    }
    state.expired = false;
    state.sent.push(text.to_string());
    drop(state);
    shared.1.notify_waiters();
    Ok(())
}

#[async_trait]
impl RemoteTransport for MockTransport {
    async fn send(&self, text: &str) -> Result<(), SendError> {
        record(&self.shared, text)
    }

    fn set_protocol_version(&self, version: &str) {
        self.shared.0.lock().unwrap().protocol_version = Some(version.to_string());
    }

    async fn close(&self) {
        self.shared.0.lock().unwrap().closed = true;
    }
}

#[async_trait]
impl Opener for MockOpener {
    async fn open(&self, initialize: &str) -> Result<Opened, SendError> {
        let gate = self.shared.0.lock().unwrap().gate.clone();
        if let Some(gate) = gate {
            gate.notified().await;
        }
        record(&self.shared, initialize)?;

        let (tx, events) = mpsc::channel(EVENT_BUFFER);
        let reply = {
            let mut state = self.shared.0.lock().unwrap();
            state.events = Some(tx);
            state.init_reply.clone().unwrap_or_else(|| DEFAULT_INIT_REPLY.to_string())
        };

        let transport = Arc::new(MockTransport { shared: Arc::clone(&self.shared) });
        Ok(Opened { transport, events, reply })
    }
}
