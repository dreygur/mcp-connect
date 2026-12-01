//! OAuth sign in, refresh and token storage against a local mock.

use mcp_client::oauth::{FileCredentialStore, OAuthOptions, OAuthSession};
use mcp_client::remote::{Opener, SendError};
use mcp_client::streamable::HttpOpener;
use mcp_client::test_support::{HttpMock, MockBrowser};
use rmcp::transport::auth::CredentialStore;
use serde_json::json;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

const INITIALIZE: &str = r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"t","version":"1"}}}"#;

fn temp_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("mcp-connect-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port()
}

fn session(mock: &HttpMock, dir: &Path, browser: Arc<MockBrowser>, options: OAuthOptions) -> Arc<OAuthSession> {
    let options = OAuthOptions { redirect_port: Some(free_port()), sign_in_timeout: Duration::from_secs(10), ..options };
    OAuthSession::new(&mock.url(), options, browser, Some(dir.to_path_buf())).unwrap()
}

// Saved sign ins from before the upgrade keep working
#[tokio::test]
async fn test_old_token_file_converts() {
    let dir = temp_dir("convert");
    let endpoint = "https://remote.example/mcp";
    let old = dir.join(format!("{:x}.json", md5::compute(endpoint)));
    std::fs::write(
        &old,
        json!({
            "access_token": "at", "refresh_token": "rt", "expires_at": 1,
            "client_id": "cid", "client_secret": "sec", "endpoint": endpoint
        })
        .to_string(),
    )
    .unwrap();

    let store = FileCredentialStore::at(&dir, endpoint);
    let credentials = store.load().await.unwrap().expect("converted");
    let value = serde_json::to_value(&credentials).unwrap();
    assert_eq!(value["client_id"], "cid");
    assert_eq!(value["token_response"]["refresh_token"], "rt");
    assert_eq!(value["token_response"]["expires_in"], 0);
    assert_eq!(store.client().unwrap(), (Some("sec".to_string()), Some("http://localhost:8085/callback".to_string())));
    assert!(old.exists());

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let v2 = dir.join(format!("{:x}.v2.json", md5::compute(endpoint)));
        assert_eq!(std::fs::metadata(v2).unwrap().permissions().mode() & 0o777, 0o600);
    }

    store.clear_all().unwrap();
    assert!(store.load().await.unwrap().is_none());
}

#[tokio::test]
async fn test_placeholder_client_is_not_converted() {
    let dir = temp_dir("placeholder");
    let endpoint = "https://remote.example/mcp";
    std::fs::write(
        dir.join(format!("{:x}.json", md5::compute(endpoint))),
        json!({"access_token": "at", "client_id": "dynamic", "endpoint": endpoint}).to_string(),
    )
    .unwrap();
    assert!(FileCredentialStore::at(&dir, endpoint).load().await.unwrap().is_none());
}

// First use signs in through the browser; an expired token refreshes without it
#[tokio::test]
async fn test_sign_in_then_refresh() {
    let mock = HttpMock::start().await;
    mock.require_oauth();
    let dir = temp_dir("signin");
    let browser = Arc::new(MockBrowser::default());
    let options = OAuthOptions { authorize_params: vec![("audience".to_string(), "api".to_string())], ..Default::default() };
    let oauth = session(&mock, &dir, Arc::clone(&browser), options);

    let opened = HttpOpener::new(mock.options(), Some(Arc::clone(&oauth))).open(INITIALIZE).await.unwrap();
    assert_eq!(browser.opened().len(), 1);
    assert!(browser.opened()[0].contains("audience=api"));
    assert_eq!(mock.token_grants(), ["authorization_code"]);

    mock.expire_tokens();
    let call = r#"{"jsonrpc":"2.0","id":2,"method":"tools/list"}"#;
    opened.transport.send(call).await.unwrap();
    assert_eq!(browser.opened().len(), 1);
    assert_eq!(mock.token_grants(), ["authorization_code", "refresh_token"]);

    // A second session reads the saved, rotated token: no browser, no stale refresh
    let again = session(&mock, &dir, Arc::clone(&browser), OAuthOptions::default());
    assert!(again.token().await.is_some());
    assert_eq!(browser.opened().len(), 1);
}

#[tokio::test]
async fn test_sign_in_failure_is_unauthorized() {
    let mock = HttpMock::start().await;
    mock.require_oauth();
    let dir = temp_dir("fail");
    let options = OAuthOptions {
        redirect_port: Some(free_port()),
        sign_in_timeout: Duration::from_millis(200),
        ..Default::default()
    };
    // A browser that never comes back
    struct Silent;
    impl mcp_client::oauth::BrowserOpener for Silent {
        fn open(&self, _url: &str) {}
    }
    let oauth = OAuthSession::new(&mock.url(), options, Arc::new(Silent), Some(dir)).unwrap();

    let result = HttpOpener::new(mock.options(), Some(oauth)).open(INITIALIZE).await;
    assert!(matches!(result, Err(SendError::Unauthorized(_))));
}

// A hostile remote's metadata must not make us launch file: or custom schemes
#[test]
fn test_unsafe_browser_url_refused() {
    use mcp_client::oauth::session::check_browser_url;
    assert!(check_browser_url("https://auth.example/authorize?x=1").is_ok());
    assert!(check_browser_url("http://localhost:9000/authorize").is_ok());
    assert!(check_browser_url("http://auth.example/authorize").is_err());
    assert!(check_browser_url("file:///etc/passwd").is_err());
    assert!(check_browser_url("vscode://x/y").is_err());
}

// Only the callback carrying our state may end the wait, and its text is escaped
#[tokio::test]
async fn test_callback_checks_state() {
    use mcp_client::oauth::callback;
    let port = free_port();
    let listener = callback::bind(port).await.unwrap();
    let waiting = tokio::spawn(async move { callback::wait(&listener, "/callback", "s1").await });

    let forged = format!("http://127.0.0.1:{port}/callback?error=%3Cscript%3E&state=other");
    let page = reqwest::get(forged).await.unwrap().text().await.unwrap();
    assert!(!page.contains("<script>"));
    assert!(!waiting.is_finished());

    reqwest::get(format!("http://127.0.0.1:{port}/callback?code=c1&state=s1")).await.unwrap();
    assert_eq!(waiting.await.unwrap().unwrap(), ("c1".to_string(), "s1".to_string()));
}

#[test]
fn test_protocol_params_refused() {
    let options = OAuthOptions { authorize_params: vec![("client_id".to_string(), "x".to_string())], ..Default::default() };
    let browser = Arc::new(MockBrowser::default());
    assert!(OAuthSession::new("https://remote.example/mcp", options, browser, Some(std::env::temp_dir())).is_err());
}
