use super::*;

fn goal_draft() -> code_engine::GoalRun {
    serde_json::from_value(json!({
        "id":"original", "contract":code_engine::goal::GoalContract::default(),
        "disposition":"paused", "phase":"draft", "pauseReason":"approval",
        "policy":code_config::GoalConfig::default(), "model":"test/model", "effort":null,
        "modelConfig":{}, "turns":0, "tokens":0,
        "costUsd":0.0, "activeSeconds":0.0, "noProgressTurns":0, "reviewRounds":0,
        "gapFingerprint":null, "repeatedGapRounds":0, "usageResumes":0,
        "gaps":[], "nextStep":null, "history":[], "baselineTokens":0, "baselineUsd":0.0,
        "unknownCostCalls":0, "baselineUnknownCostCalls":0,
        "caching":code_config::PromptCaching::default()
    }))
    .unwrap()
}

#[test]
fn goal_dialog_only_resolves_the_same_pending_draft() {
    let mut goal = goal_draft();
    assert!(matches_goal_draft(Some("original"), Some(&goal)));
    assert!(!matches_goal_draft(None, Some(&goal)));
    assert!(!matches_goal_draft(Some("original"), None));
    goal.id = "replacement".into();
    assert!(!matches_goal_draft(Some("original"), Some(&goal)));
    goal.id = "original".into();
    goal.disposition = "cleared".into();
    assert!(!matches_goal_draft(Some("original"), Some(&goal)));
    goal.disposition = "running".into();
    goal.phase = "executing".into();
    assert!(!matches_goal_draft(Some("original"), Some(&goal)));
    goal.disposition = "paused".into();
    assert!(!matches_goal_draft(Some("original"), Some(&goal)));
}

struct TestDir(PathBuf);
impl Drop for TestDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn approval_session(command: bool) -> (TestDir, Arc<AcpSession>, mpsc::UnboundedReceiver<String>) {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let root = TestDir(std::env::temp_dir().join(format!(
        "code-acp-approval-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    )));
    let config = root.0.join("config");
    std::fs::create_dir_all(&config).unwrap();
    std::fs::write(
        config.join("config.json"),
        r#"{"skills":{"suggest":false}}"#,
    )
    .unwrap();
    if command {
        std::fs::create_dir(config.join("providers")).unwrap();
        std::fs::write(config.join("providers/p.json"), json!({
            "type":"command", "command":{
                "argv":["sh", "-c", r#"printf '%s\n' '{"type":"tool_call","id":"call","name":"shell","arguments":{"command":"true"}}' '{"type":"done","stopReason":"tool_use"}'"#],
                "output":"jsonl",
            },
            "models":{"m":{"capabilities":{"output":["text"],"tools":true}}},
        }).to_string()).unwrap();
    }
    let store = ConfigStore::load(code_config::Directories {
        config,
        data: root.0.join("data"),
        cache: root.0.join("cache"),
    })
    .unwrap();
    let session = Session::create(
        store.clone(),
        root.0.clone(),
        code_engine::SessionOptions {
            model: command.then(|| "p/m".into()),
            ..Default::default()
        },
    )
    .unwrap();
    session.set_mode(PermissionMode::Manual).unwrap();
    let (tx, frames) = mpsc::unbounded_channel();
    let acp = Arc::new(AcpSession {
        acp_id: session.id(),
        session,
        store,
        out: Arc::new(Out::new(tx)),
        caps: ClientCaps::default(),
        state: Mutex::new(State::default()),
        stop: tokio::sync::Notify::new(),
    });
    (root, acp, frames)
}

#[cfg(unix)]
fn start_call(acp: &Arc<AcpSession>, view: &mut View, cwd: &Path) {
    acp.event(
        view,
        cwd,
        EngineEvent::ToolStart {
            call: serde_json::from_value(
                json!({"id":"call","name":"shell","arguments":{},"complete":true}),
            )
            .unwrap(),
        },
    );
}

#[cfg(unix)]
fn end_call(acp: &Arc<AcpSession>, view: &mut View, cwd: &Path, is_error: bool) {
    acp.event(
        view,
        cwd,
        EngineEvent::ToolEnd {
            id: "call".into(),
            name: "shell".into(),
            output: "done".into(),
            is_error,
            details: Default::default(),
        },
    );
}

fn next_status(frames: &mut mpsc::UnboundedReceiver<String>) -> String {
    let frame: Value = serde_json::from_str(&frames.try_recv().unwrap()).unwrap();
    frame["params"]["update"]["status"].as_str().unwrap().into()
}

#[cfg(unix)]
#[tokio::test]
async fn successful_approval_resumes_only_before_tool_end() {
    for end_first in [false, true] {
        for is_error in [false, true] {
            let (root, acp, mut frames) = approval_session(true);
            let mut events = acp.session.send("run true");
            let req = tokio::time::timeout(std::time::Duration::from_secs(10), async {
                while let Some(event) = events.recv().await {
                    if let EngineEvent::ApprovalRequest { request } = event {
                        return request;
                    }
                }
                panic!("turn ended without an approval");
            })
            .await
            .expect("approval was not requested");
            let mut view = View::default();
            start_call(&acp, &mut view, &root.0);
            assert_eq!(next_status(&mut frames), "in_progress");
            // What `approve` records when it sends the permission request.
            acp.state.lock().unwrap().approving.insert("call".into());
            if end_first {
                end_call(&acp, &mut view, &root.0, is_error);
            }
            acp.resolve_approval(&req, ApprovalDecision::Once, false, "call");
            {
                // Resolution forgets the call, so the sets stay bounded.
                let state = acp.state.lock().unwrap();
                assert!(state.approving.is_empty() && state.terminal_calls.is_empty());
            }
            assert!(
                acp.session
                    .respond_approval(&req.id, ApprovalDecision::Once)
                    .is_err()
            );
            if !end_first {
                assert_eq!(next_status(&mut frames), "in_progress");
                end_call(&acp, &mut view, &root.0, is_error);
            }
            assert_eq!(
                next_status(&mut frames),
                if is_error { "failed" } else { "completed" }
            );
            assert!(frames.try_recv().is_err());
            // Calls without a pending approval are never recorded.
            assert!(acp.state.lock().unwrap().terminal_calls.is_empty());
            // Backends may reuse ids in a later turn.
            start_call(&acp, &mut view, &root.0);
            assert_eq!(next_status(&mut frames), "in_progress");
            acp.approval_status("call", false, true);
            assert_eq!(next_status(&mut frames), "in_progress");
            acp.session.shutdown().await.unwrap();
        }
    }
}

#[tokio::test]
async fn retired_approval_fails_only_synthetic_cards() {
    let (_root, acp, mut frames) = approval_session(false);
    let req: ApprovalRequest = serde_json::from_value(json!({
        "id":"retired", "callId":"call", "agentId":"root", "breadcrumb":"root",
        "tool":"shell", "requested":{}, "resolved":{}, "reason":"approval"
    }))
    .unwrap();
    for synthetic in [false, true] {
        for decision in [
            ApprovalDecision::Once,
            ApprovalDecision::Retry,
            ApprovalDecision::Deny {
                feedback: "no".into(),
            },
        ] {
            let again = matches!(decision, ApprovalDecision::Retry);
            if !synthetic {
                acp.state.lock().unwrap().approving.insert("call".into());
            }
            acp.resolve_approval(&req, decision, synthetic, "call");
            if again {
                // The question was over before the engine refused.
                let shown = if synthetic {
                    "completed"
                } else {
                    "in_progress"
                };
                assert_eq!(next_status(&mut frames), shown);
            }
            if synthetic {
                assert_eq!(next_status(&mut frames), "failed");
            }
            assert!(frames.try_recv().is_err());
            assert!(acp.state.lock().unwrap().approving.is_empty());
        }
    }
    acp.session.shutdown().await.unwrap();
}

#[test]
fn an_unavailable_safety_model_offers_retry_and_manual() {
    let options = |unavailable: bool| {
        let req: ApprovalRequest = serde_json::from_value(json!({
            "id":"a", "callId":"call", "agentId":"root", "breadcrumb":"root", "tool":"shell",
            "requested":{}, "resolved":{}, "reason":"no model",
            "safetyUnavailable":unavailable
        }))
        .unwrap();
        mapping::approval_options(&req)
    };
    assert_eq!(options(false).len(), 2);
    let offered = options(true);
    let chosen =
        |i: usize| json!({"outcome":{"outcome":"selected", "optionId":offered[i]["optionId"]}});
    assert_eq!(offered[1]["optionId"], mapping::DENY);
    assert!(matches!(
        mapping::approval_decision(&chosen(2)),
        ApprovalDecision::Retry
    ));
    assert!(mapping::manual_approvals(&chosen(3)));
    assert!(!mapping::manual_approvals(&chosen(2)));
    // Neither allows anything.
    assert!(offered[2..].iter().all(|o| o["kind"] == "reject_once"));
}

#[tokio::test]
async fn an_approval_the_engine_decided_stops_asking_the_client() {
    let (root, acp, mut frames) = approval_session(false);
    let cwd = root.0.clone();
    let mut view = View::default();
    let req: ApprovalRequest = serde_json::from_value(json!({
        "id":"a", "callId":"call", "agentId":"child", "breadcrumb":"child",
        "tool":"shell", "requested":{}, "resolved":{}, "reason":"approval"
    }))
    .unwrap();
    acp.event(
        &mut view,
        &cwd,
        EngineEvent::ApprovalRequest { request: req },
    );
    assert_eq!(next_status(&mut frames), "pending");
    tokio::task::yield_now().await;
    assert!(frames.try_recv().unwrap().contains("request_permission"));
    acp.retire_approval("a", false);
    assert_eq!(next_status(&mut frames), "failed");
    tokio::task::yield_now().await;
    assert_eq!(acp.out.waiting(), 0);
    acp.session.shutdown().await.unwrap();
}

#[test]
fn question_forms_keep_structured_ids_and_answer_types() {
    let q: QuestionRecord = serde_json::from_value(json!({
        "id":"set", "asker":"root", "recipient":null, "breadcrumb":"root", "text":"summary", "answer":null, "note":null,
        "questions":[{"id":"where", "text":"Where?", "kind":"text"},
            {"id":"proceed", "text":"Proceed?", "kind":"boolean"}]
    })).unwrap();
    let schema = mapping::elicitation_schema(&q.questions);
    assert_eq!(schema["properties"]["where"]["type"], "string");
    let answers =
        mapping::elicitation_answers(&q.questions, &json!({"where":"Here", "proceed":true}));
    assert_eq!(answers[0].id, "where");
    assert_eq!(answers[0].text.as_deref(), Some("Here"));
    assert_eq!(answers[1].boolean, Some(true));
    assert!(
        mapping::elicitation_answers(&q.questions, &json!({}))
            .iter()
            .all(|a| a.skipped)
    );
}

#[tokio::test]
async fn acp_models_coexist_with_colliding_provider_and_hint_on_bare_harness_ids() {
    let root = TestDir(
        std::env::temp_dir().join(format!("code-acp-harness-collision-{}", std::process::id())),
    );
    let config = root.0.join("config");
    std::fs::create_dir_all(config.join("providers")).unwrap();
    std::fs::write(
        config.join("providers/copilot.json"),
        json!({
            "label": "GitHub Copilot (subscription)",
            "type": "command",
            "command": { "argv": ["false"], "output": "jsonl" },
            "models": {
                "native-m": { "capabilities": { "input": ["text"], "output": ["text"], "tools": true } }
            }
        })
        .to_string(),
    )
    .unwrap();
    std::fs::write(
        config.join("config.json"),
        json!({
            "skills": { "suggest": false },
            "harnesses": {
                "enabled": true,
                "copilot": { "enabled": true, "models": ["Fast", "fast"] }
            }
        })
        .to_string(),
    )
    .unwrap();
    let store = ConfigStore::load(code_config::Directories {
        config,
        data: root.0.join("data"),
        cache: root.0.join("cache"),
    })
    .unwrap();
    let session = Session::create(store.clone(), root.0.clone(), Default::default()).unwrap();
    let (tx, _frames) = mpsc::unbounded_channel();
    let acp = AcpSession {
        acp_id: session.id(),
        session,
        store,
        out: Arc::new(Out::new(tx)),
        caps: ClientCaps::default(),
        state: Mutex::new(State::default()),
        stop: tokio::sync::Notify::new(),
    };

    let models = acp.models();
    assert!(
        models.iter().any(|(id, _)| id == "copilot/native-m"),
        "{models:?}"
    );
    assert!(
        models.iter().any(|(id, _)| id == "harness:copilot/Fast"),
        "{models:?}"
    );
    assert!(
        models.iter().any(|(id, _)| id == "harness:copilot/fast"),
        "{models:?}"
    );

    // Bare missing-provider harness ID gets canonical hint.
    let err_missing = acp
        .set_config("model", "claude/claude-opus-4-6")
        .unwrap_err();
    assert!(
        err_missing
            .message
            .contains("did you mean harness:claude/claude-opus-4-6?"),
        "{}",
        err_missing.message
    );

    // Bare colliding-provider missing-model ID gets canonical hint.
    let err_colliding = acp
        .set_config("model", "copilot/only-on-harness")
        .unwrap_err();
    assert!(
        err_colliding
            .message
            .contains("did you mean harness:copilot/only-on-harness?"),
        "{}",
        err_colliding.message
    );

    // Canonical selection succeeds.
    acp.set_config("model", "harness:copilot/Fast").unwrap();
    assert_eq!(acp.model().as_deref(), Some("harness:copilot/Fast"));

    acp.session.shutdown().await.unwrap();
}

#[tokio::test]
async fn repeated_tool_start_emits_tool_call_update_and_preserves_notes() {
    let (root, acp, mut frames) = approval_session(false);
    let mut view = View::default();

    // First ToolStart opens the card with `tool_call`.
    acp.event(
        &mut view,
        &root.0,
        EngineEvent::ToolStart {
            call: serde_json::from_value(json!({
                "id": "hc-1",
                "name": "harness.edit",
                "arguments": { "title": "Edit file", "kind": "edit" },
                "complete": true
            }))
            .unwrap(),
        },
    );
    let first: Value = serde_json::from_str(&frames.try_recv().unwrap()).unwrap();
    assert_eq!(first["params"]["update"]["sessionUpdate"], "tool_call");
    assert_eq!(first["params"]["update"]["toolCallId"], "hc-1");
    assert_eq!(first["params"]["update"]["title"], "Edit file");
    assert_eq!(first["params"]["update"]["kind"], "edit");

    // Attach a safety-review note to the active card.
    view.review(&acp.out, &acp.acp_id, "hc-1".into(), "Reviewed safe".into());
    let _note_frame = frames.try_recv().unwrap();

    // Second ToolStart for the same call ID emits `tool_call_update` instead of
    // a duplicate `tool_call`, carries enriched harness title/kind/locations,
    // and preserves the review note in CallView.
    acp.event(
        &mut view,
        &root.0,
        EngineEvent::ToolStart {
            call: serde_json::from_value(json!({
                "id": "hc-1",
                "name": "harness.edit",
                "arguments": {
                    "title": "Edit src/lib.rs",
                    "kind": "edit",
                    "locations": ["src/lib.rs"],
                    "rawInput": { "path": "src/lib.rs" }
                },
                "complete": true
            }))
            .unwrap(),
        },
    );
    let second: Value = serde_json::from_str(&frames.try_recv().unwrap()).unwrap();
    assert_eq!(
        second["params"]["update"]["sessionUpdate"],
        "tool_call_update"
    );
    assert_eq!(second["params"]["update"]["toolCallId"], "hc-1");
    assert_eq!(second["params"]["update"]["title"], "Edit src/lib.rs");
    assert_eq!(second["params"]["update"]["kind"], "edit");
    assert_eq!(
        second["params"]["update"]["locations"][0]["path"],
        json!(root.0.join("src/lib.rs"))
    );

    // Finishing the call still includes the preserved review note.
    acp.event(
        &mut view,
        &root.0,
        EngineEvent::ToolEnd {
            id: "hc-1".into(),
            name: "harness.edit".into(),
            output: "Finished".into(),
            is_error: false,
            details: Default::default(),
        },
    );
    let done: Value = serde_json::from_str(&frames.try_recv().unwrap()).unwrap();
    let content_str = done["params"]["update"]["content"].to_string();
    assert!(
        content_str.contains("Reviewed safe") && content_str.contains("Finished"),
        "expected preserved note and output, got: {content_str}"
    );
    acp.session.shutdown().await.unwrap();
}
