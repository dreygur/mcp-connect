//! Tokens from an `OAuthSession` for clients built on `TokenProvider` (`serve`).

use super::session::OAuthSession;
use crate::auth::TokenProvider;
use crate::error::{ClientError, Result};
use async_trait::async_trait;
use std::sync::Arc;

/// A current token on every call, refreshed when expired.
pub struct ManagerTokenProvider(pub Arc<OAuthSession>);

#[async_trait]
impl TokenProvider for ManagerTokenProvider {
    async fn get_token(&self) -> Result<String> {
        self.0
            .token()
            .await
            .ok_or_else(|| ClientError::Auth("sign in again: run mcp-connect auth <url>".to_string()))
    }
}
