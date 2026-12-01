use crate::error::{ClientError, Result};
use crate::transport::{create_transport, McpClientTransport, TransportConfig};
use mcp_types::{McpClient, TransportType};
use rmcp::model::{
    ClientCapabilities, Implementation, InitializeRequestParams, InitializeResult, ProtocolVersion,
};
use serde_json::{json, Value};
use std::sync::Arc;
use tokio::sync::Mutex;
use tracing::{error, info, warn};

// serve passes the remote's negotiated version straight to the local client,
// so this must be one that today's MCP clients accept. rmcp's default tracks
// the newest spec, which older clients disconnect on.
const PROTOCOL_VERSION: ProtocolVersion = ProtocolVersion::V_2025_06_18;

const INITIALIZED_NOTIFICATION: &str = r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#;

fn is_initialize(request: &str) -> bool {
    serde_json::from_str::<Value>(request)
        .map(|v| v["method"] == "initialize")
        .unwrap_or(false)
}

/// Open a fresh session on a rebuilt transport before reuse.
async fn replay_handshake(transport: &mut dyn McpClientTransport, init_request: &str) -> Result<()> {
    transport.send_request(init_request).await?;
    transport.send_request(INITIALIZED_NOTIFICATION).await?;
    Ok(())
}

pub struct McpRemoteClient {
    transports: Vec<(TransportType, TransportConfig)>,
    current_transport: Arc<Mutex<Option<Box<dyn McpClientTransport>>>>,
    current_transport_index: Arc<Mutex<usize>>,
    initialized: Arc<Mutex<bool>>,
    client_info: Implementation,
    capabilities: ClientCapabilities,
    request_id: Arc<Mutex<u64>>,
    /// Last successful initialize request, replayed when the transport is
    /// rebuilt so the new session is initialized before it is used.
    init_request: Arc<Mutex<Option<String>>>,
}

impl McpRemoteClient {
    pub fn new(primary_endpoint: String, fallback_transports: Vec<TransportType>) -> Self {
        let mut transports = vec![];

        // Primary transport (HTTP by default)
        let primary_config = TransportConfig {
            endpoint: primary_endpoint,
            ..Default::default()
        };
        transports.push((TransportType::Http, primary_config));

        // Add fallback transports
        for transport_type in fallback_transports {
            let config = match transport_type {
                TransportType::Stdio => TransportConfig {
                    endpoint: "mcp-server".to_string(), // Default server command
                    ..Default::default()
                },
                TransportType::Tcp => TransportConfig {
                    endpoint: "8080".to_string(), // Default port
                    ..Default::default()
                },
                TransportType::Http => continue, // Skip if already added as primary
            };
            transports.push((transport_type, config));
        }

        let client_info = Implementation::new("mcp-connect-client", "0.1.0");

        let capabilities = ClientCapabilities::builder()
            .enable_experimental()
            .build();

        Self {
            transports,
            current_transport: Arc::new(Mutex::new(None)),
            current_transport_index: Arc::new(Mutex::new(0)),
            initialized: Arc::new(Mutex::new(false)),
            client_info,
            capabilities,
            request_id: Arc::new(Mutex::new(1)),
            init_request: Arc::new(Mutex::new(None)),
        }
    }

    pub async fn with_custom_transports(transports: Vec<(TransportType, TransportConfig)>) -> Self {
        let client_info = Implementation::new("mcp-connect-client", "0.1.0");

        let capabilities = ClientCapabilities::builder()
            .enable_experimental()
            .build();

        Self {
            transports,
            current_transport: Arc::new(Mutex::new(None)),
            current_transport_index: Arc::new(Mutex::new(0)),
            initialized: Arc::new(Mutex::new(false)),
            client_info,
            capabilities,
            request_id: Arc::new(Mutex::new(1)),
            init_request: Arc::new(Mutex::new(None)),
        }
    }

    pub fn new_with_config(primary_config: TransportConfig, fallback_transports: Vec<TransportType>) -> Self {
        let mut transports = vec![];

        // Primary transport (HTTP by default)
        transports.push((TransportType::Http, primary_config));

        // Add fallback transports
        for transport_type in fallback_transports {
            let config = match transport_type {
                TransportType::Stdio => TransportConfig {
                    endpoint: "mcp-server".to_string(), // Default server command
                    ..Default::default()
                },
                TransportType::Tcp => TransportConfig {
                    endpoint: "8080".to_string(), // Default port
                    ..Default::default()
                },
                TransportType::Http => continue, // Skip if already added as primary
            };
            transports.push((transport_type, config));
        }

        let client_info = Implementation::new("mcp-connect-client", "0.1.0");

        let capabilities = ClientCapabilities::builder()
            .enable_experimental()
            .build();

        Self {
            transports,
            current_transport: Arc::new(Mutex::new(None)),
            current_transport_index: Arc::new(Mutex::new(0)),
            initialized: Arc::new(Mutex::new(false)),
            client_info,
            capabilities,
            request_id: Arc::new(Mutex::new(1)),
            init_request: Arc::new(Mutex::new(None)),
        }
    }

    async fn next_request_id(&self) -> u64 {
        let mut id = self.request_id.lock().await;
        *id += 1;
        *id
    }

    async fn try_connect_transport(&self, index: usize) -> Result<Box<dyn McpClientTransport>> {
        if index >= self.transports.len() {
            return Err(ClientError::Connection("No more transports to try".to_string()));
        }

        let (transport_type, config) = &self.transports[index];
        info!("Attempting to connect using {:?} transport", transport_type);

        let mut transport = create_transport(transport_type.clone(), config.clone()).await?;
        transport.connect().await?;

        Ok(transport)
    }

    async fn connect_with_fallbacks(&self) -> Result<()> {
        let current_index = *self.current_transport_index.lock().await;

        for i in current_index..self.transports.len() {
            match self.try_connect_transport(i).await {
                Ok(transport) => {
                    *self.current_transport.lock().await = Some(transport);
                    *self.current_transport_index.lock().await = i;
                    info!("Successfully connected using transport {}", i);
                    return Ok(());
                }
                Err(e) => {
                    warn!("Transport {} failed: {}", i, e);
                }
            }
        }

        Err(ClientError::Connection("All transports failed".to_string()))
    }

    /// Returns true when a new transport had to be built.
    async fn ensure_connected(&self) -> Result<bool> {
        let transport_guard = self.current_transport.lock().await;
        if let Some(transport) = transport_guard.as_ref() {
            if transport.is_connected().await {
                return Ok(false);
            }
        }
        drop(transport_guard);

        // Try to reconnect
        self.connect_with_fallbacks().await?;
        Ok(true)
    }

    async fn send_request_with_retry(&self, request: &str) -> Result<String> {
        const MAX_RETRY_ATTEMPTS: usize = 3;
        const BASE_DELAY_MS: u64 = 100;

        let mut attempted_transports = std::collections::HashSet::new();

        let sending_init = is_initialize(request);

        for attempt in 1..=MAX_RETRY_ATTEMPTS {
            let rebuilt = self.ensure_connected().await?;
            let replay = if rebuilt && !sending_init {
                self.init_request.lock().await.clone()
            } else {
                None
            };

            let current_index = *self.current_transport_index.lock().await;
            attempted_transports.insert(current_index);

            let mut transport_guard = self.current_transport.lock().await;
            if let Some(transport) = transport_guard.as_mut() {
                let result = match replay {
                    Some(init) => match replay_handshake(transport.as_mut(), &init).await {
                        Ok(()) => transport.send_request(request).await,
                        Err(e) => Err(e),
                    },
                    None => transport.send_request(request).await,
                };

                match result {
                    Ok(response) => {
                        if sending_init {
                            *self.init_request.lock().await = Some(request.to_string());
                        }
                        return Ok(response);
                    }
                    Err(e) => {
                        error!("Request attempt {} failed: {}", attempt, e);
                        if !e.never_sent() && !e.session_expired() {
                            return Err(e);
                        }

                        // Mark transport as disconnected
                        drop(transport_guard);
                        *self.current_transport.lock().await = None;

                        // Move to next transport (without wrap-around to avoid infinite loop)
                        let mut index_guard = self.current_transport_index.lock().await;
                        let next_index = *index_guard + 1;

                        // Check if we've exhausted all transports
                        if next_index >= self.transports.len() || attempted_transports.len() >= self.transports.len() {
                            if attempt == MAX_RETRY_ATTEMPTS {
                                return Err(e);
                            }
                            // Reset to first transport for next retry round
                            *index_guard = 0;
                            attempted_transports.clear();
                        } else {
                            *index_guard = next_index;
                        }

                        // Exponential backoff before retry
                        let delay = BASE_DELAY_MS * (1 << (attempt - 1));
                        tokio::time::sleep(std::time::Duration::from_millis(delay)).await;
                    }
                }
            } else {
                return Err(ClientError::Connection("No transport available".to_string()));
            }
        }

        Err(ClientError::Connection("All retry attempts failed".to_string()))
    }

    fn init_params(&self) -> InitializeRequestParams {
        InitializeRequestParams::new(self.capabilities.clone(), self.client_info.clone())
            .with_protocol_version(PROTOCOL_VERSION)
    }

    // The spec requires this after a successful initialize; servers may
    // refuse other requests until it arrives.
    async fn notify_initialized(&self) {
        if let Err(e) = self.send_request_with_retry(INITIALIZED_NOTIFICATION).await {
            warn!("Failed to send initialized notification: {}", e);
        }
    }

    pub async fn initialize(&self) -> Result<InitializeResult> {
        let request_id = self.next_request_id().await;

        let request_params = self.init_params();

        let json_request = json!({
            "jsonrpc": "2.0",
            "id": request_id,
            "method": "initialize",
            "params": request_params
        });

        let request_str = json_request.to_string();
        info!("Sending initialization request: {}", request_str);
        let response = self.send_request_with_retry(&request_str).await?;
        info!("Received initialization response: {}", response);

        if response == "{}" || response.trim().is_empty() {
            // HTTP transport might return empty response for 202 Accepted
            warn!("Received empty response, assuming initialization succeeded");
            *self.initialized.lock().await = true;
            self.notify_initialized().await;
            return Ok(InitializeResult::new(Default::default())
                .with_server_info(Implementation::new("unknown", "unknown")));
        }

        let parsed: Value = serde_json::from_str(&response)
            .map_err(|e| ClientError::Json(e))?;

        if let Some(error) = parsed.get("error") {
            return Err(ClientError::Protocol(format!("Initialize error: {}", error)));
        }

        let result: InitializeResult = serde_json::from_value(
            parsed.get("result").unwrap_or(&Value::Null).clone()
        )?;

        *self.initialized.lock().await = true;
        self.notify_initialized().await;
        info!("Successfully initialized MCP client");

        Ok(result)
    }

    pub async fn list_tools(&self) -> Result<Value> {
        if !*self.initialized.lock().await {
            return Err(ClientError::Protocol("Client not initialized".to_string()));
        }

        let request_id = self.next_request_id().await;
        let request = json!({
            "jsonrpc": "2.0",
            "id": request_id,
            "method": "tools/list"
        });

        let response = self.send_request_with_retry(&request.to_string()).await?;

        if response == "{}" || response.trim().is_empty() {
            return Ok(json!({"tools": []}));
        }

        let parsed: Value = serde_json::from_str(&response)?;

        if let Some(error) = parsed.get("error") {
            return Err(ClientError::Protocol(format!("List tools error: {}", error)));
        }

        Ok(parsed.get("result").unwrap_or(&Value::Null).clone())
    }

    pub async fn list_resources(&self) -> Result<Value> {
        if !*self.initialized.lock().await {
            return Err(ClientError::Protocol("Client not initialized".to_string()));
        }

        let request_id = self.next_request_id().await;
        let request = json!({
            "jsonrpc": "2.0",
            "id": request_id,
            "method": "resources/list"
        });

        let response = self.send_request_with_retry(&request.to_string()).await?;

        if response == "{}" || response.trim().is_empty() {
            return Ok(json!({"resources": []}));
        }

        let parsed: Value = serde_json::from_str(&response)?;

        if let Some(error) = parsed.get("error") {
            return Err(ClientError::Protocol(format!("List resources error: {}", error)));
        }

        Ok(parsed.get("result").unwrap_or(&Value::Null).clone())
    }

    pub async fn call_tool(&self, name: &str, arguments: Value) -> Result<Value> {
        if !*self.initialized.lock().await {
            return Err(ClientError::Protocol("Client not initialized".to_string()));
        }

        let request_id = self.next_request_id().await;
        let request = json!({
            "jsonrpc": "2.0",
            "id": request_id,
            "method": "tools/call",
            "params": {
                "name": name,
                "arguments": arguments
            }
        });

        let response = self.send_request_with_retry(&request.to_string()).await?;

        if response == "{}" || response.trim().is_empty() {
            return Err(ClientError::Protocol("Empty response for tool call".to_string()));
        }

        let parsed: Value = serde_json::from_str(&response)?;

        if let Some(error) = parsed.get("error") {
            return Err(ClientError::Protocol(format!("Tool call error: {}", error)));
        }

        Ok(parsed.get("result").unwrap_or(&Value::Null).clone())
    }

    pub async fn read_resource(&self, uri: &str) -> Result<Value> {
        if !*self.initialized.lock().await {
            return Err(ClientError::Protocol("Client not initialized".to_string()));
        }

        let request_id = self.next_request_id().await;
        let request = json!({
            "jsonrpc": "2.0",
            "id": request_id,
            "method": "resources/read",
            "params": {
                "uri": uri
            }
        });

        let response = self.send_request_with_retry(&request.to_string()).await?;

        if response == "{}" || response.trim().is_empty() {
            return Err(ClientError::Protocol("Empty response for resource read".to_string()));
        }

        let parsed: Value = serde_json::from_str(&response)?;

        if let Some(error) = parsed.get("error") {
            return Err(ClientError::Protocol(format!("Resource read error: {}", error)));
        }

        Ok(parsed.get("result").unwrap_or(&Value::Null).clone())
    }
}

#[async_trait::async_trait]
impl McpClient for McpRemoteClient {
    async fn connect(&mut self) -> mcp_types::Result<()> {
        // A new connection starts a new session: end the old one and
        // forget its handshake, which the caller will redo.
        if let Some(mut old) = self.current_transport.lock().await.take() {
            let _ = old.disconnect().await;
        }
        *self.init_request.lock().await = None;

        self.connect_with_fallbacks().await
            .map_err(|e| mcp_types::McpError::Connection(e.to_string()))
    }

    async fn send_request(&mut self, request: &str) -> mcp_types::Result<String> {
        self.send_request_with_retry(request).await
            .map_err(|e| mcp_types::McpError::Transport(e.to_string()))
    }

    async fn disconnect(&mut self) -> mcp_types::Result<()> {
        if let Some(mut transport) = self.current_transport.lock().await.take() {
            transport.disconnect().await
                .map_err(|e| mcp_types::McpError::Transport(e.to_string()))?;
        }
        *self.initialized.lock().await = false;
        *self.init_request.lock().await = None;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_init_params_protocol_version() {
        let client = McpRemoteClient::new("http://127.0.0.1/mcp".to_string(), vec![]);
        assert_eq!(client.init_params().protocol_version, ProtocolVersion::V_2025_06_18);
    }

    // No roots/list handler exists, so advertising roots would leave a
    // server's request unanswered.
    #[test]
    fn test_init_params_no_roots() {
        let client = McpRemoteClient::new("http://127.0.0.1/mcp".to_string(), vec![]);
        assert!(client.init_params().capabilities.roots.is_none());
    }
}
