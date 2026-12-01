//! Sign in and tokens for one remote, on rmcp's `AuthorizationManager`.
//!
//! Sign in is single flight: concurrent 401s in one process share one browser
//! flow, and a lock file makes other processes for the same remote wait and
//! then load the saved token instead of opening a second browser.

use super::callback;
use super::store::{lock_file, FileCredentialStore};
use futures::future::{BoxFuture, FutureExt, Shared};
use rmcp::transport::auth::{
    AuthError, AuthorizationManager, AuthorizationRequest, AuthorizationSession, CredentialStore,
};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tracing::{info, warn};
use url::Url;

const DEFAULT_PORT: u16 = 8085;
const DEFAULT_CALLBACK_PATH: &str = "/callback";
const DEFAULT_SIGN_IN_TIMEOUT: Duration = Duration::from_secs(300);
const CLIENT_NAME: &str = "mcp-connect";
/// Authorize URL parameters the flow itself owns; `--authorize-param` may not set them.
const PROTOCOL_PARAMS: [&str; 8] = [
    "client_id",
    "redirect_uri",
    "state",
    "code_challenge",
    "code_challenge_method",
    "response_type",
    "scope",
    "resource",
];

/// How to sign in, from flags or `serve` config.
#[derive(Debug, Clone)]
pub struct OAuthOptions {
    pub client_id: Option<String>,
    pub client_secret: Option<String>,
    pub scopes: Vec<String>,
    /// Preset endpoints for servers without discovery metadata; both or neither.
    pub auth_url: Option<String>,
    pub token_url: Option<String>,
    pub redirect_port: Option<u16>,
    pub callback_path: String,
    pub authorize_params: Vec<(String, String)>,
    pub sign_in_timeout: Duration,
}

impl Default for OAuthOptions {
    fn default() -> Self {
        Self {
            client_id: None,
            client_secret: None,
            scopes: Vec::new(),
            auth_url: None,
            token_url: None,
            redirect_port: None,
            callback_path: DEFAULT_CALLBACK_PATH.to_string(),
            authorize_params: Vec::new(),
            sign_in_timeout: DEFAULT_SIGN_IN_TIMEOUT,
        }
    }
}

/// Rejects `--authorize-param` values that would override the flow's own.
pub fn check_authorize_params(params: &[(String, String)]) -> Result<(), String> {
    match params.iter().find(|(k, _)| PROTOCOL_PARAMS.contains(&k.as_str())) {
        Some((k, _)) => Err(format!("--authorize-param cannot set {k}")),
        None => Ok(()),
    }
}

/// Allows https, or http on this machine. The URL comes from the remote's
/// metadata, and the OS would launch whatever handler its scheme names.
pub fn check_browser_url(url: &str) -> Result<(), String> {
    let parsed = Url::parse(url).map_err(|e| format!("bad sign in URL: {e}"))?;
    let local = matches!(parsed.host_str(), Some("localhost" | "127.0.0.1" | "[::1]"));
    match parsed.scheme() {
        "https" => Ok(()),
        "http" if local => Ok(()),
        _ => Err(format!("refusing sign in URL {url}: only https, or http on localhost")),
    }
}

/// Opens the sign in page. Swapped out in tests.
pub trait BrowserOpener: Send + Sync {
    fn open(&self, url: &str);
}

/// The system browser; the URL also goes to stderr for headless use.
pub struct SystemBrowser;

impl BrowserOpener for SystemBrowser {
    fn open(&self, url: &str) {
        if let Err(e) = check_browser_url(url) {
            warn!("{e}");
            return;
        }
        eprintln!("mcp-connect: sign in at {url}");
        if let Err(e) = open::that(url) {
            warn!("could not open a browser: {e}");
        }
    }
}

type SignIn = Shared<BoxFuture<'static, Result<(), String>>>;

pub struct OAuthSession {
    endpoint: String,
    options: OAuthOptions,
    browser: Arc<dyn BrowserOpener>,
    store_dir: PathBuf,
    manager: tokio::sync::Mutex<Option<AuthorizationManager>>,
    pending: Mutex<Option<SignIn>>,
}

fn auth_error(e: AuthError) -> String {
    e.to_string()
}

fn with_authorize_params(url: &str, params: &[(String, String)]) -> Result<String, String> {
    let mut url = Url::parse(url).map_err(|e| e.to_string())?;
    for (key, value) in params {
        url.query_pairs_mut().append_pair(key, value);
    }
    Ok(url.into())
}

fn query_param(url: &str, name: &str) -> Option<String> {
    let url = Url::parse(url).ok()?;
    url.query_pairs().find(|(k, _)| k == name).map(|(_, v)| v.into_owned())
}

fn port_of(redirect_uri: &str) -> Option<u16> {
    Url::parse(redirect_uri).ok()?.port()
}

impl OAuthSession {
    /// A session whose tokens live in `store_dir`; `None` uses the user's cache.
    pub fn new(
        endpoint: &str,
        options: OAuthOptions,
        browser: Arc<dyn BrowserOpener>,
        store_dir: Option<PathBuf>,
    ) -> Result<Arc<Self>, String> {
        check_authorize_params(&options.authorize_params)?;
        let store_dir = match store_dir {
            Some(dir) => dir,
            None => dirs::cache_dir().ok_or("no cache directory")?.join("mcp-connect").join("oauth"),
        };
        Ok(Arc::new(Self {
            endpoint: endpoint.to_string(),
            options,
            browser,
            store_dir,
            manager: tokio::sync::Mutex::new(None),
            pending: Mutex::new(None),
        }))
    }

    fn store(&self) -> FileCredentialStore {
        FileCredentialStore::at(&self.store_dir, &self.endpoint)
    }

    async fn new_manager(&self) -> Result<AuthorizationManager, String> {
        let mut manager = AuthorizationManager::new(self.endpoint.as_str()).await.map_err(auth_error)?;
        manager.set_credential_store(self.store());
        if let (Some(auth_url), Some(token_url)) = (&self.options.auth_url, &self.options.token_url) {
            let mut metadata = rmcp::transport::auth::AuthorizationMetadata::default();
            metadata.authorization_endpoint = auth_url.clone();
            metadata.token_endpoint = token_url.clone();
            manager.set_metadata(metadata);
        }
        Ok(manager)
    }

    /// The redirect URI: `[port]`/flag, then the stored one's port, then 8085.
    fn redirect_uri(&self, stored: Option<&str>) -> String {
        let port = self
            .options
            .redirect_port
            .or_else(|| stored.and_then(port_of))
            .unwrap_or(DEFAULT_PORT);
        format!("http://localhost:{port}{}", self.options.callback_path)
    }

    /// A manager configured from saved credentials, if there are any.
    async fn manager_from_store(&self) -> Result<Option<AuthorizationManager>, String> {
        let store = self.store();
        if store.load().await.map_err(auth_error)?.is_none() {
            return Ok(None);
        }
        let mut manager = self.new_manager().await?;
        if !manager.initialize_from_store().await.map_err(auth_error)? {
            return Ok(None);
        }

        let (stored_secret, stored_redirect) = store.client().map_err(auth_error)?;
        let Some(stored) = store.load().await.map_err(auth_error)? else { return Ok(None) };
        let redirect = self.redirect_uri(stored_redirect.as_deref());
        let mut config = rmcp::transport::auth::OAuthClientConfig::new(stored.client_id, redirect)
            .with_scopes(self.options.scopes.clone());
        if let Some(secret) = stored_secret.or_else(|| self.options.client_secret.clone()) {
            config = config.with_client_secret(secret);
        }
        manager.configure_client(config).map_err(auth_error)?;
        Ok(Some(manager))
    }

    /// A current token, refreshed if expired; `None` when a sign in is needed.
    pub async fn token(&self) -> Option<String> {
        let mut manager = self.manager.lock().await;
        if manager.is_none() {
            *manager = self.manager_from_store().await.unwrap_or_else(|e| {
                warn!("cannot load saved credentials: {e}");
                None
            });
        }
        let token = manager.as_ref()?.get_access_token().await;
        token.map_err(|e| warn!("no usable token: {e}")).ok()
    }

    /// Forces a refresh after a 401; false when there is nothing to refresh.
    pub async fn refresh(&self) -> bool {
        let manager = self.manager.lock().await;
        match manager.as_ref() {
            Some(manager) => manager.refresh_token().await.is_ok(),
            None => false,
        }
    }

    /// The saved access token; changes whenever anyone saves a new one.
    async fn saved_token(&self) -> Option<String> {
        let stored = self.store().load().await.ok().flatten()?;
        let value = serde_json::to_value(stored).ok()?;
        value.pointer("/token_response/access_token")?.as_str().map(str::to_string)
    }

    async fn sign_in_now(&self) -> Result<(), String> {
        let store = self.store();
        let before = self.saved_token().await;
        let _lock = lock_file(store.sign_in_lock()).await.map_err(|e| e.to_string())?;

        // Another process signed in while this one waited. A token that was
        // already saved does not count: the remote may have revoked it.
        let after = self.saved_token().await;
        if after.is_some() && after != before {
            if let Some(manager) = self.manager_from_store().await? {
                *self.manager.lock().await = Some(manager);
                return Ok(());
            }
        }

        let mut manager = self.new_manager().await?;
        if self.options.auth_url.is_none() {
            let resolution = manager.resolve_metadata().await.map_err(auth_error)?;
            // The code and refresh token go to this endpoint
            check_browser_url(&resolution.metadata.token_endpoint)?;
            manager.set_metadata(resolution.metadata);
        }

        let (_, stored_redirect) = store.client().map_err(auth_error)?;
        let redirect = self.redirect_uri(stored_redirect.as_deref());
        let port = port_of(&redirect).unwrap_or(DEFAULT_PORT);
        let listener = callback::bind(port).await.map_err(|e| e.to_string())?;

        let mut request = AuthorizationRequest::new(redirect.clone()).with_client_name(CLIENT_NAME);
        if !self.options.scopes.is_empty() {
            request = request.with_scopes(self.options.scopes.clone());
        }
        if let Some(client_id) = &self.options.client_id {
            request = request.with_preregistered_client(client_id.clone());
            if let Some(secret) = &self.options.client_secret {
                request = request.with_client_secret(secret.clone());
            }
        }

        let session = AuthorizationSession::new(manager, request).await.map_err(|(_, e)| auth_error(e))?;
        let url = with_authorize_params(session.get_authorization_url(), &self.options.authorize_params)?;
        check_browser_url(&url)?;
        let state = query_param(&url, "state").ok_or("sign in URL has no state")?;
        self.browser.open(&url);

        let callback = callback::wait(&listener, &self.options.callback_path, &state);
        let (code, state) = tokio::time::timeout(self.options.sign_in_timeout, callback)
            .await
            .map_err(|_| "sign in timed out".to_string())?
            .map_err(|e| e.to_string())?;
        session.handle_callback(&code, &state).await.map_err(auth_error)?;

        store.set_client(self.options.client_secret.clone(), &redirect).map_err(auth_error)?;
        *self.manager.lock().await = Some(session.auth_manager);
        info!("signed in to {}", self.endpoint);
        Ok(())
    }

    /// Runs the browser sign in once, however many callers ask at the same time.
    /// It keeps running if callers give up, so the token still gets saved.
    pub async fn sign_in(self: &Arc<Self>) -> Result<(), String> {
        let flight = {
            let mut pending = self.pending.lock().unwrap();
            if let Some(flight) = pending.as_ref() {
                flight.clone()
            } else {
                let this = Arc::clone(self);
                let flight: SignIn = async move {
                    let result = this.sign_in_now().await;
                    *this.pending.lock().unwrap() = None;
                    result
                }
                .boxed()
                .shared();
                tokio::spawn(flight.clone());
                *pending = Some(flight.clone());
                flight
            }
        };
        flight.await
    }

    /// Waits for a sign in still running, so its token is saved before exit.
    pub async fn pending_sign_in(&self) {
        let flight = self.pending.lock().unwrap().clone();
        if let Some(flight) = flight {
            let _ = tokio::time::timeout(self.options.sign_in_timeout, flight).await;
        }
    }

    /// Removes saved credentials for this remote, new and old format.
    pub fn clear(&self) -> std::io::Result<()> {
        self.store().clear_all()
    }
}
