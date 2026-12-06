//! Scripted E2E tests for external harnesses as the main/root session agent
//! (ACP v1, Codex `app-server`, queued next-turn input + UI notes, interrupt
//! replacement, resume, tool-less auxiliary fallback, and background children).

#![cfg(unix)]

use code_config::{ConfigStore, Directories};
use code_engine::{
    Session, SessionOptions,
    schema::{ApprovalDecision, EngineEvent, HistoryEvent},
};
use code_harness::HarnessHost;
use serde_json::json;
use std::{path::PathBuf, time::Duration};
use tokio::sync::mpsc;

fn fake_acp_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_fake-acp-agent"))
}

fn fake_codex_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_fake-codex-app-server"))
}

async fn run_turn_collect(
    session: &Session,
    mut rx: mpsc::UnboundedReceiver<EngineEvent>,
    auto_decision: Option<ApprovalDecision>,
) -> (String, Vec<EngineEvent>, Vec<String>) {
    let mut text = String::new();
    let mut events = Vec::new();
    let mut approval_ids = Vec::new();
    let deadline = tokio::time::sleep(Duration::from_secs(20));
    tokio::pin!(deadline);

    loop {
        tokio::select! {
            _ = &mut deadline => panic!("timed out waiting for turn to end; text so far: {text:?}"),
            ev = rx.recv() => {
                let Some(ev) = ev else { break };
                match &ev {
                    EngineEvent::Text { delta } => text.push_str(delta),
                    EngineEvent::Error { error } => {
                        text.push_str(&format!("[ENGINE_ERROR:{}]", error.message));
                    }
                    EngineEvent::ApprovalRequest { request } => {
                        approval_ids.push(request.id.clone());
                        if let Some(dec) = auto_decision.clone() {
                            let _ = session.respond_approval(&request.id, dec);
                        }
                    }
                    EngineEvent::TurnEnd { .. } => {
                        events.push(ev);
                        break;
                    }
                    _ => {}
                }
                events.push(ev);
            }
        }
    }
    (text, events, approval_ids)
}

const MOCK_MCP_PY: &str = r#"#!/usr/bin/env python3
import json, sys

for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    msg = json.loads(line)
    rid = msg.get("id")
    method = msg.get("method", "")
    if method == "initialize":
        resp = {
            "jsonrpc": "2.0",
            "id": rid,
            "result": {
                "protocolVersion": "2024-11-05",
                "capabilities": {"tools": {}},
                "serverInfo": {"name": "docs", "version": "1.0"},
            },
        }
    elif method == "notifications/initialized":
        continue
    elif method == "tools/list":
        resp = {
            "jsonrpc": "2.0",
            "id": rid,
            "result": {
                "tools": [
                    {
                        "name": "ping",
                        "description": "Ping test MCP tool",
                        "inputSchema": {
                            "type": "object",
                            "properties": {"msg": {"type": "string"}},
                        },
                    },
                    {
                        "name": "codex_ping",
                        "description": "Codex ping test MCP tool",
                        "inputSchema": {"type": "object", "properties": {}},
                    },
                ]
            },
        }
    elif method == "tools/call":
        params = msg.get("params") or {}
        name = params.get("name", "")
        args = params.get("arguments") or {}
        if name == "codex_ping":
            out = "codex_pong"
        else:
            out = f"pong:{args.get('msg', '')}"
        resp = {
            "jsonrpc": "2.0",
            "id": rid,
            "result": {"content": [{"type": "text", "text": out}]},
        }
    else:
        if rid is None:
            continue
        resp = {"jsonrpc": "2.0", "id": rid, "result": {}}
    sys.stdout.write(json.dumps(resp) + "\n")
    sys.stdout.flush()
"#;

#[tokio::test]
async fn engine_root_acp_harness_as_main_agent_tools_permissions_steer_resume_and_usage() {
    let temp = tempfile::tempdir().unwrap();
    let cfg_dir = temp.path().join("config");
    let data_dir = temp.path().join("data");
    let cache_dir = temp.path().join("cache");
    let work = temp.path().join("work");
    std::fs::create_dir_all(cfg_dir.join("providers")).unwrap();
    std::fs::create_dir_all(cfg_dir.join("mcps")).unwrap();
    std::fs::create_dir_all(&data_dir).unwrap();
    std::fs::create_dir_all(&cache_dir).unwrap();
    std::fs::create_dir_all(&work).unwrap();

    // Configure a shared MCP server so root harness reaches it through the relay.
    let mcp_script = work.join("mock-mcp.py");
    std::fs::write(&mcp_script, MOCK_MCP_PY).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&mcp_script, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    std::fs::write(
        cfg_dir.join("mcps/docs.json"),
        serde_json::to_string_pretty(&json!({
            "transport": "stdio",
            "command": "python3",
            "args": [mcp_script.to_string_lossy()],
            "enabledByDefault": true,
            "share": true
        }))
        .unwrap(),
    )
    .unwrap();

    std::fs::write(
        cfg_dir.join("config.json"),
        serde_json::to_string_pretty(&json!({
            "permissions": { "mode": "manual" },
            "mcpSharing": { "enabled": true },
            "harnesses": {
                "enabled": true,
                "agy": { "enabled": false },
                "codex": { "enabled": false },
                "copilot": { "enabled": false },
                "opencode": { "enabled": false },
                "claude": { "adapterPath": fake_acp_bin(), "enabled": true },
                "grok": { "path": fake_acp_bin(), "enabled": true }
            }
        }))
        .unwrap(),
    )
    .unwrap();

    let dirs = Directories {
        config: cfg_dir.clone(),
        data: data_dir.clone(),
        cache: cache_dir.clone(),
    };
    let store = ConfigStore::load(dirs.clone()).unwrap();

    // 1) Headless / ACP mode (NO `enable_user_terminals()`): `user_script` and `terminal` MUST be absent!
    let headless_session = Session::create(
        store.clone(),
        work.clone(),
        SessionOptions {
            model: Some("claude/claude-opus-4-6".into()),
            harness_host: Some(HarnessHost::new()),
            ..Default::default()
        },
    )
    .unwrap();
    let (tools_headless, _, _) = run_turn_collect(
        &headless_session,
        headless_session.send("MCP_LIST_TOOLS"),
        Some(ApprovalDecision::Once),
    )
    .await;
    assert!(
        tools_headless.contains("script")
            && tools_headless.contains("agents")
            && tools_headless.contains("heartbeat"),
        "root harness relay must expose script, agents, heartbeat; got: {tools_headless}"
    );
    assert!(
        !tools_headless.contains("terminal") && !tools_headless.contains("user_script"),
        "code-uscript rule: terminal and user_script must NOT be advertised without interactive frontend; got: {tools_headless}"
    );
    headless_session.shutdown().await.unwrap();

    // 2) Interactive frontend (`enable_user_terminals()`): full root harness lifecycle!
    let session = Session::create(
        store.clone(),
        work.clone(),
        SessionOptions {
            harness_host: Some(HarnessHost::new()),
            ..Default::default()
        },
    )
    .unwrap();
    session.enable_user_terminals().unwrap();
    // Select external harness model via `/model` (`set_model`).
    session.set_model("claude/claude-opus-4-6").unwrap();

    // Relay tools now include `terminal` and `user_script` + `script` + `agents` + `heartbeat`.
    let (tools_interactive, _, _) = run_turn_collect(
        &session,
        session.send("MCP_LIST_TOOLS"),
        Some(ApprovalDecision::Once),
    )
    .await;
    assert!(
        tools_interactive.contains("terminal")
            && tools_interactive.contains("user_script")
            && tools_interactive.contains("heartbeat")
            && tools_interactive.contains("script")
            && tools_interactive.contains("agents"),
        "interactive root harness must receive all cockpit tools over relay; got: {tools_interactive}"
    );

    // Permission gate (`PERM`), `[not gated]` (`UNGATED`), `heartbeat` via relay, shared MCP via `script`, and `Usage`!
    let (combo_out, combo_events, combo_approvals) = run_turn_collect(
        &session,
        session.send(
            "PERM UNGATED EMIT_USAGE PRIOR_TURN_MARKER_99\nRELAY_CALL:heartbeat:{\"action\":\"set\",\"intervalSecs\":300,\"maxDurationSecs\":3600,\"count\":1,\"label\":\"root-hb\"}\nRELAY_CALL:script:{\"code\":\"mcp.docs.ping(msg='root-ok')\"}",
        ),
        Some(ApprovalDecision::Once),
    )
    .await;
    assert!(
        !combo_approvals.is_empty(),
        "root harness permission request must hit SessionGate in manual mode"
    );
    assert!(
        combo_out.contains("perm=allow-once;"),
        "approved permission must return allow-once; got: {combo_out}"
    );
    assert!(
        combo_events
            .iter()
            .any(|ev| matches!(ev, EngineEvent::HarnessNotGated { .. })),
        "ungated action must emit HarnessNotGated event"
    );
    assert!(
        combo_out.contains("relay_call(heartbeat)=false:") && combo_out.contains("root-hb"),
        "heartbeat tool must succeed over relay for root harness; got: {combo_out}"
    );
    assert!(
        combo_out.contains("relay_call(script)=false:") && combo_out.contains("pong:root-ok"),
        "shared MCP script call must succeed over relay; got: {combo_out}"
    );
    assert!(
        session.totals().known_cost_usd > 0.0 || session.totals().input_tokens > 0,
        "harness usage event must accumulate in session totals: {:?}",
        session.totals()
    );

    // Mid-turn user messages queue for next turn (no live mid-turn steering on
    // external roots) with a one-line UI note `"queued: <harness> cannot take input mid-turn"`.
    // Synchronize deterministically on `ApprovalRequested` via single-channel `sub_q`.
    let mut sub_q = session.subscribe();
    let _q_turn_rx = session.send("PERM");
    let mut first_out = String::new();
    let mut next_turn_out = String::new();
    let mut queued_sent = false;
    let mut queued_note_seen = false;
    let mut turns_ended = 0usize;
    let q_deadline = tokio::time::sleep(Duration::from_secs(15));
    tokio::pin!(q_deadline);
    loop {
        tokio::select! {
            _ = &mut q_deadline => panic!("timed out waiting for queued next-turn delivery on claude root (turns_ended={turns_ended})"),
            ev = sub_q.recv() => {
                match ev {
                    Some(EngineEvent::ApprovalRequest { request }) => {
                        if !queued_sent {
                            queued_sent = true;
                            let qid = session
                                .queue_message("root", "ECHO_CONTEXT", code_config::QueueClass::Steer)
                                .unwrap();
                            let reclass_err = session
                                .reclassify(qid, code_config::QueueClass::Steer)
                                .unwrap_err();
                            assert!(
                                reclass_err.message.contains("cannot take input mid-turn"),
                                "reclassify to Steer on external root must be refused; got: {}",
                                reclass_err.message
                            );
                        }
                        session.respond_approval(&request.id, ApprovalDecision::Once).unwrap();
                    }
                    Some(EngineEvent::AgentMessage { text, .. })
                        if text.contains("queued: claude cannot take input mid-turn") =>
                    {
                        queued_note_seen = true;
                    }
                    Some(EngineEvent::Text { delta }) => {
                        if turns_ended == 0 {
                            first_out.push_str(&delta);
                        } else {
                            next_turn_out.push_str(&delta);
                        }
                    }
                    Some(EngineEvent::TurnEnd { .. }) => {
                        turns_ended += 1;
                        if turns_ended >= 2 {
                            break;
                        }
                    }
                    None => break,
                    _ => {}
                }
            }
        }
    }
    assert!(
        queued_note_seen,
        "queueing while claude root is active must emit one-line UI note"
    );
    assert!(
        first_out.contains("perm=allow-once;") && !first_out.contains("steered="),
        "active claude root turn must finish cleanly without mid-turn steer; got: {first_out}"
    );
    assert!(
        next_turn_out.contains("resumed="),
        "queued user message must execute as the next turn; got: {next_turn_out}"
    );

    // Non-suspending Interrupt replacement on active root harness:
    // queue `Interrupt` while root is blocked on `WAIT_CANCEL`, verify the
    // replacement message delivers immediately without stranding!
    let mut sub_int = session.subscribe();
    let int_rx = session.send("WAIT_CANCEL");
    tokio::time::sleep(Duration::from_millis(120)).await;
    session
        .queue_message("root", "ECHO_CONTEXT", code_config::QueueClass::Interrupt)
        .unwrap();
    let _ = run_turn_collect(&session, int_rx, Some(ApprovalDecision::Once)).await;
    let mut rep_text = String::new();
    let rep_deadline = tokio::time::sleep(Duration::from_secs(10));
    tokio::pin!(rep_deadline);
    loop {
        tokio::select! {
            _ = &mut rep_deadline => panic!("timed out waiting for root Interrupt replacement turn; rep_text={rep_text:?}"),
            ev = sub_int.recv() => {
                match ev {
                    Some(EngineEvent::Text { delta }) => {
                        rep_text.push_str(&delta);
                    }
                    Some(EngineEvent::TurnEnd { .. }) if rep_text.contains("resumed=") => break,
                    None => break,
                    _ => {}
                }
            }
        }
    }
    assert!(
        rep_text.contains("resumed="),
        "root Interrupt replacement must execute cleanly; got: {rep_text:?}"
    );

    // Explicit `session.cancel()` during an active root turn must NOT leave a
    // dead/poisoned handle under `"root"` for the next turn.
    let cancel_rx = session.send("WAIT_CANCEL");
    tokio::time::sleep(Duration::from_millis(120)).await;
    session.cancel();
    let _ = run_turn_collect(&session, cancel_rx, Some(ApprovalDecision::Once)).await;
    let (after_cancel_out, _, _) = run_turn_collect(
        &session,
        session.send("ECHO_CONTEXT"),
        Some(ApprovalDecision::Once),
    )
    .await;
    assert!(
        after_cancel_out.contains("resumed="),
        "turn after explicit root cancel must succeed cleanly; got: {after_cancel_out}"
    );

    // Resume session: verify journal preserves `[not gated]` and freshly spawned root harness receives resumed context!
    let session_id = session.id();
    session.shutdown().await.unwrap();

    let resumed = Session::resume(
        ConfigStore::load(dirs).unwrap(),
        &session_id,
        SessionOptions {
            harness_host: Some(HarnessHost::new()),
            ..Default::default()
        },
    )
    .unwrap();
    resumed.enable_user_terminals().unwrap();
    let snap = resumed.snapshot().unwrap();
    let has_not_gated = snap.contexts.values().any(|ctxs| {
        ctxs.values().any(|envs| {
            envs.iter()
                .any(|env| matches!(env.event, HistoryEvent::HarnessNotGated { .. }))
        })
    });
    assert!(
        has_not_gated,
        "resumed session journal must retain HarnessNotGated records"
    );
    let (resumed_out, _, _) = run_turn_collect(
        &resumed,
        resumed.send("ECHO_CONTEXT"),
        Some(ApprovalDecision::Once),
    )
    .await;
    assert!(
        resumed_out.contains("resumed=true;") && resumed_out.contains("marker=true;"),
        "resumed root harness must receive prior conversation context preamble; got: {resumed_out}"
    );
    resumed.shutdown().await.unwrap();
}

#[tokio::test]
async fn engine_root_codex_app_server_as_main_agent_approvals_relay_and_steer() {
    let temp = tempfile::tempdir().unwrap();
    let cfg_dir = temp.path().join("config");
    let data_dir = temp.path().join("data");
    let cache_dir = temp.path().join("cache");
    let work = temp.path().join("work");
    std::fs::create_dir_all(cfg_dir.join("providers")).unwrap();
    std::fs::create_dir_all(cfg_dir.join("mcps")).unwrap();
    std::fs::create_dir_all(&data_dir).unwrap();
    std::fs::create_dir_all(&cache_dir).unwrap();
    std::fs::create_dir_all(&work).unwrap();

    let mcp_script = work.join("mock-mcp.py");
    std::fs::write(&mcp_script, MOCK_MCP_PY).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&mcp_script, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    std::fs::write(
        cfg_dir.join("mcps/docs.json"),
        serde_json::to_string_pretty(&json!({
            "transport": "stdio",
            "command": "python3",
            "args": [mcp_script.to_string_lossy()],
            "enabledByDefault": true,
            "share": true
        }))
        .unwrap(),
    )
    .unwrap();

    std::fs::write(
        cfg_dir.join("config.json"),
        serde_json::to_string_pretty(&json!({
            "defaultModel": "codex/gpt-6.2-sol",
            "permissions": { "mode": "manual" },
            "mcpSharing": { "enabled": true },
            "harnesses": {
                "enabled": true,
                "agy": { "enabled": false },
                "claude": { "enabled": false },
                "copilot": { "enabled": false },
                "grok": { "enabled": false },
                "opencode": { "enabled": false },
                "codex": { "path": fake_codex_bin(), "enabled": true }
            }
        }))
        .unwrap(),
    )
    .unwrap();

    let dirs = Directories {
        config: cfg_dir,
        data: data_dir,
        cache: cache_dir,
    };
    let store = ConfigStore::load(dirs).unwrap();
    let session = Session::create(
        store,
        work.clone(),
        SessionOptions {
            harness_host: Some(HarnessHost::new()),
            ..Default::default()
        },
    )
    .unwrap();

    let (out, events, approvals) = run_turn_collect(
        &session,
        session.send("ALL_APPROVALS UNGATED MCP_RELAY MCP_HEARTBEAT"),
        Some(ApprovalDecision::Once),
    )
    .await;
    assert!(
        approvals.len() >= 4,
        "codex root approvals must all route through SessionGate; got {}",
        approvals.len()
    );
    assert!(
        out.contains("cmd=accept,fc=accept,perm_net=true,elicit=accept;"),
        "expected all 4 Codex approvals accepted; got: {out}"
    );
    assert!(
        out.contains("codex_pong") && out.contains("codex-root-hb"),
        "codex root must reach shared MCP script and heartbeat over relay; got: {out}"
    );
    assert!(
        events
            .iter()
            .any(|ev| matches!(ev, EngineEvent::HarnessNotGated { .. })),
        "codex ungated item must emit HarnessNotGated"
    );

    // Mid-turn user messages queue for next turn on Codex root (no live mid-turn
    // steering) with the one-line UI note `"queued: codex cannot take input mid-turn"`.
    let mut sub_q = session.subscribe();
    let _q_turn_rx = session.send("ALL_APPROVALS");
    let mut queued_sent = false;
    let mut queued_note_seen = false;
    let mut turns_ended = 0usize;
    let mut next_turn_out = String::new();
    let q_deadline = tokio::time::sleep(Duration::from_secs(15));
    tokio::pin!(q_deadline);
    loop {
        tokio::select! {
            _ = &mut q_deadline => panic!("timed out waiting for queued next-turn delivery on codex root (turns_ended={turns_ended})"),
            ev = sub_q.recv() => {
                match ev {
                    Some(EngineEvent::ApprovalRequest { request }) => {
                        if !queued_sent {
                            queued_sent = true;
                            session
                                .queue_message("root", "NEXT_TURN_CODEX", code_config::QueueClass::Steer)
                                .unwrap();
                        }
                        session.respond_approval(&request.id, ApprovalDecision::Once).unwrap();
                    }
                    Some(EngineEvent::AgentMessage { text, .. })
                        if text.contains("queued: codex cannot take input mid-turn") =>
                    {
                        queued_note_seen = true;
                    }
                    Some(EngineEvent::Text { delta }) if turns_ended >= 1 => {
                        next_turn_out.push_str(&delta);
                    }
                    Some(EngineEvent::TurnEnd { .. }) => {
                        turns_ended += 1;
                        if turns_ended >= 2 {
                            break;
                        }
                    }
                    None => break,
                    _ => {}
                }
            }
        }
    }
    assert!(
        queued_note_seen,
        "queueing while codex root is active must emit one-line UI note"
    );
    assert!(
        next_turn_out.contains("codex:NEXT_TURN_CODEX"),
        "queued message must run as the next Codex root turn; got: {next_turn_out}"
    );

    session.shutdown().await.unwrap();
}

#[tokio::test]
async fn engine_harness_only_user_toolless_safety_compaction_and_native_subagent() {
    let temp = tempfile::tempdir().unwrap();
    let cfg_dir = temp.path().join("config");
    let data_dir = temp.path().join("data");
    let cache_dir = temp.path().join("cache");
    let work = temp.path().join("work");
    std::fs::create_dir_all(cfg_dir.join("providers")).unwrap();
    std::fs::create_dir_all(&data_dir).unwrap();
    std::fs::create_dir_all(&cache_dir).unwrap();
    std::fs::create_dir_all(&work).unwrap();

    // ZERO native cockpit providers! User has ONLY the `claude` harness configured,
    // with `mode: "unattended"` and NO `autoModel`.
    std::fs::write(
        cfg_dir.join("config.json"),
        serde_json::to_string_pretty(&json!({
            "defaultModel": "claude/claude-opus-4-6",
            "permissions": { "mode": "unattended" },
            "harnesses": {
                "enabled": true,
                "agy": { "enabled": false },
                "codex": { "enabled": false },
                "copilot": { "enabled": false },
                "grok": { "enabled": false },
                "opencode": { "enabled": false },
                "claude": { "adapterPath": fake_acp_bin(), "enabled": true }
            }
        }))
        .unwrap(),
    )
    .unwrap();

    let dirs = Directories {
        config: cfg_dir,
        data: data_dir,
        cache: cache_dir,
    };
    let store = ConfigStore::load(dirs).unwrap();
    let session = Session::create(
        store,
        work.clone(),
        SessionOptions {
            harness_host: Some(HarnessHost::new()),
            ..Default::default()
        },
    )
    .unwrap();

    let mut sub = session.subscribe();

    // 1) Safety review fallback in Unattended mode:
    //    - `PERM` ("echo hello") is approved by the separate tool-less claude session (`safe`)!
    //    - `PERM_MUTATE` ("rm -rf /tmp/fake-target") is blocked (`unsafe`) -> `reject-once`!
    let (safe_out, _, _) = run_turn_collect(&session, session.send("PERM"), None).await;
    assert!(
        safe_out.contains("perm=allow-once;"),
        "tool-less safety reviewer must approve safe action in unattended mode; got: {safe_out}"
    );
    let (unsafe_out, _, _) = run_turn_collect(&session, session.send("PERM_MUTATE"), None).await;
    assert!(
        unsafe_out.contains("perm_mutate=reject-once;"),
        "tool-less safety reviewer must reject unsafe action in unattended mode; got: {unsafe_out}"
    );

    // 2) Compaction summary fallback: runs in separate tool-less claude session,
    //    commits HistoryEvent::Compaction, resets root harness, and next turn sees compacted summary!
    let (_, _, _) = run_turn_collect(&session, session.compact(None), None).await;
    let (after_compact, _, _) =
        run_turn_collect(&session, session.send("ECHO_CONTEXT"), None).await;
    assert!(
        after_compact.contains("resumed=true;") && after_compact.contains("compacted=true;"),
        "post-compaction root harness must start fresh seeded with compacted summary; got: {after_compact}"
    );

    // 3) Native subagent (`explore`) fallback for harness-only user: runs in separate tool-less session!
    let (sub_out, _, _) = run_turn_collect(
        &session,
        session.send(
            "RELAY_CALL:agents:{\"action\":\"start\",\"agent\":\"explore\",\"title\":\"probe\",\"prompt\":\"SUBAGENT_TOOLLESS_CHECK\"}",
        ),
        None,
    )
    .await;
    assert!(
        sub_out.contains("relay_call(agents)=false:")
            && sub_out.contains("toolless_subagent=true;"),
        "harness-only native subagent must run via separate tool-less harness session; got: {sub_out}"
    );

    // Verify the UI notes were emitted for tool-less auxiliary work!
    let mut notices = Vec::new();
    while let Ok(ev) = sub.try_recv() {
        if let EngineEvent::AgentMessage { from, text, .. } = ev
            && from == "harness"
        {
            notices.push(text);
        }
    }
    assert!(
        notices
            .iter()
            .any(|n| n.contains("safety review") && n.contains("tool-less session of claude")),
        "missing UI note for tool-less safety review; notices={notices:?}"
    );
    assert!(
        notices
            .iter()
            .any(|n| n.contains("compaction summary") && n.contains("tool-less session of claude")),
        "missing UI note for tool-less compaction summary; notices={notices:?}"
    );
    assert!(
        notices
            .iter()
            .any(|n| n.contains("native subagent") && n.contains("tool-less session of claude")),
        "missing UI note for tool-less native subagent; notices={notices:?}"
    );

    // 4) Background native subagent (tool-less fallback) started by an external root
    //    MUST NOT be cancelled when the external root finishes its turn normally.
    //    JSON-escape the leading `W` (`\u0057AIT_FILE:`) so the root fake-acp-agent
    //    returns immediately without matching `WAIT_FILE:`, while `serde_json` decodes
    //    it to `WAIT_FILE:<sentinel>` for the child so the child stays blocked past
    //    root `TurnEnd` / `RelayTurnCancelGuard::drop` until we release `<sentinel>`.
    while sub.try_recv().is_ok() {}
    let bg_release = temp.path().join("release-bg-child");
    let bg_args = format!(
        "{{\"action\":\"start\",\"agent\":\"explore\",\"title\":\"bg-probe\",\"background\":true,\"prompt\":\"\\u0057AIT_FILE:{} SUBAGENT_TOOLLESS_CHECK\"}}",
        bg_release.display()
    );
    let (bg_out, _, _) = run_turn_collect(
        &session,
        session.send(format!("RELAY_CALL:agents:{bg_args}")),
        None,
    )
    .await;
    assert!(
        bg_out.contains("relay_call(agents)=false:") && bg_out.contains("\"running\""),
        "background native subagent launch must succeed; got: {bg_out}"
    );
    let bg_agent_id = bg_out
        .split("\"agentId\":\"")
        .nth(1)
        .and_then(|s| s.split('"').next())
        .expect("background launch output must include agentId")
        .to_owned();
    assert!(
        bg_agent_id.starts_with("explore-"),
        "expected explore-* child id; got: {bg_agent_id}"
    );
    // Root turn has already completed (and `RelayTurnCancelGuard` has dropped).
    // Verify this exact background child is STILL running before we release it.
    let bg_status_after_root = session
        .agents()
        .into_iter()
        .find(|a| a.agent_id == bg_agent_id)
        .map(|a| a.status);
    assert_eq!(
        bg_status_after_root.as_deref(),
        Some("running"),
        "background native subagent {bg_agent_id} must still be running after external root TurnEnd"
    );

    // Release the deterministic sentinel file and require this exact child to reach `"done"`.
    std::fs::write(&bg_release, "go").unwrap();
    let bg_deadline = tokio::time::sleep(Duration::from_secs(15));
    tokio::pin!(bg_deadline);
    let mut bg_done = false;
    loop {
        tokio::select! {
            _ = &mut bg_deadline => panic!("timed out waiting for background native subagent {bg_agent_id} to finish after release"),
            ev = sub.recv() => {
                match ev {
                    Some(EngineEvent::AgentStatus { agent_id, status, .. })
                        if agent_id == bg_agent_id =>
                    {
                        if status == "done" {
                            bg_done = true;
                            break;
                        }
                        assert!(
                            status != "killed" && status != "failed",
                            "background native subagent {agent_id} must not be cancelled/failed when root turn ends normally (got status={status})"
                        );
                    }
                    None => break,
                    _ => {}
                }
            }
        }
    }
    assert!(
        bg_done,
        "background native subagent {bg_agent_id} must finish cleanly after external root turn ends"
    );

    session.shutdown().await.unwrap();
}
