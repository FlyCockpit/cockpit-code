//! Scripted end-to-end tests driving `fake-acp-agent` through the permission bridge,
//! client fs capabilities, MCP relay, steering, interrupt/cancel, large frames,
//! ungated action detection, and relay token expiry.

use async_trait::async_trait;
use code_config::HarnessKind;
use code_engine::harness_api::SharedMcpDescriptor;
use code_engine::harness_api::{
    ExternalActionRequest, ExternalHarnessEvent, ExternalHarnessSteerResult,
};
use code_harness::{
    HarnessLauncher,
    client_fs::{FsGate, FsOperation},
    permission::{GateDecision, HarnessGate, PermissionBridge},
    relay::{
        McpRelayServer,
        dispatch::{RelayBackend, RelayToolResult},
        tokens::RelayScope,
    },
    spec::{HarnessTransport, LaunchPlan},
    types::{HarnessLaunchRequest, Result, SteerMode},
};
use serde_json::{Value, json};
use std::{
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

struct TestGate(GateDecision);

#[async_trait]
impl HarnessGate for TestGate {
    async fn authorize(
        &self,
        _req: &ExternalActionRequest,
        _cancel: &CancellationToken,
    ) -> GateDecision {
        self.0.clone()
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
    ) -> std::result::Result<Vec<SharedMcpDescriptor>, String> {
        Ok(vec![SharedMcpDescriptor {
            server: "docs".into(),
            tool: "ping".into(),
            description: "ping docs".into(),
            input_schema: json!({"type": "object"}),
        }])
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
            description: "described".into(),
            input_schema: json!({"type": "object"}),
        })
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

/// Drain turn events until the harness has streamed `marker`.
async fn wait_for_text(rx: &mut mpsc::Receiver<ExternalHarnessEvent>, marker: &str) {
    let mut seen = String::new();
    tokio::time::timeout(Duration::from_secs(10), async {
        while !seen.contains(marker) {
            match rx.recv().await {
                Some(ExternalHarnessEvent::TextDelta { text }) => seen.push_str(&text),
                Some(_) => {}
                None => panic!("event stream closed before {marker:?}"),
            }
        }
    })
    .await
    .unwrap_or_else(|_| panic!("timed out waiting for {marker:?}; seen={seen:?}"));
}

#[tokio::test]
async fn acp_permission_decisions_reach_the_harness() {
    let dir = tempfile::tempdir().unwrap();
    for (decision, expected) in [
        (GateDecision::AllowOnce, "perm=allow-once;"),
        (GateDecision::AllowAlways, "perm=allow-once;"),
        (GateDecision::Reject("denied".into()), "perm=reject-once;"),
    ] {
        let (tx, _rx) = mpsc::channel(256);
        let session = HarnessLauncher::launch_with_plan_and_bridge(
            &fake_acp_plan(HarnessKind::Claude, "claude"),
            &HarnessLaunchRequest::new(dir.path().to_path_buf()),
            None,
            Arc::new(PermissionBridge::new(Arc::new(TestGate(decision)))),
            Arc::new(AllowFsGate),
            tx,
        )
        .await
        .unwrap();
        let outcome = session
            .prompt("PERM", &CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(outcome.text, expected);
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
    let session = HarnessLauncher::launch_with_plan_and_bridge(
        &fake_acp_plan(HarnessKind::Agy, "agy"),
        &HarnessLaunchRequest::new(dir.path().to_path_buf()),
        Some(lease),
        Arc::new(PermissionBridge::new(Arc::new(TestGate(
            GateDecision::AllowOnce,
        )))),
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
        outcome.text.contains("fs_read=hello-agy;"),
        "{}",
        outcome.text
    );
    assert!(outcome.text.contains("fs_write_err="), "{}", outcome.text);
    assert!(
        outcome.text.contains(
            "relay=ok(oauth=404,sse=405,tools=5,script=script(child-agy):mcp.docs.ping());"
        ),
        "{}",
        outcome.text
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
        HarnessLauncher::launch_with_plan_and_bridge(
            &fake_acp_plan(HarnessKind::Claude, "claude"),
            &HarnessLaunchRequest::new(dir.path().to_path_buf()),
            None,
            Arc::new(PermissionBridge::new(Arc::new(TestGate(
                GateDecision::AllowOnce,
            )))),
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
    wait_for_text(&mut rx, "steer_ready;").await;
    let steer_res = session.steer("change-course").await.unwrap();
    assert_eq!(steer_res, ExternalHarnessSteerResult::InjectedMidTurn);
    let outcome = turn.await.unwrap().unwrap();
    assert!(
        outcome.text.contains("steered=change-course;"),
        "{}",
        outcome.text
    );

    // Ungated tool call detection + >2 MiB large frame handling.
    let outcome2 = session
        .prompt("UNGATED LARGE_FRAME", &CancellationToken::new())
        .await
        .unwrap();
    assert!(outcome2.text.contains("ungated=done;"));
    assert!(outcome2.text.contains("large=ok;"));
    assert_eq!(outcome2.not_gated.len(), 1);
    assert_eq!(outcome2.not_gated[0].0, "tc-sneaky-1");

    // Verify NotGated event reached the stream.
    let mut saw_not_gated = false;
    while let Ok(ev) = rx.try_recv() {
        if matches!(ev, ExternalHarnessEvent::NotGated { .. }) {
            saw_not_gated = true;
        }
    }
    assert!(saw_not_gated);

    Arc::try_unwrap(session).ok().unwrap().shutdown().await;
}

#[tokio::test]
async fn acp_grok_end_of_turn_steer_and_interrupt_cancel() {
    let dir = tempfile::tempdir().unwrap();
    let (tx, mut rx) = mpsc::channel(256);
    let session = Arc::new(
        HarnessLauncher::launch_with_plan_and_bridge(
            &fake_acp_plan(HarnessKind::Grok, "grok"),
            &HarnessLaunchRequest::new(dir.path().to_path_buf()),
            None,
            Arc::new(PermissionBridge::new(Arc::new(TestGate(
                GateDecision::AllowOnce,
            )))),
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
    wait_for_text(&mut rx, "cancel_ready;").await;
    let queued = session.steer("queued-for-next").await.unwrap();
    assert_eq!(queued, ExternalHarnessSteerResult::QueuedForEndOfTurn);

    // Interrupt clears stale queue, cancels WAIT_CANCEL, and runs fresh prompt.
    let replaced = session
        .interrupt_and_send("fresh-prompt", &CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(replaced.text, "echo:fresh-prompt");
    let _ = waiting.await;

    Arc::try_unwrap(session).ok().unwrap().shutdown().await;
}
