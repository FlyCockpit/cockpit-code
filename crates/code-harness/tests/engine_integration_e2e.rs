//! Full wired Part 2 scripted E2E tests exercising `code_engine::Session` +
//! `code_harness::HarnessHost` + fake ACP / fake Codex binaries + loopback
//! `McpRelayServer` + `SessionGate` + user queue + tree depth & cancel cascade.

#![cfg(unix)]

use code_config::{ConfigStore, Directories, PermissionMode, QueueClass};
use code_engine::{
    Session, SessionOptions,
    schema::{ApprovalDecision, EngineEvent, HistoryEvent},
};
use code_harness::HarnessHost;
use serde_json::{Value, json};
use std::{
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    time::Duration,
};
use tempfile::TempDir;
use tokio::sync::mpsc;

fn fake_acp_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_fake-acp-agent"))
}

fn fake_codex_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_fake-codex-app-server"))
}

/// Write a tiny executable shell wrapper that sets `FAKE_ACP_FLAVOR` and execs
/// `fake-acp-agent` (since `harnesses.<name>.path` points to an executable).
fn write_acp_flavor_wrapper(dir: &Path, name: &str, flavor: &str) -> PathBuf {
    let path = dir.join(name);
    let bin = fake_acp_bin();
    let script = format!(
        "#!/bin/sh\nexport FAKE_ACP_FLAVOR=\"{flavor}\"\nexec \"{}\" \"$@\"\n",
        bin.display()
    );
    std::fs::write(&path, script).unwrap();
    let mut perms = std::fs::metadata(&path).unwrap().permissions();
    perms.set_mode(0o755);
    std::fs::set_permissions(&path, perms).unwrap();
    path
}

const MOCK_DRIVER_PY: &str = r#"#!/usr/bin/env python3
import json, sys, uuid

try:
    sys.stdin.read()
except Exception:
    pass

with open(sys.argv[1], "r", encoding="utf-8") as f:
    msgs = json.load(f)

non_notice = [m for m in msgs if isinstance(m, dict) and not m.get("notice")]
last = non_notice[-1] if non_notice else {}
if last.get("kind") == "tool_result":
    out = str(last.get("output", ""))
    print(json.dumps({"type": "text", "delta": out}))
    print(json.dumps({"type": "done", "stopReason": "end_turn"}))
    sys.exit(0)

text = ""
for m in reversed(non_notice):
    if m.get("kind") == "user":
        text = str(m.get("text", ""))
        break

if text.startswith("TASK:"):
    args = json.loads(text[5:].splitlines()[0])
    print(json.dumps({
        "type": "tool_call",
        "id": f"call-task-{uuid.uuid4().hex[:8]}",
        "name": "task",
        "arguments": args
    }))
    print(json.dumps({"type": "done", "stopReason": "tool_use"}))
else:
    print(json.dumps({"type": "text", "delta": f"reply:{text}"}))
    print(json.dumps({"type": "done", "stopReason": "end_turn"}))
"#;

/// Build an isolated config store with a scripted mock command provider that
/// triggers a `task` tool call from the first user prompt (formatted as
/// `TASK:<json>`) and prints the tool result back on the follow-up request.
fn build_test_store(extra_config: Value) -> (TempDir, PathBuf, ConfigStore) {
    let temp = TempDir::new().unwrap();
    let work = temp.path().join("work");
    let cfg = temp.path().join("config");
    let data = temp.path().join("data");
    let cache = temp.path().join("cache");
    std::fs::create_dir_all(&work).unwrap();
    std::fs::create_dir_all(cfg.join("providers")).unwrap();
    std::fs::create_dir_all(&data).unwrap();
    std::fs::create_dir_all(&cache).unwrap();

    // Scripted command provider in Python (reads messagesFile JSON of HistoryEvent items):
    // - If the last non-notice item is a tool_result, emit its output as assistant text and end_turn.
    // - Else if the last non-notice user item starts with "TASK:", parse the JSON after "TASK:" and emit a `task` tool_call.
    // - Else reply "reply:<text>".
    let provider_py = temp.path().join("mock_provider.py");
    std::fs::write(&provider_py, MOCK_DRIVER_PY).unwrap();
    let mut perms = std::fs::metadata(&provider_py).unwrap().permissions();
    perms.set_mode(0o755);
    std::fs::set_permissions(&provider_py, perms).unwrap();

    std::fs::write(
        cfg.join("providers").join("p.json"),
        json!({
            "type": "command",
            "command": {
                "argv": ["python3", provider_py.to_string_lossy(), "{messagesFile}"],
                "output": "jsonl"
            },
            "models": {
                "m": {
                    "contextWindow": 200000,
                    "capabilities": { "output": ["text"], "tools": true }
                }
            }
        })
        .to_string(),
    )
    .unwrap();

    let mut config_obj = json!({
        "defaultModel": "p/m",
        "skills": { "suggest": false },
        "harnesses": {
            "agy": { "enabled": false },
            "grok": { "enabled": false },
            "opencode": { "enabled": false },
            "copilot": { "enabled": false },
            "claude": {
                "enabled": true,
                "adapterPath": fake_acp_bin().to_string_lossy(),
                "startupTimeoutSecs": 15
            },
            "codex": {
                "enabled": true,
                "path": fake_codex_bin().to_string_lossy(),
                "startupTimeoutSecs": 15
            }
        }
    });
    if let (Some(base), Some(extra)) = (config_obj.as_object_mut(), extra_config.as_object()) {
        for (k, v) in extra {
            if k == "harnesses"
                && let (Some(base_h), Some(extra_h)) = (
                    base.get_mut("harnesses").and_then(Value::as_object_mut),
                    v.as_object(),
                )
            {
                for (hk, hv) in extra_h {
                    base_h.insert(hk.clone(), hv.clone());
                }
            } else {
                base.insert(k.clone(), v.clone());
            }
        }
    }
    std::fs::write(cfg.join("config.json"), config_obj.to_string()).unwrap();

    let dirs = Directories {
        config: cfg,
        data,
        cache,
    };
    let store = ConfigStore::load(dirs).unwrap();
    let work = work.canonicalize().unwrap();
    (temp, work, store)
}

async fn run_turn_collect(
    session: &Session,
    mut rx: mpsc::UnboundedReceiver<EngineEvent>,
    auto_decision: Option<ApprovalDecision>,
) -> (String, Vec<EngineEvent>, Vec<String>) {
    let mut text = String::new();
    let mut events = Vec::new();
    let mut approval_ids = Vec::new();

    tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            let ev = rx.recv().await;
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
    })
    .await
    .unwrap_or_else(|_| panic!("timed out waiting for turn to end; text so far: {text:?}"));
    (text, events, approval_ids)
}

/// Consume session events until `agent` has streamed `marker`.
async fn wait_for_text(rx: &mut mpsc::UnboundedReceiver<EngineEvent>, agent: &str, marker: &str) {
    let mut seen = String::new();
    tokio::time::timeout(Duration::from_secs(10), async {
        while !seen.contains(marker) {
            match rx.recv().await {
                Some(EngineEvent::Text { delta }) if agent == "root" => seen.push_str(&delta),
                Some(EngineEvent::AgentEvent {
                    agent_id, event, ..
                }) if agent_id == agent => {
                    if let EngineEvent::Text { delta } = *event {
                        seen.push_str(&delta);
                    }
                }
                Some(_) => {}
                None => panic!("event stream closed before {agent} sent {marker:?}"),
            }
        }
    })
    .await
    .unwrap_or_else(|_| panic!("timed out waiting for {marker:?} from {agent}; seen={seen:?}"));
}

#[tokio::test]
async fn engine_task_runs_acp_harness_permission_modes_and_not_gated_replay() {
    let (_temp, work, store) = build_test_store(json!({}));
    let host = HarnessHost::new();
    let session = Session::create(
        store.clone(),
        work.clone(),
        SessionOptions {
            harness_host: Some(host.clone()),
            ..Default::default()
        },
    )
    .unwrap();
    session.set_mode(PermissionMode::Manual).unwrap();

    // 1) Manual mode: approve permission + observe live [not gated] event
    let prompt = format!(
        "TASK:{}",
        json!({ "agent": "claude", "title": "perm-ungated", "prompt": "PERM UNGATED" })
    );
    let (text, events, approvals) = run_turn_collect(
        &session,
        session.send(&prompt),
        Some(ApprovalDecision::Once),
    )
    .await;
    assert!(
        !approvals.is_empty(),
        "manual mode must prompt user for harness permission; text={text}"
    );
    assert!(
        text.contains("perm=allow-once;"),
        "expected approved perm result, got: {text}"
    );
    assert!(
        text.contains("ungated=done;"),
        "expected ungated action marker, got: {text}"
    );
    let saw_live_not_gated = events.iter().any(|ev| {
        matches!(
            ev,
            EngineEvent::AgentEvent { event, .. }
                if matches!(event.as_ref(), EngineEvent::HarnessNotGated { title, .. } if title.contains(".env"))
        )
    });
    assert!(
        saw_live_not_gated,
        "expected live EngineEvent::HarnessNotGated for ungated tool call"
    );

    // 2) Manual mode: deny permission -> reject-once
    let prompt_deny = format!(
        "TASK:{}",
        json!({ "agent": "claude", "title": "perm-check", "prompt": "PERM" })
    );
    let (text_deny, _, approvals_deny) = run_turn_collect(
        &session,
        session.send(&prompt_deny),
        Some(ApprovalDecision::Deny {
            feedback: String::new(),
        }),
    )
    .await;
    assert!(!approvals_deny.is_empty());
    assert!(
        text_deny.contains("perm=reject-once;"),
        "expected denied perm result, got: {text_deny}"
    );

    // 3) Yolo mode: auto-allows normal actions with ZERO approval prompts
    session.set_mode(PermissionMode::Yolo).unwrap();
    let (text_yolo, _, approvals_yolo) =
        run_turn_collect(&session, session.send(&prompt_deny), None).await;
    assert!(
        approvals_yolo.is_empty(),
        "yolo mode should not prompt user for normal actions"
    );
    assert!(
        text_yolo.contains("perm=allow-once;"),
        "expected yolo allow, got: {text_yolo}"
    );

    // 4) Unattended mode: never hangs waiting for a human; refuses mutating action without autoModel
    session.set_mode(PermissionMode::Unattended).unwrap();
    let prompt_mutate = format!(
        "TASK:{}",
        json!({ "agent": "claude", "title": "perm-mutate", "prompt": "PERM_MUTATE" })
    );
    let (text_unatt, _, approvals_unatt) =
        run_turn_collect(&session, session.send(&prompt_mutate), None).await;
    assert!(
        approvals_unatt.is_empty(),
        "unattended mode must never emit a blocking human approval prompt"
    );
    assert!(
        text_unatt.contains("perm_mutate=reject-once;"),
        "unattended mode without safety model should fail closed, got: {text_unatt}"
    );

    let sid = session.id();
    session.shutdown().await.unwrap();

    // 5) Session resume replays persisted HistoryEvent::HarnessNotGated
    let resumed = Session::resume(
        store,
        &sid,
        SessionOptions {
            harness_host: Some(host),
            ..Default::default()
        },
    )
    .unwrap();
    let snap = resumed.snapshot().unwrap();
    let replayed_not_gated = snap.contexts.values().any(|ctxs| {
        ctxs.values().any(|envs| {
            envs.iter().any(|env| {
                matches!(
                    &env.event,
                    HistoryEvent::HarnessNotGated { title, .. } if title.contains(".env")
                )
            })
        })
    });
    assert!(
        replayed_not_gated,
        "session resume must replay persisted HistoryEvent::HarnessNotGated"
    );
    resumed.shutdown().await.unwrap();
}

#[tokio::test]
async fn engine_task_runs_codex_app_server_approvals_and_steer() {
    let (_temp, work, store) = build_test_store(json!({}));
    let host = HarnessHost::new();
    let session = Session::create(
        store,
        work,
        SessionOptions {
            harness_host: Some(host),
            ..Default::default()
        },
    )
    .unwrap();
    session.set_mode(PermissionMode::Manual).unwrap();

    // 1) Codex approvals round-trip
    let prompt = format!(
        "TASK:{}",
        json!({ "agent": "codex", "title": "codex-approvals", "prompt": "ALL_APPROVALS" })
    );
    let (text, _, approvals) = run_turn_collect(
        &session,
        session.send(&prompt),
        Some(ApprovalDecision::Once),
    )
    .await;
    assert!(
        !approvals.is_empty(),
        "codex approvals must bridge to user approval requests"
    );
    assert!(
        text.contains("cmd=accept")
            && text.contains("fc=accept")
            && text.contains("perm_net=true")
            && text.contains("elicit=accept"),
        "expected accepted codex approvals, got: {text}"
    );

    // 2) Codex mid-turn steer via background harness + queue_message
    session.set_mode(PermissionMode::Yolo).unwrap();
    let mut sub = session.subscribe();
    let bg_prompt = format!(
        "TASK:{}",
        json!({ "agent": "codex", "title": "codex-steer", "prompt": "STEER_WAIT", "background": true })
    );
    let _turn_rx = session.send(&bg_prompt);
    let mut child_id = None;
    let mut steer_sent = false;
    let mut job_done = false;
    let mut steered_output = String::new();

    tokio::time::timeout(Duration::from_secs(15), async {
        while !job_done {
            let ev = sub.recv().await;
            let Some(ev) = ev else { break };
            match ev {
                EngineEvent::AgentStarted { agent, .. } if agent.agent == "codex" => {
                    child_id = Some(agent.agent_id.clone());
                }
                EngineEvent::AgentEvent {
                    agent_id, event, ..
                } if !steer_sent && Some(agent_id.as_str()) == child_id.as_deref() => {
                    if let EngineEvent::Text { delta } = event.as_ref()
                        && delta.contains("waiting;")
                    {
                        steer_sent = true;
                        session
                            .queue_message(&agent_id, "pivot-now", QueueClass::Steer)
                            .unwrap();
                    }
                }
                EngineEvent::AgentFinished {
                    agent_id, report, ..
                } if Some(agent_id.as_str()) == child_id.as_deref() => {
                    steered_output = report;
                    job_done = true;
                }
                _ => {}
            }
        }
    })
    .await
    .unwrap_or_else(|_| panic!("timed out waiting for steered codex background task"));
    assert!(steer_sent, "expected mid-turn waiting marker before steer");
    assert!(
        steered_output.contains("steered=pivot-now"),
        "expected codex turn/steer delivery, got: {steered_output}"
    );

    session.shutdown().await.unwrap();
}

#[tokio::test]
async fn engine_relay_tools_script_user_queue_acp_exclusion_and_token_expiry() {
    let (_temp, work, store) = build_test_store(json!({}));
    std::fs::write(work.join("hello.txt"), "hello-from-workspace").unwrap();
    let host = HarnessHost::new();

    // Part A: Interactive frontend (`enable_user_terminals()` called)
    let session = Session::create(
        store.clone(),
        work.clone(),
        SessionOptions {
            harness_host: Some(host.clone()),
            ..Default::default()
        },
    )
    .unwrap();
    session.set_mode(PermissionMode::Yolo).unwrap();
    session.enable_user_terminals().unwrap();

    let task_text = [
        "RELAY_INFO",
        "RELAY_TOOLS",
        r#"RELAY_CALL:script:{"code":"read(path=\"hello.txt\")"}"#,
        r#"RELAY_CALL:script:{"code":"shell(command=\"id\")"}"#,
        r#"RELAY_CALL:terminal:{"prompt":"check version","command":"echo ok","wait":"whenever"}"#,
        r#"RELAY_CALL:user_script:{"prompt":"compute two","code":"1 + 1","wait":"whenever"}"#,
    ]
    .join("\n");
    let prompt = format!(
        "TASK:{}",
        json!({ "agent": "claude", "title": "relay-tools", "prompt": task_text })
    );
    let (text, _, _) = run_turn_collect(&session, session.send(&prompt), None).await;

    assert!(
        text.contains("relay_tools=agents,heartbeat,script,terminal,user_script;"),
        "interactive frontend must expose all 5 relay tools, got: {text}"
    );
    assert!(
        text.contains("relay_call(script)=false:") && text.contains("hello-from-workspace"),
        "restricted Monty read() should succeed, got: {text}"
    );
    assert!(
        text.contains("relay_call(script)=true:") && text.contains("not available"),
        "restricted Monty must block shell(), got: {text}"
    );
    assert!(
        text.contains("relay_call(terminal)=false:"),
        "interactive relay terminal queue must succeed, got: {text}"
    );
    assert!(
        text.contains("relay_call(user_script)=false:"),
        "interactive relay user_script queue must succeed, got: {text}"
    );

    let queue_items = session.user_queue();
    assert!(
        queue_items.len() >= 2,
        "expected >= 2 queued items from external harness, got {}",
        queue_items.len()
    );

    // Verify echoed bearer token was REDACTED in harness report/transcript!
    assert!(
        text.contains("relay_auth=Bearer [redacted];"),
        "echoed relay bearer token MUST be redacted in harness output, got: {text}"
    );
    // Read raw relay URL & bearer auth recorded by fake agent for post-shutdown expiry check.
    let raw_relay = std::fs::read_to_string(work.join(".fake_relay_info"))
        .expect("fake agent must write .fake_relay_info");
    let mut lines = raw_relay.lines();
    let relay_url = lines.next().expect("missing relay_url").to_owned();
    let relay_auth = lines.next().expect("missing relay_auth").to_owned();
    assert!(
        !text.contains(relay_auth.trim_start_matches("Bearer ")),
        "raw bearer token leaked into report text!"
    );

    // Shut down session: token MUST be revoked and relay listener closed immediately.
    session.shutdown().await.unwrap();

    let http = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(3))
        .build()
        .unwrap();
    let post_shutdown = http
        .post(&relay_url)
        .header("Authorization", &relay_auth)
        .json(&json!({ "jsonrpc": "2.0", "id": 99, "method": "tools/list", "params": {} }))
        .send()
        .await;
    match post_shutdown {
        Err(_) => {} // Connection refused (relay server stopped) — expected!
        Ok(resp) => assert_eq!(
            resp.status(),
            reqwest::StatusCode::UNAUTHORIZED,
            "post-shutdown relay call must be rejected"
        ),
    }

    // Part B: Headless / ACP frontend (NO `enable_user_terminals()`)
    let acp_session = Session::create(
        store,
        work,
        SessionOptions {
            harness_host: Some(host),
            ..Default::default()
        },
    )
    .unwrap();
    acp_session.set_mode(PermissionMode::Yolo).unwrap();
    let acp_task = [
        "RELAY_TOOLS",
        r#"RELAY_CALL:terminal:{"prompt":"should fail","command":"echo nope","wait":"whenever"}"#,
        r#"RELAY_CALL:user_script:{"prompt":"should fail","code":"1","wait":"whenever"}"#,
    ]
    .join("\n");
    let acp_prompt = format!(
        "TASK:{}",
        json!({ "agent": "claude", "title": "acp-relay-tools", "prompt": acp_task })
    );
    let (acp_text, _, _) =
        run_turn_collect(&acp_session, acp_session.send(&acp_prompt), None).await;
    assert!(
        acp_text.contains("relay_tools=agents,heartbeat,script;"),
        "ACP/headless relay must omit terminal and user_script, got: {acp_text}"
    );
    assert!(
        acp_text.contains("relay_call(terminal)=true:")
            && acp_text.contains("relay_call(user_script)=true:"),
        "ACP/headless relay must refuse terminal/user_script calls, got: {acp_text}"
    );
    acp_session.shutdown().await.unwrap();
}

#[tokio::test]
async fn engine_tree_max_depth_disabled_harness_and_cancel_cascade() {
    let (_temp, work, store) = build_test_store(json!({
        "subagents": { "maxDepth": 1 },
        "harnesses": {
            "claude": {
                "enabled": true,
                "adapterPath": fake_acp_bin().to_string_lossy(),
                "startupTimeoutSecs": 15
            },
            "opencode": {
                "enabled": false,
                "path": fake_acp_bin().to_string_lossy()
            }
        }
    }));
    let host = HarnessHost::new();
    let session = Session::create(
        store,
        work,
        SessionOptions {
            harness_host: Some(host),
            ..Default::default()
        },
    )
    .unwrap();
    session.set_mode(PermissionMode::Yolo).unwrap();

    // 1) Disabled harness is refused
    let disabled_prompt = format!(
        "TASK:{}",
        json!({ "agent": "opencode", "title": "disabled-test", "prompt": "hello" })
    );
    let (disabled_text, _, _) =
        run_turn_collect(&session, session.send(&disabled_prompt), None).await;
    assert!(
        disabled_text.contains("disabled") || disabled_text.contains("must be one of"),
        "disabled harness must be refused, got: {disabled_text}"
    );

    // 2) maxDepth = 1 prevents depth-1 external harness from spawning depth-2 child via `agents`
    let depth_task = r#"RELAY_CALL:agents:{"action":"start","agent":"claude","task":"nested"}"#;
    let depth_prompt = format!(
        "TASK:{}",
        json!({ "agent": "claude", "title": "depth-test", "prompt": depth_task })
    );
    let (depth_text, _, _) = run_turn_collect(&session, session.send(&depth_prompt), None).await;
    assert!(
        depth_text.contains("relay_call(agents)=true:")
            && (depth_text.contains("depth") || depth_text.contains("maxDepth")),
        "nested start past maxDepth must fail, got: {depth_text}"
    );

    // 3) Cancel cascade: background harness waiting forever is cleanly stopped by `stop_agent`
    let wait_prompt = format!(
        "TASK:{}",
        json!({ "agent": "claude", "title": "wait-cancel", "prompt": "WAIT_CANCEL", "background": true })
    );
    let mut child_events = session.subscribe();
    let mut rx = session.send(&wait_prompt);
    let mut child_id = None;
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let ev = rx.recv().await;
            let Some(ev) = ev else { break };
            if let EngineEvent::AgentStarted { agent, .. } = ev
                && agent.agent == "claude"
            {
                child_id = Some(agent.agent_id);
                break;
            }
        }
    })
    .await
    .unwrap_or_else(|_| panic!("timed out waiting for background harness start"));
    let cid = child_id.expect("expected child agent id");
    wait_for_text(&mut child_events, &cid, "cancel_ready;").await;
    session.stop_agent(&cid, "test cancel").await.unwrap();
    tokio::time::timeout(Duration::from_secs(10), session.shutdown())
        .await
        .expect("shutdown after cancel cascade must not hang")
        .unwrap();
}

#[tokio::test]
async fn engine_agy_non_acp_cli_env_and_no_fs_write_and_claude_no_env_leak() {
    let wrap_dir = TempDir::new().unwrap();
    let agy_wrapper = write_acp_flavor_wrapper(wrap_dir.path(), "fake-agy", "agy");
    let claude_wrapper = write_acp_flavor_wrapper(wrap_dir.path(), "fake-claude", "claude");

    let (_temp, work, store) = build_test_store(json!({
        "harnesses": {
            "agy": {
                "enabled": true,
                "path": agy_wrapper.to_string_lossy(),
                "startupTimeoutSecs": 15
            },
            "claude": {
                "enabled": true,
                "adapterPath": claude_wrapper.to_string_lossy(),
                "startupTimeoutSecs": 15
            }
        }
    }));
    let host = HarnessHost::new();
    let session = Session::create(
        store,
        work.clone(),
        SessionOptions {
            harness_host: Some(host),
            ..Default::default()
        },
    )
    .unwrap();
    session.set_mode(PermissionMode::Yolo).unwrap();

    // 1) `agy`: omits mcpCapabilities -> receives CLI env vars + notice; fs/writeTextFile refused
    let target = work.join("agy-should-not-write.txt");
    let agy_task = format!("CHECK_CLI_ENV FS_WRITE:{}", target.display());
    let agy_prompt = format!(
        "TASK:{}",
        json!({ "agent": "agy", "title": "agy-cli-fs", "prompt": agy_task })
    );
    let (agy_text, _, _) = run_turn_collect(&session, session.send(&agy_prompt), None).await;
    assert!(
        agy_text.contains("cli_env=ok(") && agy_text.contains("notice=true"),
        "agy must receive CLI relay env and cockpit-code mcp notice, got: {agy_text}"
    );
    assert!(
        agy_text.contains("fs_write_err=") && !target.exists(),
        "agy must never be allowed fs/writeTextFile, got: {agy_text}"
    );

    // 2) `claude`: supports HTTP MCP -> bearer token goes ONLY over stdin JSON-RPC, NEVER in env
    let claude_prompt = format!(
        "TASK:{}",
        json!({ "agent": "claude", "title": "claude-no-env", "prompt": "CHECK_CLI_ENV" })
    );
    let (claude_text, _, _) = run_turn_collect(&session, session.send(&claude_prompt), None).await;
    assert!(
        claude_text.contains("cli_env=absent;"),
        "HTTP-MCP harness must NOT receive relay token in env, got: {claude_text}"
    );

    // 3) Write-scope enforcement: read-only scope (`scope: []`) blocks `fs/write_text_file`
    let ro_target = work.join("ro-scope-blocked.txt");
    let ro_prompt = format!(
        "TASK:{}",
        json!({
            "agent": "claude",
            "title": "ro-scope",
            "scope": [],
            "prompt": format!("FS_WRITE:{}", ro_target.display())
        })
    );
    let (ro_text, _, _) = run_turn_collect(&session, session.send(&ro_prompt), None).await;
    assert!(
        ro_text.contains("fs_write_err=") && !ro_target.exists(),
        "read-only scope must block fs/write_text_file, got: {ro_text}"
    );

    // 4) `maxDescendants: 0` blocks nested agent launch even when `maxDepth` is unlimited
    let cap_task =
        r#"RELAY_CALL:agents:{"action":"start","agent":"claude","title":"nested","prompt":"hi"}"#;
    let cap_prompt = format!(
        "TASK:{}",
        json!({
            "agent": "claude",
            "title": "descendant-cap",
            "maxDescendants": 0,
            "prompt": cap_task
        })
    );
    let (cap_text, _, _) = run_turn_collect(&session, session.send(&cap_prompt), None).await;
    assert!(
        cap_text.contains("relay_call(agents)=true:"),
        "maxDescendants=0 must block nested launch, got: {cap_text}"
    );

    session.shutdown().await.unwrap();
}

#[tokio::test]
async fn engine_concurrent_siblings_keep_independent_relay_callbacks_and_interrupt_replaces_cleanly()
 {
    let (_temp, work, store) = build_test_store(json!({
        "harnesses": {
            "claude": {
                "enabled": true,
                "adapterPath": fake_acp_bin().to_string_lossy(),
                "startupTimeoutSecs": 15
            }
        }
    }));
    let host = HarnessHost::new();
    let session = Session::create(
        store,
        work,
        SessionOptions {
            harness_host: Some(host),
            ..Default::default()
        },
    )
    .unwrap();
    session.set_mode(PermissionMode::Yolo).unwrap();

    // Launch Child 1 in the background waiting for cancel/interrupt.
    let child1_prompt = format!(
        "TASK:{}",
        json!({
            "agent": "claude",
            "title": "sibling-1",
            "prompt": "WAIT_CANCEL",
            "background": true
        })
    );
    let mut rx1 = session.send(&child1_prompt);
    let mut child1_id = None;
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let ev = rx1.recv().await;
            let Some(ev) = ev else { break };
            match ev {
                EngineEvent::AgentStarted { agent, .. } if agent.agent == "claude" => {
                    child1_id = Some(agent.agent_id);
                }
                EngineEvent::TurnEnd { .. } => break,
                _ => {}
            }
        }
    })
    .await
    .unwrap_or_else(|_| panic!("timed out waiting for sibling-1"));
    let cid1 = child1_id.expect("sibling-1 agent id");

    // Launch Child 2 in the background, then stop Child 2 immediately.
    // Previously, stopping the newest child dropped the session-wide weak callbacks
    // and broke Child 1's relay calls.
    let child2_prompt = format!(
        "TASK:{}",
        json!({
            "agent": "claude",
            "title": "sibling-2",
            "prompt": "WAIT_CANCEL",
            "background": true
        })
    );
    let mut rx2 = session.send(&child2_prompt);
    let mut child2_id = None;
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let ev = rx2.recv().await;
            let Some(ev) = ev else { break };
            match ev {
                EngineEvent::AgentStarted { agent, .. }
                    if agent.agent == "claude" && agent.agent_id != cid1 =>
                {
                    child2_id = Some(agent.agent_id);
                }
                EngineEvent::TurnEnd { .. } => break,
                _ => {}
            }
        }
    })
    .await
    .unwrap_or_else(|_| panic!("timed out waiting for sibling-2"));
    let cid2 = child2_id.expect("sibling-2 agent id");
    session
        .stop_agent(&cid2, "close newest sibling")
        .await
        .unwrap();

    // Now Interrupt Child 1 with a replacement prompt that invokes the MCP relay (`RELAY_TOOLS`).
    // Both fixes are verified together:
    // 1) Interrupt replaces the cancelled WAIT_CANCEL turn cleanly without shutting down Child 1.
    // 2) Child 1's relay call still succeeds after Child 2 was stopped!
    let mut sub = session.subscribe();
    session
        .queue_message(&cid1, "RELAY_TOOLS", code_config::QueueClass::Interrupt)
        .unwrap();

    let (finished_status, report) = tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            let ev = sub.recv().await;
            if let Some(EngineEvent::AgentFinished {
                agent_id,
                status,
                report,
                ..
            }) = ev
                && agent_id == cid1
            {
                break (status, report);
            }
        }
    })
    .await
    .unwrap_or_else(|_| panic!("timed out waiting for sibling-1 interrupt replacement"));
    assert_eq!(
        finished_status, "done",
        "interrupt replacement must complete cleanly as done, report: {report}"
    );
    assert!(
        report.contains("relay_tools="),
        "sibling-1 relay must still work after sibling-2 stopped, got: {report}"
    );

    session.shutdown().await.unwrap();
}

#[tokio::test]
async fn engine_harness_enable_disable_and_mid_session_drain_and_tree_cancel() {
    let (_temp, work, store) = build_test_store(json!({
        "permissions": { "mode": "yolo" },
        "harnesses": {
            "enabled": true,
            "claude": { "adapterPath": fake_acp_bin(), "enabled": true },
            "grok": { "path": fake_acp_bin(), "enabled": true }
        }
    }));
    let host = HarnessHost::new();
    let session = Session::create(
        store,
        work.clone(),
        SessionOptions {
            harness_host: Some(host),
            ..Default::default()
        },
    )
    .unwrap();
    session.set_harness_probe_timings_for_test(Duration::from_millis(50), Duration::from_secs(2));

    // 1) Start two background claude children: start the indefinitely-blocked
    //    `WAIT_CANCEL` child first so spawning it never eats into the 1s `SLOW_TURN`
    //    window, then start `SLOW_TURN` and disable mid-turn right as `slow_started;`
    //    arrives. Also capture `AgentFinished` for `cid_drain` if it arrives early.
    let mut sub = session.subscribe();
    let p_cancel = format!(
        "TASK:{}",
        json!({ "agent": "claude", "title": "cancel-me", "prompt": "WAIT_CANCEL", "background": true })
    );
    let mut rx_cancel = session.send(&p_cancel);
    let mut rx_cancel_done = false;
    let mut cid_cancel = None;
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if rx_cancel_done && cid_cancel.is_some() {
                break;
            }
            tokio::select! {
                ev = rx_cancel.recv(), if !rx_cancel_done => {
                    if ev.is_none() || matches!(ev, Some(EngineEvent::TurnEnd { .. })) {
                        rx_cancel_done = true;
                    }
                }
                ev = sub.recv() => {
                    if let Some(EngineEvent::AgentStarted { agent, .. }) = ev
                        && agent.agent == "claude"
                    {
                        cid_cancel = Some(agent.agent_id);
                    }
                }
            }
        }
    })
    .await
    .unwrap_or_else(|_| {
        panic!(
            "timed out waiting for cancel-me to start \
             (rx_done={rx_cancel_done}, cid={cid_cancel:?})"
        )
    });
    let cid_cancel = cid_cancel.unwrap();

    let p_drain = format!(
        "TASK:{}",
        json!({ "agent": "claude", "title": "drain-me", "prompt": "SLOW_TURN", "background": true })
    );
    let mut rx_drain = session.send(&p_drain);
    let mut rx_drain_done = false;
    let mut cid_drain = None;
    let mut slow_started = false;
    let mut drain_finished: Option<(String, String)> = None;
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if rx_drain_done && cid_drain.is_some() && (slow_started || drain_finished.is_some()) {
                break;
            }
            tokio::select! {
                ev = rx_drain.recv(), if !rx_drain_done => {
                    if ev.is_none() || matches!(ev, Some(EngineEvent::TurnEnd { .. })) {
                        rx_drain_done = true;
                    }
                }
                ev = sub.recv() => {
                    match ev {
                        Some(EngineEvent::AgentStarted { agent, .. })
                            if agent.agent == "claude" && agent.agent_id != cid_cancel =>
                        {
                            cid_drain = Some(agent.agent_id);
                        }
                        Some(EngineEvent::AgentEvent { agent_id, event, .. })
                            if Some(agent_id.as_str()) == cid_drain.as_deref() =>
                        {
                            if let EngineEvent::Text { delta } = event.as_ref()
                                && delta.contains("slow_started;")
                            {
                                slow_started = true;
                            }
                        }
                        Some(EngineEvent::AgentFinished { agent_id, status, report, .. })
                            if Some(agent_id.as_str()) == cid_drain.as_deref() =>
                        {
                            drain_finished = Some((status, report));
                        }
                        _ => {}
                    }
                }
            }
        }
    })
    .await
    .unwrap_or_else(|_| {
        panic!(
            "timed out waiting for drain-me to start (rx_done={rx_drain_done}, \
             cid={cid_drain:?}, started={slow_started})"
        )
    });
    let cid_drain = cid_drain.unwrap();

    // 2) Disable `claude` mid-session:
    //    - New starts MUST be refused immediately.
    //    - Running child `cid_drain` MUST finish its current turn cleanly (`done` + `slow_finished;`) and then end.
    //    - Running child `cid_cancel` can be cancelled immediately from the tree via `stop_agent`.
    session.set_harness_enabled("claude", false).unwrap();
    assert!(!session.is_harness_enabled("claude"));

    let (refused_text, _, _) = run_turn_collect(
        &session,
        session.send(format!(
            "TASK:{}",
            json!({ "agent": "claude", "title": "refused", "prompt": "hello" })
        )),
        None,
    )
    .await;
    assert!(
        refused_text.contains("disabled") || refused_text.contains("must be one of"),
        "new start after mid-session disable must be refused immediately, got: {refused_text}"
    );

    // Cancel `cid_cancel` immediately from the tree.
    session
        .stop_agent(&cid_cancel, "cancelled by user from tree")
        .await
        .unwrap();

    // Wait for `cid_drain` to finish its current turn cleanly.
    let (drain_status, drain_report) = if let Some(done) = drain_finished {
        done
    } else {
        tokio::time::timeout(Duration::from_secs(15), async {
            loop {
                let ev = sub.recv().await;
                if let Some(EngineEvent::AgentFinished {
                    agent_id,
                    status,
                    report,
                    ..
                }) = ev
                    && agent_id == cid_drain
                {
                    break (status, report);
                }
            }
        })
        .await
        .unwrap_or_else(|_| panic!("timed out waiting for draining child to finish turn"))
    };
    assert_eq!(drain_status, "done");
    assert!(
        drain_report.contains("slow_finished;"),
        "draining child must finish its active turn before ending, got: {drain_report}"
    );

    // Background child completion may automatically trigger a root wake-up turn;
    // wait for root to settle idle before sending the next explicit turn.
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if !session.is_active() {
                // Give any just-scheduled mailbox wake-up one scheduler tick to start.
                tokio::task::yield_now().await;
                if !session.is_active() {
                    break;
                }
            }
            let ev = sub.recv().await;
            if ev.is_none() {
                break;
            }
        }
    })
    .await
    .unwrap_or_else(|_| panic!("timed out waiting for root to settle after draining child"));

    // Continuing `cid_drain` after its draining turn ended must fail because it shut down.
    let (cont_text, _, _) = run_turn_collect(
        &session,
        session.send(format!(
            "TASK:{}",
            json!({ "continue": cid_drain, "prompt": "after drain" })
        )),
        None,
    )
    .await;
    assert!(
        cont_text.contains("no longer running") || cont_text.contains("disabled"),
        "draining child must shut down after finishing its turn, got: {cont_text}"
    );

    // 3) Global session disable blocks even `grok`.
    session.set_harnesses_enabled(false).unwrap();
    assert!(!session.harnesses_enabled());
    assert!(!session.is_harness_enabled("grok"));
    let (global_refused, _, _) = run_turn_collect(
        &session,
        session.send(format!(
            "TASK:{}",
            json!({ "agent": "grok", "title": "global-off", "prompt": "hello" })
        )),
        None,
    )
    .await;
    assert!(
        global_refused.contains("disabled") || global_refused.contains("must be one of"),
        "global disable must refuse grok, got: {global_refused}"
    );

    session.shutdown().await.unwrap();
}

#[tokio::test]
async fn engine_harness_startup_probe_cache_slow_timeout_and_auth_failure() {
    let temp = tempfile::tempdir().unwrap();
    let cfg_dir = temp.path().join("config");
    let data_dir = temp.path().join("data");
    let cache_dir = temp.path().join("cache");
    let work = temp.path().join("work");
    std::fs::create_dir_all(cfg_dir.join("providers")).unwrap();
    std::fs::create_dir_all(&data_dir).unwrap();
    std::fs::create_dir_all(&cache_dir).unwrap();
    std::fs::create_dir_all(&work).unwrap();

    let driver_script = work.join("mock-driver.py");
    std::fs::write(&driver_script, MOCK_DRIVER_PY).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&driver_script, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    std::fs::write(
        cfg_dir.join("providers/mock.json"),
        serde_json::to_string_pretty(&json!({
            "type": "command",
            "enabled": true,
            "command": {
                "argv": [driver_script.to_string_lossy(), "{messagesFile}"],
                "output": "jsonl"
            },
            "models": {
                "fast": { "capabilities": { "input": ["text"], "output": ["text"], "tools": true } }
            }
        }))
        .unwrap(),
    )
    .unwrap();

    // Seed a stale cache entry for `codex` so startup immediately exposes it while refreshing.
    let mut seed_cache = code_harness::probe::HarnessProbeCache::default();
    seed_cache.upsert(code_engine::harness_api::ExternalHarnessCapability {
        harness: "codex".into(),
        checked_at_unix: 1, // stale!
        installed: true,
        logged_in: true,
        models: vec![code_engine::harness_api::ExternalHarnessModelInfo {
            id: "stale-cached-model".into(),
            name: "Stale Cached".into(),
            ..Default::default()
        }],
        default_model: Some("stale-cached-model".into()),
        config_fingerprint: "old-fp".into(),
        ..Default::default()
    });
    seed_cache.save(&cache_dir).unwrap();

    std::fs::write(
        cfg_dir.join("config.json"),
        serde_json::to_string_pretty(&json!({
            "defaultModel": "mock/fast",
            "permissions": { "mode": "yolo" },
            "harnesses": {
                "enabled": true,
                "agy": { "enabled": false },
                "claude": { "enabled": false },
                "copilot": { "enabled": false },
                "grok": { "enabled": false },
                "opencode": { "enabled": false },
                "codex": { "path": fake_codex_bin(), "enabled": true },
                "slow-acp": {
                    "protocol": "acp",
                    "command": fake_acp_bin(),
                    "args": ["--flavor", "slow"],
                    "env": { "FAKE_ACP_DELAY_MS": "6000" },
                    "models": ["hint-model"]
                },
                "unauth-acp": {
                    "protocol": "acp",
                    "command": fake_acp_bin(),
                    "args": ["--flavor", "unauth"],
                    "env": { "FAKE_ACP_AUTH_ERROR": "1" }
                }
            }
        }))
        .unwrap(),
    )
    .unwrap();

    let dirs = Directories {
        config: cfg_dir,
        data: data_dir,
        cache: cache_dir.clone(),
    };
    let store = ConfigStore::load(dirs).unwrap();
    let host = HarnessHost::new();
    let session = Session::create(
        store,
        work.clone(),
        SessionOptions {
            harness_host: Some(host),
            ..Default::default()
        },
    )
    .unwrap();
    // Bound first-message wait to 250ms (far below slow-acp's 6000ms delay) so we prove
    // the first message proceeds at the cap while slow-acp is still probing, and later
    // updates dynamically when slow-acp completes.
    session.set_harness_probe_timings_for_test(Duration::from_millis(250), Duration::from_secs(12));

    // Stale cache is loaded synchronously on startup!
    let initial_models: Vec<String> = session
        .harness_models()
        .into_iter()
        .map(|(id, _, _)| id)
        .collect();
    assert!(
        initial_models
            .iter()
            .any(|m| m == "harness:slow-acp/hint-model"),
        "static hints must be available immediately: {initial_models:?}"
    );

    let mut sub = session.subscribe();
    let (reply, _, _) = run_turn_collect(&session, session.send("plain hello"), None).await;
    assert!(reply.contains("reply:plain hello"), "got: {reply}");
    assert!(
        session.harnesses_probing().iter().any(|h| h == "slow-acp"),
        "first message must NOT wait for slow-acp to finish probing; probing={:?}",
        session.harnesses_probing()
    );

    // Wait for slow-acp probe to complete in background and emit HarnessCapabilitiesUpdated.
    tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            if session.harnesses_probing().is_empty()
                && session
                    .harness_models()
                    .iter()
                    .any(|(id, _, _)| id == "harness:slow-acp/slow-fast")
            {
                break;
            }
            let ev = sub.recv().await;
            if ev.is_none() {
                break;
            }
        }
    })
    .await
    .unwrap_or_else(|_| {
        panic!(
            "timed out waiting for background probe completion; probing={:?} models={:?}",
            session.harnesses_probing(),
            session.harness_models()
        )
    });

    let statuses = session.harness_statuses();
    let codex_st = statuses.iter().find(|s| s.name == "codex").unwrap();
    assert_eq!(codex_st.installed, Some(true));
    assert_eq!(codex_st.logged_in, Some(true));
    assert!(
        codex_st.models.iter().any(|m| m.id == "gpt-6.2-sol"),
        "codex probe must replace stale cache with live model/list: {:?}",
        codex_st.models
    );

    let slow_st = statuses.iter().find(|s| s.name == "slow-acp").unwrap();
    assert_eq!(slow_st.logged_in, Some(true));
    assert!(slow_st.models.iter().any(|m| m.id == "slow-fast"));
    assert!(slow_st.models.iter().any(|m| m.id == "hint-model"));

    let unauth_st = statuses.iter().find(|s| s.name == "unauth-acp").unwrap();
    assert_eq!(unauth_st.installed, Some(true));
    assert_eq!(unauth_st.logged_in, Some(false));
    assert!(
        unauth_st
            .error
            .as_deref()
            .is_some_and(|e| e.contains("not logged in")),
        "{:?}",
        unauth_st.error
    );

    // Verify persistent cache file was updated on disk.
    let disk_cache = code_harness::probe::HarnessProbeCache::load(&cache_dir);
    assert!(disk_cache.get("codex").is_some_and(|r| r.logged_in));
    assert!(disk_cache.get("slow-acp").is_some_and(|r| r.logged_in));

    session.shutdown().await.unwrap();
}

#[tokio::test]
async fn engine_custom_acp_harness_safe_defaults_and_copilot_sixth_builtin() {
    let (_temp, work, store) = build_test_store(json!({
        "permissions": { "mode": "manual" },
        "harnesses": {
            "enabled": true,
            "copilot": {
                "path": fake_acp_bin(),
                "enabled": true
            },
            "my-custom": {
                "protocol": "acp",
                "command": fake_acp_bin(),
                "args": ["--flavor", "custom"],
                "askPermissionOption": "ask-custom-once",
                "models": ["custom-model-1"]
            }
        }
    }));
    let host = HarnessHost::new();
    let session = Session::create(
        store,
        work.clone(),
        SessionOptions {
            harness_host: Some(host),
            ..Default::default()
        },
    )
    .unwrap();
    session.set_harness_probe_timings_for_test(Duration::from_millis(50), Duration::from_secs(3));

    // 1) Custom ACP harness:
    //    - Safe default: writeTextFile is OFF (fs/write_text_file rejected!)
    //    - Every action routes through cockpit permission gate
    //    - askPermissionOption selects "ask-custom-once" instead of "other-once"
    let blocked_file = work.join("custom-write.txt");
    let custom_prompt = format!(
        "TASK:{}",
        json!({
            "agent": "my-custom",
            "title": "custom-test",
            "prompt": format!("ASK_OPT_CUSTOM FS_WRITE:{}", blocked_file.display())
        })
    );
    let (custom_out, _, custom_approvals) = run_turn_collect(
        &session,
        session.send(&custom_prompt),
        Some(ApprovalDecision::Once),
    )
    .await;
    assert!(
        !custom_approvals.is_empty(),
        "custom ACP harness must route through cockpit permission gate"
    );
    assert!(
        custom_out.contains("custom_opt=ask-custom-once;"),
        "askPermissionOption hint must be honored, got: {custom_out}"
    );
    assert!(
        custom_out.contains("fs_write_err="),
        "custom ACP harness must default writeTextFile=false, got: {custom_out}"
    );
    assert!(!blocked_file.exists());

    // 2) GitHub Copilot CLI 6th built-in:
    //    - Runs via ACP, scrubs COPILOT_ALLOW_ALL / GH_COPILOT_ALLOW_ALL
    //    - Refines misclassified `kind: "read"` shell command into `Execute` at permission gate
    //      (verified by denying in manual mode and seeing `copilot_cmd=reject-once`)
    let copilot_prompt = format!(
        "TASK:{}",
        json!({
            "agent": "copilot",
            "title": "copilot-test",
            "prompt": "COPILOT_READ_CMD"
        })
    );
    let (copilot_out, _, copilot_approvals) = run_turn_collect(
        &session,
        session.send(&copilot_prompt),
        Some(ApprovalDecision::Deny {
            feedback: "denied by test".into(),
        }),
    )
    .await;
    assert!(
        !copilot_approvals.is_empty(),
        "copilot misclassified read+command must hit permission gate"
    );
    assert!(
        copilot_out.contains("copilot_cmd=reject-once;")
            && copilot_out.contains("copilot_scrubbed=true;"),
        "expected copilot strict reject and scrubbed env, got: {copilot_out}"
    );

    session.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn external_harness_security_scope_and_not_gated_attribution_inc1() {
    let (_temp, work, store) = build_test_store(json!({
        "permissions": { "mode": "yolo" },
        "agents": { "sharedPaths": ["shared.txt"] },
        "harnesses": {
            "enabled": true,
            "copilot": { "enabled": true, "path": fake_acp_bin() },
            "agy": { "enabled": true, "path": fake_acp_bin() },
            "claude": { "enabled": false },
            "codex": { "enabled": false },
            "grok": { "enabled": false },
            "opencode": { "enabled": false }
        }
    }));
    std::fs::create_dir_all(work.join("allowed_dir")).unwrap();
    std::fs::write(work.join("note.txt"), "hello world").unwrap();
    std::fs::write(work.join("shared.txt"), "shared").unwrap();
    std::fs::write(work.join(".env"), "SECRET_KEY=demo").unwrap();

    let host = HarnessHost::new();
    let session = Session::create(
        store,
        work.clone(),
        SessionOptions {
            harness_host: Some(host),
            ..Default::default()
        },
    )
    .unwrap();
    session.set_harness_probe_timings_for_test(Duration::from_millis(50), Duration::from_secs(3));

    // 1) Read-only child (`scope: []`) in yolo mode:
    //    - writeTextFile is disabled (`advertised_write=false`)
    //    - gated mutating Execute (`touch`) is rejected
    //    - gated statically read-only Execute (`ls`) is allowed
    //    - gated MCP/Other is rejected
    //    - gated client fs/read_text_file & verified cockpit-code-mcp relay produce ZERO false NotGated
    //    - genuinely pre-approved native tool call completes cleanly with real title/kind/harness!
    let ro_prompt = format!(
        "TASK:{}",
        json!({
            "agent": "copilot",
            "title": "ro-inc1-test",
            "scope": [],
            "prompt": "SEC_INC1_RO_SCOPE"
        })
    );
    let (ro_out, ro_events, _) = run_turn_collect(&session, session.send(&ro_prompt), None).await;
    assert!(
        ro_out.contains("advertised_write=false;") && ro_out.contains("ro_flags=true;"),
        "read-only child must disable writeTextFile and pass Copilot read-only launch flags, got: {ro_out}"
    );
    assert!(
        ro_out.contains("exec_mut=reject-once;"),
        "read-only child must reject mutating Execute even in yolo mode, got: {ro_out}"
    );
    assert!(
        ro_out.contains("exec_ro=reject-once;"),
        "read-only child must reject even `git diff` Execute fail-closed, got: {ro_out}"
    );
    assert!(
        ro_out.contains("edit_shared=reject-once;"),
        "read-only child must reject Edit on sharedPaths too, got: {ro_out}"
    );
    assert!(
        ro_out.contains("mcp=reject-once"),
        "read-only child must reject opaque MCP/Other under scope:[], got: {ro_out}"
    );

    let not_gated_events: Vec<(String, String, Option<String>)> = ro_events
        .iter()
        .filter_map(|e| match e {
            EngineEvent::AgentEvent { event, .. } => match event.as_ref() {
                EngineEvent::HarnessNotGated {
                    title,
                    action_kind,
                    harness,
                    ..
                } => Some((title.clone(), action_kind.clone(), harness.clone())),
                _ => None,
            },
            EngineEvent::HarnessNotGated {
                title,
                action_kind,
                harness,
                ..
            } => Some((title.clone(), action_kind.clone(), harness.clone())),
            _ => None,
        })
        .collect();
    assert_eq!(
        not_gated_events.len(),
        1,
        "expected exactly 1 HarnessNotGated (zero false positives for ClientFsHandler & verified relay), got: {not_gated_events:?}"
    );
    assert_eq!(not_gated_events[0].0, "View .env");
    assert_eq!(not_gated_events[0].1, "read");
    assert_eq!(not_gated_events[0].2.as_deref(), Some("copilot"));

    // 2) Narrowed-scope child (`scope: ["allowed_dir"]`) in yolo mode:
    let before_narrow_ids: std::collections::HashSet<String> =
        session.agents().into_iter().map(|a| a.agent_id).collect();
    let narrow_prompt = format!(
        "TASK:{}",
        json!({
            "agent": "copilot",
            "title": "narrow-inc1-test",
            "scope": ["allowed_dir"],
            "prompt": "SEC_INC1_NARROW_SCOPE"
        })
    );
    let (narrow_out, _, _) = run_turn_collect(&session, session.send(&narrow_prompt), None).await;
    assert!(
        narrow_out.contains("advertised_write=true;") && narrow_out.contains("ro_flags=false;"),
        "writable narrowed child keeps writeTextFile enabled and omits read-only deny flags, got: {narrow_out}"
    );
    assert!(
        narrow_out.contains("exec_out=reject-once;"),
        "narrowed child must reject Execute outside write scope, got: {narrow_out}"
    );
    assert!(
        narrow_out.contains("exec_in=reject-once;"),
        "narrowed child must reject unsandboxed Execute even with cwd inside allowed_dir, got: {narrow_out}"
    );
    assert!(
        narrow_out.contains("edit_in=allow-once;"),
        "narrowed child must allow explicit Edit inside write scope in yolo mode, got: {narrow_out}"
    );
    assert!(
        narrow_out.contains("edit_out=reject-once;"),
        "narrowed child must reject explicit Edit outside write scope, got: {narrow_out}"
    );
    assert!(
        narrow_out.contains("other_out=reject-once"),
        "narrowed child must reject opaque Other/MCP without proven in-scope paths, got: {narrow_out}"
    );

    // 3) Unsupported read-only harness (`agy` with `scope: []`) fails closed at launch.
    let agy_ro_prompt = format!(
        "TASK:{}",
        json!({
            "agent": "agy",
            "title": "agy-ro-fail-closed",
            "scope": [],
            "prompt": "SEC_INC1_RO_SCOPE"
        })
    );
    let (agy_ro_out, _, _) = run_turn_collect(&session, session.send(&agy_ro_prompt), None).await;
    assert!(
        agy_ro_out.contains("does not support verified launch-time read-only isolation"),
        "unsupported read-only harness must fail closed, got: {agy_ro_out}"
    );

    // 4) Continuing the explicitly captured writable child with `scope: []`
    //    refuses the read-only transition rather than reusing a live writable handle.
    let writable_child_id = session
        .agents()
        .into_iter()
        .find(|a| !before_narrow_ids.contains(&a.agent_id) && a.agent == "copilot")
        .map(|a| a.agent_id)
        .expect("explicitly launched writable child agent id");
    let cont_ro_prompt = format!(
        "TASK:{}",
        json!({
            "continue": writable_child_id,
            "scope": [],
            "prompt": "SEC_INC1_RO_SCOPE"
        })
    );
    let (cont_ro_out, _, _) = run_turn_collect(&session, session.send(&cont_ro_prompt), None).await;
    assert!(
        cont_ro_out.contains("cannot change between read-only and writable scope"),
        "continuing writable child with scope:[] must refuse live transition, got: {cont_ro_out}"
    );

    session.shutdown().await.unwrap();
}
