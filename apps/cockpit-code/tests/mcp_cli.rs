//! End-to-end CLI tests for `cockpit-code mcp list/describe/call/script/terminal/user-script/agents`
//! exercising the real compiled binary against a live loopback `McpRelayServer`.

use async_trait::async_trait;
use code_config::HarnessKind;
use code_engine::harness_api::SharedMcpDescriptor;
use code_harness::{
    cli_client::{ENV_MCP_TOKEN, ENV_MCP_URL},
    relay::{
        McpRelayServer,
        dispatch::{RelayBackend, RelayToolResult},
        tokens::RelayScope,
    },
};
use serde_json::{Value, json};
use std::sync::Arc;
use tokio::process::Command;

struct CliRelayBackend;

#[async_trait]
impl RelayBackend for CliRelayBackend {
    async fn list_mcp_tools(
        &self,
        _scope: &RelayScope,
        _server_filter: Option<&str>,
    ) -> Result<Vec<SharedMcpDescriptor>, String> {
        Ok(vec![SharedMcpDescriptor {
            server: "docs".into(),
            tool: "search".into(),
            description: "Search docs".into(),
            input_schema: json!({ "type": "object", "properties": { "q": { "type": "string" } } }),
        }])
    }

    async fn describe_mcp_tool(
        &self,
        _scope: &RelayScope,
        server: &str,
        tool: &str,
    ) -> Result<SharedMcpDescriptor, String> {
        Ok(SharedMcpDescriptor {
            server: server.into(),
            tool: tool.into(),
            description: "Search docs".into(),
            input_schema: json!({ "type": "object", "properties": { "q": { "type": "string" } } }),
        })
    }

    async fn call_mcp_tool(
        &self,
        scope: &RelayScope,
        server: &str,
        tool: &str,
        arguments: Value,
    ) -> RelayToolResult {
        RelayToolResult::ok(format!(
            "ok:{}:{server}.{tool}:{}",
            scope.agent_id(),
            arguments["q"].as_str().unwrap_or("")
        ))
    }

    async fn run_script(&self, _scope: &RelayScope, code: &str) -> RelayToolResult {
        RelayToolResult::ok(format!("script-out:{code}"))
    }

    async fn queue_terminal(&self, _scope: &RelayScope, arguments: Value) -> RelayToolResult {
        RelayToolResult::ok(format!(
            "queued-term:{}",
            arguments["command"].as_str().unwrap_or("")
        ))
    }

    async fn queue_user_script(&self, _scope: &RelayScope, arguments: Value) -> RelayToolResult {
        RelayToolResult::ok(format!(
            "queued-uscript:{}",
            arguments["prompt"].as_str().unwrap_or("")
        ))
    }

    async fn manage_agents(&self, _scope: &RelayScope, arguments: Value) -> RelayToolResult {
        RelayToolResult::ok(format!(
            "agents-out:{}",
            arguments["action"].as_str().unwrap_or("")
        ))
    }
}

#[tokio::test]
async fn cockpit_code_mcp_cli_exercises_all_subcommands_and_token_expiry() {
    let relay = McpRelayServer::start(Arc::new(CliRelayBackend))
        .await
        .unwrap();
    let scope = RelayScope::new("sess-cli", "child-cli", 1)
        .with_max_depth(Some(3))
        .with_allow_user_queue(true)
        .with_mcp_sharing(true, ["docs".into()])
        .with_enabled_harnesses([HarnessKind::Agy, HarnessKind::Grok]);
    let mut lease = relay.issue_lease(scope).unwrap();
    let bin = env!("CARGO_BIN_EXE_cockpit-code");
    let url = lease.info().url().to_owned();
    let tok = lease.info().token().expose().to_owned();

    let run_cli = |args: Vec<&'static str>| {
        let url = url.clone();
        let tok = tok.clone();
        async move {
            Command::new(bin)
                .args(&args)
                .env(ENV_MCP_URL, &url)
                .env(ENV_MCP_TOKEN, &tok)
                .output()
                .await
                .expect("spawn cockpit-code mcp")
        }
    };

    let out = run_cli(vec!["mcp", "list"]).await;
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(String::from_utf8_lossy(&out.stdout).contains("docs.search"));

    let out = run_cli(vec!["mcp", "describe", "docs", "search", "--json"]).await;
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(String::from_utf8_lossy(&out.stdout).contains("\"name\": \"search\""));

    let out = run_cli(vec![
        "mcp",
        "call",
        "docs.search",
        "--args",
        r#"{"q":"hello"}"#,
    ])
    .await;
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(String::from_utf8_lossy(&out.stdout).contains("ok:child-cli:docs.search:hello"));

    let out = run_cli(vec!["mcp", "script", "--code", "1 + 1"]).await;
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(String::from_utf8_lossy(&out.stdout).contains("script-out:1 + 1"));

    let out = run_cli(vec![
        "mcp",
        "terminal",
        "--prompt",
        "Run check",
        "--command",
        "echo hi",
    ])
    .await;
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(String::from_utf8_lossy(&out.stdout).contains("queued-term:echo hi"));

    let out = run_cli(vec![
        "mcp",
        "user-script",
        "--prompt",
        "Ask token",
        "--code",
        "user.secret('tok')",
    ])
    .await;
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(String::from_utf8_lossy(&out.stdout).contains("queued-uscript:Ask token"));

    let out = run_cli(vec!["mcp", "agents", "--args", r#"{"action":"list"}"#]).await;
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(String::from_utf8_lossy(&out.stdout).contains("agents-out:list"));

    // Revoking token causes subsequent CLI calls to fail immediately.
    lease.revoke_now();
    let out = run_cli(vec!["mcp", "list"]).await;
    assert!(!out.status.success());
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("expired or revoked"),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );

    relay.shutdown().await;
}
