pub mod client;
pub mod transport;
pub mod error;
pub mod auth;
pub mod oauth_discovery;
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
pub use auth::{
    OAuthClient, OAuthClientConfig, ClientToken,
    TokenProvider, StaticTokenProvider,
};
pub use oauth_discovery::{OAuthDiscovery, OAuthMetadata, OAuthRequirement};
