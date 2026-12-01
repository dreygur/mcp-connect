//! Proxy command handlers for MCP Connect.

use anyhow::{bail, Context, Result};
use mcp_client::remote::{Opener, RemoteEvent};
use mcp_client::remote_options::RemoteOptions;
use mcp_client::streamable::HttpOpener;
use mcp_client::{OAuthDiscovery, OAuthRequirement};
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
pub async fn run_proxy(options: RemoteOptions, log: LogSink) -> Result<ExitReason> {
    let opts = RelayOptions { url: options.url.clone(), timeout: options.timeout, log };
    let opener = Arc::new(HttpOpener::new(options));
    let reason = relay::run(tokio::io::stdin(), tokio::io::stdout(), opener, opts).await?;
    Ok(reason)
}

/// Opens the remote, lists its tools and prints what came back.
pub async fn test_connection(options: RemoteOptions) -> Result<()> {
    let limit = options.timeout.unwrap_or(TEST_TIMEOUT);
    let url = options.url.clone();
    let mut opened = HttpOpener::new(options)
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

pub async fn run_auth(
    endpoint: String,
    oauth_client_id: Option<String>,
    oauth_client_secret: Option<String>,
    oauth_redirect_port: u16,
    clear: bool,
) -> Result<()> {
    if clear {
        OAuthDiscovery::clear_cached_token(&endpoint)?;
        println!("Cleared cached token for {}", endpoint);
        return Ok(());
    }

    if let Some((token, _, _, _)) = OAuthDiscovery::load_cached_token(&endpoint) {
        println!("Found cached token: {}...", &token[..token.len().min(20)]);
        println!("To re-authenticate: mcp-connect auth --endpoint {} --clear", endpoint);
        return Ok(());
    }

    let discovery = OAuthDiscovery::with_credentials(oauth_client_id.clone(), oauth_client_secret.clone(), Some(oauth_redirect_port))?;

    match discovery.check_oauth_required(&endpoint).await {
        Ok(OAuthRequirement::NotRequired) => {
            println!("OAuth not required for this endpoint");
        }
        Ok(OAuthRequirement::Required(metadata)) => {
            println!("OAuth required, starting authentication...\n");
            let token = discovery.authenticate(&metadata, None).await
                .map_err(|e| anyhow::anyhow!("OAuth failed: {}", e))?;

            // Use the actual client_id from token (from dynamic registration) or fallback
            let client_id = token.client_id.as_deref()
                .or(oauth_client_id.as_deref())
                .unwrap_or("dynamic");
            let client_secret = token.client_secret.as_deref()
                .or(oauth_client_secret.as_deref());
            OAuthDiscovery::save_token_to_cache(
                &endpoint, &token.access_token, token.refresh_token.as_deref(),
                token.expires_at, client_id, client_secret,
            )?;

            println!("\n✓ Authentication successful!");
            println!("Use: claude mcp add myserver -- mcp-connect proxy --endpoint {}", endpoint);
        }
        Ok(OAuthRequirement::RequiredButNoMetadata(reason)) => {
            return Err(anyhow::anyhow!("OAuth required but discovery failed: {}", reason));
        }
        Err(e) => {
            return Err(anyhow::anyhow!("Failed to check OAuth: {}", e));
        }
    }
    Ok(())
}
