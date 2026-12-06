//! Loopback Streamable HTTP MCP relay server (`cockpit-code-mcp`).
//!
//! Binds strictly to `127.0.0.1:0`, authenticates every `/mcp` call with a
//! per-session Bearer token that is revoked when the child session ends or
//! crashes, and formats the exact `mcpServers` payload for ACP and Codex.

pub mod dispatch;
mod http;
pub mod tokens;

use crate::types::{HarnessError, RELAY_SERVER_NAME, RelayConnectionInfo, RelayToken, Result};
use dispatch::RelayBackend;
use serde_json::{Value, json};
use std::{net::Ipv4Addr, sync::Arc, time::Duration};
use tokens::{RelayScope, TokenRegistry};
use tokio::{
    net::TcpListener,
    sync::Semaphore,
    task::{JoinHandle, JoinSet},
};
use tokio_util::sync::CancellationToken;

const MAX_CONCURRENT_CONNECTIONS: usize = 64;

/// Running loopback HTTP MCP relay shared across one cockpit-code session's tree.
pub struct McpRelayServer {
    port: u16,
    tokens: Arc<TokenRegistry>,
    cancel: CancellationToken,
    accept_task: Option<JoinHandle<()>>,
}

/// Cloneable revocation handle bound to one issued relay token so transport
/// EOF / process death can revoke the token immediately without holding the lease.
#[derive(Clone)]
pub struct RelayRevoker {
    tokens: Arc<TokenRegistry>,
    token: RelayToken,
}

impl RelayRevoker {
    pub fn revoke(&self) {
        self.tokens.revoke(&self.token);
    }
}

/// RAII token lease that automatically revokes its relay token on drop.
pub struct RelayTokenLease {
    tokens: Arc<TokenRegistry>,
    info: RelayConnectionInfo,
    revoked: bool,
}

impl RelayTokenLease {
    pub fn info(&self) -> &RelayConnectionInfo {
        &self.info
    }

    pub fn revoker(&self) -> RelayRevoker {
        RelayRevoker {
            tokens: Arc::clone(&self.tokens),
            token: self.info.token().clone(),
        }
    }

    pub fn revoke_now(&mut self) {
        if !self.revoked {
            self.tokens.revoke(self.info.token());
            self.revoked = true;
        }
    }
}

impl Drop for RelayTokenLease {
    fn drop(&mut self) {
        self.revoke_now();
    }
}

impl McpRelayServer {
    /// Start listening on an ephemeral loopback port (`127.0.0.1:0`).
    pub async fn start(backend: Arc<dyn RelayBackend>) -> Result<Self> {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
            .await
            .map_err(|e| HarnessError::Relay(format!("failed to bind loopback relay: {e}")))?;
        let port = listener
            .local_addr()
            .map_err(|e| HarnessError::Relay(format!("failed to read relay addr: {e}")))?
            .port();
        let tokens = Arc::new(TokenRegistry::new());
        let cancel = CancellationToken::new();
        let accept_task =
            spawn_accept_loop(listener, port, tokens.clone(), backend, cancel.clone());
        Ok(Self {
            port,
            tokens,
            cancel,
            accept_task: Some(accept_task),
        })
    }

    pub fn port(&self) -> u16 {
        self.port
    }

    pub fn url(&self) -> String {
        format!("http://127.0.0.1:{}/mcp", self.port)
    }

    pub fn active_token_count(&self) -> usize {
        self.tokens.active_count()
    }

    /// Issue a per-session token bound to `scope` wrapped in an RAII [`RelayTokenLease`].
    pub fn issue_lease(&self, scope: RelayScope) -> Result<RelayTokenLease> {
        let token = self.tokens.issue(scope)?;
        Ok(RelayTokenLease {
            tokens: Arc::clone(&self.tokens),
            info: RelayConnectionInfo::new(self.url(), token),
            revoked: false,
        })
    }

    /// Issue a raw token (caller must revoke via [`Self::revoke_token`] or [`Self::revoke_session`]).
    pub fn issue_token(&self, scope: RelayScope) -> Result<RelayConnectionInfo> {
        let token = self.tokens.issue(scope)?;
        Ok(RelayConnectionInfo::new(self.url(), token))
    }

    pub fn revoke_token(&self, token: &RelayToken) -> bool {
        self.tokens.revoke(token)
    }

    pub fn revoke_session(&self, session_id: &str) -> usize {
        self.tokens.revoke_session(session_id)
    }

    pub fn revoke_agent(&self, session_id: &str, agent_id: &str) -> usize {
        self.tokens.revoke_agent(session_id, agent_id)
    }

    /// Immediately revoke every issued token and cancel the listener/connections.
    pub fn stop(&self) {
        self.tokens.revoke_all();
        self.cancel.cancel();
    }

    /// Revoke all tokens, cancel the listener and active connections, and wait for cleanup.
    pub async fn shutdown(mut self) {
        self.stop();
        if let Some(handle) = self.accept_task.take() {
            let _ = tokio::time::timeout(Duration::from_secs(3), handle).await;
        }
    }
}

impl Drop for McpRelayServer {
    fn drop(&mut self) {
        self.tokens.revoke_all();
        self.cancel.cancel();
    }
}

/// Format the ACP `session/new` `mcpServers` entry for this relay connection.
pub fn acp_mcp_server_entry(info: &RelayConnectionInfo) -> Value {
    json!({
        "type": "http",
        "name": info.server_name(),
        "url": info.url(),
        "headers": [
            { "name": "Authorization", "value": info.authorization_header() }
        ]
    })
}

/// Format the dotted `thread/start` `config` key/value for Codex `app-server`.
pub fn codex_mcp_server_config(info: &RelayConnectionInfo) -> (String, Value) {
    let key = format!("mcp_servers.{RELAY_SERVER_NAME}");
    let value = json!({
        "url": info.url(),
        "http_headers": {
            "Authorization": info.authorization_header()
        }
    });
    (key, value)
}

fn spawn_accept_loop(
    listener: TcpListener,
    port: u16,
    tokens: Arc<TokenRegistry>,
    backend: Arc<dyn RelayBackend>,
    cancel: CancellationToken,
) -> JoinHandle<()> {
    let limiter = Arc::new(Semaphore::new(MAX_CONCURRENT_CONNECTIONS));
    tokio::spawn(async move {
        let mut active: JoinSet<()> = JoinSet::new();
        loop {
            // Reap completed connection tasks without blocking.
            while active.try_join_next().is_some() {}

            let permit = tokio::select! {
                biased;
                _ = cancel.cancelled() => break,
                acquired = limiter.clone().acquire_owned() => match acquired {
                    Ok(p) => p,
                    Err(_) => break,
                },
            };
            let accepted = tokio::select! {
                biased;
                _ = cancel.cancelled() => break,
                res = listener.accept() => res,
            };
            let (socket, _) = match accepted {
                Ok(pair) => pair,
                Err(_) => {
                    drop(permit);
                    tokio::time::sleep(Duration::from_millis(20)).await;
                    continue;
                }
            };
            let tokens = Arc::clone(&tokens);
            let backend = Arc::clone(&backend);
            let conn_cancel = cancel.child_token();
            active.spawn(async move {
                let _permit = permit;
                http::handle_connection(socket, port, tokens, backend, conn_cancel).await;
            });
        }
        // Gracefully drain or abort all active connection tasks on shutdown.
        let drain = async { while active.join_next().await.is_some() {} };
        if tokio::time::timeout(Duration::from_secs(2), drain)
            .await
            .is_err()
        {
            active.abort_all();
            while active.join_next().await.is_some() {}
        }
    })
}
