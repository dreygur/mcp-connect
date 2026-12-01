//! The seam between the relay and a remote MCP server.
//!
//! Messages cross it as raw JSON text, never parsed into typed models, so
//! fields a typed model does not know survive the trip.

use async_trait::async_trait;
use std::sync::Arc;
use tokio::sync::mpsc;

/// Something the remote sent on its own: a message, or the end of the link.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RemoteEvent {
    Message(String),
    Lost(String),
}

/// Why one message could not be delivered.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum SendError {
    /// The request never left; resending cannot repeat a side effect.
    #[error("not sent: {0}")]
    NeverSent(String),
    /// Sign in failed or timed out.
    #[error("unauthorized: {0}")]
    Unauthorized(String),
    #[error("HTTP {0}: {1}")]
    Status(u16, String),
    /// The remote dropped the session; the caller must initialize again.
    #[error("session expired")]
    SessionExpired,
    #[error("{0}")]
    Other(String),
}

/// One live connection to a remote.
#[async_trait]
pub trait RemoteTransport: Send + Sync {
    async fn send(&self, text: &str) -> Result<(), SendError>;
    /// The version the remote chose at initialize; sent as a header from then on.
    fn set_protocol_version(&self, version: &str);
    async fn close(&self);
}

/// A connection opened with the IDE's initialize, and the remote's reply to it.
pub struct Opened {
    pub transport: Arc<dyn RemoteTransport>,
    pub events: mpsc::Receiver<RemoteEvent>,
    pub reply: String,
}

/// Opens a remote. The relay owns no transport logic, so tests swap this out.
#[async_trait]
pub trait Opener: Send + Sync {
    async fn open(&self, initialize: &str) -> Result<Opened, SendError>;
}
