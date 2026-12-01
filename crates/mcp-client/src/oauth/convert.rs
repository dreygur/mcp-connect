//! Reads token files written before the switch to rmcp's OAuth.
//!
//! Kept separate from `oauth_discovery.rs`, which is deleted once nothing
//! calls it; the old format must stay readable after that.

use serde::Deserialize;
use serde_json::json;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

const LEGACY_EXTENSION: &str = "json";
/// Placeholder the old `proxy` stored when it had no real client id.
const PLACEHOLDER_CLIENT_ID: &str = "dynamic";
/// The redirect every old sign in used (`oauth_discovery.rs:509`).
pub const LEGACY_REDIRECT_URI: &str = "http://localhost:8085/callback";

/// The old file's shape (`CachedTokenData` in `oauth_discovery.rs`).
#[derive(Deserialize)]
struct LegacyToken {
    access_token: String,
    refresh_token: Option<String>,
    expires_at: Option<u64>,
    client_id: String,
    client_secret: Option<String>,
}

/// What an old file holds, in the new store's terms.
pub struct Converted {
    /// rmcp `StoredCredentials` as JSON.
    pub credentials: serde_json::Value,
    pub client_secret: Option<String>,
    pub redirect_uri: String,
}

fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

/// `<cache dir>/<md5 of endpoint>.json`, the old file name.
pub fn legacy_path(dir: &Path, endpoint: &str) -> PathBuf {
    dir.join(format!("{:x}.{LEGACY_EXTENSION}", md5::compute(endpoint.as_bytes())))
}

/// Converts an old token file; `None` when it is missing, unreadable, or a placeholder.
pub fn read_legacy(path: &Path) -> Option<Converted> {
    let text = std::fs::read_to_string(path).ok()?;
    let old: LegacyToken = serde_json::from_str(&text).ok()?;
    if old.client_id == PLACEHOLDER_CLIENT_ID {
        return None;
    }

    let now = now();
    let mut token = json!({"access_token": old.access_token, "token_type": "bearer"});
    if let Some(refresh) = old.refresh_token {
        token["refresh_token"] = json!(refresh);
    }
    // An expired token keeps 0, so the first use refreshes it
    if let Some(expires_at) = old.expires_at {
        token["expires_in"] = json!(expires_at.saturating_sub(now));
    }

    let credentials = json!({
        "client_id": old.client_id,
        "token_response": token,
        "granted_scopes": [],
        "token_received_at": now,
    });
    Some(Converted { credentials, client_secret: old.client_secret, redirect_uri: LEGACY_REDIRECT_URI.to_string() })
}
