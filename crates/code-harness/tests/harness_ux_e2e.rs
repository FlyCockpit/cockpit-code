//! End-to-end UX regression tests for external harnesses (ACP & Codex):
//! - Increment 2 (Symptom 1): KMP streaming assembly, thinking/text/tool transition
//!   flushing, lossless direct event delivery without 128-slot channel drops,
//!   `ReplyEnd` ordering after all deltas, and paragraph separation across tool calls.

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

fn setup_store(tmp: &tempfile::TempDir, config_json: serde_json::Value) -> (ConfigStore, PathBuf) {
    let cfg_dir = tmp.path().join("config");
    let data_dir = tmp.path().join("data");
    let cache_dir = tmp.path().join("cache");
    let work = tmp.path().join("work");
    std::fs::create_dir_all(cfg_dir.join("providers")).unwrap();
    std::fs::create_dir_all(cfg_dir.join("mcps")).unwrap();
    std::fs::create_dir_all(&data_dir).unwrap();
    std::fs::create_dir_all(&cache_dir).unwrap();
    std::fs::create_dir_all(&work).unwrap();
    std::fs::write(
        cfg_dir.join("config.json"),
        serde_json::to_string_pretty(&config_json).unwrap(),
    )
    .unwrap();
    let dirs = Directories {
        config: cfg_dir,
        data: data_dir,
        cache: cache_dir,
    };
    (ConfigStore::load(dirs).unwrap(), work)
}

async fn run_turn_collect(
    session: &Session,
    mut rx: mpsc::UnboundedReceiver<EngineEvent>,
    auto_decision: Option<ApprovalDecision>,
) -> Vec<EngineEvent> {
    let mut events = Vec::new();
    let deadline = tokio::time::sleep(Duration::from_secs(20));
    tokio::pin!(deadline);

    loop {
        tokio::select! {
            _ = &mut deadline => panic!("timed out waiting for turn to end; events={}", events.len()),
            ev = rx.recv() => {
                let Some(ev) = ev else { break };
                if let EngineEvent::ApprovalRequest { request } = &ev
                    && let Some(dec) = auto_decision.clone()
                {
                    let _ = session.respond_approval(&request.id, dec);
                }
                let done = matches!(ev, EngineEvent::TurnEnd { .. });
                events.push(ev);
                if done {
                    break;
                }
            }
        }
    }
    events
}

fn root_assistant_texts(session: &Session) -> Vec<String> {
    let snap = session.snapshot().unwrap();
    let mut out = Vec::new();
    if let Some(ctxs) = snap.contexts.get("root") {
        for envs in ctxs.values() {
            for env in envs {
                if let HistoryEvent::Assistant { text, .. } = &env.event {
                    out.push(text.clone());
                }
            }
        }
    }
    out
}

#[tokio::test]
async fn acp_root_streaming_preserves_markdown_thinking_paragraphs_and_bursts_inc2() {
    let tmp = tempfile::tempdir().unwrap();
    let (store, work) = setup_store(
        &tmp,
        json!({
            "permissions": { "mode": "yolo" },
            "harnesses": {
                "enabled": true,
                "agy": { "enabled": false },
                "claude": { "enabled": false },
                "codex": { "enabled": false },
                "grok": { "enabled": false },
                "opencode": { "enabled": false },
                "copilot": {
                    "enabled": true,
                    "path": fake_acp_bin(),
                    "args": ["--flavor", "copilot"]
                }
            }
        }),
    );

    let session = Session::create(
        store,
        work,
        SessionOptions {
            model: Some("harness:copilot/copilot-fast".into()),
            harness_host: Some(HarnessHost::new()),
            ..Default::default()
        },
    )
    .unwrap();

    // Turn 1: thinking + inline-backtick markdown prose ending in backticks.
    let events1 = run_turn_collect(
        &session,
        session.send("INC2_TURN1"),
        Some(ApprovalDecision::Once),
    )
    .await;

    let reply_end_idx = events1
        .iter()
        .position(|e| matches!(e, EngineEvent::ReplyEnd))
        .expect("Turn 1 must emit ReplyEnd");
    let turn_end_idx = events1
        .iter()
        .position(|e| matches!(e, EngineEvent::TurnEnd { .. }))
        .expect("Turn 1 must emit TurnEnd");
    assert!(
        reply_end_idx < turn_end_idx,
        "ReplyEnd ({reply_end_idx}) must precede TurnEnd ({turn_end_idx})"
    );

    let mut reasoning_indices = Vec::new();
    let mut text_indices = Vec::new();
    let mut live_reasoning = String::new();
    let mut live_text = String::new();
    for (idx, ev) in events1.iter().enumerate() {
        match ev {
            EngineEvent::Reasoning { delta } => {
                reasoning_indices.push(idx);
                live_reasoning.push_str(delta);
            }
            EngineEvent::Text { delta } => {
                text_indices.push(idx);
                live_text.push_str(delta);
            }
            _ => {}
        }
    }
    assert!(!reasoning_indices.is_empty());
    assert!(!text_indices.is_empty());
    assert!(
        *reasoning_indices.last().unwrap() < text_indices[0],
        "all thinking deltas must arrive BEFORE the first text delta (no tail bleed)"
    );
    assert!(
        *text_indices.last().unwrap() < reply_end_idx,
        "all text deltas must arrive BEFORE ReplyEnd (no trailing 42-byte split after ReplyEnd)"
    );
    assert_eq!(
        live_reasoning,
        "I've confirmed my model is gemini-4-neon. My harness is set to copilot/gemini-4-neon. I am ready to proceed."
    );
    assert_eq!(
        live_text,
        "Hi! I'm powered by **gemini-4-neon** (model ID: `gemini-4-neon`), running in the **GitHub Copilot CLI** harness (`harness:copilot/gemini-4-neon`, hosted via `cockpit-code`)."
    );

    // Turn 2: thinking + pre-tool prose + tool_call + tool_call_update + post-tool prose.
    let events2 = run_turn_collect(
        &session,
        session.send("INC2_TURN2"),
        Some(ApprovalDecision::Once),
    )
    .await;

    let reply_end_2 = events2
        .iter()
        .position(|e| matches!(e, EngineEvent::ReplyEnd))
        .expect("Turn 2 must emit ReplyEnd");
    let tool_start_2 = events2
        .iter()
        .position(|e| matches!(e, EngineEvent::ToolStart { .. }))
        .expect("Turn 2 must emit ToolStart");
    let tool_end_2 = events2
        .iter()
        .position(|e| matches!(e, EngineEvent::ToolEnd { .. }))
        .expect("Turn 2 must emit ToolEnd");
    let first_reasoning_2 = events2
        .iter()
        .position(|e| matches!(e, EngineEvent::Reasoning { .. }))
        .unwrap();
    let pre_tool_text_2 = events2
        .iter()
        .position(
            |e| matches!(e, EngineEvent::Text { delta } if delta.contains("inspect the repo")),
        )
        .unwrap();
    let post_tool_text_2 = events2
        .iter()
        .position(
            |e| matches!(e, EngineEvent::Text { delta } if delta.contains("Found `Cargo.toml`")),
        )
        .unwrap();
    assert!(first_reasoning_2 < pre_tool_text_2);
    assert!(pre_tool_text_2 < tool_start_2);
    assert!(tool_start_2 < tool_end_2);
    assert!(tool_end_2 < post_tool_text_2);
    assert!(post_tool_text_2 < reply_end_2);

    // Persisted Assistant.text must have a `\n\n` paragraph break across the tool call.
    let assistant_texts = root_assistant_texts(&session);
    assert!(
        assistant_texts
            .iter()
            .any(|t| t == "Let me inspect the repo.\n\nFound `Cargo.toml` cleanly."),
        "expected paragraph break across tool boundary, got: {assistant_texts:?}"
    );

    // Turn 3: 300-delta burst (well above old 128-slot channel capacity) loses zero deltas.
    let events3 = run_turn_collect(
        &session,
        session.send("INC2_BURST"),
        Some(ApprovalDecision::Once),
    )
    .await;
    let reply_end_3 = events3
        .iter()
        .position(|e| matches!(e, EngineEvent::ReplyEnd))
        .expect("Turn 3 must emit ReplyEnd");
    let mut burst_live = String::new();
    for (idx, ev) in events3.iter().enumerate() {
        if let EngineEvent::Text { delta } = ev {
            assert!(idx < reply_end_3, "delta at {idx} arrived after ReplyEnd");
            burst_live.push_str(delta);
        }
    }
    let expected_burst: String = (0..300).map(|i| format!("[{i}]")).collect();
    assert_eq!(burst_live, expected_burst);

    session.shutdown().await.unwrap();
}

#[tokio::test]
async fn codex_root_streaming_preserves_order_paragraphs_and_bursts_inc2() {
    let tmp = tempfile::tempdir().unwrap();
    let (store, work) = setup_store(
        &tmp,
        json!({
            "permissions": { "mode": "yolo" },
            "harnesses": {
                "enabled": true,
                "agy": { "enabled": false },
                "claude": { "enabled": false },
                "copilot": { "enabled": false },
                "grok": { "enabled": false },
                "opencode": { "enabled": false },
                "codex": {
                    "enabled": true,
                    "path": fake_codex_bin()
                }
            }
        }),
    );

    let session = Session::create(
        store,
        work,
        SessionOptions {
            model: Some("harness:codex/gpt-6.2-sol".into()),
            harness_host: Some(HarnessHost::new()),
            ..Default::default()
        },
    )
    .unwrap();

    let events = run_turn_collect(
        &session,
        session.send("INC2_CODEX_STREAMING"),
        Some(ApprovalDecision::Once),
    )
    .await;

    let reply_end_idx = events
        .iter()
        .position(|e| matches!(e, EngineEvent::ReplyEnd))
        .expect("Codex turn must emit ReplyEnd");
    let turn_end_idx = events
        .iter()
        .position(|e| matches!(e, EngineEvent::TurnEnd { .. }))
        .expect("Codex turn must emit TurnEnd");
    assert!(reply_end_idx < turn_end_idx);

    let tool_start_idx = events
        .iter()
        .position(|e| matches!(e, EngineEvent::ToolStart { .. }))
        .expect("Codex turn must emit ToolStart");
    let tool_end_idx = events
        .iter()
        .position(|e| matches!(e, EngineEvent::ToolEnd { .. }))
        .expect("Codex turn must emit ToolEnd");
    let reasoning_idx = events
        .iter()
        .position(|e| matches!(e, EngineEvent::Reasoning { .. }))
        .expect("Codex turn must emit Reasoning");
    let pre_tool_idx = events
        .iter()
        .position(|e| matches!(e, EngineEvent::Text { delta } if delta.contains("Inspecting")))
        .unwrap();
    let post_tool_idx = events
        .iter()
        .position(|e| matches!(e, EngineEvent::Text { delta } if delta.contains("Done!")))
        .unwrap();
    assert!(reasoning_idx < pre_tool_idx);
    assert!(pre_tool_idx < tool_start_idx);
    assert!(tool_start_idx < tool_end_idx);
    assert!(tool_end_idx < post_tool_idx);

    let mut live_text = String::new();
    for (idx, ev) in events.iter().enumerate() {
        if let EngineEvent::Text { delta } = ev {
            assert!(
                idx < reply_end_idx,
                "Codex text delta at {idx} arrived after ReplyEnd ({reply_end_idx})"
            );
            live_text.push_str(delta);
        }
    }
    let tail_burst: String = (1..300).map(|i| format!("[{i}]")).collect();
    assert_eq!(
        live_text,
        format!("Inspecting `Cargo.toml` now.Done! `[0]`{tail_burst}")
    );

    // Persisted Assistant.text must separate pre-tool and post-tool prose with `\n\n`.
    let assistant_texts = root_assistant_texts(&session);
    assert_eq!(
        assistant_texts.last().map(String::as_str),
        Some(format!("Inspecting `Cargo.toml` now.\n\nDone! `[0]`{tail_burst}").as_str())
    );

    session.shutdown().await.unwrap();
}

#[tokio::test]
async fn acp_queued_steer_drains_deferred_not_gated_before_subturn_completion_inc2() {
    use async_trait::async_trait;
    use code_config::{HarnessKind, PermissionMode};
    use code_harness::{
        HarnessLauncher,
        client_fs::{FsGate, FsOperation},
        permission::{GateDecision, HarnessActionRequest, HarnessGate, SafetyVerdict},
        spec::{HarnessTransport, LaunchPlan},
        types::{HarnessEvent, HarnessEventSink, HarnessLaunchRequest, Result, SteerOutcome},
    };
    use std::path::Path;
    use std::sync::{Arc, Mutex};
    use tokio_util::sync::CancellationToken;

    struct AllowGate;
    #[async_trait]
    impl HarnessGate for AllowGate {
        fn mode(&self) -> PermissionMode {
            PermissionMode::Yolo
        }
        async fn review_action(
            &self,
            _: &HarnessActionRequest,
            _: &CancellationToken,
        ) -> SafetyVerdict {
            SafetyVerdict::Safe
        }
        async fn ask_user(
            &self,
            _: &HarnessActionRequest,
            _: Option<&str>,
            _: &CancellationToken,
        ) -> GateDecision {
            GateDecision::AllowOnce
        }
    }
    struct AllowFs;
    #[async_trait]
    impl FsGate for AllowFs {
        async fn authorize_fs(
            &self,
            _: FsOperation,
            _: &Path,
            _: Option<&[u8]>,
            _: Option<&str>,
            _: &CancellationToken,
        ) -> Result<()> {
            Ok(())
        }
    }

    let dir = tempfile::tempdir().unwrap();
    let plan = LaunchPlan::new(
        HarnessKind::Grok,
        HarnessTransport::Acp,
        fake_acp_bin(),
        Vec::new(),
    )
    .with_env("FAKE_ACP_FLAVOR", "grok");

    let recorded: Arc<Mutex<Vec<HarnessEvent>>> = Arc::new(Mutex::new(Vec::new()));
    let ready_notify = Arc::new(tokio::sync::Notify::new());
    let rec_cb = Arc::clone(&recorded);
    let notify_cb = Arc::clone(&ready_notify);
    let sink = HarnessEventSink::direct(move |ev| {
        if let HarnessEvent::TextDelta { ref text } = ev
            && text.contains("subturn1_ready;")
        {
            notify_cb.notify_one();
        }
        rec_cb.lock().unwrap().push(ev);
    });

    let session = Arc::new(
        HarnessLauncher::launch_with_plan(
            &plan,
            &HarnessLaunchRequest::new(HarnessKind::Grok, dir.path().to_path_buf()),
            None,
            Arc::new(AllowGate),
            Arc::new(AllowFs),
            sink,
        )
        .await
        .unwrap(),
    );

    let s1 = Arc::clone(&session);
    let cancel = CancellationToken::new();
    let turn = tokio::spawn(async move { s1.prompt("INC2_QUEUED_STEER_DEFERRED", &cancel).await });

    tokio::time::timeout(Duration::from_secs(10), ready_notify.notified())
        .await
        .expect("subturn 1 readiness delta");
    assert_eq!(
        session.steer("followup_steer").await.unwrap(),
        SteerOutcome::QueuedForEndOfTurn
    );

    let outcome = turn.await.unwrap().unwrap();
    assert!(
        outcome.text().contains("subturn1_ready;")
            && outcome.text().contains("echo:followup_steer"),
        "expected both subturns in combined text: {:?}",
        outcome.text()
    );
    assert_eq!(
        outcome.not_gated().len(),
        1,
        "deferred not_gated from subturn 1 must be preserved in combined TurnOutcome"
    );
    assert_eq!(outcome.not_gated()[0].tool_call_id(), "tc-deferred-steer-1");

    {
        let evs = recorded.lock().unwrap();
        let ng_idx = evs
            .iter()
            .position(|e| {
                matches!(e, HarnessEvent::NotGated(ng) if ng.tool_call_id() == "tc-deferred-steer-1")
            })
            .expect("deferred NotGated event must be emitted");
        let first_completed = evs
            .iter()
            .position(|e| matches!(e, HarnessEvent::TurnCompleted { .. }))
            .expect("subturn 1 TurnCompleted must be emitted");
        let subturn2_text = evs
            .iter()
            .position(|e| {
                matches!(e, HarnessEvent::TextDelta { text } if text.contains("echo:followup_steer"))
            })
            .expect("subturn 2 text must be emitted");
        assert!(
            ng_idx < first_completed && first_completed < subturn2_text,
            "deferred NotGated ({ng_idx}) must precede subturn 1 TurnCompleted ({first_completed}) and subturn 2 text ({subturn2_text})"
        );
    }

    Arc::try_unwrap(session).ok().unwrap().shutdown().await;
}

const MOCK_TOOL_DRIVER_PY: &str = r#"#!/usr/bin/env python3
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
elif text.startswith("AGENTS:"):
    args = json.loads(text[7:].splitlines()[0])
    print(json.dumps({
        "type": "tool_call",
        "id": f"call-agents-{uuid.uuid4().hex[:8]}",
        "name": "agents",
        "arguments": args
    }))
    print(json.dumps({"type": "done", "stopReason": "tool_use"}))
else:
    print(json.dumps({"type": "text", "delta": f"reply:{text}"}))
    print(json.dumps({"type": "done", "stopReason": "end_turn"}))
"#;

fn setup_mock_store(
    tmp: &tempfile::TempDir,
    config_json: serde_json::Value,
) -> (ConfigStore, PathBuf) {
    use std::os::unix::fs::PermissionsExt;
    let cfg_dir = tmp.path().join("config");
    let data_dir = tmp.path().join("data");
    let cache_dir = tmp.path().join("cache");
    let work = tmp.path().join("work");
    std::fs::create_dir_all(cfg_dir.join("providers")).unwrap();
    std::fs::create_dir_all(cfg_dir.join("mcps")).unwrap();
    std::fs::create_dir_all(&data_dir).unwrap();
    std::fs::create_dir_all(&cache_dir).unwrap();
    std::fs::create_dir_all(&work).unwrap();

    let driver = tmp.path().join("mock_tool_driver.py");
    std::fs::write(&driver, MOCK_TOOL_DRIVER_PY).unwrap();
    let mut perms = std::fs::metadata(&driver).unwrap().permissions();
    perms.set_mode(0o755);
    std::fs::set_permissions(&driver, perms).unwrap();

    std::fs::write(
        cfg_dir.join("providers/p.json"),
        json!({
            "type": "command",
            "command": {
                "argv": ["python3", driver.to_string_lossy(), "{messagesFile}"],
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

    std::fs::write(
        cfg_dir.join("config.json"),
        serde_json::to_string_pretty(&config_json).unwrap(),
    )
    .unwrap();
    let dirs = Directories {
        config: cfg_dir,
        data: data_dir,
        cache: cache_dir,
    };
    (ConfigStore::load(dirs).unwrap(), work)
}

#[tokio::test]
async fn acp_root_denial_recovery_and_journal_history_inc3() {
    let tmp = tempfile::tempdir().unwrap();
    let (store, work) = setup_store(
        &tmp,
        json!({
            "permissions": { "mode": "manual" },
            "harnesses": {
                "enabled": true,
                "agy": { "enabled": false },
                "claude": { "enabled": false },
                "codex": { "enabled": false },
                "grok": { "enabled": false },
                "opencode": { "enabled": false },
                "copilot": {
                    "enabled": true,
                    "path": fake_acp_bin(),
                    "args": ["--flavor", "copilot"],
                    "models": ["fake-copilot"]
                }
            }
        }),
    );

    let host = HarnessHost::new();
    let session = Session::create(
        store,
        work,
        SessionOptions {
            model: Some("harness:copilot/fake-copilot".into()),
            harness_host: Some(host),
            ..Default::default()
        },
    )
    .unwrap();
    session.set_harness_probe_timings_for_test(Duration::from_millis(50), Duration::from_secs(3));

    let rx = session.send("INC3_DENIAL_RECOVERY_SUCCEEDS");
    let _events = run_turn_collect(
        &session,
        rx,
        Some(ApprovalDecision::Deny {
            feedback: "user denied touch blocked.txt".into(),
        }),
    )
    .await;

    let assistant_texts = root_assistant_texts(&session);
    let final_text = assistant_texts.last().map(String::as_str).unwrap_or("");
    assert!(
        final_text.contains("RECOVERED_AFTER_DENIAL:")
            && final_text.contains("opt=reject-once-inferred;")
            && final_text.contains("recovery_count=1"),
        "root turn must recover cleanly on same session with inferred reject_once (never reject_always), got: {final_text:?}"
    );
    assert!(
        final_text.contains("user denied touch blocked.txt"),
        "ACP _meta.reason must carry the denial feedback to the harness, got: {final_text:?}"
    );

    let snap = session.snapshot().unwrap();
    let root_events: Vec<&HistoryEvent> = snap
        .contexts
        .get("root")
        .into_iter()
        .flat_map(|ctxs| ctxs.values())
        .flat_map(|envs| envs.iter().map(|e| &e.event))
        .collect();
    assert!(
        root_events.iter().any(|e| matches!(
            e,
            HistoryEvent::HarnessPermission {
                tool_call_id,
                decision,
                reason: Some(r),
                ..
            } if tool_call_id == "tc-inc3-deny-1"
                && decision == "reject"
                && r.contains("user denied touch blocked.txt")
        )),
        "root journal must persist HarnessPermission rejection"
    );
    assert!(
        root_events.iter().any(|e| matches!(
            e,
            HistoryEvent::HarnessToolCall {
                tool_call_id,
                title,
                action_kind,
                status,
                ..
            } if tool_call_id == "tc-inc3-read-1"
                && title == "Inspect README.md"
                && action_kind == "read"
                && status == "completed"
        )),
        "root journal must persist HarnessToolCall"
    );

    session.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn acp_child_denial_recovery_and_agents_show_history_inc3() {
    let tmp = tempfile::tempdir().unwrap();
    let (store, work) = setup_mock_store(
        &tmp,
        json!({
            "defaultModel": "p/m",
            "skills": { "suggest": false },
            "permissions": { "mode": "yolo" },
            "harnesses": {
                "enabled": true,
                "agy": { "enabled": false },
                "claude": { "enabled": false },
                "codex": { "enabled": false },
                "grok": { "enabled": false },
                "opencode": { "enabled": false },
                "copilot": {
                    "enabled": true,
                    "path": fake_acp_bin(),
                    "args": ["--flavor", "copilot"],
                    "models": ["fake-copilot"]
                }
            }
        }),
    );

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
    session.set_harness_probe_timings_for_test(Duration::from_millis(50), Duration::from_secs(3));

    let prompt = format!(
        "TASK:{}",
        json!({
            "agent": "copilot",
            "title": "ro-inc3-recover",
            "scope": [],
            "prompt": "INC3_DENIAL_RECOVERY_SUCCEEDS"
        })
    );
    let _events = run_turn_collect(&session, session.send(&prompt), None).await;
    let task_reply = root_assistant_texts(&session)
        .last()
        .cloned()
        .unwrap_or_default();
    assert!(
        task_reply.contains("RECOVERED_AFTER_DENIAL:")
            && task_reply.contains("opt=reject-once-inferred;")
            && task_reply.contains("read-only scope"),
        "child must recover cleanly with scope denial reason in _meta.reason, got: {task_reply}"
    );

    let child = session
        .agents()
        .into_iter()
        .find(|a| a.agent_id != "root")
        .expect("child agent must exist");
    assert_eq!(
        child.status, "done",
        "recovered child must be 'done' (never 'killed')"
    );

    let show_prompt = format!(
        "AGENTS:{}",
        json!({
            "action": "show",
            "id": child.agent_id
        })
    );
    let _show_events = run_turn_collect(&session, session.send(&show_prompt), None).await;
    let show_text = root_assistant_texts(&session)
        .last()
        .cloned()
        .unwrap_or_default();
    let show_json_line = show_text.lines().next().unwrap_or(&show_text);
    let show_val: serde_json::Value = serde_json::from_str(show_json_line)
        .unwrap_or_else(|e| panic!("agents show returned non-JSON ({e}): {show_text}"));
    assert_eq!(show_val["lastTool"], "harness.read");
    let recent_calls = show_val["recentCalls"].as_array().unwrap();
    assert!(
        recent_calls
            .iter()
            .any(|c| c["id"] == "tc-inc3-read-1" && c["name"] == "harness.read"),
        "agents::show recentCalls must include HarnessToolCall: {show_val}"
    );
    let recent_perms = show_val["recentPermissions"].as_array().unwrap();
    assert!(
        recent_perms
            .iter()
            .any(|p| p["toolCallId"] == "tc-inc3-deny-1" && p["decision"] == "reject"),
        "agents::show recentPermissions must include HarnessPermission rejection: {show_val}"
    );

    session.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn acp_child_denial_recovery_exhausted_fails_not_killed_inc3() {
    let tmp = tempfile::tempdir().unwrap();
    let (store, work) = setup_mock_store(
        &tmp,
        json!({
            "defaultModel": "p/m",
            "skills": { "suggest": false },
            "permissions": { "mode": "yolo" },
            "harnesses": {
                "enabled": true,
                "agy": { "enabled": false },
                "claude": { "enabled": false },
                "codex": { "enabled": false },
                "grok": { "enabled": false },
                "opencode": { "enabled": false },
                "copilot": {
                    "enabled": true,
                    "path": fake_acp_bin(),
                    "args": ["--flavor", "copilot"],
                    "models": ["fake-copilot"]
                }
            }
        }),
    );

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
    session.set_harness_probe_timings_for_test(Duration::from_millis(50), Duration::from_secs(3));

    let prompt = format!(
        "TASK:{}",
        json!({
            "agent": "copilot",
            "title": "ro-inc3-exhaust",
            "scope": [],
            "prompt": "INC3_DENIAL_RECOVERY_EXHAUSTED"
        })
    );
    let _events = run_turn_collect(&session, session.send(&prompt), None).await;
    let task_reply = root_assistant_texts(&session)
        .last()
        .cloned()
        .unwrap_or_default();
    assert!(
        task_reply.contains("permission denial"),
        "parent must receive denial failure explanation, got: {task_reply}"
    );

    let child = session
        .agents()
        .into_iter()
        .find(|a| a.agent_id != "root")
        .expect("child agent must exist");
    assert_eq!(
        child.status, "failed",
        "child that repeatedly aborts after denial without cockpit-code cancellation must be 'failed', NEVER 'killed'"
    );

    let snap = session.snapshot().unwrap();
    let child_events: Vec<&HistoryEvent> = snap
        .contexts
        .get(&child.agent_id)
        .into_iter()
        .flat_map(|ctxs| ctxs.values())
        .flat_map(|envs| envs.iter().map(|e| &e.event))
        .collect();
    let reject_count = child_events
        .iter()
        .filter(|e| matches!(e, HistoryEvent::HarnessPermission { decision, .. } if decision == "reject"))
        .count();
    assert_eq!(
        reject_count, 3,
        "expected 1 initial denial + 2 bounded recovery denials (max 2 recovery attempts), got {reject_count}"
    );
    assert!(
        child_events
            .iter()
            .any(|e| matches!(e, HistoryEvent::TurnError { error } if error.message.contains("permission denial"))),
        "child journal must record TurnError explaining denial abort"
    );

    session.shutdown().await.unwrap();
}

#[tokio::test]
async fn acp_and_codex_stateful_tool_metadata_and_outputs_inc4() {
    let tmp = tempfile::tempdir().unwrap();
    let (store, work) = setup_store(
        &tmp,
        json!({
            "permissions": { "mode": "yolo" },
            "harnesses": {
                "enabled": true,
                "agy": { "enabled": false },
                "claude": { "enabled": false },
                "grok": { "enabled": false },
                "opencode": { "enabled": false },
                "copilot": {
                    "enabled": true,
                    "path": fake_acp_bin(),
                    "args": ["--flavor", "copilot"]
                },
                "codex": {
                    "enabled": true,
                    "path": fake_codex_bin(),
                    "args": []
                }
            }
        }),
    );

    // 1) ACP root: stateful merge across stateless updates + terminal-only tool call.
    let acp_session = Session::create(
        store.clone(),
        work.clone(),
        SessionOptions {
            model: Some("harness:copilot/copilot-fast".into()),
            harness_host: Some(HarnessHost::new()),
            ..Default::default()
        },
    )
    .unwrap();
    let acp_events = run_turn_collect(
        &acp_session,
        acp_session.send("INC4_TOOL_META"),
        Some(ApprovalDecision::Once),
    )
    .await;

    let end1 = acp_events
        .iter()
        .find_map(|e| match e {
            EngineEvent::ToolEnd {
                id,
                name,
                output,
                is_error,
                ..
            } if id == "tc-inc4-1" => Some((name.clone(), output.clone(), *is_error)),
            _ => None,
        })
        .expect("tc-inc4-1 must emit ToolEnd");
    assert_eq!(end1.0, "harness.read");
    assert!(
        end1.1.contains("[workspace]") && !end1.1.contains("tool call (completed)"),
        "ACP ToolEnd must carry real content output, got: {:?}",
        end1.1
    );
    assert!(!end1.2);

    // Terminal-only tool_call_update must emit BOTH ToolStart and ToolEnd.
    let term_start = acp_events.iter().find_map(|e| match e {
        EngineEvent::ToolStart { call } if call.id == "tc-inc4-terminal" => Some(call.clone()),
        _ => None,
    });
    assert!(
        term_start
            .as_ref()
            .is_some_and(|c| c.name == "harness.search"
                && c.arguments["rawInput"]["pattern"] == "code-harness"),
        "terminal-only ACP call must synthesize ToolStart with enriched args: {term_start:?}"
    );
    let term_end = acp_events.iter().find_map(|e| match e {
        EngineEvent::ToolEnd { id, output, .. } if id == "tc-inc4-terminal" => Some(output.clone()),
        _ => None,
    });
    assert_eq!(
        term_end.as_deref(),
        Some("crates/code-harness/Cargo.toml:2")
    );

    // Persisted journal must retain merged title/kind/rawInput/locations/metaToolName/output.
    let snap = acp_session.snapshot().unwrap();
    let root_events: Vec<&HistoryEvent> = snap
        .contexts
        .get("root")
        .into_iter()
        .flat_map(|ctxs| ctxs.values())
        .flat_map(|envs| envs.iter().map(|e| &e.event))
        .collect();
    assert!(
        root_events.iter().any(|e| matches!(
            e,
            HistoryEvent::HarnessToolCall {
                tool_call_id,
                title,
                action_kind,
                status,
                locations,
                meta_tool_name,
                output,
                ..
            } if tool_call_id == "tc-inc4-1"
                && status == "completed"
                && title == "View Cargo.toml"
                && action_kind == "read"
                && locations.iter().any(|p| p == "Cargo.toml")
                && meta_tool_name.as_deref() == Some("view_file")
                && output.as_deref().is_some_and(|o| o.contains("[workspace]"))
        )),
        "persisted completed HarnessToolCall must preserve merged metadata and real output"
    );
    acp_session.shutdown().await.unwrap();

    // 2) Codex root: enriched webSearch, commandExecution output, and fileChange paths.
    let codex_session = Session::create(
        store,
        work,
        SessionOptions {
            model: Some("harness:codex/codex-fast".into()),
            harness_host: Some(HarnessHost::new()),
            ..Default::default()
        },
    )
    .unwrap();
    let codex_events = run_turn_collect(
        &codex_session,
        codex_session.send("INC4_CODEX_TOOLS"),
        Some(ApprovalDecision::Once),
    )
    .await;

    let ws_start = codex_events
        .iter()
        .find_map(|e| match e {
            EngineEvent::ToolStart { call } if call.id == "codex-ws-1" => Some(call.clone()),
            _ => None,
        })
        .expect("codex webSearch must emit ToolStart");
    assert_eq!(ws_start.name, "harness.fetch");
    assert_eq!(
        ws_start.arguments["title"],
        "Web search: cockpit code harness"
    );

    let cmd_end = codex_events
        .iter()
        .find_map(|e| match e {
            EngineEvent::ToolEnd { id, output, .. } if id == "codex-cmd-1" => Some(output.clone()),
            _ => None,
        })
        .expect("codex commandExecution must emit ToolEnd");
    assert_eq!(cmd_end, "M Cargo.toml");

    let fc_start = codex_events
        .iter()
        .find_map(|e| match e {
            EngineEvent::ToolStart { call } if call.id == "codex-fc-1" => Some(call.clone()),
            _ => None,
        })
        .expect("codex fileChange must emit ToolStart");
    assert_eq!(fc_start.name, "harness.edit");
    assert_eq!(fc_start.arguments["title"], "Edit Cargo.toml");
    assert_eq!(fc_start.arguments["locations"][0], "Cargo.toml");

    codex_session.shutdown().await.unwrap();
}

#[tokio::test]
async fn harness_started_subagents_emit_native_task_rows_and_fold_wrappers_inc5() {
    let tmp = tempfile::tempdir().unwrap();
    let (store, work) = setup_store(
        &tmp,
        json!({
            "permissions": { "mode": "yolo" },
            "harnesses": {
                "enabled": true,
                "agy": { "enabled": false },
                "claude": { "enabled": false },
                "grok": { "enabled": false },
                "opencode": { "enabled": false },
                "copilot": {
                    "enabled": true,
                    "path": fake_acp_bin(),
                    "args": ["--flavor", "copilot"]
                },
                "codex": {
                    "enabled": true,
                    "path": fake_codex_bin(),
                    "args": []
                }
            }
        }),
    );

    // 1) ACP root spawns a Codex child via cockpit-code-mcp agents(action="start").
    let acp_session = Session::create(
        store.clone(),
        work.clone(),
        SessionOptions {
            model: Some("harness:copilot/copilot-fast".into()),
            harness_host: Some(HarnessHost::new()),
            ..Default::default()
        },
    )
    .unwrap();
    let acp_events = run_turn_collect(
        &acp_session,
        acp_session.send("INC5_SUBAGENT_TASK"),
        Some(ApprovalDecision::Once),
    )
    .await;

    // Native `task` ToolStart MUST appear BEFORE AgentStarted with matching task_call_id.
    let task_start_idx = acp_events
        .iter()
        .position(|e| matches!(e, EngineEvent::ToolStart { call } if call.name == "task"))
        .expect("harness agents(action=start) must emit native ToolStart { name: \"task\" }");
    let task_call = match &acp_events[task_start_idx] {
        EngineEvent::ToolStart { call } => call.clone(),
        _ => unreachable!(),
    };
    assert_eq!(task_call.arguments["agent"], "codex");
    assert_eq!(task_call.arguments["title"], "Audit harness crate");
    assert!(task_call.arguments.get("action").is_none());

    let started_idx = acp_events
        .iter()
        .position(|e| {
            matches!(
                e,
                EngineEvent::AgentStarted { task_call_id: Some(cid), .. } if cid == &task_call.id
            )
        })
        .expect("AgentStarted must link to synthesized task_call_id");
    assert!(
        task_start_idx < started_idx,
        "native task ToolStart ({task_start_idx}) must precede AgentStarted ({started_idx})"
    );

    let task_end_out = acp_events
        .iter()
        .find_map(|e| match e {
            EngineEvent::ToolEnd {
                id,
                name,
                output,
                is_error,
                ..
            } if id == &task_call.id && name == "task" => Some((output.clone(), *is_error)),
            _ => None,
        })
        .expect("synthesized task row must emit matching ToolEnd");
    assert!(
        !task_end_out.1,
        "task ToolEnd should succeed: {task_end_out:?}"
    );
    let end_json: serde_json::Value =
        serde_json::from_str(&task_end_out.0).expect("task output JSON");
    let child_id = end_json["agentId"]
        .as_str()
        .expect("task ToolEnd JSON must carry agentId for ChildLink");

    // Redundant `tc-inc5-start-wrap` MUST be folded (no ToolStart/ToolEnd/HarnessToolCall).
    assert!(
        !acp_events.iter().any(|e| matches!(
            e,
            EngineEvent::ToolStart { call } if call.id == "tc-inc5-start-wrap"
        )),
        "redundant cockpit-code-mcp agents(action=start) wrapper must be folded"
    );
    // Non-start `tc-inc5-list` MUST NOT be folded.
    assert!(
        acp_events.iter().any(|e| matches!(
            e,
            EngineEvent::ToolStart { call } if call.id == "tc-inc5-list"
        )),
        "non-start agents(action=list) row must remain visible"
    );

    // Persisted journal must contain HistoryEvent::HarnessTaskCall with result carrying agentId
    // and must NOT contain a HarnessToolCall for the folded start wrapper.
    let snap = acp_session.snapshot().unwrap();
    let root_events: Vec<&HistoryEvent> = snap
        .contexts
        .get("root")
        .into_iter()
        .flat_map(|ctxs| ctxs.values())
        .flat_map(|envs| envs.iter().map(|e| &e.event))
        .collect();
    assert!(
        root_events.iter().any(|e| matches!(
            e,
            HistoryEvent::HarnessTaskCall { call, result: Some(res) }
                if call.id == task_call.id
                    && call.name == "task"
                    && !res.is_error
                    && res.output.contains(child_id)
        )),
        "root journal must persist completed HarnessTaskCall carrying child agentId"
    );
    assert!(
        !root_events.iter().any(|e| matches!(
            e,
            HistoryEvent::HarnessToolCall { tool_call_id, .. } if tool_call_id == "tc-inc5-start-wrap"
        )),
        "folded start wrapper must not pollute root journal"
    );

    // Switching root model via set_model updates /agents root model immediately (no stale model).
    acp_session.set_model("harness:codex/codex-fast").unwrap();
    let listed_val = acp_session.agent_rows(json!({})).unwrap();
    let root_row = listed_val
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["agentId"] == "root")
        .expect("root row in agent_rows");
    assert_eq!(
        root_row["model"], "harness:codex/codex-fast",
        "/agents root row must reflect switched harness model immediately"
    );
    acp_session.shutdown().await.unwrap();

    // 2) Codex root spawns a Copilot child via cockpit-code-mcp agents(action="start").
    let codex_session = Session::create(
        store,
        work.clone(),
        SessionOptions {
            model: Some("harness:codex/codex-fast".into()),
            harness_host: Some(HarnessHost::new()),
            ..Default::default()
        },
    )
    .unwrap();
    let codex_events = run_turn_collect(
        &codex_session,
        codex_session.send("INC5_CODEX_SUBAGENT"),
        Some(ApprovalDecision::Once),
    )
    .await;
    assert!(
        codex_events.iter().any(|e| matches!(
            e,
            EngineEvent::ToolStart { call } if call.name == "task" && call.arguments["agent"] == "copilot"
        )),
        "Codex root starting subagent must emit native task ToolStart"
    );
    assert!(
        !codex_events.iter().any(|e| matches!(
            e,
            EngineEvent::ToolStart { call } if call.id == "codex-inc5-wrap"
        )),
        "Codex cockpit-code-mcp agents(action=start) wrapper must be folded"
    );
    codex_session.shutdown().await.unwrap();

    // 3) Pre-dispatch rejected starts (e.g. relay agents disabled) MUST NOT be folded
    //    for either ACP or Codex so the rejection error stays visible and journaled.
    let tmp_rej = tempfile::tempdir().unwrap();
    let (store_rej, work_rej) = setup_store(
        &tmp_rej,
        json!({
            "permissions": { "mode": "yolo" },
            "subagents": { "maxDepth": 0 },
            "harnesses": {
                "enabled": true,
                "agy": { "enabled": false },
                "claude": { "enabled": false },
                "grok": { "enabled": false },
                "opencode": { "enabled": false },
                "copilot": {
                    "enabled": true,
                    "path": fake_acp_bin(),
                    "args": ["--flavor", "copilot"]
                },
                "codex": {
                    "enabled": true,
                    "path": fake_codex_bin(),
                    "args": []
                }
            }
        }),
    );
    for (model_id, prompt, wrap_id) in [
        (
            "harness:copilot/copilot-fast",
            "INC5_SUBAGENT_TASK",
            "tc-inc5-start-wrap",
        ),
        (
            "harness:codex/codex-fast",
            "INC5_CODEX_SUBAGENT",
            "codex-inc5-wrap",
        ),
    ] {
        let rej_session = Session::create(
            store_rej.clone(),
            work_rej.clone(),
            SessionOptions {
                model: Some(model_id.into()),
                harness_host: Some(HarnessHost::new()),
                ..Default::default()
            },
        )
        .unwrap();
        let rej_events = run_turn_collect(
            &rej_session,
            rej_session.send(prompt),
            Some(ApprovalDecision::Once),
        )
        .await;
        assert!(
            !rej_events
                .iter()
                .any(|e| matches!(e, EngineEvent::ToolStart { call } if call.name == "task")),
            "{model_id}: rejected start must not synthesize a task row"
        );
        assert!(
            rej_events
                .iter()
                .any(|e| matches!(e, EngineEvent::ToolStart { call } if call.id == wrap_id)),
            "{model_id}: pre-dispatch rejected wrapper {wrap_id} must remain visible"
        );
        rej_session.shutdown().await.unwrap();
    }
}

#[tokio::test]
async fn harness_usage_and_resumed_thinking_parity_inc6() {
    let dir = tempfile::tempdir().unwrap();
    let (store, work) = setup_store(
        &dir,
        json!({
            "harnesses": {
                "enabled": true,
                "agy": { "enabled": false },
                "claude": { "enabled": false },
                "grok": { "enabled": false },
                "opencode": { "enabled": false },
                "copilot": {
                    "enabled": true,
                    "path": fake_acp_bin(),
                    "args": ["--flavor", "copilot"]
                },
                "codex": {
                    "enabled": true,
                    "path": fake_codex_bin(),
                    "args": []
                }
            }
        }),
    );

    // 1) Spec-compliant ACP context-only `usage_update { used, size }`:
    //    updates EngineEvent::Context WITHOUT forging a 0-token UsageRecord.
    let ctx_session = Session::create(
        store.clone(),
        work.clone(),
        SessionOptions {
            model: Some("harness:copilot/copilot-fast".into()),
            harness_host: Some(HarnessHost::new()),
            ..Default::default()
        },
    )
    .unwrap();
    let ctx_events = run_turn_collect(
        &ctx_session,
        ctx_session.send("INC6_CONTEXT_ONLY"),
        Some(ApprovalDecision::Once),
    )
    .await;
    assert!(
        ctx_events.iter().any(|e| matches!(
            e,
            EngineEvent::Context { meter }
                if meter.used == 14000 && meter.window == Some(200000) && meter.source == "harness"
        )),
        "context-only usage_update must update context meter"
    );
    assert_eq!(ctx_session.totals().calls, 0);
    assert_eq!(ctx_session.totals().token_reported_calls, 0);
    let rows = ctx_session.agent_rows(json!({})).unwrap();
    let root_row = rows
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["agentId"] == "root")
        .expect("root row");
    assert_eq!(root_row["isExternalHarness"], true);
    assert_eq!(root_row["usageReported"], false);
    assert_eq!(root_row["usageCalls"], 0);
    ctx_session.shutdown().await.unwrap();

    // 2) ACP `PromptResponse.usage` + segmented thinking `/resume` parity.
    let acp_session = Session::create(
        store.clone(),
        work.clone(),
        SessionOptions {
            model: Some("harness:copilot/copilot-fast".into()),
            harness_host: Some(HarnessHost::new()),
            ..Default::default()
        },
    )
    .unwrap();
    let acp_events = run_turn_collect(
        &acp_session,
        acp_session.send("INC6_USAGE_THINKING"),
        Some(ApprovalDecision::Once),
    )
    .await;
    let usage_idx = acp_events
        .iter()
        .position(|e| matches!(e, EngineEvent::Usage { .. }))
        .expect("ACP PromptResponse.usage must emit EngineEvent::Usage");
    let reply_end_idx = acp_events
        .iter()
        .position(|e| matches!(e, EngineEvent::ReplyEnd))
        .expect("ReplyEnd");
    assert!(
        usage_idx < reply_end_idx,
        "PromptResponse.usage must be emitted before ReplyEnd"
    );
    let acp_totals = acp_session.totals();
    // Streamed `usage_update` (1200/340) + matching `PromptResponse.usage` MUST NOT double-count!
    assert_eq!(acp_totals.input_tokens, 1200);
    assert_eq!(acp_totals.output_tokens, 340);
    assert_eq!(acp_totals.cache_read_tokens, 500);
    assert_eq!(acp_totals.known_cost_calls, 1);
    assert!((acp_totals.known_cost_usd - 0.015).abs() < 1e-9);
    let acp_rows = acp_session.agent_rows(json!({})).unwrap();
    let acp_root = acp_rows
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["agentId"] == "root")
        .expect("acp root row");
    assert_eq!(acp_root["usageReported"], true);
    assert_eq!(acp_root["tokens"], 1540);

    // Turn 2 with session-cumulative `totalCostUsd: 0.04`: total cost must be $0.04 (delta $0.025), NOT $0.055!
    let _ = run_turn_collect(
        &acp_session,
        acp_session.send("INC6_CUMULATIVE_COST_2"),
        Some(ApprovalDecision::Once),
    )
    .await;
    let acp_totals2 = acp_session.totals();
    assert_eq!(acp_totals2.input_tokens, 1300);
    assert_eq!(acp_totals2.output_tokens, 390);
    assert!((acp_totals2.known_cost_usd - 0.04).abs() < 1e-9);

    let acp_sid = acp_session.id().to_owned();
    acp_session.shutdown().await.unwrap();
    let resumed_acp = Session::resume(
        store.clone(),
        &acp_sid,
        SessionOptions {
            harness_host: Some(HarnessHost::new()),
            ..Default::default()
        },
    )
    .unwrap();
    let resumed_totals = resumed_acp.totals();
    assert_eq!(resumed_totals.input_tokens, 1300);
    assert_eq!(resumed_totals.output_tokens, 390);
    assert!((resumed_totals.known_cost_usd - 0.04).abs() < 1e-9);
    let snap = resumed_acp.snapshot().unwrap();
    let root_events: Vec<&HistoryEvent> = snap
        .contexts
        .get("root")
        .into_iter()
        .flat_map(|m| m.values())
        .flat_map(|v| v.iter().map(|e| &e.event))
        .collect();
    // Exact interleaved causal order: Thought A -> Prose B -> Tool -> Thought C -> Prose D.
    // Every segment that ends before a boundary ends in '.', a byte outside the relay
    // token's URL-safe base64 alphabet: the redactor holds back any tail that could
    // begin the random token, and that tail only reaches the next segment of its stream.
    let t1_idx = root_events
        .iter()
        .position(
            |e| matches!(e, HistoryEvent::HarnessThinking { text } if text == "Plan step one."),
        )
        .expect("first HarnessThinking persisted");
    let p1_idx = root_events
        .iter()
        .position(|e| matches!(e, HistoryEvent::HarnessText { text } if text == "Intro prose."))
        .expect("first HarnessText persisted");
    let tool_idx = root_events
        .iter()
        .position(|e| matches!(e, HistoryEvent::HarnessToolCall { tool_call_id, .. } if tool_call_id == "tc-inc6-read"))
        .expect("HarnessToolCall persisted");
    let t2_idx = root_events
        .iter()
        .position(
            |e| matches!(e, HistoryEvent::HarnessThinking { text } if text == "Summarize findings."),
        )
        .expect("second HarnessThinking persisted");
    let p2_idx = root_events
        .iter()
        .position(|e| matches!(e, HistoryEvent::HarnessText { text } if text == "INC6_ACP_OK"))
        .expect("second HarnessText persisted");
    assert!(
        t1_idx < p1_idx && p1_idx < tool_idx && tool_idx < t2_idx && t2_idx < p2_idx,
        "interleaved causal order broken: t1={t1_idx} p1={p1_idx} tool={tool_idx} t2={t2_idx} p2={p2_idx}"
    );
    resumed_acp.shutdown().await.unwrap();

    // 2b) Thinking followed directly by clean transport EOF MUST still persist on prompt failure!
    let eof_session = Session::create(
        store.clone(),
        work.clone(),
        SessionOptions {
            model: Some("harness:copilot/copilot-fast".into()),
            harness_host: Some(HarnessHost::new()),
            ..Default::default()
        },
    )
    .unwrap();
    let _ = run_turn_collect(
        &eof_session,
        eof_session.send("INC6_THINKING_EOF"),
        Some(ApprovalDecision::Once),
    )
    .await;
    let eof_sid = eof_session.id().to_owned();
    eof_session.shutdown().await.unwrap();
    let resumed_eof = Session::resume(
        store.clone(),
        &eof_sid,
        SessionOptions {
            harness_host: Some(HarnessHost::new()),
            ..Default::default()
        },
    )
    .unwrap();
    let eof_snap = resumed_eof.snapshot().unwrap();
    let eof_events: Vec<&HistoryEvent> = eof_snap
        .contexts
        .get("root")
        .into_iter()
        .flat_map(|m| m.values())
        .flat_map(|v| v.iter().map(|e| &e.event))
        .collect();
    assert!(
        eof_events.iter().any(|e| matches!(
            e,
            HistoryEvent::HarnessThinking { text } if text == "Thinking before sudden EOF"
        )),
        "buffered thinking must persist on clean transport EOF without TurnCompleted/Error"
    );
    resumed_eof.shutdown().await.unwrap();

    // 3) Codex `thread/tokenUsage/updated` (delta tracking + dedup + context occupancy)
    //    and segmented thinking `/resume` parity.
    let codex_session = Session::create(
        store.clone(),
        work.clone(),
        SessionOptions {
            model: Some("harness:codex/codex-fast".into()),
            harness_host: Some(HarnessHost::new()),
            ..Default::default()
        },
    )
    .unwrap();
    let codex_events = run_turn_collect(
        &codex_session,
        codex_session.send("INC6_CODEX_USAGE_THINKING"),
        Some(ApprovalDecision::Once),
    )
    .await;
    let codex_totals = codex_session.totals();
    assert_eq!(codex_totals.input_tokens, 1000);
    assert_eq!(codex_totals.output_tokens, 250);
    assert_eq!(codex_totals.cache_read_tokens, 150);
    assert_eq!(codex_totals.token_reported_calls, 2);
    assert_eq!(codex_totals.known_cost_calls, 0);
    assert_eq!(codex_totals.unknown_cost_calls, 2);
    let last_ctx = codex_events
        .iter()
        .rev()
        .find_map(|e| match e {
            EngineEvent::Context { meter } => Some((meter.used, meter.window)),
            _ => None,
        })
        .expect("Codex context meter event");
    assert_eq!(last_ctx, (750, Some(258400)));

    let codex_sid = codex_session.id().to_owned();
    codex_session.shutdown().await.unwrap();
    let resumed_codex = Session::resume(
        store,
        &codex_sid,
        SessionOptions {
            harness_host: Some(HarnessHost::new()),
            ..Default::default()
        },
    )
    .unwrap();
    let csnap = resumed_codex.snapshot().unwrap();
    let cevents: Vec<&HistoryEvent> = csnap
        .contexts
        .get("root")
        .into_iter()
        .flat_map(|m| m.values())
        .flat_map(|v| v.iter().map(|e| &e.event))
        .collect();
    let ct1 = cevents
        .iter()
        .position(|e| matches!(e, HistoryEvent::HarnessThinking { text } if text == "Codex step 1 reasoning."))
        .expect("Codex first thinking persisted");
    let ctool = cevents
        .iter()
        .position(|e| matches!(e, HistoryEvent::HarnessToolCall { tool_call_id, .. } if tool_call_id == "cmd-inc6-1"))
        .expect("Codex command tool persisted");
    let ct2 = cevents
        .iter()
        .position(|e| matches!(e, HistoryEvent::HarnessThinking { text } if text == "Codex step 2 reasoning."))
        .expect("Codex second thinking persisted");
    let casst = cevents
        .iter()
        .position(
            |e| matches!(e, HistoryEvent::Assistant { text, .. } if text.contains("INC6_CODEX_OK")),
        )
        .expect("Codex assistant persisted");
    assert!(
        ct1 < ctool && ctool < ct2 && ct2 < casst,
        "Codex resumed causal order broken: ct1={ct1} ctool={ctool} ct2={ct2} casst={casst}"
    );
    resumed_codex.shutdown().await.unwrap();
}
