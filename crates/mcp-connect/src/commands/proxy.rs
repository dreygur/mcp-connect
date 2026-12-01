//! Proxy command handlers for MCP Connect.

use anyhow::{bail, Context, Result};
use mcp_client::remote::{Opener, RemoteEvent};
use mcp_client::remote_options::RemoteOptions;
use mcp_client::oauth::OAuthSession;
use mcp_client::streamable::HttpOpener;
use mcp_proxy::log_layer::LogSink;
use mcp_proxy::relay::{self, ExitReason, RelayOptions};
use serde_json::Value;
use std::sync::Arc;
use std::time::Duration;

/// Wait for `test`'s replies when `--timeout` is not given.
const TEST_TIMEOUT: Duration = Duration::from_secs(10);
const TEST_INITIALIZE: &str = r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"mcp-connect-test","version":"1"}}}"#;
const TEST_INITIALIZED: &str = r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#;
const TEST_LIST_TOOLS: &str = r#"{"jsonrpc":"2.0","id":2,"method":"tools/list"}"#;
const TEST_LIST_ID: u64 = 2;

/// Relays stdio to the remote until the IDE leaves or the remote is lost.
/// A browser sign in still running then gets to finish, so its token is saved.
pub async fn run_proxy(
    options: RemoteOptions,
    oauth: Option<Arc<OAuthSession>>,
    log: LogSink,
) -> Result<ExitReason> {
    let opts = RelayOptions { url: options.url.clone(), timeout: options.timeout, log };
    let opener = Arc::new(HttpOpener::new(options, oauth.clone()));
    let reason = relay::run(tokio::io::stdin(), tokio::io::stdout(), opener, opts).await?;
    if let Some(oauth) = oauth {
        oauth.pending_sign_in().await;
    }
    Ok(reason)
}

/// Opens the remote, lists its tools and prints what came back.
pub async fn test_connection(options: RemoteOptions, oauth: Option<Arc<OAuthSession>>) -> Result<()> {
    let limit = options.timeout.unwrap_or(TEST_TIMEOUT);
    let url = options.url.clone();
    let mut opened = HttpOpener::new(options, oauth)
        .open(TEST_INITIALIZE)
        .await
        .with_context(|| format!("cannot open {url}"))?;

    let init: Value = serde_json::from_str(&opened.reply)?;
    let server = &init["result"]["serverInfo"];
    println!("Server: {} {}", server["name"].as_str().unwrap_or("?"), server["version"].as_str().unwrap_or("?"));

    opened.transport.send(TEST_INITIALIZED).await?;
    opened.transport.send(TEST_LIST_TOOLS).await?;
    let tools = tokio::time::timeout(limit, async {
        while let Some(RemoteEvent::Message(text)) = opened.events.recv().await {
            let message: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
            if message["id"] == TEST_LIST_ID {
                return Some(message);
            }
        }
        None
    })
    .await
    .ok()
    .flatten();
    opened.transport.close().await;

    let Some(tools) = tools else { bail!("no reply to tools/list") };
    let names: Vec<&str> = tools["result"]["tools"]
        .as_array()
        .map(|t| t.iter().filter_map(|tool| tool["name"].as_str()).collect())
        .unwrap_or_default();
    println!("Tools ({}): {}", names.len(), names.join(", "));
    println!("Connection test successful");
    Ok(())
}

/// Signs in from a terminal, for clients that time out during a first sign in.
pub async fn run_auth(url: &str, oauth: Arc<OAuthSession>, clear: bool) -> Result<()> {
    if clear {
        oauth.clear()?;
        println!("Cleared saved sign in for {url}");
        return Ok(());
    }
    if oauth.token().await.is_some() {
        println!("Already signed in to {url}; use --clear to sign in again");
        return Ok(());
    }

    oauth.sign_in().await.map_err(anyhow::Error::msg)?;
    println!("Signed in to {url}");
    println!("Use: claude mcp add myserver -- npx @dreygur/mcp {url}");
    Ok(())
}
