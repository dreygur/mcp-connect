use crate::error::Result;
use async_trait::async_trait;

#[async_trait]
pub trait ProxyStrategy: Send + Sync {
    async fn handle_request(&self, request: &str) -> Result<Option<String>>;
    async fn initialize(&self) -> Result<()>;
    async fn shutdown(&self) -> Result<()>;
}
