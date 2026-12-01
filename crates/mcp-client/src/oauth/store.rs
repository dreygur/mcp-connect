//! Saved OAuth credentials, one file per remote.
//!
//! rmcp's `StoredCredentials` has no client secret, so the file wraps it with
//! the secret and redirect URI a later run needs to refresh.
//!
//!   <cache>/mcp-connect/oauth/<md5>.v2.json   this store
//!   <cache>/mcp-connect/oauth/<md5>.json      old format, converted once, left in place

use super::convert::{legacy_path, read_legacy};
use async_trait::async_trait;
use rmcp::transport::auth::{AuthError, CredentialRefreshGuard, CredentialStore, StoredCredentials};
use serde::{Deserialize, Serialize};
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};

const STORE_DIR: [&str; 2] = ["mcp-connect", "oauth"];

#[derive(Default, Serialize, Deserialize)]
struct FileContent {
    client_secret: Option<String>,
    redirect_uri: Option<String>,
    credentials: Option<StoredCredentials>,
}

fn store_error(context: &str, e: impl std::fmt::Display) -> AuthError {
    AuthError::CredentialStoreError(format!("{context}: {e}"))
}

/// Creates the file readable by its owner only, before any secret is in it.
fn create_private(path: &Path) -> std::io::Result<File> {
    let mut options = OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options.open(path)
}

pub struct FileCredentialStore {
    path: PathBuf,
    legacy: PathBuf,
    lock: PathBuf,
}

impl FileCredentialStore {
    /// The store for `endpoint` under `dir`.
    pub fn at(dir: &Path, endpoint: &str) -> Self {
        let hash = format!("{:x}", md5::compute(endpoint.as_bytes()));
        Self {
            path: dir.join(format!("{hash}.v2.json")),
            legacy: legacy_path(dir, endpoint),
            lock: dir.join(format!("{hash}.v2.lock")),
        }
    }

    /// The store for `endpoint` in the user's cache directory.
    pub fn for_endpoint(endpoint: &str) -> Option<Self> {
        let dir = STORE_DIR.iter().fold(dirs::cache_dir()?, |dir, part| dir.join(part));
        Some(Self::at(&dir, endpoint))
    }

    /// The lock file shared by every process signing in to this remote.
    pub fn sign_in_lock(&self) -> PathBuf {
        self.path.with_extension("signin.lock")
    }

    fn read(&self) -> Result<FileContent, AuthError> {
        if let Ok(text) = std::fs::read_to_string(&self.path) {
            return serde_json::from_str(&text).or_else(|_| Ok(FileContent::default()));
        }
        let Some(old) = read_legacy(&self.legacy) else {
            return Ok(FileContent::default());
        };
        let content = FileContent {
            client_secret: old.client_secret,
            redirect_uri: Some(old.redirect_uri),
            credentials: serde_json::from_value(old.credentials).ok(),
        };
        self.write(&content)?;
        Ok(content)
    }

    /// Writes a temp file, then renames it, so a crash never leaves half a file.
    fn write(&self, content: &FileContent) -> Result<(), AuthError> {
        let dir = self.path.parent().ok_or_else(|| store_error("store path", "no parent"))?;
        std::fs::create_dir_all(dir).map_err(|e| store_error("create store dir", e))?;

        let json = serde_json::to_vec_pretty(content).map_err(|e| store_error("encode", e))?;
        let temp = self.path.with_extension("tmp");
        let mut file = create_private(&temp).map_err(|e| store_error("write", e))?;
        file.write_all(&json).map_err(|e| store_error("write", e))?;
        file.sync_all().map_err(|e| store_error("write", e))?;
        std::fs::rename(&temp, &self.path).map_err(|e| store_error("rename", e))
    }

    /// The client secret and redirect URI saved with the credentials.
    pub fn client(&self) -> Result<(Option<String>, Option<String>), AuthError> {
        let content = self.read()?;
        Ok((content.client_secret, content.redirect_uri))
    }

    pub fn set_client(&self, secret: Option<String>, redirect_uri: &str) -> Result<(), AuthError> {
        let mut content = self.read()?;
        content.client_secret = secret;
        content.redirect_uri = Some(redirect_uri.to_string());
        self.write(&content)
    }

    /// Removes this store and the old file, so nothing converts back.
    pub fn clear_all(&self) -> std::io::Result<()> {
        for path in [&self.path, &self.legacy] {
            match std::fs::remove_file(path) {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e),
                _ => {}
            }
        }
        Ok(())
    }
}

/// Holds an exclusive file lock until dropped.
struct LockGuard(File);

impl Drop for LockGuard {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}

/// Takes an exclusive lock on `path`, creating it; blocks until free.
pub async fn lock_file(path: PathBuf) -> std::io::Result<impl Send + 'static> {
    tokio::task::spawn_blocking(move || {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let file = OpenOptions::new().create(true).truncate(false).write(true).open(&path)?;
        file.lock()?;
        Ok(LockGuard(file))
    })
    .await
    .map_err(std::io::Error::other)?
}

#[async_trait]
impl CredentialStore for FileCredentialStore {
    async fn load(&self) -> Result<Option<StoredCredentials>, AuthError> {
        Ok(self.read()?.credentials)
    }

    async fn save(&self, credentials: StoredCredentials) -> Result<(), AuthError> {
        let mut content = self.read()?;
        content.credentials = Some(credentials);
        self.write(&content)
    }

    async fn clear(&self) -> Result<(), AuthError> {
        let mut content = self.read()?;
        content.credentials = None;
        self.write(&content)
    }

    // Another process may refresh the same remote; rmcp reloads after this lock
    async fn acquire_refresh_guard(&self) -> Result<Option<CredentialRefreshGuard>, AuthError> {
        let guard = lock_file(self.lock.clone()).await.map_err(|e| store_error("lock", e))?;
        Ok(Some(CredentialRefreshGuard::new(guard)))
    }
}
