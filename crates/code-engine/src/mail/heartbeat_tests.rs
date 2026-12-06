use crate::{Session, State, schema::*, sessions::AgentRecord};
use chrono::{Duration as ChronoDuration, Utc};
use code_config::{ConfigStore, PermissionMode};
use serde_json::{Value, json};
use std::sync::Arc;
use tokio_util::sync::CancellationToken;

fn mock_store() -> (tempfile::TempDir, ConfigStore) {
    let (temp, store) = crate::test_support::store(json!({
        "defaultModel": "p/m",
        "permissions": { "mode": "manual" }
    }));
    let providers = store.directories().config.join("providers");
    std::fs::create_dir_all(&providers).unwrap();
    let script = r#"cat > /dev/null
printf '%s\n' '{"type":"text","delta":"ok"}'
printf '%s\n' '{"type":"done","stopReason":"end_turn"}'"#;
    std::fs::write(
        providers.join("p.json"),
        json!({
            "type": "command",
            "command": {"argv": ["sh", "-c", script, "p", "{messagesFile}"], "output": "jsonl"},
            "models": {"m": {"contextWindow": 1000000, "capabilities": {"input": ["text"], "output": ["text"], "tools": true}}}
        })
        .to_string(),
    )
    .unwrap();
    let store = ConfigStore::load(store.directories()).unwrap();
    (temp, store)
}

async fn finish(mut turn: tokio::sync::mpsc::UnboundedReceiver<EngineEvent>) -> Option<String> {
    let mut error = None;
    while let Some(event) = turn.recv().await {
        match event {
            EngineEvent::Error { error: e } => error = Some(e.message),
            EngineEvent::TurnEnd { .. } => break,
            _ => {}
        }
    }
    error
}

async fn call_tool(state: &State, name: &str, arguments: Value) -> Result<String, String> {
    let call = ToolCall {
        id: uuid::Uuid::new_v4().to_string(),
        name: name.into(),
        arguments,
        complete: true,
    };
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let cancel = CancellationToken::new();
    let result = crate::execute(state, call, cancel, Default::default(), &tx).await;
    if result.is_error {
        Err(result.output)
    } else {
        Ok(result.output)
    }
}

#[tokio::test]
async fn heartbeat_available_in_every_mode_even_without_frontend_and_enforces_limits() {
    let (temp, store) = mock_store();
    let cwd = temp.path().canonicalize().unwrap();
    for mode in [
        PermissionMode::Manual,
        PermissionMode::Auto,
        PermissionMode::Yolo,
        PermissionMode::Unattended,
    ] {
        // Deliberately do NOT call enable_user_terminals() (simulating headless/ACP).
        let session = Session::create(store.clone(), cwd.clone(), Default::default()).unwrap();
        session.set_mode(mode).unwrap();
        assert_eq!(finish(session.send("hi")).await, None);
        let st = session.state.lock().await;
        let defs = st.available_definitions();
        assert!(
            defs.iter().any(|d| d.name == "heartbeat"),
            "heartbeat must be offered in mode {mode:?} even without frontend"
        );
        // Reject interval < 300s (5-minute floor)
        let err = call_tool(
            &st,
            "heartbeat",
            json!({"action": "set", "intervalSecs": 299, "maxDurationSecs": 600}),
        )
        .await
        .unwrap_err();
        assert!(err.contains("300"), "expected 300s floor error, got: {err}");

        // Reject missing or unbounded maxDurationSecs
        assert!(
            call_tool(
                &st,
                "heartbeat",
                json!({"action": "set", "intervalSecs": 300})
            )
            .await
            .is_err()
        );
        assert!(
            call_tool(
                &st,
                "heartbeat",
                json!({"action": "set", "intervalSecs": 600, "maxDurationSecs": 300})
            )
            .await
            .is_err()
        );
        assert!(
            call_tool(
                &st,
                "heartbeat",
                json!({"action": "set", "intervalSecs": 300, "maxDurationSecs": 8 * 86400})
            )
            .await
            .is_err()
        );
        // Reject count == 0 and oversized label
        assert!(
            call_tool(
                &st,
                "heartbeat",
                json!({"action": "set", "intervalSecs": 300, "maxDurationSecs": 600, "count": 0})
            )
            .await
            .is_err()
        );
        assert!(
            call_tool(
                &st,
                "heartbeat",
                json!({"action": "set", "intervalSecs": 300, "maxDurationSecs": 600, "label": "x".repeat(300)})
            )
            .await
            .is_err()
        );

        // Monty heartbeat.set / list / stop works in every mode including Unattended.
        let out = call_tool(
            &st,
            "script",
            json!({
                "code": r#"
hb = heartbeat.set(intervalSecs=300, maxDurationSecs=600, count=1, label="check build")
listed = heartbeat.list()
stopped = heartbeat.stop(id=hb["heartbeatId"])
{"id": hb["heartbeatId"], "listed": len(listed["heartbeats"]), "status": stopped["status"]}
"#
            }),
        )
        .await
        .unwrap();
        let v: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(v["value"]["listed"], 1);
        assert_eq!(v["value"]["status"], "stopped");
        drop(st);
        let _ = session.shutdown().await;
    }
}

#[tokio::test]
async fn heartbeat_caps_ownership_firing_count_one_coalescing_expiry_and_privacy() {
    let (temp, store) = mock_store();
    let cwd = temp.path().canonicalize().unwrap();
    let session = Arc::new(Session::create(store, cwd.clone(), Default::default()).unwrap());
    session.set_mode(PermissionMode::Auto).unwrap();
    assert_eq!(finish(session.send("init")).await, None);

    // 1. Per-agent cap: 4 active heartbeats allowed, 5th refused until one is stopped.
    let mut ids = Vec::new();
    {
        let st = session.state.lock().await;
        for i in 0..4 {
            let out = call_tool(
                &st,
                "heartbeat",
                json!({"action": "set", "intervalSecs": 300, "maxDurationSecs": 1200, "label": format!("hb-{i}")}),
            )
            .await
            .unwrap();
            ids.push(
                serde_json::from_str::<Value>(&out).unwrap()["heartbeatId"]
                    .as_str()
                    .unwrap()
                    .to_owned(),
            );
        }
        let err = call_tool(
            &st,
            "heartbeat",
            json!({"action": "set", "intervalSecs": 300, "maxDurationSecs": 1200}),
        )
        .await
        .unwrap_err();
        assert!(err.contains("maximum"), "expected cap error, got: {err}");
        // Stop 3 of them via tool and cancel 1 via TUI API.
        for id in &ids[0..3] {
            call_tool(&st, "heartbeat", json!({"action": "stop", "id": id}))
                .await
                .unwrap();
        }
    }
    let cancelled = session.cancel_heartbeat(&ids[3]).unwrap();
    assert_eq!(cancelled.status, HeartbeatStatus::Cancelled);
    assert_eq!(session.active_heartbeat_count(), 0);

    // 2. Ownership: a heartbeat owned by child-a cannot be listed or stopped by sibling child-b,
    //    while root (ancestor) CAN list and stop it.
    let child_sub = cwd.join("sub");
    std::fs::create_dir_all(&child_sub).unwrap();
    {
        let mut j = session.control.journal.lock().unwrap();
        for (cid, parent) in [("child-a", "root"), ("child-b", "root")] {
            j.register(AgentRecord {
                agent_id: cid.into(),
                parent_id: Some(parent.into()),
                agent: cid.into(),
                model: Some("p/m".into()),
                status: "running".into(),
                created_at: Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
                stable_prompt: String::new(),
            })
            .unwrap();
            j.executions.insert(
                cid.into(),
                AgentExecution {
                    title: cid.into(),
                    spawning_context: None,
                    max_descendants: None,
                    model_policy: vec![],
                    launch_id: format!("launch-{cid}"),
                    original_task: cid.into(),
                    reasoning_effort: None,
                    agent_id: cid.into(),
                    cwd: child_sub.clone(),
                    remaining_depth: Some(1),
                    task: cid.into(),
                    background: false,
                },
            );
        }
        let now = Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
        let child_hb = HeartbeatRecord {
            id: "hb-child-a".into(),
            agent_id: "child-a".into(),
            breadcrumb: "root › child-a".into(),
            label: Some("child check".into()),
            interval_secs: 300,
            max_duration_secs: 900,
            max_count: Some(1),
            fired_count: 0,
            status: HeartbeatStatus::Active,
            created_at: now.clone(),
            expires_at: (Utc::now() + ChronoDuration::seconds(900))
                .to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
            next_fire_at: (Utc::now() + ChronoDuration::seconds(300))
                .to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
            last_check_at: now.clone(),
            updated_at: now,
            end_reason: None,
        };
        j.append(
            "child-a",
            HistoryEvent::HeartbeatUpserted {
                heartbeat: Box::new(child_hb),
            },
        )
        .unwrap();
    }
    // Exercise sibling child-b: list must be empty and stop must be refused!
    {
        let mut st = session.state.lock().await;
        let saved_id = st.agent_id.clone();
        st.agent_id = "child-b".into();
        let sib_listed: Value = serde_json::from_str(
            &call_tool(&st, "heartbeat", json!({"action": "list"}))
                .await
                .unwrap(),
        )
        .unwrap();
        assert!(
            sib_listed["heartbeats"].as_array().unwrap().is_empty(),
            "sibling child-b must not see child-a's heartbeat"
        );
        let sib_stop = call_tool(
            &st,
            "heartbeat",
            json!({"action": "stop", "id": "hb-child-a"}),
        )
        .await
        .unwrap_err();
        assert!(
            sib_stop.contains("outside your subtree"),
            "sibling stop must be refused, got: {sib_stop}"
        );
        st.agent_id = saved_id;

        // Root (parent) lists and stops child-a's heartbeat cleanly.
        let listed: Value = serde_json::from_str(
            &call_tool(&st, "heartbeat", json!({"action": "list"}))
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(listed["heartbeats"].as_array().unwrap().len(), 1);
        assert_eq!(listed["heartbeats"][0]["heartbeatId"], "hb-child-a");
        let stopped: Value = serde_json::from_str(
            &call_tool(
                &st,
                "heartbeat",
                json!({"action": "stop", "id": "hb-child-a"}),
            )
            .await
            .unwrap(),
        )
        .unwrap();
        assert_eq!(stopped["status"], "stopped");
    }

    // 3. Stale/failed writes excluded + child subdir private path filtering +
    //    boundary maxDurationSecs == intervalSecs + root coalescing + expiry!
    let stale_file = cwd.join("stale-before-hb.txt");
    let secret_sub_file = child_sub.join("secret-private.txt");
    let public_file = cwd.join("public-change.txt");
    std::fs::write(&stale_file, "old").unwrap();
    std::fs::write(&secret_sub_file, "SECRET_VAL").unwrap();
    std::fs::write(&public_file, "hello").unwrap();

    // Record a stale successful write BEFORE scheduling heartbeats (must NOT appear!).
    {
        let mut j = session.control.journal.lock().unwrap();
        j.append(
            "root",
            HistoryEvent::ToolCall {
                call: ToolCall {
                    id: "c-stale".into(),
                    name: "write".into(),
                    arguments: json!({"path": "stale-before-hb.txt", "content": "old"}),
                    complete: true,
                },
            },
        )
        .unwrap();
        j.append(
            "root",
            HistoryEvent::ToolResult {
                id: "c-stale".into(),
                name: "write".into(),
                output: "ok".into(),
                is_error: false,
                details: Default::default(),
            },
        )
        .unwrap();
    }
    tokio::time::sleep(std::time::Duration::from_millis(20)).await;

    // Schedule boundary one-shot (maxDurationSecs == intervalSecs == 300, count: 1)
    // AND a recurring heartbeat (intervalSecs: 300, maxDurationSecs: 700).
    let (oneshot_id, recurring_id) = {
        let st = session.state.lock().await;
        let o1: Value = serde_json::from_str(
            &call_tool(
                &st,
                "heartbeat",
                json!({"action": "set", "intervalSecs": 300, "maxDurationSecs": 300, "count": 1, "label": "boundary-one-shot"}),
            )
            .await
            .unwrap(),
        )
        .unwrap();
        // Ensure distinct millisecond timestamps so o1 deterministically fires before o2.
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        let o2: Value = serde_json::from_str(
            &call_tool(
                &st,
                "heartbeat",
                json!({"action": "set", "intervalSecs": 300, "maxDurationSecs": 700, "label": "recurring check"}),
            )
            .await
            .unwrap(),
        )
        .unwrap();
        (
            o1["heartbeatId"].as_str().unwrap().to_owned(),
            o2["heartbeatId"].as_str().unwrap().to_owned(),
        )
    };
    tokio::time::sleep(std::time::Duration::from_millis(20)).await;

    // Mark child's sub/secret-private.txt as private via secret subscription guard.
    {
        let _g = session
            .control
            .subscription_guard_secret_op(Some(secret_sub_file.clone()));
    }
    // Commit: child-a relative write to "secret-private.txt" (resolves to sub/secret-private.txt -> private!),
    // failed write to failed-write.txt, and successful write to public-change.txt.
    {
        let mut j = session.control.journal.lock().unwrap();
        j.append(
            "child-a",
            HistoryEvent::ToolCall {
                call: ToolCall {
                    id: "c-priv".into(),
                    name: "write".into(),
                    arguments: json!({"path": "secret-private.txt", "content": "[secret]"}),
                    complete: true,
                },
            },
        )
        .unwrap();
        j.append(
            "child-a",
            HistoryEvent::ToolResult {
                id: "c-priv".into(),
                name: "write".into(),
                output: "ok".into(),
                is_error: false,
                details: Default::default(),
            },
        )
        .unwrap();
        j.append(
            "root",
            HistoryEvent::ToolCall {
                call: ToolCall {
                    id: "c-fail".into(),
                    name: "write".into(),
                    arguments: json!({"path": "failed-write.txt", "content": "nope"}),
                    complete: true,
                },
            },
        )
        .unwrap();
        j.append(
            "root",
            HistoryEvent::ToolResult {
                id: "c-fail".into(),
                name: "write".into(),
                output: "denied".into(),
                is_error: true,
                details: Default::default(),
            },
        )
        .unwrap();
        j.append(
            "root",
            HistoryEvent::ToolCall {
                call: ToolCall {
                    id: "c-pub".into(),
                    name: "write".into(),
                    arguments: json!({"path": "public-change.txt", "content": "hello"}),
                    complete: true,
                },
            },
        )
        .unwrap();
        j.append(
            "root",
            HistoryEvent::ToolResult {
                id: "c-pub".into(),
                name: "write".into(),
                output: "ok".into(),
                is_error: false,
                details: Default::default(),
            },
        )
        .unwrap();
    }

    // Advance simulated clock by 302s (within boundary wake grace!):
    // - boundary-one-shot (maxDurationSecs == intervalSecs == 300) MUST fire and complete!
    // - recurring check MUST coalesce because an unread Heartbeat check-in is now in root's mailbox!
    let t1 = Utc::now() + ChronoDuration::seconds(302);
    let _ = session.control.process_due_heartbeats(t1);

    let hbs = session.heartbeats();
    let oneshot = hbs.iter().find(|h| h.id == oneshot_id).unwrap();
    assert_eq!(
        oneshot.status,
        HeartbeatStatus::Completed,
        "maxDurationSecs == intervalSecs one-shot must fire and complete"
    );
    assert_eq!(oneshot.fired_count, 1);

    let recurring = hbs.iter().find(|h| h.id == recurring_id).unwrap();
    assert_eq!(recurring.status, HeartbeatStatus::Active);
    assert_eq!(
        recurring.fired_count, 0,
        "second due heartbeat must coalesce while unread check-in is pending in root mailbox"
    );

    // Verify committed check-in message content: untrusted from "jobs", includes public-change.txt,
    // excludes stale-before-hb.txt, failed-write.txt, and child subdir secret-private.txt!
    let msgs: Vec<String> = {
        let j = session.control.journal.lock().unwrap();
        j.histories["root"]
            .iter()
            .filter_map(|e| match e {
                HistoryEvent::Message { from, to, text }
                    if from == "jobs" && to == "root" && text.starts_with("Heartbeat check-in") =>
                {
                    Some(text.clone())
                }
                _ => None,
            })
            .collect()
    };
    assert_eq!(msgs.len(), 1, "expected exactly 1 coalesced check-in");
    assert!(msgs[0].contains("boundary-one-shot"));
    assert!(msgs[0].contains("public-change.txt"));
    assert!(
        !msgs[0].contains("stale-before-hb.txt"),
        "stale pre-heartbeat file leaked into summary: {}",
        msgs[0]
    );
    assert!(
        !msgs[0].contains("failed-write.txt"),
        "failed write leaked into summary: {}",
        msgs[0]
    );
    assert!(
        !msgs[0].contains("secret-private.txt"),
        "child subdir private path leaked into summary: {}",
        msgs[0]
    );
    let user_hb_events = {
        let j = session.control.journal.lock().unwrap();
        j.histories["root"]
            .iter()
            .filter(|e| matches!(e, HistoryEvent::User { text, .. } if text.contains("Heartbeat")))
            .count()
    };
    assert_eq!(user_hb_events, 0);

    // Advance simulated clock well past maxDurationSecs (750s) -> recurring expires without firing.
    let t2 = Utc::now() + ChronoDuration::seconds(750);
    let _ = session.control.process_due_heartbeats(t2);
    let recurring_after = session
        .heartbeats()
        .into_iter()
        .find(|h| h.id == recurring_id)
        .unwrap();
    assert_eq!(recurring_after.status, HeartbeatStatus::Expired);

    let _ = session.shutdown().await;
}

#[tokio::test]
async fn heartbeats_end_with_session_and_when_goal_finishes_and_invalidate_pending_mail() {
    let (temp, store) = mock_store();
    let cwd = temp.path().canonicalize().unwrap();
    let session =
        Arc::new(Session::create(store.clone(), cwd.clone(), Default::default()).unwrap());
    assert_eq!(finish(session.send("hi")).await, None);
    let sid = session.id();

    let hb_id = {
        let st = session.state.lock().await;
        let out: Value = serde_json::from_str(
            &call_tool(
                &st,
                "heartbeat",
                json!({"action": "set", "intervalSecs": 300, "maxDurationSecs": 1200, "label": "goal check"}),
            )
            .await
            .unwrap(),
        )
        .unwrap();
        out["heartbeatId"].as_str().unwrap().to_owned()
    };
    assert_eq!(session.active_heartbeat_count(), 1);

    // Fire once so a pending unread check-in is in root's mailbox, then finish the goal:
    // goal completion MUST end active heartbeats AND invalidate pending unread heartbeat mail!
    let _ = session
        .control
        .process_due_heartbeats(Utc::now() + ChronoDuration::seconds(305));
    assert!(
        session
            .control
            .journal
            .lock()
            .unwrap()
            .has_pending_heartbeat_mail("root")
    );

    let mut run = crate::goal_controller::GoalRun {
        id: "g1".into(),
        contract: crate::goal::GoalContract {
            objective: "finish task".into(),
            ..Default::default()
        },
        disposition: "complete".into(),
        phase: "done".into(),
        pause_reason: None,
        policy: code_config::GoalConfig::default(),
        model: "p/m".into(),
        effort: None,
        model_config: store.provider("p").unwrap().models["m"].clone(),
        turns: 1,
        tokens: 0,
        cost_usd: 0.0,
        active_seconds: 1.0,
        no_progress_turns: 0,
        review_rounds: 0,
        gap_fingerprint: None,
        repeated_gap_rounds: 0,
        usage_resumes: 0,
        gaps: vec![],
        next_step: None,
        history: vec![],
        baseline_tokens: 0,
        baseline_usd: 0.0,
        unknown_cost_calls: 0,
        baseline_unknown_cost_calls: 0,
        caching: code_config::PromptCaching::default(),
    };
    run.transition("complete", None);
    session.control.save_goal(run.clone()).unwrap();
    assert_eq!(session.active_heartbeat_count(), 0);
    assert!(
        !session
            .control
            .journal
            .lock()
            .unwrap()
            .has_pending_heartbeat_mail("root"),
        "pending unread heartbeat mail must be invalidated when goal finishes"
    );
    let ended = session
        .heartbeats()
        .into_iter()
        .find(|h| h.id == hb_id)
        .unwrap();
    assert_eq!(ended.status, HeartbeatStatus::Ended);
    assert_eq!(ended.end_reason.as_deref(), Some("goal finished"));

    // A background script state OR an in-flight turn that reloads config mid-turn
    // must NOT recreate a heartbeat after the goal finished.
    {
        let mut st = session.state.lock().await;
        let bg_script_st = st.for_script(Some("bg-after-goal".into()));
        let err = call_tool(
            &bg_script_st,
            "heartbeat",
            json!({"action": "set", "intervalSecs": 300, "maxDurationSecs": 600}),
        )
        .await
        .unwrap_err();
        assert!(err.contains("goal finished"), "unexpected error: {err}");

        // Config reload mid-turn must NOT advance a stale heartbeat_epoch!
        st.reload().unwrap();
        let err2 = call_tool(
            &st,
            "heartbeat",
            json!({"action": "set", "intervalSecs": 300, "maxDurationSecs": 600}),
        )
        .await
        .unwrap_err();
        assert!(
            err2.contains("goal finished"),
            "reload must not clear stale goal epoch, got: {err2}"
        );
    }

    // Lexical normalization handles relative parent traversals and never escapes root.
    assert_eq!(
        crate::sessions::normalize_lexical(std::path::Path::new("../../a/b/../c")),
        std::path::PathBuf::from("../../a/c")
    );
    assert_eq!(
        crate::sessions::normalize_lexical(std::path::Path::new("/../../etc/./passwd")),
        std::path::PathBuf::from("/etc/passwd")
    );

    // 2. Starting a fresh post-goal root turn admits it into the new goal generation.
    assert_eq!(finish(session.send("fresh post-goal turn")).await, None);
    let hb_interleave_id = {
        let st = session.state.lock().await;
        let out: Value = serde_json::from_str(
            &call_tool(
                &st,
                "heartbeat",
                json!({"action": "set", "intervalSecs": 300, "maxDurationSecs": 1200, "label": "interleave check"}),
            )
            .await
            .unwrap(),
        )
        .unwrap();
        out["heartbeatId"].as_str().unwrap().to_owned()
    };
    assert_eq!(session.active_heartbeat_count(), 1);

    // Simulate a failed durable ending write: commit GoalState{cleared} directly into the
    // journal (without calling end_all_heartbeats) so hb_interleave_id stays Active on disk.
    // The goal generation invalidation must immediately drop pending heartbeat mail, exclude
    // it from live count, prevent firing even past next_fire_at, and retry persisting Ended.
    {
        let mut j = session.control.journal.lock().unwrap();
        j.append(
            "root",
            HistoryEvent::Message {
                from: "jobs".into(),
                to: "root".into(),
                text: format!("Heartbeat check-in ({hb_interleave_id}, 1, 900s left)"),
            },
        )
        .unwrap();
        assert!(j.has_pending_heartbeat_mail("root"));
        let mut cleared_run = run.clone();
        cleared_run.id = "g2".into();
        cleared_run.transition("cleared", None);
        j.append(
            "root",
            HistoryEvent::GoalState {
                state: Box::new(cleared_run),
            },
        )
        .unwrap();
        assert!(
            !j.has_pending_heartbeat_mail("root"),
            "GoalState metadata must atomically drop pending unread heartbeat mail"
        );
        assert_eq!(
            j.pending_heartbeat_end(&hb_interleave_id),
            Some((HeartbeatStatus::Ended, "goal finished"))
        );
        assert!(!j.heartbeat_is_live(&hb_interleave_id));
        assert_eq!(j.active_heartbeat_count(), 0);
    }
    // Read-only Session::heartbeats() AND heartbeat list(status="all") must both project
    // Ended("goal finished") before the 5s retry commits on disk!
    {
        let projected = session
            .heartbeats()
            .into_iter()
            .find(|h| h.id == hb_interleave_id)
            .unwrap();
        assert_eq!(projected.status, HeartbeatStatus::Ended);
        assert_eq!(projected.end_reason.as_deref(), Some("goal finished"));

        let st = session.state.lock().await;
        let listed: Value = serde_json::from_str(
            &call_tool(&st, "heartbeat", json!({"action": "list", "status": "all"}))
                .await
                .unwrap(),
        )
        .unwrap();
        let entry = listed["heartbeats"]
            .as_array()
            .unwrap()
            .iter()
            .find(|v| v["heartbeatId"] == hb_interleave_id)
            .unwrap();
        assert_eq!(entry["status"], "ended");
        assert_eq!(entry["endReason"], "goal finished");

        // Stopping an already-invalidated heartbeat must return alreadyEnded without
        // overwriting its preserved "goal finished" reason!
        let stopped: Value = serde_json::from_str(
            &call_tool(
                &st,
                "heartbeat",
                json!({"action": "stop", "id": hb_interleave_id}),
            )
            .await
            .unwrap(),
        )
        .unwrap();
        assert_eq!(stopped["alreadyEnded"], true);
        assert_eq!(stopped["status"], "ended");
        assert_eq!(stopped["endReason"], "goal finished");
    }
    // Redundant flush of the same already-cleared GoalRun (e.g. drive() unwind) must NOT
    // bump goal_generation a second time!
    {
        let gen_before = session.control.heartbeat_epoch();
        let mut duplicate_clear = run.clone();
        duplicate_clear.id = "g2".into();
        duplicate_clear.transition("cleared", None);
        session.control.save_goal(duplicate_clear).unwrap();
        assert_eq!(
            session.control.heartbeat_epoch(),
            gen_before,
            "redundant flush of an already-terminal goal must not double-bump goal_generation"
        );
    }
    let far_future = Utc::now() + ChronoDuration::seconds(310);
    session.control.process_due_heartbeats(far_future);
    assert!(
        !session
            .control
            .journal
            .lock()
            .unwrap()
            .has_pending_heartbeat_mail("root"),
        "stale-goal heartbeat must never fire after GoalState committed"
    );
    let interleaved = session
        .heartbeats()
        .into_iter()
        .find(|h| h.id == hb_interleave_id)
        .unwrap();
    assert_eq!(interleaved.fired_count, 0);
    assert_eq!(interleaved.status, HeartbeatStatus::Ended);
    assert_eq!(interleaved.end_reason.as_deref(), Some("goal finished"));

    // 3. Injected write failure on resume cleanup preserves "previous session ended"
    //    even across a subsequent goal completion, enforces backoff (not 50ms spin),
    //    and commits the exact preserved reason once storage recovers.
    assert_eq!(finish(session.send("second post-goal turn")).await, None);
    let hb2_id = {
        let st = session.state.lock().await;
        let out: Value = serde_json::from_str(
            &call_tool(
                &st,
                "heartbeat",
                json!({"action": "set", "intervalSecs": 300, "maxDurationSecs": 1200, "label": "session check"}),
            )
            .await
            .unwrap(),
        )
        .unwrap();
        out["heartbeatId"].as_str().unwrap().to_owned()
    };
    assert_eq!(session.active_heartbeat_count(), 1);
    {
        session
            .control
            .journal
            .lock()
            .unwrap()
            .fail_next_heartbeat_appends = 2;
    }
    session.control.end_stale_heartbeats_on_resume();
    assert_eq!(session.active_heartbeat_count(), 0);
    // A later bulk goal cleanup must NOT overwrite the preserved "previous session ended" reason!
    session.control.end_all_heartbeats("goal finished");
    let projected_session = session
        .heartbeats()
        .into_iter()
        .find(|h| h.id == hb2_id)
        .unwrap();
    assert_eq!(projected_session.status, HeartbeatStatus::Ended);
    assert_eq!(
        projected_session.end_reason.as_deref(),
        Some("previous session ended")
    );
    // Immediate wake returns backoff (~5s, NOT 50ms tight loop).
    let backoff_wait = session
        .control
        .process_due_heartbeats(Utc::now())
        .expect("pending retry must schedule a backoff wake");
    assert!(
        backoff_wait >= std::time::Duration::from_secs(3),
        "expected >=3s retry backoff, got {backoff_wait:?}"
    );
    // Once past backoff & storage recovered, scheduler persists Ended("previous session ended").
    session.control.process_due_heartbeats(far_future);
    assert!(
        !session
            .control
            .journal
            .lock()
            .unwrap()
            .heartbeat(&hb2_id)
            .unwrap()
            .status
            .is_active()
    );
    let ended_session_hb = session
        .heartbeats()
        .into_iter()
        .find(|h| h.id == hb2_id)
        .unwrap();
    assert_eq!(ended_session_hb.fired_count, 0);
    assert_eq!(ended_session_hb.status, HeartbeatStatus::Ended);
    assert_eq!(
        ended_session_hb.end_reason.as_deref(),
        Some("previous session ended")
    );

    // 4. Real finalize_subtree with a resumable child and injected durable ending write
    //    failure MUST NOT resurrect the finalized child after AgentFinalized clears
    //    `finalizing` and marks it "done".
    {
        let mut j = session.control.journal.lock().unwrap();
        j.register(AgentRecord {
            agent_id: "child-fin".into(),
            parent_id: Some("root".into()),
            agent: "explore".into(),
            model: Some("p/m".into()),
            status: "running".into(),
            created_at: Utc::now().to_rfc3339(),
            stable_prompt: String::new(),
        })
        .unwrap();
        j.executions.insert(
            "child-fin".into(),
            AgentExecution {
                title: "child-fin".into(),
                spawning_context: None,
                max_descendants: None,
                model_policy: vec![],
                launch_id: "launch-child-fin".into(),
                original_task: "child-fin".into(),
                reasoning_effort: None,
                agent_id: "child-fin".into(),
                cwd: cwd.clone(),
                remaining_depth: Some(1),
                task: "child-fin".into(),
                background: false,
            },
        );
        let now_str = Utc::now().to_rfc3339();
        let hb_child = HeartbeatRecord {
            id: "hb-child-fin".into(),
            agent_id: "child-fin".into(),
            breadcrumb: "child-fin".into(),
            label: Some("fin check".into()),
            interval_secs: 300,
            max_duration_secs: 1200,
            max_count: None,
            fired_count: 0,
            status: HeartbeatStatus::Active,
            created_at: now_str.clone(),
            expires_at: (Utc::now() + ChronoDuration::seconds(1200)).to_rfc3339(),
            next_fire_at: (Utc::now() + ChronoDuration::seconds(300)).to_rfc3339(),
            last_check_at: now_str.clone(),
            updated_at: now_str,
            end_reason: None,
        };
        j.append(
            "child-fin",
            HistoryEvent::HeartbeatUpserted {
                heartbeat: Box::new(hb_child),
            },
        )
        .unwrap();
        // Inject write failure on the durable ending write triggered by finalize_subtree.
        j.fail_next_heartbeat_appends = 1;
    }
    session
        .control
        .finalize_subtree("root", "child-fin")
        .unwrap();
    // Terminal intent must already be installed even though the durable ending write failed.
    assert_eq!(
        session
            .control
            .journal
            .lock()
            .unwrap()
            .pending_heartbeat_end("hb-child-fin"),
        Some((HeartbeatStatus::Ended, "agent finalizing"))
    );
    // Simulate finalization completing -> AgentFinalized removes `finalizing` and child becomes "done".
    {
        let mut j = session.control.journal.lock().unwrap();
        j.append("child-fin", HistoryEvent::AgentFinalized).unwrap();
        assert!(!j.finalizing.contains("child-fin"));
    }
    session.control.agent_status("child-fin", "done").unwrap();
    // Even past next_fire_at on a resumable "done" child, hb-child-fin MUST NOT fire or enqueue mail;
    // once storage recovered, it persists Ended("agent finalizing").
    let future4 = Utc::now() + ChronoDuration::seconds(310);
    session.control.process_due_heartbeats(future4);
    assert!(
        !session
            .control
            .queue
            .lock()
            .unwrap()
            .has_heartbeat_mail("child-fin")
    );
    let fin_hb = session
        .heartbeats()
        .into_iter()
        .find(|h| h.id == "hb-child-fin")
        .unwrap();
    assert_eq!(fin_hb.fired_count, 0);
    assert_eq!(fin_hb.status, HeartbeatStatus::Ended);
    assert_eq!(fin_hb.end_reason.as_deref(), Some("agent finalizing"));

    // Isolated child-queue delivery guards:
    // (a) Stale goal generation rejected against an otherwise LIVE, ACTIVE heartbeat & running child.
    // (b) Terminal owner ("killed") rejected even with the CURRENT goal generation and active on-disk heartbeat.
    {
        let mut j = session.control.journal.lock().unwrap();
        j.register(AgentRecord {
            agent_id: "child-live".into(),
            parent_id: Some("root".into()),
            agent: "explore".into(),
            model: Some("p/m".into()),
            status: "running".into(),
            created_at: Utc::now().to_rfc3339(),
            stable_prompt: String::new(),
        })
        .unwrap();
        let now_str = Utc::now().to_rfc3339();
        let hb_live = HeartbeatRecord {
            id: "hb-child-live".into(),
            agent_id: "child-live".into(),
            breadcrumb: "child-live".into(),
            label: Some("live check".into()),
            interval_secs: 300,
            max_duration_secs: 1200,
            max_count: None,
            fired_count: 0,
            status: HeartbeatStatus::Active,
            created_at: now_str.clone(),
            expires_at: (Utc::now() + ChronoDuration::seconds(1200)).to_rfc3339(),
            next_fire_at: (Utc::now() + ChronoDuration::seconds(300)).to_rfc3339(),
            last_check_at: now_str.clone(),
            updated_at: now_str,
            end_reason: None,
        };
        j.append(
            "child-live",
            HistoryEvent::HeartbeatUpserted {
                heartbeat: Box::new(hb_live),
            },
        )
        .unwrap();
        assert!(j.heartbeat_is_live("hb-child-live"));
    }
    // (a) Stale generation ONLY (hb-child-live is Active & live, child-live is running).
    {
        let stale_gen = session.control.heartbeat_epoch().saturating_sub(1);
        let hist_before = session
            .control
            .journal
            .lock()
            .unwrap()
            .histories
            .get("child-live")
            .map_or(0, Vec::len);
        session.control.queue.lock().unwrap().push_heartbeat_mail(
            "child-live",
            "Heartbeat check-in (hb-child-live, 1, 900s left)".into(),
            "hb-child-live".into(),
            stale_gen,
        );
        let delivered = session
            .control
            .deliver_queue("child-live", true, Some(&CancellationToken::new()), || {
                Ok(())
            })
            .unwrap();
        assert!(
            !delivered,
            "stale-generation queued mail must be dropped even for an otherwise live heartbeat"
        );
        assert!(
            !session
                .control
                .queue
                .lock()
                .unwrap()
                .has_heartbeat_mail("child-live")
        );
        let hist_after = session
            .control
            .journal
            .lock()
            .unwrap()
            .histories
            .get("child-live")
            .map_or(0, Vec::len);
        assert_eq!(hist_before, hist_after);
    }
    // (b) Terminal owner ("killed") with CURRENT generation and an active heartbeat + queued
    //     mail present in Control::queue (proving commit_heartbeat_mail_guarded's owner check
    //     non-vacuously drops it without committing any Message to child history).
    {
        session
            .control
            .agent_status("child-live", "killed")
            .unwrap();
        let cur_gen = session.control.heartbeat_epoch();
        let now_str = Utc::now().to_rfc3339();
        let hb_killed = HeartbeatRecord {
            id: "hb-child-killed".into(),
            agent_id: "child-live".into(),
            breadcrumb: "child-live".into(),
            label: Some("killed check".into()),
            interval_secs: 300,
            max_duration_secs: 1200,
            max_count: None,
            fired_count: 0,
            status: HeartbeatStatus::Active,
            created_at: now_str.clone(),
            expires_at: (Utc::now() + ChronoDuration::seconds(1200)).to_rfc3339(),
            next_fire_at: (Utc::now() + ChronoDuration::seconds(300)).to_rfc3339(),
            last_check_at: now_str.clone(),
            updated_at: now_str,
            end_reason: None,
        };
        {
            let mut j = session.control.journal.lock().unwrap();
            j.append(
                "child-live",
                HistoryEvent::HeartbeatUpserted {
                    heartbeat: Box::new(hb_killed),
                },
            )
            .unwrap();
            assert!(j.heartbeat_is_live("hb-child-killed"));
        }
        session.control.queue.lock().unwrap().push_heartbeat_mail(
            "child-live",
            "Heartbeat check-in (hb-child-killed, 1, 900s left)".into(),
            "hb-child-killed".into(),
            cur_gen,
        );
        assert!(
            session
                .control
                .queue
                .lock()
                .unwrap()
                .has_heartbeat_mail("child-live"),
            "mail must be queued right before deliver_queue"
        );
        let hist_before = session
            .control
            .journal
            .lock()
            .unwrap()
            .histories
            .get("child-live")
            .map_or(0, Vec::len);
        let delivered = session
            .control
            .deliver_queue("child-live", true, Some(&CancellationToken::new()), || {
                Ok(())
            })
            .unwrap();
        assert!(
            !delivered,
            "queued heartbeat mail for a killed child must be dropped even with current generation"
        );
        assert!(
            !session
                .control
                .queue
                .lock()
                .unwrap()
                .has_heartbeat_mail("child-live")
        );
        let hist_after = session
            .control
            .journal
            .lock()
            .unwrap()
            .histories
            .get("child-live")
            .map_or(0, Vec::len);
        assert_eq!(hist_before, hist_after);
        // Retire this fixture's heartbeat so section 5's write-failure injection targets only hb_root_id.
        session.control.end_agent_heartbeats(
            "child-live",
            HeartbeatStatus::Stopped,
            "agent killed",
        );
    }

    // 5. Root drain_mail(false) (compaction) + /goal clear invalidates heartbeat-derived
    //    root_mail_pending while preserving unrelated non-heartbeat root mail, AND failed
    //    root firing write enforces backoff (not 50ms spin).
    let hb_root_id = {
        let st = session.state.lock().await;
        let out: Value = serde_json::from_str(
            &call_tool(
                &st,
                "heartbeat",
                json!({"action": "set", "intervalSecs": 300, "maxDurationSecs": 1200, "label": "root drain check"}),
            )
            .await
            .unwrap(),
        )
        .unwrap();
        out["heartbeatId"].as_str().unwrap().to_owned()
    };
    let future5 = Utc::now() + ChronoDuration::seconds(310);
    // First test injected write failure on root firing -> backoff ~5s.
    {
        session
            .control
            .journal
            .lock()
            .unwrap()
            .fail_next_heartbeat_appends = 1;
    }
    let fire_backoff = session
        .control
        .process_due_heartbeats(future5)
        .expect("failed root fire must return retry backoff");
    let retry_deadline = session
        .control
        .heartbeat_backoff
        .lock()
        .unwrap()
        .get(&hb_root_id)
        .copied()
        .expect("failed root fire must record retry deadline");
    assert!(
        retry_deadline >= future5 + ChronoDuration::seconds(4)
            && fire_backoff >= std::time::Duration::from_secs(3),
        "failed root fire must back off ~5s past now, got deadline={retry_deadline} wait={fire_backoff:?}"
    );
    // Clear backoff and let root heartbeat fire cleanly.
    session
        .control
        .heartbeat_backoff
        .lock()
        .unwrap()
        .remove(&hb_root_id);
    session.control.process_due_heartbeats(future5);
    assert!(session.control.root_mail_pending());
    // Compaction drains root heartbeat mail with answering=false -> root_mail_pending stays true.
    {
        let st = session.state.lock().await;
        st.drain_mail(false).unwrap();
    }
    assert!(session.control.root_mail_pending());
    // /goal clear invalidates the heartbeat-only taken mail -> root_mail_pending becomes false!
    {
        let mut g3 = run.clone();
        g3.id = "g3".into();
        g3.transition("cleared", None);
        session.control.save_goal(g3).unwrap();
    }
    assert!(
        !session.control.root_mail_pending(),
        "heartbeat-only mail drained during compaction must not trigger a post-clear root turn"
    );
    // Now verify unrelated non-heartbeat mail drained during compaction IS preserved across /goal clear!
    {
        session
            .control
            .journal
            .lock()
            .unwrap()
            .append(
                "root",
                HistoryEvent::Message {
                    from: "worker".into(),
                    to: "root".into(),
                    text: "unrelated worker update".into(),
                },
            )
            .unwrap();
        let st = session.state.lock().await;
        st.drain_mail(false).unwrap();
    }
    {
        let mut g4 = run.clone();
        g4.id = "g4".into();
        g4.transition("cleared", None);
        session.control.save_goal(g4).unwrap();
    }
    assert!(
        session.control.root_mail_pending(),
        "unrelated non-heartbeat root mail must remain pending across /goal clear"
    );
    session.control.set_mail_taken(false);

    // 6. Active heartbeat ends cleanly on Session::shutdown() and stays ended after resume.
    assert_eq!(finish(session.send("third post-goal turn")).await, None);
    let hb3_id = {
        let st = session.state.lock().await;
        let out: Value = serde_json::from_str(
            &call_tool(
                &st,
                "heartbeat",
                json!({"action": "set", "intervalSecs": 300, "maxDurationSecs": 1200, "label": "shutdown check"}),
            )
            .await
            .unwrap(),
        )
        .unwrap();
        out["heartbeatId"].as_str().unwrap().to_owned()
    };
    assert_eq!(session.active_heartbeat_count(), 1);
    session.shutdown().await.unwrap();

    let resumed = Session::resume(store, &sid, Default::default()).unwrap();
    assert_eq!(resumed.active_heartbeat_count(), 0);
    assert!(
        !resumed
            .control
            .journal
            .lock()
            .unwrap()
            .has_pending_heartbeat_mail("root")
    );
    let hb3 = resumed
        .heartbeats()
        .into_iter()
        .find(|h| h.id == hb3_id)
        .unwrap();
    assert_eq!(hb3.status, HeartbeatStatus::Ended);
    assert_eq!(hb3.end_reason.as_deref(), Some("session ended"));
    let _ = resumed.shutdown().await;
}
