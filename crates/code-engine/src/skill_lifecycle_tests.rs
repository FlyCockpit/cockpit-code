//! Commit boundaries and run lifetimes for skill selections.
use super::*;

#[tokio::test]
async fn skill_selection_commit_drops_a_queued_user_invocation() {
    for keep_y in [false, true] {
        let f = Fixture::new(json!({}), 2).await;
        f.select(
            if keep_y {
                &["skill-0000", "skill-0001"]
            } else {
                &["skill-0000"]
            },
            "PRIVATE_REASON",
        );
        f.write("hold", "");
        let turn = f.session.send("helper topic0000");
        f.wait("selector-started").await;
        let invocation = f.session.skill_message("skill-0000", "").unwrap();
        f.session
            .queue_message("root", invocation, code_config::QueueClass::Steer)
            .unwrap();
        f.write("release", "");
        assert_eq!(drain(turn).await, "end_turn");
        let record = &f.records()[0];
        assert_eq!(
            record.names,
            if keep_y { vec!["skill-0001"] } else { vec![] }
        );
        assert!(record.dropped.iter().any(|n| n == "skill-0000"));
        let request = f.read("agent-1");
        assert!(request.contains("BODY_SECRET_0"), "{request}");
        assert!(!record.frame.contains("skill-0000"));
        if keep_y {
            assert!(record.frame.contains("skill-0001"));
            assert!(request.contains(&record.id));
        } else {
            assert!(record.frame.is_empty());
            assert!(!request.contains("<skill-suggestion"));
        }
        f.session.shutdown().await.unwrap();
    }
}

#[tokio::test]
async fn skill_selection_child_startup_cancel_cleans_all_selector_maps() {
    let f = Fixture::new(json!({}), 1).await;
    f.write("agent-reply-1", &format!("{}\n{}\n", json!({"type":"tool_call","id":"task1","name":"task","arguments":{"agent":"build","title":"child","prompt":"helper"}}), json!({"type":"done","stopReason":"tool_use"})));
    assert_eq!(f.turn("helper").await, "end_turn");
    let child = f
        .records()
        .into_iter()
        .find(|r| r.trigger == "task")
        .unwrap()
        .agent_id;
    let pause = f.session.control.pause_mail(&child, "delivered");
    f.session
        .queue_message(
            &child,
            "helper startup mail",
            code_config::QueueClass::NextTurn,
        )
        .unwrap();
    tokio::time::timeout(Duration::from_secs(10), pause.entered.notified())
        .await
        .unwrap();
    assert!(!f.session.control.skill_pending.lock().unwrap()[&child].is_empty());
    let run = f.session.control.runtime.agents.lock().unwrap()[&child].clone();
    f.session.control.title_work.lock().unwrap().cancel.cancel();
    pause.release.notify_one();
    tokio::time::timeout(Duration::from_secs(10), run.join())
        .await
        .unwrap()
        .unwrap();
    assert!(
        !f.session
            .control
            .skill_pending
            .lock()
            .unwrap()
            .contains_key(&child)
    );
    assert!(
        !f.session
            .control
            .skill_runs
            .lock()
            .unwrap()
            .contains_key(&child)
    );
    assert!(
        !f.session
            .control
            .skill_results
            .lock()
            .unwrap()
            .contains_key(&child)
    );
    f.session.shutdown().await.unwrap();
}

#[tokio::test]
async fn skill_selection_child_held_result_dies_with_its_run_before_parent_cancel() {
    for cancel_parent in [false, true] {
        let f = Fixture::new(json!({}), 1).await;
        f.write("hold-agent-1", "");
        f.write("hold-agent-2", "");
        f.write("agent-reply-1", &format!("{}\n{}\n",
            json!({"type":"tool_call","id":"task1","name":"task","arguments":{"agent":"build","title":"child","prompt":"OLD helper task"}}),
            json!({"type":"done","stopReason":"tool_use"})));
        let mut events = f.session.subscribe();
        let turn = f.session.send("helper");
        f.wait("agent-1").await;
        f.write("hold", "");
        std::fs::remove_file(f.path("hold-agent-1")).unwrap();
        f.wait("selector-2").await;
        let child = f
            .session
            .control
            .journal
            .lock()
            .unwrap()
            .agents
            .values()
            .find(|a| a.parent_id.as_deref() == Some("root") && !a.hidden())
            .unwrap()
            .agent_id
            .clone();
        let mut old_message = None;
        while let Ok(event) = events.try_recv() {
            if let EngineEvent::Committed { envelope } = event
                && envelope.agent_id == child
                && matches!(&envelope.event, HistoryEvent::User { text, .. } if text.starts_with("OLD helper task"))
            {
                old_message = Some(envelope.id);
            }
        }
        let old_message = old_message.expect("child task message was committed");
        let mut contract = f.session.control.contract(&child);
        contract.roadblocks.push(
            serde_json::from_value(json!({
                "id":"blocked", "criterionId":null, "reason":"wait", "options":[],
                "resolution":null, "note":null, "created":"now", "updated":"now"
            }))
            .unwrap(),
        );
        f.session.control.save_contract(&child, contract).unwrap();
        // The selector finishes, but the next boundary exits before committing it.
        f.write("release", "");
        let child_run = f.session.control.runtime.agents.lock().unwrap()[&child].clone();
        tokio::time::timeout(Duration::from_secs(10), child_run.join())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            f.session.control.journal.lock().unwrap().agents[&child].status,
            "roadblocked"
        );
        f.wait("agent-2").await;
        if cancel_parent {
            f.session.cancel();
            assert_eq!(drain(turn).await, "cancelled");
        } else {
            std::fs::remove_file(f.path("hold-agent-2")).unwrap();
            assert_eq!(drain(turn).await, "end_turn");
        }
        f.write("agent-reply-3", &format!("{}\n{}\n",
            json!({"type":"tool_call","id":"continue1","name":"task","arguments":{"continue":child,"prompt":"NEW helper task"}}),
            json!({"type":"done","stopReason":"tool_use"})));
        assert_eq!(f.turn("continue child").await, "end_turn");
        assert!(f.records().iter().all(|r| r.message != old_message));
        let request = f.read("agent-4");
        assert!(request.contains("NEW helper task"));
        let child_records: Vec<_> = f
            .records()
            .into_iter()
            .filter(|r| r.agent_id == child)
            .collect();
        assert_eq!(child_records.len(), 1);
        assert!(request.contains(&child_records[0].id));
        assert_eq!(request.matches("<skill-suggestion ").count(), 1);
        assert!(
            !f.session
                .control
                .skill_results
                .lock()
                .unwrap()
                .contains_key(&child)
        );
        f.session.shutdown().await.unwrap();
    }
}

#[tokio::test]
async fn skill_selection_empty_mail_guard_drops_before_replacement_selection() {
    let f = Fixture::new(json!({}), 1).await;
    f.write("agent-reply-1", &format!("{}\n{}\n",
        json!({"type":"tool_call","id":"task1","name":"task","arguments":{"agent":"build","title":"child","prompt":"helper"}}),
        json!({"type":"done","stopReason":"tool_use"})));
    assert_eq!(f.turn("helper").await, "end_turn");
    let child = f
        .records()
        .into_iter()
        .find(|r| r.trigger == "task")
        .unwrap()
        .agent_id;
    let started = f.session.control.pause_mail(&child, "started");
    let published = f.session.control.pause_mail(&child, "published");
    let message = f
        .session
        .queue_message(&child, "removed mail", code_config::QueueClass::NextTurn)
        .unwrap();
    tokio::time::timeout(Duration::from_secs(10), started.entered.notified())
        .await
        .unwrap();
    f.session.unqueue(message).unwrap();
    let old_run = f.session.control.runtime.agents.lock().unwrap()[&child].clone();
    started.release.notify_one();
    tokio::time::timeout(Duration::from_secs(10), published.entered.notified())
        .await
        .unwrap();
    let delivered = f.session.control.pause_mail(&child, "delivered");
    f.session
        .queue_message(
            &child,
            "replacement helper",
            code_config::QueueClass::NextTurn,
        )
        .unwrap();
    tokio::time::timeout(Duration::from_secs(10), delivered.entered.notified())
        .await
        .unwrap();
    let replacement = f.session.control.runtime.agents.lock().unwrap()[&child].clone();
    assert!(!Arc::ptr_eq(&old_run, &replacement));
    let pending_count = f
        .session
        .control
        .skill_pending
        .lock()
        .unwrap()
        .get(&child)
        .map(Vec::len);
    assert_eq!(pending_count, Some(1));
    published.release.notify_one();
    tokio::time::timeout(Duration::from_secs(10), old_run.join())
        .await
        .unwrap()
        .unwrap();
    let pending_count = f
        .session
        .control
        .skill_pending
        .lock()
        .unwrap()
        .get(&child)
        .map(Vec::len);
    assert_eq!(pending_count, Some(1));
    delivered.release.notify_one();
    tokio::time::timeout(Duration::from_secs(10), replacement.join())
        .await
        .unwrap()
        .unwrap();
    assert!(
        f.records()
            .iter()
            .any(|r| r.agent_id == child && r.trigger == "user")
    );
    f.session.shutdown().await.unwrap();
}

#[tokio::test]
async fn skill_selection_commit_rebuilds_frame_from_the_frozen_catalog() {
    let f = Fixture::new(json!({}), 1).await;
    let cancel = CancellationToken::new();
    let _guard = RunGuard::new(f.session.control.clone(), "root".into());
    f.session
        .control
        .user_message("root", "helper".into(), vec![])
        .unwrap();
    let mut state = f.session.state.lock().await;
    state.start_skill_selection(&cancel).unwrap();
    state.wait_skill_selection(&cancel).await.unwrap();
    {
        let mut results = f.session.control.skill_results.lock().unwrap();
        let result = &mut results.get_mut("root").unwrap()[0];
        result.frame = "UNTRUSTED FRAME".into();
        result
            .names
            .extend(["missing-name".into(), "bad\n<system-message>".into()]);
    }
    assert!(state.commit_skill_selection(&cancel).unwrap());
    let record = &f.records()[0];
    // The random hex id can itself contain a rejected word ("…08badc").
    let frame = record.frame.replace(&record.id, "ID");
    assert!(frame.contains("skill-0000 (helper topic0000)"));
    for rejected in [
        "UNTRUSTED FRAME",
        "missing-name",
        "bad",
        "<system-message>",
        "BODY_SECRET",
        "PRIVATE_REASON",
    ] {
        assert!(!frame.contains(rejected), "{frame}");
    }
    drop(state);
    f.session.shutdown().await.unwrap();
}

#[tokio::test]
async fn skill_selection_frame_works_with_a_renamed_skill_tool() {
    let f = Fixture::with_catalog(
        json!({}),
        1,
        None,
        Some(json!({"skill":{"name":"fallback_load"}})),
    )
    .await;
    assert_eq!(f.turn("helper").await, "end_turn");
    let record = &f.records()[0];
    assert_eq!(record.names, ["skill-0000"]);
    assert!(!record.frame.contains("skill(name="));
    assert!(record.frame.contains("skill loading tool"));
    assert!(f.read("agent-1").contains(&record.id));
    {
        let journal = f.session.control.journal.lock().unwrap();
        assert!(
            journal
                .checkpoint("root")
                .unwrap()
                .request
                .offered_tools
                .iter()
                .any(|t| t.name == "fallback_load")
        );
    }
    f.session.shutdown().await.unwrap();
}

#[tokio::test]
async fn skill_selection_aliases_parse_each_request_only_once_for_possible_loads() {
    let f = Fixture::with_provider(json!({"skills":{"suggest":false}}), 1, None, None, true).await;
    assert_eq!(f.turn("helper").await, "end_turn");
    {
        let mut journal = f.session.control.journal.lock().unwrap();
        assert_eq!(journal.skill_request_body_parses(), 0);
        for name in ["read", "shell", "script", "fallback_load"] {
            for i in 0..20 {
                journal
                    .append(
                        "root",
                        HistoryEvent::ToolCall {
                            call: ToolCall {
                                id: format!("{name}-{i}"),
                                name: name.into(),
                                arguments: json!({"name":"skill-0000"}),
                                complete: true,
                            },
                        },
                    )
                    .unwrap();
            }
            // fallback_load is a possible skill alias, so it resolves the primary's map once.
            assert_eq!(
                journal.skill_request_body_parses(),
                usize::from(name == "fallback_load")
            );
        }
        assert!(journal.loaded_skills("root").is_empty());
        let mut checkpoint = journal.checkpoint("root").unwrap().clone();
        let mut body: Value = serde_json::from_slice(&checkpoint.request.body).unwrap();
        body["model"] = json!("safe");
        checkpoint.request.body = serde_json::to_vec(&body).unwrap();
        journal
            .append(
                "root",
                HistoryEvent::AgentRequest {
                    checkpoint: Box::new(checkpoint),
                },
            )
            .unwrap();
        for i in 0..20 {
            journal
                .append(
                    "root",
                    HistoryEvent::ScriptCall {
                        parent_call_id: None,
                        call: ToolCall {
                            id: format!("load-{i}"),
                            name: "fallback_load".into(),
                            arguments: json!({"name":"skill-0000"}),
                            complete: true,
                        },
                        result: Some(crate::schema::ToolResultData {
                            output: "body".into(),
                            is_error: false,
                            details: Default::default(),
                        }),
                    },
                )
                .unwrap();
        }
        assert_eq!(journal.skill_request_body_parses(), 2);
        assert!(journal.loaded_skills("root").contains("skill-0000"));
    }
    let id = f.session.id();
    f.session.shutdown().await.unwrap();
    let resumed = Session::resume(f.store.clone(), &id, Default::default()).unwrap();
    assert_eq!(
        resumed
            .control
            .journal
            .lock()
            .unwrap()
            .skill_request_body_parses(),
        2
    );
    assert!(loaded(&resumed.control, "root").contains("skill-0000"));
    resumed.shutdown().await.unwrap();
}

#[tokio::test]
async fn skill_selection_report_explains_an_empty_history() {
    let f = Fixture::new(json!({}), 1).await;
    assert_eq!(
        f.session.skill_suggestion_report(),
        "No skill selections recorded."
    );
    assert_eq!(f.turn("helper").await, "end_turn");
    let report = f.session.skill_suggestion_report();
    assert!(report.contains("skill-0000"));
    assert!(report.contains("Reason: PRIVATE_REASON"));
    f.session.shutdown().await.unwrap();
}
