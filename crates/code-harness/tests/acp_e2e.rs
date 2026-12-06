//! Scripted end-to-end tests driving `fake-acp-agent` across all modes,
//! client fs capabilities, MCP relay, steering, interrupt/cancel, large frames,
//! ungated action detection, and relay token expiry.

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
    types::{HarnessEvent, HarnessLaunchRequest, Result, SteerMode, SteerOutcome},
};
use serde_json::{Value, json};
use std::{
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

struct TestGate {
    mode: PermissionMode,
    verdict: SafetyVerdict,
    user_decision: GateDecision,
}

#[async_trait]
impl HarnessGate for TestGate {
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
        self.user_decision.clone()
    }
}

struct AllowFsGate;
#[async_trait]
impl FsGate for AllowFsGate {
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

struct TestRelayBackend;
#[async_trait]
impl RelayBackend for TestRelayBackend {
    async fn list_mcp_tools(
        &self,
        _scope: &RelayScope,
        _server_filter: Option<&str>,
    ) -> std::result::Result<Vec<SharedMcpTool>, String> {
        Ok(vec![SharedMcpTool::new(
            "docs",
            "ping",
            "ping docs",
            json!({"type": "object"}),
        )])
    }
    async fn describe_mcp_tool(
        &self,
        _scope: &RelayScope,
        server: &str,
        tool: &str,
    ) -> std::result::Result<SharedMcpTool, String> {
        Ok(SharedMcpTool::new(
            server,
            tool,
            "described",
            json!({"type": "object"}),
        ))
    }
    async fn call_mcp_tool(
        &self,
        _scope: &RelayScope,
        server: &str,
        tool: &str,
        _arguments: Value,
    ) -> RelayToolResult {
        RelayToolResult::ok(format!("called:{server}.{tool}"))
    }
    async fn run_script(&self, scope: &RelayScope, code: &str) -> RelayToolResult {
        RelayToolResult::ok(format!("script({}):{code}", scope.agent_id()))
    }
    async fn queue_terminal(&self, scope: &RelayScope, _arguments: Value) -> RelayToolResult {
        RelayToolResult::ok(format!("terminal({})", scope.agent_id()))
    }
    async fn queue_user_script(&self, scope: &RelayScope, _arguments: Value) -> RelayToolResult {
        RelayToolResult::ok(format!("user_script({})", scope.agent_id()))
    }
    async fn manage_agents(&self, scope: &RelayScope, _arguments: Value) -> RelayToolResult {
        RelayToolResult::ok(format!("agents({})", scope.agent_id()))
    }
}

fn fake_acp_plan(kind: HarnessKind, flavor: &str) -> LaunchPlan {
    LaunchPlan::new(
        kind,
        HarnessTransport::Acp,
        PathBuf::from(env!("CARGO_BIN_EXE_fake-acp-agent")),
        Vec::new(),
    )
    .with_env("FAKE_ACP_FLAVOR", flavor)
}

#[tokio::test]
async fn acp_permissions_across_all_four_modes() {
    let dir = tempfile::tempdir().unwrap();
    let cases = [
        (
            PermissionMode::Manual,
            SafetyVerdict::Unsafe("x".into()),
            GateDecision::AllowOnce,
            "perm=allow-once;",
        ),
        (
            PermissionMode::Auto,
            SafetyVerdict::Safe,
            GateDecision::Reject("x".into()),
            "perm=allow-once;",
        ),
        (
            PermissionMode::Auto,
            SafetyVerdict::Unsure("u".into()),
            GateDecision::Reject("denied".into()),
            "perm=reject-once;",
        ),
        (
            PermissionMode::Unattended,
            SafetyVerdict::Unsure("u".into()),
            GateDecision::AllowOnce,
            "perm=reject-once;",
        ),
        (
            PermissionMode::Yolo,
            SafetyVerdict::Unsafe("x".into()),
            GateDecision::Reject("x".into()),
            "perm=allow-once;",
        ),
    ];
    for (mode, verdict, user_decision, expected) in cases {
        let (tx, _rx) = mpsc::channel(256);
        let session = HarnessLauncher::launch_with_plan(
            &fake_acp_plan(HarnessKind::Claude, "claude"),
            &HarnessLaunchRequest::new(HarnessKind::Claude, dir.path().to_path_buf()),
            None,
            Arc::new(TestGate {
                mode,
                verdict,
                user_decision,
            }),
            Arc::new(AllowFsGate),
            tx,
        )
        .await
        .unwrap();
        let outcome = session
            .prompt("PERM", &CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(outcome.text(), expected, "mode={mode:?}");
        session.shutdown().await;
    }
}

#[tokio::test]
async fn acp_agy_disables_write_text_file_and_still_gets_http_mcp_relay() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("note.txt"), "hello-agy").unwrap();

    let relay = McpRelayServer::start(Arc::new(TestRelayBackend))
        .await
        .unwrap();
    let scope = RelayScope::new("s-1", "child-agy", 1)
        .with_allow_user_queue(true)
        .with_mcp_sharing(true, ["docs".into()]);
    let lease = relay.issue_lease(scope).unwrap();
    let token_copy = lease.info().token().clone();

    let (tx, _rx) = mpsc::channel(256);
    let session = HarnessLauncher::launch_with_plan(
        &fake_acp_plan(HarnessKind::Agy, "agy"),
        &HarnessLaunchRequest::new(HarnessKind::Agy, dir.path().to_path_buf()),
        Some(lease),
        Arc::new(TestGate {
            mode: PermissionMode::Yolo,
            verdict: SafetyVerdict::Safe,
            user_decision: GateDecision::AllowOnce,
        }),
        Arc::new(AllowFsGate),
        tx,
    )
    .await
    .unwrap();

    assert_eq!(
        session.capabilities().steer_mode(),
        SteerMode::AcpConcurrentPrompt
    );
    assert!(!session.capabilities().supports_client_fs_write());

    let outcome = session
        .prompt(
            "FS_READ:note.txt FS_WRITE:out.txt MCP_RELAY",
            &CancellationToken::new(),
        )
        .await
        .unwrap();
    assert!(
        outcome.text().contains("fs_read=hello-agy;"),
        "{}",
        outcome.text()
    );
    assert!(
        outcome.text().contains("fs_write_err="),
        "{}",
        outcome.text()
    );
    assert!(
        outcome.text().contains(
            "relay=ok(oauth=404,sse=405,tools=4,script=script(child-agy):mcp.docs.ping());"
        ),
        "{}",
        outcome.text()
    );
    assert!(!dir.path().join("out.txt").exists());

    // After session shutdown, the relay token must expire immediately.
    session.shutdown().await;
    assert_eq!(relay.active_token_count(), 0);
    let cli = code_harness::cli_client::McpCliClient::new(relay.url(), token_copy).unwrap();
    assert!(cli.list(None).await.is_err());
    relay.shutdown().await;
}

#[tokio::test]
async fn acp_mid_turn_steering_end_of_turn_queue_ungated_and_large_frames() {
    let dir = tempfile::tempdir().unwrap();
    let (tx, mut rx) = mpsc::channel(256);
    let session = Arc::new(
        HarnessLauncher::launch_with_plan(
            &fake_acp_plan(HarnessKind::Claude, "claude"),
            &HarnessLaunchRequest::new(HarnessKind::Claude, dir.path().to_path_buf()),
            None,
            Arc::new(TestGate {
                mode: PermissionMode::Yolo,
                verdict: SafetyVerdict::Safe,
                user_decision: GateDecision::AllowOnce,
            }),
            Arc::new(AllowFsGate),
            tx,
        )
        .await
        .unwrap(),
    );
    assert_eq!(session.capabilities().steer_mode(), SteerMode::AcpSteering);

    // Mid-turn steer via `_session/steering`.
    let s1 = Arc::clone(&session);
    let cancel = CancellationToken::new();
    let turn = tokio::spawn(async move { s1.prompt("STEER_WAIT", &cancel).await });
    tokio::time::sleep(Duration::from_millis(120)).await;
    let steer_res = session.steer("change-course").await.unwrap();
    assert_eq!(steer_res, SteerOutcome::InjectedMidTurn);
    let outcome = turn.await.unwrap().unwrap();
    assert!(
        outcome.text().contains("steered=change-course;"),
        "{}",
        outcome.text()
    );

    // Ungated tool call detection + >2 MiB large frame handling.
    let outcome2 = session
        .prompt("UNGATED LARGE_FRAME", &CancellationToken::new())
        .await
        .unwrap();
    assert!(outcome2.text().contains("ungated=done;"));
    assert!(outcome2.text().contains("large=ok;"));
    assert_eq!(outcome2.not_gated().len(), 1);
    assert_eq!(outcome2.not_gated()[0].tool_call_id(), "tc-sneaky-1");

    // Verify NotGated event reached the stream.
    let mut saw_not_gated = false;
    while let Ok(ev) = rx.try_recv() {
        if matches!(ev, HarnessEvent::NotGated(_)) {
            saw_not_gated = true;
        }
    }
    assert!(saw_not_gated);

    Arc::try_unwrap(session).ok().unwrap().shutdown().await;
}

#[tokio::test]
async fn acp_grok_end_of_turn_steer_and_interrupt_cancel() {
    let dir = tempfile::tempdir().unwrap();
    let (tx, _rx) = mpsc::channel(256);
    let session = Arc::new(
        HarnessLauncher::launch_with_plan(
            &fake_acp_plan(HarnessKind::Grok, "grok"),
            &HarnessLaunchRequest::new(HarnessKind::Grok, dir.path().to_path_buf()),
            None,
            Arc::new(TestGate {
                mode: PermissionMode::Yolo,
                verdict: SafetyVerdict::Safe,
                user_decision: GateDecision::AllowOnce,
            }),
            Arc::new(AllowFsGate),
            tx,
        )
        .await
        .unwrap(),
    );
    assert_eq!(
        session.capabilities().steer_mode(),
        SteerMode::EndOfTurnQueue
    );

    // Interrupt cancels active turn and runs the replacement prompt.
    let s1 = Arc::clone(&session);
    let c1 = CancellationToken::new();
    let waiting = tokio::spawn(async move { s1.prompt("WAIT_CANCEL", &c1).await });
    tokio::time::sleep(Duration::from_millis(120)).await;
    let queued = session.steer("queued-for-next").await.unwrap();
    assert_eq!(queued, SteerOutcome::QueuedForEndOfTurn);

    // Interrupt clears stale queue, cancels WAIT_CANCEL, and runs fresh prompt.
    let replaced = session
        .interrupt_and_send("fresh-prompt", &CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(replaced.text(), "echo:fresh-prompt");
    let _ = waiting.await;

    Arc::try_unwrap(session).ok().unwrap().shutdown().await;
}
