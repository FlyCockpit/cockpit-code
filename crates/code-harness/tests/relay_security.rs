//! Security and protocol tests for the loopback MCP relay and `McpCliClient`:
//! auth checks, token expiry, Origin/Host checks, OAuth/SSE probes, tool scope
//! enforcement (`allow_user_queue`, `max_depth`, disabled harness refusal,
//! global + per-server MCP sharing switches), and non-ACP CLI flow.

use async_trait::async_trait;
use code_config::{HarnessKind, HarnessOverride, HarnessesConfig};
use code_engine::harness_api::SharedMcpDescriptor;
use code_harness::{
    HarnessLauncher,
    adapter::{AdapterArtifact, AdapterConfirm},
    cli_client::McpCliClient,
    relay::{
        McpRelayServer,
        dispatch::{RelayBackend, RelayToolResult},
        tokens::RelayScope,
    },
    types::{HarnessError, Result},
};
use serde_json::{Value, json};
use std::sync::Arc;

struct MockBackend;

#[async_trait]
impl RelayBackend for MockBackend {
    async fn list_mcp_tools(
        &self,
        _scope: &RelayScope,
        server_filter: Option<&str>,
    ) -> std::result::Result<Vec<SharedMcpDescriptor>, String> {
        let all = vec![
            SharedMcpDescriptor {
                server: "docs".into(),
                tool: "search".into(),
                description: "search docs".into(),
                input_schema: json!({"type": "object"}),
            },
            SharedMcpDescriptor {
                server: "secret_srv".into(),
                tool: "dump".into(),
                description: "private".into(),
                input_schema: json!({"type": "object"}),
            },
        ];
        Ok(match server_filter {
            Some(srv) => all.into_iter().filter(|t| t.server == srv).collect(),
            None => all,
        })
    }

    async fn describe_mcp_tool(
        &self,
        _scope: &RelayScope,
        server: &str,
        tool: &str,
    ) -> std::result::Result<SharedMcpDescriptor, String> {
        Ok(SharedMcpDescriptor {
            server: server.into(),
            tool: tool.into(),
            description: "tool desc".into(),
            input_schema: json!({"type": "object", "properties": {"q": {"type": "string"}}}),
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
            "caller={}:{server}.{tool}:{arguments}",
            scope.agent_id()
        ))
    }

    async fn run_script(&self, scope: &RelayScope, code: &str) -> RelayToolResult {
        RelayToolResult::ok(format!("ran({}):{code}", scope.agent_id()))
    }

    async fn queue_terminal(&self, scope: &RelayScope, arguments: Value) -> RelayToolResult {
        RelayToolResult::ok(format!("queued_term({}):{arguments}", scope.agent_id()))
    }

    async fn queue_user_script(&self, scope: &RelayScope, arguments: Value) -> RelayToolResult {
        RelayToolResult::ok(format!("queued_uscript({}):{arguments}", scope.agent_id()))
    }

    async fn manage_agents(&self, scope: &RelayScope, arguments: Value) -> RelayToolResult {
        RelayToolResult::ok(format!("agents({}):{arguments}", scope.agent_id()))
    }
}

struct DenyConfirm;
#[async_trait]
impl AdapterConfirm for DenyConfirm {
    async fn confirm_download(&self, _artifact: &AdapterArtifact) -> Result<bool> {
        Ok(false)
    }
}

#[tokio::test]
async fn relay_auth_origin_probes_and_token_expiry() {
    let relay = McpRelayServer::start(Arc::new(MockBackend)).await.unwrap();
    let http = reqwest::Client::new();

    // OAuth discovery probe returns 404 without auth.
    let oauth = http
        .get(format!(
            "http://127.0.0.1:{}/.well-known/oauth-protected-resource",
            relay.port()
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(oauth.status(), reqwest::StatusCode::NOT_FOUND);

    // Unauthenticated POST /mcp returns 401.
    let unauth = http
        .post(relay.url())
        .json(&json!({"jsonrpc":"2.0","id":1,"method":"ping"}))
        .send()
        .await
        .unwrap();
    assert_eq!(unauth.status(), reqwest::StatusCode::UNAUTHORIZED);

    let scope = RelayScope::new("s1", "a1", 1)
        .with_allow_user_queue(true)
        .with_mcp_sharing(true, ["docs".into()]);
    let mut lease = relay.issue_lease(scope).unwrap();

    // Cross-origin Origin header is rejected with 403 even with a valid token.
    let cross_origin = http
        .post(relay.url())
        .header("Origin", "https://evil.example")
        .header("Authorization", lease.info().authorization_header())
        .json(&json!({"jsonrpc":"2.0","id":1,"method":"ping"}))
        .send()
        .await
        .unwrap();
    assert_eq!(cross_origin.status(), reqwest::StatusCode::FORBIDDEN);

    // GET /mcp with valid token returns 405 (opencode SSE probe).
    let sse_probe = http
        .get(relay.url())
        .header("Authorization", lease.info().authorization_header())
        .send()
        .await
        .unwrap();
    assert_eq!(sse_probe.status(), reqwest::StatusCode::METHOD_NOT_ALLOWED);

    // DELETE /mcp returns 204 without Content-Length (RFC 9112 §6.3).
    let del = http
        .delete(relay.url())
        .header("Authorization", lease.info().authorization_header())
        .send()
        .await
        .unwrap();
    assert_eq!(del.status(), reqwest::StatusCode::NO_CONTENT);
    assert!(del.headers().get("content-length").is_none());

    // Duplicate Host header and simultaneous TE+CL are rejected with 400.
    {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let port = relay.port();
        let mut s = tokio::net::TcpStream::connect(("127.0.0.1", port))
            .await
            .unwrap();
        let req = format!(
            "POST /mcp HTTP/1.1\r\nHost: evil.example:{port}\r\nHost: 127.0.0.1:{port}\r\nContent-Length: 2\r\n\r\n{{}}"
        );
        s.write_all(req.as_bytes()).await.unwrap();
        let mut resp = String::new();
        s.read_to_string(&mut resp).await.unwrap();
        assert!(resp.starts_with("HTTP/1.1 400"), "resp: {resp}");

        let mut s2 = tokio::net::TcpStream::connect(("127.0.0.1", port))
            .await
            .unwrap();
        let req2 = format!(
            "POST /mcp HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nTransfer-Encoding: chunked\r\nContent-Length: 2\r\n\r\n0\r\n\r\n"
        );
        s2.write_all(req2.as_bytes()).await.unwrap();
        let mut resp2 = String::new();
        s2.read_to_string(&mut resp2).await.unwrap();
        assert!(resp2.starts_with("HTTP/1.1 400"), "resp2: {resp2}");
    }

    // Notification returns 202.
    let notif = http
        .post(relay.url())
        .header("Authorization", lease.info().authorization_header())
        .json(&json!({"jsonrpc":"2.0","method":"notifications/initialized"}))
        .send()
        .await
        .unwrap();
    assert_eq!(notif.status(), reqwest::StatusCode::ACCEPTED);

    // Revoking token immediately causes 401.
    let auth_hdr = lease.info().authorization_header();
    lease.revoke_now();
    let after = http
        .post(relay.url())
        .header("Authorization", auth_hdr)
        .json(&json!({"jsonrpc":"2.0","id":2,"method":"ping"}))
        .send()
        .await
        .unwrap();
    assert_eq!(after.status(), reqwest::StatusCode::UNAUTHORIZED);

    relay.shutdown().await;
}

#[tokio::test]
async fn relay_enforces_depth_limit_disabled_harnesses_user_queue_and_sharing_switches() {
    let relay = McpRelayServer::start(Arc::new(MockBackend)).await.unwrap();

    // Depth at max_depth (2 of 2), no user queue, only `docs` shared, `grok` disabled.
    let scope = RelayScope::new("s2", "child-deep", 2)
        .with_max_depth(Some(2))
        .with_allow_user_queue(false)
        .with_mcp_sharing(true, ["docs".into()])
        .with_enabled_harnesses([HarnessKind::Agy, HarnessKind::Claude]);
    let lease = relay.issue_lease(scope).unwrap();
    let cli = McpCliClient::new(relay.url(), lease.info().token().clone()).unwrap();

    // `list` only returns shared server `docs`, never unshared `secret_srv`.
    let tools = cli.list(None).await.unwrap();
    assert_eq!(tools.len(), 1);
    assert_eq!(tools[0].server, "docs");
    assert!(cli.describe("secret_srv", "dump").await.is_err());
    assert!(cli.call("secret_srv", "dump", json!({})).await.is_err());

    // Allowed server call succeeds.
    let (res, is_err) = cli
        .call("docs", "search", json!({"q":"acp"}))
        .await
        .unwrap();
    assert!(!is_err);
    assert!(res.contains("caller=child-deep:docs.search"));

    // terminal and user_script are refused when allow_user_queue is false.
    let (t_msg, t_err) = cli
        .call_relay_tool("terminal", json!({"prompt":"p","command":"echo hi"}))
        .await
        .unwrap();
    assert!(t_err && t_msg.contains("unavailable"), "{t_msg}");
    let (u_msg, u_err) = cli
        .call_relay_tool("user_script", json!({"prompt":"p","code":"1"}))
        .await
        .unwrap();
    assert!(u_err && u_msg.contains("unavailable"), "{u_msg}");

    // Starting another child at depth == max_depth is refused clearly.
    let (d_msg, d_err) = cli
        .call_relay_tool(
            "agents",
            json!({"action":"start","agent":"explore","prompt":"hi"}),
        )
        .await
        .unwrap();
    assert!(d_err && d_msg.contains("depth limit reached"), "{d_msg}");

    // Another token at depth 1 (below max_depth=2) still refuses disabled harness `grok`.
    let scope_mid = RelayScope::new("s2", "child-mid", 1)
        .with_max_depth(Some(2))
        .with_allow_user_queue(true)
        .with_mcp_sharing(false, ["docs".into()])
        .with_enabled_harnesses([HarnessKind::Agy]);
    let lease_mid = relay.issue_lease(scope_mid).unwrap();
    let cli_mid = McpCliClient::new(relay.url(), lease_mid.info().token().clone()).unwrap();

    let (g_msg, g_err) = cli_mid
        .call_relay_tool(
            "agents",
            json!({"action":"start","harness":"grok","prompt":"hi"}),
        )
        .await
        .unwrap();
    assert!(g_err && g_msg.contains("disabled"), "{g_msg}");

    // Enabled harness `agy` passes validation.
    let (ok_msg, ok_err) = cli_mid
        .call_relay_tool(
            "agents",
            json!({"action":"start","harness":"agy","prompt":"hi"}),
        )
        .await
        .unwrap();
    assert!(!ok_err && ok_msg.contains("agents(child-mid)"), "{ok_msg}");

    // Global MCP sharing off returns empty list and refuses calls.
    assert!(cli_mid.list(None).await.unwrap().is_empty());
    assert!(cli_mid.call("docs", "search", json!({})).await.is_err());

    // Launcher refuses disabled harness directly too.
    let dir = tempfile::tempdir().unwrap();
    let launcher = HarnessLauncher::new(dir.path().to_path_buf()).unwrap();
    let mut cfg = HarnessesConfig::default();
    cfg.set_override(
        "grok",
        HarnessOverride {
            enabled: Some(false),
            ..Default::default()
        },
    );
    let err = launcher
        .resolve_launch_plan_for(&cfg.resolve(HarnessKind::Grok), &DenyConfirm)
        .await
        .unwrap_err();
    assert!(matches!(err, HarnessError::Disabled(ref name) if name == "grok"));

    relay.shutdown().await;
}

#[tokio::test]
async fn relay_rejects_malformed_request_line_signed_cl_and_bad_chunk_size() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    async fn raw_http(port: u16, req: &str) -> String {
        let mut s = tokio::net::TcpStream::connect(("127.0.0.1", port))
            .await
            .unwrap();
        s.write_all(req.as_bytes()).await.unwrap();
        let mut buf = Vec::new();
        let _ = s.read_to_end(&mut buf).await;
        String::from_utf8_lossy(&buf).into_owned()
    }

    let relay = McpRelayServer::start(Arc::new(MockBackend)).await.unwrap();
    let lease = relay
        .issue_lease(RelayScope::new("s3", "child", 1))
        .unwrap();
    let auth = lease.info().authorization_header();
    let port = relay.port();
    let host = format!("127.0.0.1:{port}");

    // Embedded bare LF in request line attempting to smuggle an Origin header.
    let smuggled_req_line = format!(
        "POST /mcp HTTP/1.1\nOrigin: https://evil.test\r\nHost: {host}\r\nAuthorization: {auth}\r\nContent-Length: 2\r\n\r\n{{}}"
    );
    let r1 = raw_http(port, &smuggled_req_line).await;
    assert!(r1.starts_with("HTTP/1.1 400 "), "{r1}");

    // Signed Content-Length (+2) rejected.
    let signed_cl = format!(
        "POST /mcp HTTP/1.1\r\nHost: {host}\r\nAuthorization: {auth}\r\nContent-Length: +2\r\n\r\n{{}}"
    );
    let r2 = raw_http(port, &signed_cl).await;
    assert!(r2.starts_with("HTTP/1.1 400 "), "{r2}");

    // Chunk size with leading whitespace rejected.
    let ws_chunk = format!(
        "POST /mcp HTTP/1.1\r\nHost: {host}\r\nAuthorization: {auth}\r\nTransfer-Encoding: chunked\r\n\r\n 2\r\n{{}}\r\n0\r\n\r\n"
    );
    let r3 = raw_http(port, &ws_chunk).await;
    assert!(r3.starts_with("HTTP/1.1 400 "), "{r3}");

    relay.shutdown().await;
}
