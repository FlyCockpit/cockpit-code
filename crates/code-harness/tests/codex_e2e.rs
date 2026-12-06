//! Scripted end-to-end tests driving `fake-codex-app-server`:
//! `approvalPolicy: "untrusted"`, all four approval RPCs, per-thread MCP relay
//! injection with Bearer token, native `turn/steer`, `turn/interrupt`,
//! ungated item tracking, and token expiry after shutdown.

use async_trait::async_trait;
use code_config::{HarnessKind, PermissionMode};
use code_harness::{
    HarnessLauncher,
    client_fs::{FsGate, FsOperation},
    permission::{GateDecision, HarnessActionRequest, HarnessGate, SafetyVerdict},
    relay::{
        McpRelayServer,
        dispatch::{RelayBackend, RelayToolResult, SharedMcpTool},
        tokens::RelayScope,
    },
    spec::{HarnessTransport, LaunchPlan},
    types::{HarnessLaunchRequest, Result, SteerMode, SteerOutcome},
};
use serde_json::{Value, json};
use std::{
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

struct StaticGate {
    mode: PermissionMode,
    verdict: SafetyVerdict,
    user: GateDecision,
}

#[async_trait]
impl HarnessGate for StaticGate {
    fn mode(&self) -> PermissionMode {
        self.mode
    }
    async fn review_action(
        &self,
        _req: &HarnessActionRequest,
        _cancel: &CancellationToken,
    ) -> SafetyVerdict {
        self.verdict.clone()
    }
    async fn ask_user(
        &self,
        _req: &HarnessActionRequest,
        _reason: Option<&str>,
        _cancel: &CancellationToken,
    ) -> GateDecision {
        self.user.clone()
    }
}

struct NoopFsGate;
#[async_trait]
impl FsGate for NoopFsGate {
    async fn authorize_fs(
        &self,
        _op: FsOperation,
        _path: &Path,
        _before_bytes: Option<&[u8]>,
        _write_content: Option<&str>,
        _cancel: &CancellationToken,
    ) -> Result<()> {
        Ok(())
    }
}

struct CodexTestRelay;
#[async_trait]
impl RelayBackend for CodexTestRelay {
    async fn list_mcp_tools(
        &self,
        _scope: &RelayScope,
        _server_filter: Option<&str>,
    ) -> std::result::Result<Vec<SharedMcpTool>, String> {
        Ok(vec![])
    }
    async fn describe_mcp_tool(
        &self,
        _scope: &RelayScope,
        server: &str,
        tool: &str,
    ) -> std::result::Result<SharedMcpTool, String> {
        Ok(SharedMcpTool::new(server, tool, "", json!({})))
    }
    async fn call_mcp_tool(
        &self,
        _scope: &RelayScope,
        _server: &str,
        _tool: &str,
        _arguments: Value,
    ) -> RelayToolResult {
        RelayToolResult::ok("ok")
    }
    async fn run_script(&self, scope: &RelayScope, code: &str) -> RelayToolResult {
        RelayToolResult::ok(format!("codex-script({}):{code}", scope.agent_id()))
    }
    async fn queue_terminal(&self, _scope: &RelayScope, _arguments: Value) -> RelayToolResult {
        RelayToolResult::ok("ok")
    }
    async fn queue_user_script(&self, _scope: &RelayScope, _arguments: Value) -> RelayToolResult {
        RelayToolResult::ok("ok")
    }
    async fn manage_agents(&self, _scope: &RelayScope, _arguments: Value) -> RelayToolResult {
        RelayToolResult::ok("ok")
    }
}

fn fake_codex_plan() -> LaunchPlan {
    LaunchPlan::new(
        HarnessKind::Codex,
        HarnessTransport::CodexAppServer,
        PathBuf::from(env!("CARGO_BIN_EXE_fake-codex-app-server")),
        Vec::new(),
    )
}

#[tokio::test]
async fn codex_all_four_approvals_mcp_relay_ungated_and_token_expiry() {
    let dir = tempfile::tempdir().unwrap();
    let relay = McpRelayServer::start(Arc::new(CodexTestRelay))
        .await
        .unwrap();
    let scope = RelayScope::new("s-codex", "child-codex", 1)
        .with_allow_user_queue(true)
        .with_mcp_sharing(true, ["docs".into()]);
    let lease = relay.issue_lease(scope).unwrap();
    let token_copy = lease.info().token().clone();

    // Allow path (Manual -> user allows).
    let (tx, _rx) = mpsc::channel(256);
    let session = HarnessLauncher::launch_with_plan(
        &fake_codex_plan(),
        &HarnessLaunchRequest::new(HarnessKind::Codex, dir.path().to_path_buf()),
        Some(lease),
        Arc::new(StaticGate {
            mode: PermissionMode::Manual,
            verdict: SafetyVerdict::Safe,
            user: GateDecision::AllowOnce,
        }),
        Arc::new(NoopFsGate),
        tx,
    )
    .await
    .unwrap();

    assert_eq!(
        session.capabilities().steer_mode(),
        SteerMode::CodexTurnSteer
    );

    let out = session
        .prompt("ALL_APPROVALS MCP_RELAY UNGATED", &CancellationToken::new())
        .await
        .unwrap();
    assert!(
        out.text()
            .contains("cmd=accept,fc=accept,perm_net=true,elicit=accept;"),
        "{}",
        out.text()
    );
    assert!(
        out.text()
            .contains("relay=codex-script(child-codex):mcp.docs.codex_ping();"),
        "{}",
        out.text()
    );
    assert_eq!(out.not_gated().len(), 1);
    assert_eq!(out.not_gated()[0].tool_call_id(), "cmd-ungated");

    session.shutdown().await;
    assert_eq!(relay.active_token_count(), 0);
    let cli = code_harness::cli_client::McpCliClient::new(relay.url(), token_copy).unwrap();
    assert!(cli.list(None).await.is_err());

    // Unattended + unsure declines all four approvals without asking user.
    let (tx2, _rx2) = mpsc::channel(256);
    let session2 = HarnessLauncher::launch_with_plan(
        &fake_codex_plan(),
        &HarnessLaunchRequest::new(HarnessKind::Codex, dir.path().to_path_buf()),
        None,
        Arc::new(StaticGate {
            mode: PermissionMode::Unattended,
            verdict: SafetyVerdict::Unsure("unsure".into()),
            user: GateDecision::AllowOnce,
        }),
        Arc::new(NoopFsGate),
        tx2,
    )
    .await
    .unwrap();
    let denied = session2
        .prompt("ALL_APPROVALS", &CancellationToken::new())
        .await
        .unwrap();
    assert!(
        denied
            .text()
            .contains("cmd=decline,fc=decline,perm_net=false,elicit=decline;"),
        "{}",
        denied.text()
    );
    session2.shutdown().await;
    relay.shutdown().await;
}

#[tokio::test]
async fn codex_native_turn_steer_and_interrupt() {
    let dir = tempfile::tempdir().unwrap();
    let (tx, _rx) = mpsc::channel(256);
    let session = Arc::new(
        HarnessLauncher::launch_with_plan(
            &fake_codex_plan(),
            &HarnessLaunchRequest::new(HarnessKind::Codex, dir.path().to_path_buf()),
            None,
            Arc::new(StaticGate {
                mode: PermissionMode::Yolo,
                verdict: SafetyVerdict::Safe,
                user: GateDecision::AllowOnce,
            }),
            Arc::new(NoopFsGate),
            tx,
        )
        .await
        .unwrap(),
    );

    // Native turn/steer mid-turn.
    let s1 = Arc::clone(&session);
    let c1 = CancellationToken::new();
    let turn = tokio::spawn(async move { s1.prompt("STEER_WAIT", &c1).await });
    tokio::time::sleep(Duration::from_millis(120)).await;
    let res = session.steer("pivot-now").await.unwrap();
    assert_eq!(res, SteerOutcome::InjectedMidTurn);
    let out = turn.await.unwrap().unwrap();
    assert!(out.text().contains("steered=pivot-now;"), "{}", out.text());

    // Native turn/interrupt + replacement prompt.
    let s2 = Arc::clone(&session);
    let c2 = CancellationToken::new();
    let turn2 = tokio::spawn(async move { s2.prompt("STEER_WAIT", &c2).await });
    tokio::time::sleep(Duration::from_millis(120)).await;
    let replaced = session
        .interrupt_and_send("after-interrupt", &CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(replaced.text(), "codex:after-interrupt");
    let _ = turn2.await;

    Arc::try_unwrap(session).ok().unwrap().shutdown().await;
}

/// Directly exercises `CodexSession::steer_live` vs `clear_queued_steers()` on a
/// `Ready` turn (after `turn/start` established `turn_id`): proves single-path
/// lock-serialized draining returns `DefiniteRefusal { latch_session_off: false }`
/// and writes ZERO `turn/steer` frames on the wire.
#[tokio::test]
async fn codex_ready_turn_steer_live_after_clear_queued_steers_sends_zero_wire_bytes() {
    use code_engine::harness_api::{LiveSteerOutcome, LiveSteerReadiness};
    use code_harness::types::HarnessEvent;

    let dir = tempfile::tempdir().unwrap();
    let steer_log = dir.path().join("direct_drain_steer.log");
    let plan = fake_codex_plan().with_env(
        "FAKE_CODEX_STEER_LOG",
        steer_log.to_string_lossy().into_owned(),
    );

    let (tx, mut rx) = mpsc::channel(64);
    let session = Arc::new(
        HarnessLauncher::launch_with_plan(
            &plan,
            &HarnessLaunchRequest::new(HarnessKind::Codex, dir.path().to_path_buf()),
            None,
            Arc::new(StaticGate {
                mode: PermissionMode::Yolo,
                verdict: SafetyVerdict::Safe,
                user: GateDecision::AllowOnce,
            }),
            Arc::new(NoopFsGate),
            tx,
        )
        .await
        .unwrap(),
    );

    let s1 = Arc::clone(&session);
    let cancel = CancellationToken::new();
    let c1 = cancel.clone();
    let turn = tokio::spawn(async move { s1.prompt("STEER_WAIT", &c1).await });

    // Wait deterministically for the `waiting;` text delta (proving turn_id is Ready).
    let mut seen = String::new();
    let dl = tokio::time::sleep(Duration::from_secs(10));
    tokio::pin!(dl);
    loop {
        tokio::select! {
            _ = &mut dl => panic!("timed out waiting for codex Ready turn; seen={seen:?}"),
            ev = rx.recv() => match ev {
                Some(HarnessEvent::TextDelta { text }) => {
                    seen.push_str(&text);
                    if seen.contains("waiting;") {
                        break;
                    }
                }
                None => panic!("events_rx closed before Ready"),
                _ => {}
            }
        }
    }
    assert_eq!(session.live_steer_readiness(), LiveSteerReadiness::Ready);

    // Drain while Ready, then invoke `steer_live` directly -> DefiniteRefusal + 0 wire bytes!
    session.clear_queued_steers();
    assert_eq!(
        session.live_steer_readiness(),
        LiveSteerReadiness::Unavailable
    );
    let outcome = session
        .steer_live("MUST_NOT_HIT_WIRE", "sid-direct-drain")
        .await;
    assert!(
        matches!(
            outcome,
            LiveSteerOutcome::DefiniteRefusal {
                latch_session_off: false,
                ..
            }
        ),
        "expected DefiniteRefusal(latch_session_off=false) on draining Ready turn; got {outcome:?}"
    );
    assert!(
        !steer_log.exists(),
        "draining Ready codex session must write ZERO turn/steer wire frames"
    );

    cancel.cancel();
    let _ = turn.await;
    Arc::try_unwrap(session).ok().unwrap().shutdown().await;
}
