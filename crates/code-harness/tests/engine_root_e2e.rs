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
            model: Some("harness:claude/claude-opus-4-6".into()),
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
    session.set_model("harness:claude/claude-opus-4-6").unwrap();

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

    // Live mid-turn steering on `claude` root (confirmed `_session/steering` RPC):
    // synchronize deterministically on `steer_ready;` text delta via single-channel `sub_q`.
    let mut sub_q = session.subscribe();
    let _q_turn_rx = session.send("STEER_WAIT");
    let mut first_out = String::new();
    let mut steer_sent = false;
    let mut delivered_event_seen = false;
    let q_deadline = tokio::time::sleep(Duration::from_secs(15));
    tokio::pin!(q_deadline);
    loop {
        tokio::select! {
            _ = &mut q_deadline => panic!("timed out waiting for live steer on claude root; first_out={first_out:?}"),
            ev = sub_q.recv() => {
                match ev {
                    Some(EngineEvent::Text { delta }) => {
                        first_out.push_str(&delta);
                        if !steer_sent && first_out.contains("steer_ready;") {
                            steer_sent = true;
                            session
                                .queue_message("root", "PIVOT_CLAUDE_ROOT", code_config::QueueClass::Steer)
                                .unwrap();
                        }
                    }
                    Some(EngineEvent::QueuedMessageDelivered { message })
                        if message.agent == "root" && message.text.contains("PIVOT_CLAUDE_ROOT") =>
                    {
                        delivered_event_seen = true;
                    }
                    Some(EngineEvent::TurnEnd { .. }) => break,
                    None => break,
                    _ => {}
                }
            }
        }
    }
    assert!(
        delivered_event_seen,
        "live steer on claude root must emit QueuedMessageDelivered"
    );
    assert!(
        first_out.contains("steered=PIVOT_CLAUDE_ROOT;"),
        "active claude root turn must receive mid-turn steer live; got: {first_out}"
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
            "defaultModel": "harness:codex/gpt-6.2-sol",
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

    // Live mid-turn steering on Codex root (`turn/steer` with `expectedTurnId`):
    let mut sub_q = session.subscribe();
    let _q_turn_rx = session.send("STEER_WAIT");
    let mut steer_sent = false;
    let mut delivered_event_seen = false;
    let mut turn_out = String::new();
    let q_deadline = tokio::time::sleep(Duration::from_secs(15));
    tokio::pin!(q_deadline);
    loop {
        tokio::select! {
            _ = &mut q_deadline => panic!("timed out waiting for live steer on codex root; turn_out={turn_out:?}"),
            ev = sub_q.recv() => {
                match ev {
                    Some(EngineEvent::Text { delta }) => {
                        turn_out.push_str(&delta);
                        if !steer_sent && turn_out.contains("waiting;") {
                            steer_sent = true;
                            session
                                .queue_message("root", "LIVE_STEER_CODEX", code_config::QueueClass::Steer)
                                .unwrap();
                        }
                    }
                    Some(EngineEvent::QueuedMessageDelivered { message })
                        if message.agent == "root" && message.text.contains("LIVE_STEER_CODEX") =>
                    {
                        delivered_event_seen = true;
                    }
                    Some(EngineEvent::TurnEnd { .. }) => break,
                    None => break,
                    _ => {}
                }
            }
        }
    }
    assert!(
        delivered_event_seen,
        "live steer on codex root must emit QueuedMessageDelivered"
    );
    assert!(
        turn_out.contains("steered=LIVE_STEER_CODEX;"),
        "codex root must receive live mid-turn steer; got: {turn_out}"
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
            "defaultModel": "harness:claude/claude-opus-4-6",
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

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn provider_named_copilot_and_copilot_harness_coexist_across_model_default_resume_and_bare_hint()
 {
    let temp = tempfile::tempdir().unwrap();
    let cfg_dir = temp.path().join("config");
    let data_dir = temp.path().join("data");
    let cache_dir = temp.path().join("cache");
    let work = temp.path().join("work");
    std::fs::create_dir_all(cfg_dir.join("providers")).unwrap();
    std::fs::create_dir_all(&data_dir).unwrap();
    std::fs::create_dir_all(&cache_dir).unwrap();
    std::fs::create_dir_all(&work).unwrap();

    // Configure a command provider whose file stem is `copilot` (same name as the built-in harness).
    let native_script = r#"
echo '{"type":"text","delta":"NATIVE_COPILOT_REPLY"}'
echo '{"type":"done","stopReason":"end_turn"}'
"#;
    std::fs::write(
        cfg_dir.join("providers/copilot.json"),
        json!({
            "label": "GitHub Copilot (subscription)",
            "type": "command",
            "command": {
                "argv": ["sh", "-c", native_script],
                "output": "jsonl"
            },
            "models": {
                "shared-model": {
                    "label": "Claude Sonnet 4.5",
                    "capabilities": { "input": ["text"], "output": ["text"], "tools": true }
                }
            }
        })
        .to_string(),
    )
    .unwrap();

    std::fs::write(
        cfg_dir.join("config.json"),
        json!({
            "defaultModel": "harness:copilot/shared-model",
            "permissions": { "mode": "yolo" },
            "skills": { "suggest": false },
            "harnesses": {
                "enabled": true,
                "agy": { "enabled": false },
                "claude": { "enabled": false },
                "codex": { "enabled": false },
                "grok": { "enabled": false },
                "opencode": { "enabled": false },
                "copilot": {
                    "enabled": true,
                    "path": fake_acp_bin().display().to_string(),
                    "adapterPath": fake_acp_bin().display().to_string(),
                    "autoDownloadAdapter": false
                }
            }
        })
        .to_string(),
    )
    .unwrap();

    let dirs = Directories {
        config: cfg_dir,
        data: data_dir,
        cache: cache_dir,
    };
    let store = ConfigStore::load(dirs.clone()).unwrap();
    let host = HarnessHost::new();

    // 1) Selecting `--model copilot/shared-model` routes to the native command provider.
    let native_session = Session::create(
        store.clone(),
        work.clone(),
        SessionOptions {
            model: Some("copilot/shared-model".into()),
            harness_host: Some(host.clone()),
            ..Default::default()
        },
    )
    .unwrap();
    let (native_reply, _, _) =
        run_turn_collect(&native_session, native_session.send("ping native"), None).await;
    assert!(
        native_reply.contains("NATIVE_COPILOT_REPLY"),
        "expected native copilot command provider reply, got: {native_reply}"
    );

    // Bare IDs pointing to a missing model on colliding provider or non-existent provider hint harness:.
    let err_colliding = native_session
        .set_model("copilot/harness-only")
        .unwrap_err();
    assert!(
        err_colliding
            .message
            .contains("did you mean harness:copilot/harness-only?"),
        "expected harness hint on colliding bare model, got: {}",
        err_colliding.message
    );
    let err_bare_claude = native_session
        .set_model("claude/claude-opus-4-6")
        .unwrap_err();
    assert!(
        err_bare_claude
            .message
            .contains("did you mean harness:claude/claude-opus-4-6?"),
        "expected harness hint on bare claude model, got: {}",
        err_bare_claude.message
    );
    native_session.shutdown().await.unwrap();

    // 2) `defaultModel: "harness:copilot/shared-model"` routes to the external ACP harness
    //    even while `providers/copilot.json` defines `copilot/shared-model`.
    let harness_session = Session::create(
        store.clone(),
        work.clone(),
        SessionOptions {
            harness_host: Some(host.clone()),
            ..Default::default()
        },
    )
    .unwrap();
    let session_id = harness_session.id();
    let baseline_native_usage = harness_session
        .provider_usage()
        .into_iter()
        .find(|u| u.provider == "copilot")
        .map(|u| (u.spent_usd, u.unknown_cost_calls))
        .unwrap_or((0.0, 0));
    let (harness_reply, harness_events, _) = run_turn_collect(
        &harness_session,
        harness_session.send("EMIT_USAGE hello acp"),
        None,
    )
    .await;
    assert!(
        !harness_reply.contains("NATIVE_COPILOT_REPLY") && harness_reply.contains("usage_emitted;"),
        "expected external copilot ACP harness reply, got: {harness_reply}"
    );
    // Usage accounting isolation: external `copilot` harness usage must record
    // `provider == "harness:copilot"` and must NOT contaminate native `copilot` provider totals.
    let harness_usage_providers: Vec<String> = harness_events
        .iter()
        .filter_map(|ev| match ev {
            EngineEvent::Usage { usage } => Some(usage.provider.clone()),
            _ => None,
        })
        .collect();
    assert!(
        !harness_usage_providers.is_empty()
            && harness_usage_providers
                .iter()
                .all(|p| p == "harness:copilot"),
        "expected harness usage records with provider == \"harness:copilot\", got: {harness_usage_providers:?}"
    );
    let after_native_usage = harness_session
        .provider_usage()
        .into_iter()
        .find(|u| u.provider == "copilot")
        .map(|u| (u.spent_usd, u.unknown_cost_calls))
        .unwrap_or((0.0, 0));
    assert_eq!(
        after_native_usage, baseline_native_usage,
        "external copilot harness usage must not change native copilot provider accounting"
    );
    harness_session.shutdown().await.unwrap();

    // 3) Resuming the session stays on `harness:copilot/shared-model` (never hijacked by `providers/copilot.json`).
    let resumed = Session::resume(
        store,
        &session_id,
        SessionOptions {
            harness_host: Some(host),
            ..Default::default()
        },
    )
    .unwrap();
    let (resumed_reply, _, _) =
        run_turn_collect(&resumed, resumed.send("after resume"), None).await;
    assert!(
        !resumed_reply.contains("NATIVE_COPILOT_REPLY")
            && resumed_reply.contains("echo:")
            && resumed_reply.contains("after resume"),
        "expected resumed external copilot ACP harness reply, got: {resumed_reply}"
    );
    resumed.shutdown().await.unwrap();
}

struct GatedSpawnHost {
    inner: std::sync::Arc<HarnessHost>,
    spawn_entered: std::sync::Arc<tokio::sync::Notify>,
    spawn_release: std::sync::Arc<tokio::sync::Semaphore>,
    gate_harness: String,
}

#[async_trait::async_trait]
impl code_engine::harness_api::ExternalHarnessHost for GatedSpawnHost {
    async fn spawn_harness(
        &self,
        params: code_engine::harness_api::ExternalHarnessLaunchParams,
        callbacks: std::sync::Arc<dyn code_engine::harness_api::ExternalHarnessCallbacks>,
        cancel: &tokio_util::sync::CancellationToken,
    ) -> Result<std::sync::Arc<dyn code_engine::harness_api::ExternalHarnessHandle>, String> {
        if params.harness.eq_ignore_ascii_case(&self.gate_harness) {
            self.spawn_entered.notify_waiters();
            let permit = self.spawn_release.acquire().await.unwrap();
            // Consume the permit permanently so earlier launches truly exhaust
            // the initial count and the race launch blocks until explicitly released.
            permit.forget();
        }
        self.inner.spawn_harness(params, callbacks, cancel).await
    }

    async fn shutdown_session(&self, session_id: &str) {
        self.inner.shutdown_session(session_id).await;
    }

    fn load_cached_capabilities(
        &self,
        cache_dir: &std::path::Path,
    ) -> std::collections::BTreeMap<String, code_engine::harness_api::ExternalHarnessCapability>
    {
        self.inner.load_cached_capabilities(cache_dir)
    }

    fn save_cached_capabilities(
        &self,
        cache_dir: &std::path::Path,
        entries: &std::collections::BTreeMap<
            String,
            code_engine::harness_api::ExternalHarnessCapability,
        >,
    ) {
        self.inner.save_cached_capabilities(cache_dir, entries);
    }

    fn config_fingerprint(&self, resolved: &code_config::ResolvedHarnessConfig) -> String {
        self.inner.config_fingerprint(resolved)
    }

    async fn probe_harness(
        &self,
        resolved: code_config::ResolvedHarnessConfig,
        data_dir: PathBuf,
        cwd: PathBuf,
        timeout: Duration,
        cancel: &tokio_util::sync::CancellationToken,
    ) -> code_engine::harness_api::ExternalHarnessCapability {
        let mut cap = self
            .inner
            .probe_harness(resolved, data_dir, cwd, timeout, cancel)
            .await;
        if cap.harness.eq_ignore_ascii_case(&self.gate_harness) {
            cap.default_model = None;
        }
        cap
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn canonical_harness_policy_toggles_startup_race_and_case_sensitivity() {
    let temp = tempfile::tempdir().unwrap();
    let cfg_dir = temp.path().join("config");
    let data_dir = temp.path().join("data");
    let cache_dir = temp.path().join("cache");
    let work = temp.path().join("work");
    std::fs::create_dir_all(cfg_dir.join("providers")).unwrap();
    std::fs::create_dir_all(&data_dir).unwrap();
    std::fs::create_dir_all(&cache_dir).unwrap();
    std::fs::create_dir_all(&work).unwrap();

    // 1) Mixed-case + whitespace `defaultModel` cannot bypass a lowercase `harness:claude/*` deny.
    std::fs::write(
        cfg_dir.join("config.json"),
        json!({
            "defaultModel": "  HARNESS:CLAUDE/claude-opus-4-6  ",
            "permissions": { "mode": "yolo" },
            "skills": { "suggest": false },
            "harnesses": {
                "enabled": true,
                "agy": { "enabled": false },
                "codex": { "enabled": false },
                "copilot": { "enabled": false },
                "grok": { "enabled": false },
                "opencode": { "enabled": false },
                "claude": { "adapterPath": fake_acp_bin(), "enabled": true }
            }
        })
        .to_string(),
    )
    .unwrap();
    let dirs = Directories {
        config: cfg_dir.clone(),
        data: data_dir.clone(),
        cache: cache_dir.clone(),
    };
    let store = ConfigStore::load(dirs.clone()).unwrap();
    let session = Session::create(
        store,
        work.clone(),
        SessionOptions {
            harness_host: Some(HarnessHost::new()),
            ..Default::default()
        },
    )
    .unwrap();
    let deny_call = r#"RELAY_CALL:agents:{"action":"start","agent":"explore","title":"denied","prompt":"SUBAGENT_TOOLLESS_CHECK","models":{"deny":["harness:claude/*"]}}"#;
    let (deny_out, _, _) = run_turn_collect(&session, session.send(deny_call), None).await;
    assert!(
        deny_out.contains("disallowed by subtree policy")
            && deny_out.contains("harness:claude/claude-opus-4-6"),
        "mixed-case inherited harness ID must be normalized and denied by policy; got: {deny_out}"
    );
    session.shutdown().await.unwrap();

    // 2) Case-distinct models (`Fast` vs `fast`), continuation toggle enforcement,
    //    and mid-startup toggle race.
    let live_fail_steer_arrived = temp.path().join("live-fail-steer-arrived");
    let live_fail_prompt_log = temp.path().join("live-fail-prompt.log");
    let agy_disabled_prompt_log = temp.path().join("agy-disabled-prompt.log");
    std::fs::write(
        cfg_dir.join("config.json"),
        json!({
            "defaultModel": "harness:claude/claude-opus-4-6",
            "permissions": { "mode": "yolo" },
            "skills": { "suggest": false },
            "harnesses": {
                "enabled": true,
                "agy": {
                    "enabled": true,
                    "path": fake_acp_bin().display().to_string(),
                    "midTurnSteer": false,
                    "env": {
                        "FAKE_ACP_FLAVOR": "agy",
                        "FAKE_ACP_PROMPT_LOG": agy_disabled_prompt_log.display().to_string()
                    }
                },
                "codex": { "enabled": false },
                "grok": { "enabled": false },
                "opencode": { "enabled": false },
                "claude": { "adapterPath": fake_acp_bin(), "enabled": true },
                "copilot": {
                    "enabled": true,
                    "path": fake_acp_bin().display().to_string(),
                    "adapterPath": fake_acp_bin().display().to_string(),
                    "autoDownloadAdapter": false
                },
                "nonlive-acp": {
                    "enabled": true,
                    "protocol": "acp",
                    "command": fake_acp_bin().display().to_string(),
                    "args": ["--flavor", "grok"]
                },
                "live-fail-acp": {
                    "enabled": true,
                    "protocol": "acp",
                    "midTurnSteer": true,
                    "command": fake_acp_bin().display().to_string(),
                    "args": ["--flavor", "claude"],
                    "env": {
                        "FAKE_ACP_STEER_MODE": "method_not_found",
                        "FAKE_ACP_STEER_ARRIVED_FILE": live_fail_steer_arrived.display().to_string(),
                        "FAKE_ACP_PROMPT_LOG": live_fail_prompt_log.display().to_string()
                    }
                }
            }
        })
        .to_string(),
    )
    .unwrap();
    let store2 = ConfigStore::load(dirs.clone()).unwrap();
    let spawn_entered = std::sync::Arc::new(tokio::sync::Notify::new());
    let spawn_release = std::sync::Arc::new(tokio::sync::Semaphore::new(2));
    let gated_host = std::sync::Arc::new(GatedSpawnHost {
        inner: HarnessHost::new(),
        spawn_entered: std::sync::Arc::clone(&spawn_entered),
        spawn_release: std::sync::Arc::clone(&spawn_release),
        gate_harness: "copilot".into(),
    });
    let session2 = Session::create(
        store2,
        work.clone(),
        SessionOptions {
            harness_host: Some(gated_host),
            ..Default::default()
        },
    )
    .unwrap();

    // Start a copilot child with model `Fast` (uses permit #1).
    let start_fast = r#"RELAY_CALL:agents:{"action":"start","agent":"copilot","title":"fast-child","model":"Fast","prompt":"turn one"}"#;
    let (start_out, _, _) = run_turn_collect(&session2, session2.send(start_fast), None).await;
    assert!(
        start_out.contains("relay_call(agents)=false:") && start_out.contains("echo:turn one"),
        "initial Fast child launch should succeed; got: {start_out}"
    );
    let child_id = session2
        .agents()
        .into_iter()
        .find(|a| a.agent == "copilot")
        .expect("copilot child agent record")
        .agent_id;

    // Disable ONLY `harness:copilot/Fast` (uppercase F):
    // - `harness:copilot/fast` (lowercase f) MUST still be allowed to launch (uses permit #2)!
    // - Continuing the `Fast` child MUST be rejected by session model toggles!
    session2
        .set_subagent_toggles(
            ["harness:copilot/Fast".into()].into_iter().collect(),
            Default::default(),
        )
        .unwrap();

    let start_lower = r#"RELAY_CALL:agents:{"action":"start","agent":"copilot","title":"lower-child","model":"fast","prompt":"lower ok"}"#;
    let (lower_out, _, _) = run_turn_collect(&session2, session2.send(start_lower), None).await;
    assert!(
        lower_out.contains("relay_call(agents)=false:") && lower_out.contains("echo:lower ok"),
        "disabling harness:copilot/Fast must not disable case-distinct harness:copilot/fast; got: {lower_out}"
    );

    let cont_fast = format!(
        r#"RELAY_CALL:agents:{{"action":"start","continue":"{child_id}","prompt":"turn two"}}"#
    );
    let (cont_out, _, _) = run_turn_collect(&session2, session2.send(cont_fast), None).await;
    assert!(
        cont_out.contains("disabled in session model toggles"),
        "continuing disabled harness:copilot/Fast child must be rejected; got: {cont_out}"
    );

    // 3a) Explicit `QueueClass::NextTurn` message queued while a child turn is
    //     running MUST be rejected at the turn boundary if the child's model toggle
    //     is disabled mid-turn.
    session2
        .set_subagent_toggles(Default::default(), Default::default())
        .unwrap();
    let release_running = temp.path().join("release-running-child");
    spawn_release.add_permits(1);
    let start_bg = format!(
        r#"RELAY_CALL:agents:{{"action":"start","agent":"copilot","title":"bg-queued","model":"Fast","background":true,"prompt":"\u0057AIT_FILE:{} first turn"}}"#,
        release_running.display()
    );
    let (bg_start_out, _, _) = run_turn_collect(&session2, session2.send(start_bg), None).await;
    let bg_id = bg_start_out
        .split("\"agentId\":\"")
        .nth(1)
        .and_then(|s| s.split('"').next())
        .expect("bg agentId")
        .to_owned();
    session2
        .queue_message(
            &bg_id,
            "SHOULD_NOT_DISPATCH_NEXT_TURN",
            code_config::QueueClass::NextTurn,
        )
        .unwrap();
    session2
        .set_subagent_toggles(
            ["harness:copilot/Fast".into()].into_iter().collect(),
            Default::default(),
        )
        .unwrap();
    let mut sub2 = session2.subscribe();
    std::fs::write(&release_running, "go").unwrap();
    let bg_deadline = tokio::time::sleep(Duration::from_secs(15));
    tokio::pin!(bg_deadline);
    let mut bg_report = None;
    loop {
        tokio::select! {
            _ = &mut bg_deadline => panic!("timed out waiting for bg child {bg_id} to finish"),
            ev = sub2.recv() => {
                match ev {
                    Some(EngineEvent::AgentFinished { agent_id, report, .. }) if agent_id == bg_id => {
                        bg_report = Some(report);
                        break;
                    }
                    None => break,
                    _ => {}
                }
            }
        }
    }
    let bg_report = bg_report.expect("bg child finished report");
    assert!(
        !bg_report.contains("SHOULD_NOT_DISPATCH_NEXT_TURN"),
        "queued NextTurn message must not dispatch after toggle disabled mid-turn; got: {bg_report}"
    );

    // 3b) Deferred `QueueClass::Steer` (`agents message`) on a non-live-steer ACP
    //     harness (`nonlive-acp` with `--flavor grok`) MUST route through the engine's
    //     guarded queue and be rejected at the turn boundary if its model toggle is
    //     disabled mid-turn (never bypassing via acp_client's internal next_steer loop).
    session2
        .set_subagent_toggles(Default::default(), Default::default())
        .unwrap();
    let release_nonlive = temp.path().join("release-nonlive-child");
    let start_nonlive = format!(
        r#"RELAY_CALL:agents:{{"action":"start","agent":"nonlive-acp","title":"bg-nonlive","model":"Fast","background":true,"prompt":"\u0057AIT_FILE:{} nonlive turn 1"}}"#,
        release_nonlive.display()
    );
    let (nl_start_out, _, _) =
        run_turn_collect(&session2, session2.send(start_nonlive), None).await;
    let nl_id = nl_start_out
        .split("\"agentId\":\"")
        .nth(1)
        .and_then(|s| s.split('"').next())
        .expect("nonlive agentId")
        .to_owned();
    let steer_nonlive = format!(
        r#"RELAY_CALL:agents:{{"action":"message","agentId":"{nl_id}","text":"SHOULD_NOT_DISPATCH_DEFERRED_STEER"}}"#
    );
    let _ = run_turn_collect(&session2, session2.send(steer_nonlive), None).await;
    session2
        .set_subagent_toggles(
            ["harness:nonlive-acp/Fast".into()].into_iter().collect(),
            Default::default(),
        )
        .unwrap();
    let mut sub_nl = session2.subscribe();
    std::fs::write(&release_nonlive, "go").unwrap();
    let nl_deadline = tokio::time::sleep(Duration::from_secs(15));
    tokio::pin!(nl_deadline);
    let mut nl_report = None;
    loop {
        tokio::select! {
            _ = &mut nl_deadline => panic!("timed out waiting for nonlive child {nl_id} to finish"),
            ev = sub_nl.recv() => {
                match ev {
                    Some(EngineEvent::AgentFinished { agent_id, report, .. }) if agent_id == nl_id => {
                        nl_report = Some(report);
                        break;
                    }
                    None => break,
                    _ => {}
                }
            }
        }
    }
    let nl_report = nl_report.expect("nonlive child finished report");
    assert!(
        !nl_report.contains("SHOULD_NOT_DISPATCH_DEFERRED_STEER"),
        "deferred Steer on non-live harness must not bypass turn-boundary toggle check; got: {nl_report}"
    );

    // 3c) Failed live ACP `_session/steering` (`-32601` while active) MUST fall back
    //     through the engine-owned guarded queue (never `AcpSession::queued_steers`)
    //     so disabling the child's canonical model mid-turn blocks any second prompt.
    session2
        .set_subagent_toggles(Default::default(), Default::default())
        .unwrap();
    let release_live_fail = temp.path().join("release-live-fail-child");
    let start_live_fail = format!(
        r#"RELAY_CALL:agents:{{"action":"start","agent":"live-fail-acp","title":"bg-live-fail","model":"Fast","background":true,"prompt":"\u0057AIT_FILE:{} livefail turn 1"}}"#,
        release_live_fail.display()
    );
    let (lf_start_out, _, _) =
        run_turn_collect(&session2, session2.send(start_live_fail), None).await;
    let lf_id = lf_start_out
        .split("\"agentId\":\"")
        .nth(1)
        .and_then(|s| s.split('"').next())
        .expect("live-fail agentId")
        .to_owned();
    // Wait until Turn 1's `session/prompt` has arrived at the fake ACP agent so
    // `AcpSession::steer_live` sees an active turn and sends `_session/steering`.
    let prompt_deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        let log = std::fs::read_to_string(&live_fail_prompt_log).unwrap_or_default();
        if log.contains("livefail turn 1") {
            break;
        }
        assert!(
            tokio::time::Instant::now() < prompt_deadline,
            "timed out waiting for live-fail-acp Turn 1 prompt to start; log={log:?}"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let mut sub_lf = session2.subscribe();
    let steer_live_fail = format!(
        r#"RELAY_CALL:agents:{{"action":"message","agentId":"{lf_id}","text":"SHOULD_NOT_DISPATCH_FAILED_LIVE_STEER"}}"#
    );
    let _ = run_turn_collect(&session2, session2.send(steer_live_fail), None).await;
    let steer_deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while !live_fail_steer_arrived.exists() {
        assert!(
            tokio::time::Instant::now() < steer_deadline,
            "timed out waiting for _session/steering RPC to reach live-fail-acp"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    // Give the `-32601` error reply a moment to settle into the engine's `next_turn`
    // queue while Turn 1 is still blocked on `release_live_fail`.
    tokio::time::sleep(Duration::from_millis(80)).await;
    session2
        .set_subagent_toggles(
            ["harness:live-fail-acp/Fast".into()].into_iter().collect(),
            Default::default(),
        )
        .unwrap();
    std::fs::write(&release_live_fail, "go").unwrap();
    let lf_deadline = tokio::time::sleep(Duration::from_secs(15));
    tokio::pin!(lf_deadline);
    let mut lf_report = None;
    let mut saw_lf_refusal = false;
    loop {
        if lf_report.is_some() && saw_lf_refusal {
            break;
        }
        tokio::select! {
            _ = &mut lf_deadline => panic!(
                "timed out waiting for live-fail child {lf_id} finish/refusal (report={lf_report:?}, saw_refusal={saw_lf_refusal})"
            ),
            ev = sub_lf.recv() => {
                match ev {
                    Some(EngineEvent::AgentFinished { agent_id, report, .. }) if agent_id == lf_id => {
                        lf_report = Some(report);
                    }
                    Some(EngineEvent::AgentEvent { agent_id, event, .. }) if agent_id == lf_id => {
                        if let EngineEvent::Error { error } = event.as_ref()
                            && (error.message.contains("disabled")
                                || error.message.contains("not allowed"))
                        {
                            saw_lf_refusal = true;
                        }
                    }
                    None => break,
                    _ => {}
                }
            }
        }
    }
    let lf_report = lf_report.expect("live-fail child finished report");
    assert!(
        saw_lf_refusal,
        "engine turn boundary must refuse failed-live-steer fallback after mid-turn disablement"
    );
    assert!(
        !lf_report.contains("SHOULD_NOT_DISPATCH_FAILED_LIVE_STEER"),
        "failed live steer must not dispatch via internal ACP queue after mid-turn disablement; got: {lf_report}"
    );
    let prompt_log = std::fs::read_to_string(&live_fail_prompt_log).unwrap_or_default();
    assert!(
        !prompt_log.contains("SHOULD_NOT_DISPATCH_FAILED_LIVE_STEER"),
        "ACP client must not send a second session/prompt after mid-turn disablement; prompt_log={prompt_log:?}"
    );

    // 3d) `agy` with `midTurnSteer: false` (`SteerMode::EndOfTurnQueue`) MUST route
    //     `QueueClass::Steer` through the engine queue (never legacy `handle.steer()`
    //     / `AcpSession::queued_steers`) so mid-turn disablement blocks Turn 2.
    session2
        .set_subagent_toggles(Default::default(), Default::default())
        .unwrap();
    let release_agy_disabled = temp.path().join("release-agy-disabled");
    let start_agy_disabled = format!(
        r#"RELAY_CALL:agents:{{"action":"start","agent":"agy","title":"bg-agy-disabled","model":"Fast","background":true,"prompt":"\u0057AIT_FILE:{} agy disabled turn 1"}}"#,
        release_agy_disabled.display()
    );
    let (agy_d_start_out, _, _) =
        run_turn_collect(&session2, session2.send(start_agy_disabled), None).await;
    let agy_d_id = agy_d_start_out
        .split("\"agentId\":\"")
        .nth(1)
        .and_then(|s| s.split('"').next())
        .expect("agy disabled agentId")
        .to_owned();
    let agy_d_prompt_deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        let log = std::fs::read_to_string(&agy_disabled_prompt_log).unwrap_or_default();
        if log.contains("agy disabled turn 1") {
            break;
        }
        assert!(
            tokio::time::Instant::now() < agy_d_prompt_deadline,
            "timed out waiting for agy (midTurnSteer: false) Turn 1 prompt; log={log:?}"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let mut sub_agy_d = session2.subscribe();
    let steer_agy_disabled = format!(
        r#"RELAY_CALL:agents:{{"action":"message","agentId":"{agy_d_id}","text":"SHOULD_NOT_DISPATCH_AGY_DISABLED"}}"#
    );
    let _ = run_turn_collect(&session2, session2.send(steer_agy_disabled), None).await;
    session2
        .set_subagent_toggles(
            ["harness:agy/Fast".into()].into_iter().collect(),
            Default::default(),
        )
        .unwrap();
    std::fs::write(&release_agy_disabled, "go").unwrap();
    let agy_d_deadline = tokio::time::sleep(Duration::from_secs(15));
    tokio::pin!(agy_d_deadline);
    let mut agy_d_report = None;
    let mut saw_agy_d_refusal = false;
    loop {
        if agy_d_report.is_some() && saw_agy_d_refusal {
            break;
        }
        tokio::select! {
            _ = &mut agy_d_deadline => panic!(
                "timed out waiting for agy-disabled finish/refusal (report={agy_d_report:?}, saw_refusal={saw_agy_d_refusal})"
            ),
            ev = sub_agy_d.recv() => {
                match ev {
                    Some(EngineEvent::AgentFinished { agent_id, report, .. }) if agent_id == agy_d_id => {
                        agy_d_report = Some(report);
                    }
                    Some(EngineEvent::AgentEvent { agent_id, event, .. }) if agent_id == agy_d_id => {
                        if let EngineEvent::Error { error } = event.as_ref()
                            && (error.message.contains("disabled")
                                || error.message.contains("not allowed"))
                        {
                            saw_agy_d_refusal = true;
                        }
                    }
                    None => break,
                    _ => {}
                }
            }
        }
    }
    let agy_d_report = agy_d_report.expect("agy-disabled finished report");
    assert!(
        saw_agy_d_refusal,
        "engine turn boundary must refuse agy (midTurnSteer: false) steer after mid-turn disablement"
    );
    assert!(
        !agy_d_report.contains("SHOULD_NOT_DISPATCH_AGY_DISABLED"),
        "agy with midTurnSteer: false must not dispatch via internal ACP queue; got: {agy_d_report}"
    );
    let agy_d_log = std::fs::read_to_string(&agy_disabled_prompt_log).unwrap_or_default();
    assert!(
        !agy_d_log.contains("SHOULD_NOT_DISPATCH_AGY_DISABLED"),
        "agy with midTurnSteer: false must not send second session/prompt; log={agy_d_log:?}"
    );

    // 4) An unpinned (model-omitted) child fails closed on continuation when ANY
    //    model for its harness is later disabled (cannot validate against a drifted probe default).
    session2
        .set_subagent_toggles(Default::default(), Default::default())
        .unwrap();
    spawn_release.add_permits(1);
    let start_default = r#"RELAY_CALL:agents:{"action":"start","agent":"copilot","title":"default-child","prompt":"default turn"}"#;
    let (def_out, _, _) = run_turn_collect(&session2, session2.send(start_default), None).await;
    assert!(
        def_out.contains("relay_call(agents)=false:") && def_out.contains("echo:default turn"),
        "unpinned child launch should succeed when no models are disabled; got: {def_out}"
    );
    let def_id = def_out
        .split("\"agentId\":\"")
        .nth(1)
        .and_then(|s| s.split('"').next())
        .expect("default child agentId")
        .to_owned();
    session2
        .set_subagent_toggles(
            ["harness:copilot/SomeOtherModel".into()]
                .into_iter()
                .collect(),
            Default::default(),
        )
        .unwrap();
    let cont_def = format!(
        r#"RELAY_CALL:agents:{{"action":"start","continue":"{def_id}","prompt":"should fail closed"}}"#
    );
    let (cont_def_out, _, _) = run_turn_collect(&session2, session2.send(cont_def), None).await;
    assert!(
        cont_def_out.contains("disable models for harness 'copilot'"),
        "unpinned child continuation must fail closed when any model for its harness is disabled; got: {cont_def_out}"
    );

    // Clear toggles, then test gated startup race: 0 permits remain in `spawn_release`,
    // so starting a new `copilot` child blocks inside `spawn_harness`. While blocked,
    // disable `harness:copilot` via `set_subagent_toggles`, then release startup and
    // verify the post-spawn admission gate refuses to dispatch its first turn!
    session2
        .set_subagent_toggles(Default::default(), Default::default())
        .unwrap();
    let entered_fut = spawn_entered.notified();
    tokio::pin!(entered_fut);
    entered_fut.as_mut().enable();
    let start_race = r#"RELAY_CALL:agents:{"action":"start","agent":"copilot","title":"race-child","model":"Fast","prompt":"must not run"}"#;
    let rx_race = session2.send(start_race);
    let turn_fut = run_turn_collect(&session2, rx_race, None);
    tokio::pin!(turn_fut);
    // Drive `turn_fut` until `spawn_harness` is entered for `copilot`.
    let race_out = tokio::select! {
        _ = &mut entered_fut => {
            session2
                .set_subagent_toggles(
                    Default::default(),
                    ["harness:copilot".into()].into_iter().collect(),
                )
                .unwrap();
            spawn_release.add_permits(1);
            let (out, _, _) = turn_fut.await;
            out
        }
        (out, _, _) = &mut turn_fut => out,
    };
    assert!(
        race_out.contains("disabled or cancelled during startup")
            && !race_out.contains("echo:must not run"),
        "disabling harness:copilot during startup handshake must stop its first turn; got: {race_out}"
    );

    session2.shutdown().await.unwrap();

    // 5) `agy` advertising confirmed ACP steering (`_meta.steering.supported: true`)
    //    that latches off on `-32601` MUST NOT fall back to the legacy `handle.steer()`
    //    path on subsequent steers: Turn 2 steer must route through the engine queue
    //    and be refused at the turn boundary when `harness:agy/Fast` is disabled mid-turn.
    let agy_steer_arrived = temp.path().join("agy-latched-steer-arrived");
    let agy_latched_prompt_log = temp.path().join("agy-latched-prompt.log");
    std::fs::write(
        cfg_dir.join("config.json"),
        json!({
            "defaultModel": "harness:claude/claude-opus-4-6",
            "permissions": { "mode": "yolo" },
            "skills": { "suggest": false },
            "harnesses": {
                "enabled": true,
                "agy": {
                    "enabled": true,
                    "path": fake_acp_bin().display().to_string(),
                    "env": {
                        "FAKE_ACP_FLAVOR": "agy",
                        "FAKE_ACP_ADVERTISE_STEERING": "1",
                        "FAKE_ACP_STEER_MODE": "method_not_found",
                        "FAKE_ACP_STEER_ARRIVED_FILE": agy_steer_arrived.display().to_string(),
                        "FAKE_ACP_PROMPT_LOG": agy_latched_prompt_log.display().to_string()
                    }
                },
                "codex": { "enabled": false },
                "copilot": { "enabled": false },
                "grok": { "enabled": false },
                "opencode": { "enabled": false },
                "claude": { "adapterPath": fake_acp_bin(), "enabled": true }
            }
        })
        .to_string(),
    )
    .unwrap();
    let store3 = ConfigStore::load(dirs).unwrap();
    let session3 = Session::create(
        store3,
        work.clone(),
        SessionOptions {
            harness_host: Some(HarnessHost::new()),
            ..Default::default()
        },
    )
    .unwrap();
    let release_agy_t1 = temp.path().join("release-agy-latched-t1");
    let release_agy_t2 = temp.path().join("release-agy-latched-t2");
    let start_agy_latched = format!(
        r#"RELAY_CALL:agents:{{"action":"start","agent":"agy","title":"bg-agy-latched","model":"Fast","background":true,"prompt":"\u0057AIT_FILE:{} agy latched turn 1"}}"#,
        release_agy_t1.display()
    );
    let (agy_l_start_out, _, _) =
        run_turn_collect(&session3, session3.send(start_agy_latched), None).await;
    let agy_l_id = agy_l_start_out
        .split("\"agentId\":\"")
        .nth(1)
        .and_then(|s| s.split('"').next())
        .expect("agy latched agentId")
        .to_owned();
    let t1_deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        let log = std::fs::read_to_string(&agy_latched_prompt_log).unwrap_or_default();
        if log.contains("agy latched turn 1") {
            break;
        }
        assert!(
            tokio::time::Instant::now() < t1_deadline,
            "timed out waiting for agy latched Turn 1; log={log:?}"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    // First steer hits `_session/steering` -> `-32601`, latching confirmed steering off,
    // and falls back through the engine queue to start Turn 2 once Turn 1 releases.
    let steer_agy_t1 = format!(
        r#"RELAY_CALL:agents:{{"action":"message","agentId":"{agy_l_id}","text":"\u0057AIT_FILE:{} agy latched turn 2"}}"#,
        release_agy_t2.display()
    );
    let _ = run_turn_collect(&session3, session3.send(steer_agy_t1), None).await;
    let steer1_deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while !agy_steer_arrived.exists() {
        assert!(
            tokio::time::Instant::now() < steer1_deadline,
            "timed out waiting for _session/steering on agy Turn 1"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    tokio::time::sleep(Duration::from_millis(80)).await;
    std::fs::write(&release_agy_t1, "go").unwrap();
    // Wait until Turn 2 (dispatched from the engine queue after `-32601` latch) is active.
    let t2_deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        let log = std::fs::read_to_string(&agy_latched_prompt_log).unwrap_or_default();
        if log.contains("agy latched turn 2") {
            break;
        }
        assert!(
            tokio::time::Instant::now() < t2_deadline,
            "timed out waiting for agy latched Turn 2; log={log:?}"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    // Second steer after confirmed steering is latched off MUST go to the engine queue
    // (never `handle.steer()` / `AcpSession::queued_steers`).
    let mut sub_agy_l = session3.subscribe();
    let steer_agy_t2 = format!(
        r#"RELAY_CALL:agents:{{"action":"message","agentId":"{agy_l_id}","text":"SHOULD_NOT_DISPATCH_AGY_AFTER_LATCH"}}"#
    );
    let _ = run_turn_collect(&session3, session3.send(steer_agy_t2), None).await;
    session3
        .set_subagent_toggles(
            ["harness:agy/Fast".into()].into_iter().collect(),
            Default::default(),
        )
        .unwrap();
    std::fs::write(&release_agy_t2, "go").unwrap();
    let agy_l_deadline = tokio::time::sleep(Duration::from_secs(15));
    tokio::pin!(agy_l_deadline);
    let mut agy_l_report = None;
    let mut saw_agy_l_refusal = false;
    loop {
        if agy_l_report.is_some() && saw_agy_l_refusal {
            break;
        }
        tokio::select! {
            _ = &mut agy_l_deadline => panic!(
                "timed out waiting for agy-latched finish/refusal (report={agy_l_report:?}, saw_refusal={saw_agy_l_refusal})"
            ),
            ev = sub_agy_l.recv() => {
                match ev {
                    Some(EngineEvent::AgentFinished { agent_id, report, .. }) if agent_id == agy_l_id => {
                        agy_l_report = Some(report);
                    }
                    Some(EngineEvent::AgentEvent { agent_id, event, .. }) if agent_id == agy_l_id => {
                        if let EngineEvent::Error { error } = event.as_ref()
                            && (error.message.contains("disabled")
                                || error.message.contains("not allowed"))
                        {
                            saw_agy_l_refusal = true;
                        }
                    }
                    None => break,
                    _ => {}
                }
            }
        }
    }
    let agy_l_report = agy_l_report.expect("agy-latched finished report");
    assert!(
        saw_agy_l_refusal,
        "engine turn boundary must refuse post-latch agy steer after mid-turn disablement"
    );
    assert!(
        !agy_l_report.contains("SHOULD_NOT_DISPATCH_AGY_AFTER_LATCH"),
        "post-latch agy steer must not dispatch via internal ACP queue; got: {agy_l_report}"
    );
    let agy_l_log = std::fs::read_to_string(&agy_latched_prompt_log).unwrap_or_default();
    assert!(
        !agy_l_log.contains("SHOULD_NOT_DISPATCH_AGY_AFTER_LATCH"),
        "post-latch agy steer must not send a third session/prompt; log={agy_l_log:?}"
    );

    session3.shutdown().await.unwrap();
}
