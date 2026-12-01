//! Our own logs, sent to the IDE as `notifications/message`.
//!
//! The layer is installed before the relay exists, so it only queues; the
//! relay turns it on after the handshake, and only when the remote declared
//! `logging`. No timestamps or colors, as CLAUDE.md asks.

use serde_json::json;
use std::fmt::Write as _;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::Arc;
use tokio::sync::mpsc;
use tracing::field::{Field, Visit};
use tracing::{Event, Level, Subscriber};
use tracing_subscriber::layer::Context;
use tracing_subscriber::Layer;

const LOGGER: &str = "mcp-connect";

/// Target of the relay's writer; never sent, or the writer would log into itself.
pub const WRITER_TARGET: &str = "mcp_proxy::relay::writer";

// Lower is more severe, so "passes" means rank <= threshold
const RANK_ERROR: u8 = 0;
const RANK_WARN: u8 = 1;
const RANK_INFO: u8 = 2;
const RANK_DEBUG: u8 = 3;
const RANK_TRACE: u8 = 4;

fn rank(level: &Level) -> u8 {
    match *level {
        Level::ERROR => RANK_ERROR,
        Level::WARN => RANK_WARN,
        Level::INFO => RANK_INFO,
        Level::DEBUG => RANK_DEBUG,
        Level::TRACE => RANK_TRACE,
    }
}

fn mcp_level(level: &Level) -> &'static str {
    match *level {
        Level::ERROR => "error",
        Level::WARN => "warning",
        Level::INFO => "info",
        _ => "debug",
    }
}

/// Maps an MCP log level name (`logging/setLevel`) onto our threshold.
pub fn rank_of_mcp_level(name: &str) -> Option<u8> {
    match name {
        "debug" => Some(RANK_DEBUG),
        "info" | "notice" => Some(RANK_INFO),
        "warning" => Some(RANK_WARN),
        "error" | "critical" | "alert" | "emergency" => Some(RANK_ERROR),
        _ => None,
    }
}

#[derive(Default)]
struct Text(String);

impl Visit for Text {
    fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
        let sep = if self.0.is_empty() { "" } else { " " };
        if field.name() == "message" {
            let _ = write!(self.0, "{sep}{value:?}");
        } else {
            let _ = write!(self.0, "{sep}{}={value:?}", field.name());
        }
    }

    fn record_str(&mut self, field: &Field, value: &str) {
        let sep = if self.0.is_empty() { "" } else { " " };
        if field.name() == "message" {
            let _ = write!(self.0, "{sep}{value}");
        } else {
            let _ = write!(self.0, "{sep}{}={value}", field.name());
        }
    }
}

/// The tracing layer half: turns events into notification lines.
pub struct IdeLayer {
    tx: mpsc::UnboundedSender<String>,
    enabled: Arc<AtomicBool>,
    threshold: Arc<AtomicU8>,
}

/// The relay's half: the queued lines and the switches it controls.
pub struct LogSink {
    rx: Option<mpsc::UnboundedReceiver<String>>,
    enabled: Arc<AtomicBool>,
    threshold: Arc<AtomicU8>,
}

impl LogSink {
    /// The queued notification lines; taken once by the relay's writer.
    pub fn take_lines(&mut self) -> Option<mpsc::UnboundedReceiver<String>> {
        self.rx.take()
    }

    pub fn enable(&self) {
        self.enabled.store(true, Ordering::Relaxed);
    }

    /// Applies an MCP level name; unknown names are ignored.
    pub fn set_level(&self, name: &str) {
        if let Some(rank) = rank_of_mcp_level(name) {
            self.threshold.store(rank, Ordering::Relaxed);
        }
    }
}

/// A connected layer and sink, starting at info.
pub fn ide_log_layer() -> (IdeLayer, LogSink) {
    let (tx, rx) = mpsc::unbounded_channel();
    let enabled = Arc::new(AtomicBool::new(false));
    let threshold = Arc::new(AtomicU8::new(RANK_INFO));
    let layer = IdeLayer { tx, enabled: Arc::clone(&enabled), threshold: Arc::clone(&threshold) };
    (layer, LogSink { rx: Some(rx), enabled, threshold })
}

impl<S: Subscriber> Layer<S> for IdeLayer {
    fn on_event(&self, event: &Event<'_>, _ctx: Context<'_, S>) {
        let meta = event.metadata();
        if !self.enabled.load(Ordering::Relaxed)
            || meta.target().starts_with(WRITER_TARGET)
            || rank(meta.level()) > self.threshold.load(Ordering::Relaxed)
        {
            return;
        }

        let mut text = Text::default();
        event.record(&mut text);
        let line = json!({
            "jsonrpc": "2.0",
            "method": "notifications/message",
            "params": {"level": mcp_level(meta.level()), "logger": LOGGER, "data": text.0}
        });
        let _ = self.tx.send(line.to_string());
    }
}
