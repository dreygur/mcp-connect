use thiserror::Error;

#[derive(Error, Debug)]
pub enum ClientError {
    #[error("Transport error: {0}")]
    Transport(String),

    #[error("HTTP error: {0}")]
    Http(#[from] reqwest::Error),

    #[error("HTTP error: {0}")]
    Status(reqwest::StatusCode),

    #[error("IO error: {0}")]
    Io(#[from] std::io::Error),

    #[error("JSON error: {0}")]
    Json(#[from] serde_json::Error),

    #[error("Connection failed: {0}")]
    Connection(String),

    #[error("Authentication failed: {0}")]
    Auth(String),

    #[error("Protocol error: {0}")]
    Protocol(String),

    #[error("Timeout")]
    Timeout,

    #[error("MCP error: {0}")]
    Mcp(#[from] mcp_types::McpError),

    #[error("OAuth error: {0}")]
    OAuthError(String),
}

impl ClientError {
    /// True when the remote never got the request, so sending it again
    /// cannot repeat a side effect. A timeout does not count: the remote
    /// may still be running the call.
    pub fn never_sent(&self) -> bool {
        match self {
            ClientError::Http(e) => e.is_connect(),
            ClientError::Connection(_) => true,
            _ => false,
        }
    }

    /// True when the remote dropped the session and ignored the request;
    /// the spec answers that with 404, and the client must initialize again.
    pub fn session_expired(&self) -> bool {
        matches!(self, ClientError::Status(status) if *status == reqwest::StatusCode::NOT_FOUND)
    }
}

pub type Result<T> = std::result::Result<T, ClientError>;
