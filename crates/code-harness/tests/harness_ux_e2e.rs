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
