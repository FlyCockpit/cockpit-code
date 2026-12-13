//! Client for `cockpit-code mcp` CLI commands used by non-ACP harnesses.
//!
//! Reads the relay URL (`COCKPIT_CODE_MCP_URL`) and per-session bearer token
//! (`COCKPIT_CODE_MCP_TOKEN`) strictly from environment variables (never argv),
//! verifies the URL is loopback HTTP (no proxy, pinned `localhost` -> 127.0.0.1)
//! before transmitting the token, and speaks JSON-RPC 2.0 to the live relay.

use crate::types::{HarnessError, RelayConnectionInfo, RelayToken, Result};
use code_engine::harness_api::SharedMcpDescriptor;
use serde_json::{Value, json};
use std::{
    env,
    net::{Ipv4Addr, SocketAddr},
    sync::atomic::{AtomicU64, Ordering},
    time::Duration,
};

pub const ENV_MCP_URL: &str = "COCKPIT_CODE_MCP_URL";
pub const ENV_MCP_TOKEN: &str = "COCKPIT_CODE_MCP_TOKEN";

/// Build the short prompt notice injected into non-ACP child harnesses so they
/// discover and call cockpit-code's shared MCP relay via `cockpit-code mcp ...`.
/// Never contains the bearer token value.
pub fn non_acp_mcp_notice(
    shared_servers: &[String],
    allow_user_queue: bool,
    allow_agents: bool,
) -> String {
    let mut lines = vec![
        "Cockpit Code shared MCP tools are available via the `cockpit-code mcp` CLI (authenticated automatically via environment):".to_owned(),
    ];
    if !shared_servers.is_empty() {
        lines.push(format!(
            "  Shared MCP servers: {}",
            shared_servers.join(", ")
        ));
    }
    lines.push("  - `cockpit-code mcp list [--server NAME]` — list shared MCP tools".into());
    lines.push("  - `cockpit-code mcp describe <SERVER> <TOOL>` — inspect a tool's schema".into());
    lines.push(
        "  - `cockpit-code mcp call <SERVER> <TOOL> --args '<JSON>'` — call a shared MCP tool"
            .into(),
    );
    lines.push(
        "  - `cockpit-code mcp script --code '<PYTHON>'` — run a Monty script with `mcp.SERVER.TOOL(...)` and discovery helpers".into(),
    );
    if allow_user_queue {
        lines.push(
            "  - `cockpit-code mcp terminal --prompt '<WHY>' --command '<CMD>'` — queue a terminal command for the user".into(),
        );
        lines.push(
            "  - `cockpit-code mcp user-script --prompt '<WHY>' --code '<PYTHON>'` — queue a Monty script with user input/secrets".into(),
        );
    }
    if allow_agents {
        lines.push(
            "  - `cockpit-code mcp agents --args '<JSON>'` — start or manage subagents in cockpit-code's tree".into(),
        );
    }
    lines.push(
        "  - `cockpit-code mcp heartbeat --args '<JSON>'` — set, list, or stop scheduled check-ins in cockpit-code".into(),
    );
    lines.push(
        "All calls pass cockpit-code's permission gate; credentials never leave cockpit-code."
            .into(),
    );
    lines.join("\n")
}

/// Environment variables passed to a non-ACP child harness so `cockpit-code mcp`
/// authenticates with the relay without exposing the token on argv.
pub fn non_acp_env_pairs(info: &RelayConnectionInfo) -> [(String, String); 2] {
    [
        (ENV_MCP_URL.to_owned(), info.url().to_owned()),
        (ENV_MCP_TOKEN.to_owned(), info.token().expose().to_owned()),
    ]
}

/// HTTP JSON-RPC client for the `cockpit-code mcp` CLI subcommands.
pub struct McpCliClient {
    url: String,
    token: RelayToken,
    http: reqwest::Client,
    next_id: AtomicU64,
}

impl McpCliClient {
    /// Construct from `COCKPIT_CODE_MCP_URL` and `COCKPIT_CODE_MCP_TOKEN`.
    pub fn from_env() -> Result<Self> {
        let url = env::var(ENV_MCP_URL).map_err(|_| {
            HarnessError::Relay(format!(
                "{ENV_MCP_URL} is not set; `cockpit-code mcp` is only available inside a cockpit-code child harness session"
            ))
        })?;
        let token = env::var(ENV_MCP_TOKEN).map_err(|_| {
            HarnessError::Relay(format!(
                "{ENV_MCP_TOKEN} is not set; `cockpit-code mcp` requires a per-session relay token"
            ))
        })?;
        Self::new(url, RelayToken::new(token))
    }

    /// Construct with an explicit loopback URL and token.
    pub fn new(url: String, token: RelayToken) -> Result<Self> {
        let port = validate_loopback_relay_url(&url)?;
        if token.expose().trim().is_empty() {
            return Err(HarnessError::Relay("relay token is empty".into()));
        }
        // Disable all env proxies (`HTTP_PROXY`, `ALL_PROXY`) and pin `localhost`
        // to `127.0.0.1` so the bearer token can never leave loopback.
        let http = reqwest::Client::builder()
            .no_proxy()
            .resolve("localhost", SocketAddr::from((Ipv4Addr::LOCALHOST, port)))
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(300))
            .build()
            .map_err(|e| HarnessError::Relay(format!("failed to construct HTTP client: {e}")))?;
        Ok(Self {
            url,
            token,
            http,
            next_id: AtomicU64::new(1),
        })
    }

    pub async fn list(&self, server: Option<&str>) -> Result<Vec<SharedMcpDescriptor>> {
        let params = match server {
            Some(s) => json!({ "server": s }),
            None => json!({}),
        };
        let result = self.rpc("cockpit/mcp_list", params).await?;
        let tools_val = result.get("tools").cloned().unwrap_or_else(|| json!([]));
        serde_json::from_value(tools_val)
            .map_err(|e| HarnessError::Relay(format!("invalid mcp_list response: {e}")))
    }

    pub async fn describe(&self, server: &str, tool: &str) -> Result<SharedMcpDescriptor> {
        let result = self
            .rpc(
                "cockpit/mcp_describe",
                json!({ "server": server, "tool": tool }),
            )
            .await?;
        serde_json::from_value(result)
            .map_err(|e| HarnessError::Relay(format!("invalid mcp_describe response: {e}")))
    }

    pub async fn call(&self, server: &str, tool: &str, arguments: Value) -> Result<(String, bool)> {
        let result = self
            .rpc(
                "cockpit/mcp_call",
                json!({ "server": server, "tool": tool, "arguments": arguments }),
            )
            .await?;
        Ok(extract_mcp_tool_text(&result))
    }

    pub async fn call_relay_tool(&self, name: &str, arguments: Value) -> Result<(String, bool)> {
        let result = self
            .rpc(
                "tools/call",
                json!({ "name": name, "arguments": arguments }),
            )
            .await?;
        Ok(extract_mcp_tool_text(&result))
    }

    async fn rpc(&self, method: &str, params: Value) -> Result<Value> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let body = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        });
        let resp = self
            .http
            .post(&self.url)
            .header("Authorization", format!("Bearer {}", self.token.expose()))
            .json(&body)
            .send()
            .await
            .map_err(|e| HarnessError::Relay(format!("relay request failed: {e}")))?;

        let status = resp.status();
        if status == reqwest::StatusCode::UNAUTHORIZED {
            return Err(HarnessError::Relay(
                "relay rejected session token (expired or revoked)".into(),
            ));
        }
        if !status.is_success() {
            let text = resp.text().await.unwrap_or_default();
            return Err(HarnessError::Relay(format!(
                "relay returned HTTP {status}: {text}"
            )));
        }
        let payload: Value = resp
            .json()
            .await
            .map_err(|e| HarnessError::Relay(format!("invalid JSON from relay: {e}")))?;
        if let Some(err) = payload.get("error").filter(|v| !v.is_null()) {
            let msg = err
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("unknown relay error");
            return Err(HarnessError::Relay(msg.to_owned()));
        }
        Ok(payload.get("result").cloned().unwrap_or(Value::Null))
    }
}

/// Ensure the CLI never sends a session Bearer token to a non-loopback host,
/// implicit port, userinfo URL, or unexpected path. Returns the validated port.
pub fn validate_loopback_relay_url(raw: &str) -> Result<u16> {
    let parsed =
        url::Url::parse(raw).map_err(|e| HarnessError::Relay(format!("invalid relay URL: {e}")))?;
    if parsed.scheme() != "http" {
        return Err(HarnessError::Relay(
            "relay URL must use loopback http://".into(),
        ));
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err(HarnessError::Relay(
            "relay URL must not contain credentials".into(),
        ));
    }
    if parsed.query().is_some() || parsed.fragment().is_some() {
        return Err(HarnessError::Relay(
            "relay URL must not contain query or fragment".into(),
        ));
    }
    match parsed.host_str() {
        Some("127.0.0.1" | "localhost" | "[::1]") => {}
        _ => {
            return Err(HarnessError::Relay(
                "refusing to send relay token to non-loopback host".into(),
            ));
        }
    }
    let Some(port) = parsed.port() else {
        return Err(HarnessError::Relay(
            "relay URL must include an explicit loopback port".into(),
        ));
    };
    if parsed.path() != "/mcp" {
        return Err(HarnessError::Relay("relay URL path must be /mcp".into()));
    }
    Ok(port)
}

fn extract_mcp_tool_text(result: &Value) -> (String, bool) {
    let is_error = result
        .get("isError")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let text = result
        .get("content")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|item| item.get("text").and_then(Value::as_str))
                .collect::<Vec<_>>()
                .join("\n")
        })
        .unwrap_or_default();
    (text, is_error)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_non_loopback_and_malformed_relay_urls() {
        assert_eq!(
            validate_loopback_relay_url("http://127.0.0.1:4321/mcp").unwrap(),
            4321
        );
        assert_eq!(
            validate_loopback_relay_url("http://localhost:4321/mcp").unwrap(),
            4321
        );
        assert!(validate_loopback_relay_url("http://127.0.0.1/mcp").is_err());
        assert!(validate_loopback_relay_url("http://user@127.0.0.1:4321/mcp").is_err());
        assert!(validate_loopback_relay_url("http://127.0.0.1:4321/mcp?x=1").is_err());
        assert!(validate_loopback_relay_url("https://evil.example/mcp").is_err());
        assert!(validate_loopback_relay_url("http://192.168.1.5:4321/mcp").is_err());
        assert!(validate_loopback_relay_url("http://127.0.0.1:4321/other").is_err());
    }

    #[test]
    fn non_acp_notice_includes_commands_and_never_secrets() {
        let notice = non_acp_mcp_notice(&["docs".into(), "github".into()], true, true);
        assert!(notice.contains("cockpit-code mcp list"));
        assert!(notice.contains("cockpit-code mcp describe"));
        assert!(notice.contains("cockpit-code mcp call"));
        assert!(notice.contains("cockpit-code mcp script"));
        assert!(notice.contains("cockpit-code mcp terminal"));
        assert!(notice.contains("cockpit-code mcp user-script"));
        assert!(notice.contains("docs, github"));

        let no_queue = non_acp_mcp_notice(&[], false, false);
        assert!(!no_queue.contains("mcp terminal"));
        assert!(!no_queue.contains("mcp user-script"));
        assert!(!no_queue.contains("mcp agents"));
    }
}
