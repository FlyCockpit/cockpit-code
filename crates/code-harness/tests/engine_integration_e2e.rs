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
    std::fs::write(
        &provider_py,
        r#"#!/usr/bin/env python3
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
"#,
    )
    .unwrap();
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
            base.insert(k.clone(), v.clone());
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
    let deadline = tokio::time::sleep(Duration::from_secs(15));
    tokio::pin!(deadline);

    while !job_done {
        tokio::select! {
            _ = &mut deadline => panic!("timed out waiting for steered codex background task"),
            ev = sub.recv() => {
                let Some(ev) = ev else { break };
                match ev {
                    EngineEvent::AgentStarted { agent, .. } if agent.agent == "codex" => {
                        child_id = Some(agent.agent_id.clone());
                    }
                    EngineEvent::AgentEvent { agent_id, event, .. }
                        if !steer_sent
                            && Some(agent_id.as_str()) == child_id.as_deref() =>
                    {
                        if let EngineEvent::Text { delta } = event.as_ref()
                            && delta.contains("waiting;")
                        {
                            steer_sent = true;
                            session
                                .queue_message(&agent_id, "pivot-now", QueueClass::Steer)
                                .unwrap();
                        }
                    }
                    EngineEvent::AgentFinished { agent_id, report, .. }
                        if Some(agent_id.as_str()) == child_id.as_deref() =>
                    {
                        steered_output = report;
                        job_done = true;
                    }
                    _ => {}
                }
            }
        }
    }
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
        text.contains("relay_tools=agents,script,terminal,user_script;"),
        "interactive frontend must expose all 4 relay tools, got: {text}"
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
        acp_text.contains("relay_tools=agents,script;"),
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
        disabled_text.contains("disabled"),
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
    let mut rx = session.send(&wait_prompt);
    let mut child_id = None;
    let deadline = tokio::time::sleep(Duration::from_secs(10));
    tokio::pin!(deadline);
    loop {
        tokio::select! {
            _ = &mut deadline => panic!("timed out waiting for background harness start"),
            ev = rx.recv() => {
                let Some(ev) = ev else { break };
                if let EngineEvent::AgentStarted { agent, .. } = ev
                    && agent.agent == "claude"
                {
                    child_id = Some(agent.agent_id);
                    break;
                }
            }
        }
    }
    let cid = child_id.expect("expected child agent id");
    tokio::time::sleep(Duration::from_millis(150)).await;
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
    let deadline = tokio::time::sleep(Duration::from_secs(10));
    tokio::pin!(deadline);
    loop {
        tokio::select! {
            _ = &mut deadline => panic!("timed out waiting for sibling-1"),
            ev = rx1.recv() => {
                let Some(ev) = ev else { break };
                match ev {
                    EngineEvent::AgentStarted { agent, .. } if agent.agent == "claude" => {
                        child1_id = Some(agent.agent_id);
                    }
                    EngineEvent::TurnEnd { .. } => break,
                    _ => {}
                }
            }
        }
    }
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
    let deadline2 = tokio::time::sleep(Duration::from_secs(10));
    tokio::pin!(deadline2);
    loop {
        tokio::select! {
            _ = &mut deadline2 => panic!("timed out waiting for sibling-2"),
            ev = rx2.recv() => {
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
        }
    }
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

    let wait_done = tokio::time::sleep(Duration::from_secs(15));
    tokio::pin!(wait_done);
    let (finished_status, report) = loop {
        tokio::select! {
            _ = &mut wait_done => panic!("timed out waiting for sibling-1 interrupt replacement"),
            ev = sub.recv() => {
                if let Some(EngineEvent::AgentFinished { agent_id, status, report, .. }) = ev
                    && agent_id == cid1
                {
                    break (status, report);
                }
            }
        }
    };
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
