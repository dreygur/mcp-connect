//! How to reach one remote, as the command line describes it.

use std::time::Duration;

/// Which transport to try first, as `mcp-remote`'s `--transport` names them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TransportOrder {
    #[default]
    HttpFirst,
    SseFirst,
    HttpOnly,
    SseOnly,
}

#[derive(Debug, Clone, Default)]
pub struct RemoteOptions {
    pub url: String,
    /// Sent on every request, in order; auth headers included.
    pub headers: Vec<(String, String)>,
    pub user_agent: Option<String>,
    pub transport: TransportOrder,
    /// Per request limit, enforced by the relay; transports never time out a body.
    pub timeout: Option<Duration>,
}
