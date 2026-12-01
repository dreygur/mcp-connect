//! JSON-RPC errors the relay answers with itself.
//!
//! -32001..-32004 sit below the range the 2026-07-28 spec reserves
//! (-32020..-32099), so they never collide with a remote's own errors.

use mcp_client::remote::SendError;
use serde_json::{json, Value};

pub const PARSE_ERROR: i64 = -32700;
pub const TIMED_OUT: i64 = -32001;
pub const SIGN_IN_FAILED: i64 = -32002;
pub const REMOTE_LOST: i64 = -32003;
pub const REMOTE_REJECTED: i64 = -32004;

pub fn error_line(id: &Value, code: i64, message: &str) -> String {
    json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}}).to_string()
}

pub fn parse_error() -> String {
    error_line(&Value::Null, PARSE_ERROR, "parse error")
}

pub fn timed_out(id: &Value, after: std::time::Duration) -> String {
    error_line(id, TIMED_OUT, &format!("request timed out after {}s", after.as_secs_f64()))
}

pub fn remote_lost(id: &Value, reason: &str) -> String {
    error_line(id, REMOTE_LOST, &format!("remote connection lost: {reason}"))
}

/// The reply owed to a request whose send failed.
pub fn send_failed(id: &Value, error: &SendError, url: &str) -> String {
    match error {
        SendError::Unauthorized(reason) => error_line(
            id,
            SIGN_IN_FAILED,
            &format!(
                "sign in did not finish: {reason}; finish it in the browser or run mcp-connect auth {url}, then reconnect"
            ),
        ),
        other => error_line(id, REMOTE_REJECTED, &format!("remote rejected the message: {other}")),
    }
}
