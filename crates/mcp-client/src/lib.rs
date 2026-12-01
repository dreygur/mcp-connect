pub mod client;
pub mod transport;
pub mod error;
pub mod auth;
mod legacy_sse;
pub mod oauth;
pub mod remote;
pub mod remote_options;
pub mod streamable;
mod templates;
#[cfg(feature = "test-support")]
pub mod test_support;

pub use client::McpRemoteClient;
pub use error::ClientError;
pub use transport::{HttpTransport, StdioTransport, TcpTransport};
pub use auth::{TokenProvider, StaticTokenProvider};
