//! The local page the browser returns to after sign in.

use crate::templates;
use std::collections::HashMap;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;
use url::Url;

const CALLBACK_HOST: &str = "127.0.0.1";

#[derive(Debug, thiserror::Error)]
pub enum CallbackError {
    #[error("port {0} is busy; choose another with --oauth-redirect-port")]
    PortBusy(u16),
    #[error("sign in was refused: {0}")]
    Refused(String),
    #[error("callback failed: {0}")]
    Io(#[from] std::io::Error),
}

pub async fn bind(port: u16) -> Result<TcpListener, CallbackError> {
    TcpListener::bind((CALLBACK_HOST, port)).await.map_err(|_| CallbackError::PortBusy(port))
}

async fn answer(writer: &mut (impl AsyncWriteExt + Unpin), page: &str) {
    let response = format!("HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nConnection: close\r\n\r\n{page}");
    let _ = writer.write_all(response.as_bytes()).await;
    let _ = writer.flush().await;
}

/// Waits for the browser at `path` and returns `(code, state)`.
/// Requests for other paths (a favicon, say) and callbacks without our
/// `state` are answered and skipped: any local page can call this port, and
/// only the authorization server knows the state.
pub async fn wait(listener: &TcpListener, path: &str, state: &str) -> Result<(String, String), CallbackError> {
    loop {
        let (mut socket, _) = listener.accept().await?;
        let (reader, mut writer) = socket.split();
        let mut line = String::new();
        BufReader::new(reader).read_line(&mut line).await?;

        let target = line.split_whitespace().nth(1).unwrap_or_default();
        let Ok(url) = Url::parse(&format!("http://localhost{target}")) else { continue };
        let params: HashMap<String, String> = url.query_pairs().into_owned().collect();
        if url.path() != path || params.get("state").map(String::as_str) != Some(state) {
            answer(&mut writer, "").await;
            continue;
        }

        if let Some(error) = params.get("error") {
            let description = params.get("error_description").map_or("unknown error", String::as_str);
            answer(&mut writer, &templates::error_page(error, description)).await;
            return Err(CallbackError::Refused(format!("{error}: {description}")));
        }
        let (Some(code), Some(state)) = (params.get("code"), params.get("state")) else {
            answer(&mut writer, &templates::error_page("invalid_request", "missing code or state")).await;
            return Err(CallbackError::Refused("missing code or state".to_string()));
        };

        answer(&mut writer, templates::success_page()).await;
        return Ok((code.clone(), state.clone()));
    }
}
