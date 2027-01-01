//! Request ordering and frame restoration across compaction and resume.
use super::*;

fn assert_skill_request_frame(request: &str, message: &str, id: &str) {
    assert!(
        request.find(message).expect("missing message") < request.find(id).expect("missing frame"),
        "{request}"
    );
    assert_eq!(
        request
            .matches(&format!("<skill-suggestion id=\\\"{id}"))
            .count(),
        1,
        "{request}"
    );
    assert!(!request.contains("PRIVATE_REASON"));
}

#[tokio::test]
async fn skill_selection_survives_pre_request_compaction_without_a_tail() {
    let f = Fixture::new(json!({}), 1).await;
    *f.session.state.lock().await.compact_request.lock().unwrap() = Some(None);
    assert_eq!(f.turn("topic0000 UNANSWERED").await, "end_turn");
    let request = f.read("agent-1");
    let record = &f.records()[0];
    assert!(request.find("UNANSWERED").unwrap() < request.find(&record.id).unwrap());
    assert!(request.contains("skill-suggestion"), "{request}");
    assert!(request.contains(&record.id));
    assert!(!request.contains("PRIVATE_REASON"));
    let history = f.session.state.lock().await.history();
    assert!(
        history
            .iter()
            .any(|e| matches!(e, HistoryEvent::Compaction { .. }))
    );
    assert!(
        !history
            .iter()
            .any(|e| matches!(e, HistoryEvent::User { .. })),
        "the original request must have been dropped"
    );
    assert!(history.iter().any(|e| matches!(e, HistoryEvent::SkillSuggestion { suggestion } if suggestion.message == record.message)));
    f.session.shutdown().await.unwrap();
}

#[tokio::test]
async fn skill_selection_pending_results_survive_repeated_compaction_before_commit() {
    let f = Fixture::new(json!({}), 1).await;
    f.session
        .control
        .user_message("root", "helper UNANSWERED".into(), vec![])
        .unwrap();
    let cancel = CancellationToken::new();
    let (tx, _rx) = mpsc::unbounded_channel();
    let mut state = f.session.state.lock().await;
    state.start_skill_selection(&cancel).unwrap();
    state.wait_skill_selection(&cancel).await.unwrap();
    assert!(
        f.records().is_empty(),
        "selection must wait for request preparation"
    );
    for _ in 0..2 {
        assert_eq!(
            crate::compaction::tail_start(&state.history(), 0, 0),
            state.history().len()
        );
        crate::compact(&mut state, None, false, &tx, &cancel)
            .await
            .unwrap();
    }
    assert!(!f.path("agent-calls").exists());
    assert_eq!(
        crate::run(
            &mut state,
            None,
            &tx,
            &cancel,
            Arc::new(crate::CommitBarrier::default())
        )
        .await
        .unwrap(),
        "end_turn"
    );
    let request = f.read("agent-1");
    let record = f.records()[0].clone();
    assert!(request.find("UNANSWERED").unwrap() < request.find(&record.id).unwrap());
    assert!(!request.contains("PRIVATE_REASON"));
    drop(state);
    f.session.shutdown().await.unwrap();
}

#[tokio::test]
async fn skill_selection_queued_messages_commit_after_latest_message_and_compaction() {
    let f = Fixture::new(json!({}), 2).await;
    f.write("hold", "");
    f.write(
        "reply-2",
        &script_reply("select(names=['skill-0001'], reason='PRIVATE_REASON_B')"),
    );
    *f.session.state.lock().await.compact_request.lock().unwrap() = Some(None);
    let turn = f.session.send("topic0000 A");
    f.wait("selector-started").await;
    f.session
        .queue_message("root", "topic0001 B", code_config::QueueClass::Steer)
        .unwrap();
    assert!(f.records().is_empty());
    assert!(!f.path("agent-calls").exists());
    f.write("release", "");
    assert_eq!(drain(turn).await, "end_turn");
    let history = f.session.state.lock().await.history();
    assert!(
        history
            .iter()
            .any(|e| matches!(e, HistoryEvent::Compaction { .. }))
    );
    assert!(
        !history
            .iter()
            .any(|e| matches!(e, HistoryEvent::User { .. })),
        "both original queued messages must have been dropped"
    );
    let request = f.read("agent-1");
    let records = f.records();
    assert_eq!(records.len(), 2);
    assert_ne!(records[0].message, records[1].message);
    let positions: Vec<_> = records
        .iter()
        .map(|s| request.find(&s.id).expect("missing suggestion frame"))
        .collect();
    assert!(
        request.find("topic0001 B").unwrap() < positions[0],
        "{request}"
    );
    assert!(positions[0] < positions[1], "{request}");
    assert!(!request.contains("PRIVATE_REASON"));
    // Frontend pages show each id once. Overflow tests below also cover restored copies.
    let mut ids = Vec::new();
    for context in f.session.context_numbers("root") {
        for event in f.session.read_transcript_context("root", context).unwrap() {
            if let HistoryEvent::SkillSuggestion { suggestion } = event.event {
                ids.push(suggestion.id);
            }
        }
    }
    assert_eq!(ids.len(), 2);
    let id = f.session.id();
    f.session.shutdown().await.unwrap();
    let resumed = Session::resume(f.store.clone(), &id, Default::default()).unwrap();
    let ids: Vec<_> = resumed
        .context_numbers("root")
        .into_iter()
        .flat_map(|n| resumed.read_transcript_context("root", n).unwrap())
        .filter(|e| matches!(e.event, HistoryEvent::SkillSuggestion { .. }))
        .collect();
    assert_eq!(ids.len(), 2);
    resumed.shutdown().await.unwrap();
}

#[tokio::test]
async fn skill_selection_nonempty_tail_keeps_answered_exchange_before_message_and_frame() {
    let f = Fixture::new(json!({}), 1).await;
    assert_eq!(f.turn("OLDER_ANSWERED").await, "end_turn");
    let old_id = f.records()[0].id.clone();
    let conversation = |history: Vec<HistoryEvent>| {
        history
            .into_iter()
            .filter(|event| {
                matches!(
                    event,
                    HistoryEvent::User { .. }
                        | HistoryEvent::Assistant { .. }
                        | HistoryEvent::SkillSuggestion { .. }
                )
            })
            .collect::<Vec<_>>()
    };
    let retained =
        serde_json::to_value(conversation(f.session.state.lock().await.history())).unwrap();
    *f.session.state.lock().await.compact_request.lock().unwrap() = Some(None);
    assert_eq!(f.turn("LATEST_UNANSWERED").await, "end_turn");
    let new_id = f.records()[1].id.clone();
    let request = f.read("agent-2");
    let positions: Vec<_> = ["OLDER_ANSWERED", &old_id, "LATEST_UNANSWERED", &new_id]
        .into_iter()
        .map(|text| request.find(text).expect("missing retained event"))
        .collect();
    assert!(positions.windows(2).all(|p| p[0] < p[1]), "{request}");
    assert!(!request.contains("PRIVATE_REASON"));
    let history = conversation(f.session.state.lock().await.history());
    assert_eq!(
        serde_json::to_value(&history[..3]).unwrap(),
        retained,
        "the answered exchange must remain intact before the latest input"
    );
    let messages: Vec<_> = history
        .iter()
        .filter_map(|e| match e {
            HistoryEvent::User { text, .. } => Some(text.lines().next().unwrap()),
            _ => None,
        })
        .collect();
    assert_eq!(messages, ["OLDER_ANSWERED", "LATEST_UNANSWERED"]);
    // Each frame remains immediately after its message, with the older answer between exchanges.
    for (text, id) in [("OLDER_ANSWERED", old_id), ("LATEST_UNANSWERED", new_id)] {
        let at = history
            .iter()
            .position(|e| matches!(e, HistoryEvent::User {text: t,..} if t.starts_with(text)))
            .unwrap();
        assert!(
            matches!(&history[at + 1], HistoryEvent::SkillSuggestion {suggestion} if suggestion.id == id)
        );
    }
    f.session.shutdown().await.unwrap();
}

#[tokio::test]
async fn skill_selection_overflow_after_sent_request_restores_frame() {
    let f = Fixture::new(json!({}), 1).await;
    f.write(
        "agent-reply-1",
        &format!(
            "{}\n",
            json!({"type":"error","kind":"context_overflow","message":"context limit exceeded"})
        ),
    );
    assert_eq!(f.turn("OVERFLOW_UNANSWERED").await, "end_turn");
    let record = &f.records()[0];
    for n in 1..=2 {
        assert_skill_request_frame(
            &f.read(&format!("agent-{n}")),
            "OVERFLOW_UNANSWERED",
            &record.id,
        );
    }
    assert!(
        f.session
            .state
            .lock()
            .await
            .history()
            .iter()
            .any(|e| matches!(e, HistoryEvent::Compaction { .. }))
    );
    assert!(
        !f.session
            .state
            .lock()
            .await
            .history()
            .iter()
            .any(|e| matches!(e, HistoryEvent::User { .. }))
    );
    // The original and restored copies still produce one paged transcript item.
    let copies = f
        .session
        .context_numbers("root")
        .into_iter()
        .flat_map(|n| f.session.read_transcript_context("root", n).unwrap())
        .filter(|e| matches!(e.event, HistoryEvent::SkillSuggestion { .. }))
        .count();
    assert_eq!(copies, 1);
    f.session.shutdown().await.unwrap();
}

#[tokio::test]
async fn skill_selection_overflow_with_queued_message_restores_both_frames() {
    let f = Fixture::new(json!({}), 2).await;
    f.write("hold", "");
    f.write(
        "reply-2",
        &script_reply("select(names=['skill-0001'], reason='PRIVATE_REASON_B')"),
    );
    f.write(
        "agent-reply-1",
        &format!(
            "{}\n",
            json!({"type":"error","kind":"context_overflow","message":"context limit exceeded"})
        ),
    );
    let turn = f.session.send("topic0000 A");
    f.wait("selector-started").await;
    f.session
        .queue_message("root", "topic0001 B", code_config::QueueClass::Steer)
        .unwrap();
    f.write("release", "");
    assert_eq!(drain(turn).await, "end_turn");
    let records = f.records();
    assert_eq!(records.len(), 2);
    assert!(
        !f.session
            .state
            .lock()
            .await
            .history()
            .iter()
            .any(|e| matches!(e, HistoryEvent::User { .. })),
        "overflow compaction must have dropped both queued messages"
    );
    // The retried request keeps suggestion A as well as B, after the latest message, in commit order.
    for n in 1..=2 {
        let request = f.read(&format!("agent-{n}"));
        let positions: Vec<_> = records
            .iter()
            .map(|s| request.find(&s.id).expect("missing suggestion frame"))
            .collect();
        assert!(
            request.find("topic0001 B").unwrap() < positions[0],
            "{request}"
        );
        assert!(positions[0] < positions[1], "{request}");
        for s in &records {
            assert_eq!(
                request
                    .matches(&format!("<skill-suggestion id=\\\"{}", s.id))
                    .count(),
                1,
                "{request}"
            );
        }
        assert!(!request.contains("PRIVATE_REASON"));
    }
    f.session.shutdown().await.unwrap();
}

#[tokio::test]
async fn skill_selection_overflow_after_resume_restores_previously_sent_frame() {
    let f = Fixture::new(json!({}), 1).await;
    f.write("hold-agent", "");
    let turn = f.session.send("RESUMED_UNANSWERED");
    f.wait("agent-1").await;
    let record = f.records()[0].clone();
    f.session.cancel();
    assert_eq!(drain(turn).await, "cancelled");
    let id = f.session.id();
    f.session.shutdown().await.unwrap();
    std::fs::remove_file(f.path("hold-agent")).unwrap();
    f.write(
        "agent-reply-2",
        &format!(
            "{}\n",
            json!({"type":"error","kind":"context_overflow","message":"context limit exceeded"})
        ),
    );
    let resumed = Session::resume(f.store.clone(), &id, Default::default()).unwrap();
    assert_eq!(
        drain(resumed.launch(crate::Action::GoalContinue)).await,
        "end_turn"
    );
    for n in 1..=3 {
        assert_skill_request_frame(
            &f.read(&format!("agent-{n}")),
            "RESUMED_UNANSWERED",
            &record.id,
        );
    }
    assert_eq!(f.read("selector-calls").len(), 1);
    let copies = resumed
        .context_numbers("root")
        .into_iter()
        .flat_map(|n| resumed.read_transcript_context("root", n).unwrap())
        .filter(|e| matches!(e.event, HistoryEvent::SkillSuggestion { .. }))
        .count();
    assert_eq!(copies, 1);
    resumed.shutdown().await.unwrap();
}

#[tokio::test]
async fn skill_selection_overflow_restores_frames_before_a_retained_tool_loop() {
    let f = Fixture::new(json!({}), 2).await;
    f.write("hold", "");
    f.write("hold-agent-2", "");
    f.write("retained-output", "RETAINED_TOOL_OUTPUT");
    f.write(
        "reply-2",
        &script_reply("select(names=['skill-0001'], reason='PRIVATE_REASON_B')"),
    );
    f.write("agent-reply-1", &format!("{}\n{}\n",
        json!({"type":"tool_call","id":"retained-read","name":"read","arguments":{"path":f.path("retained-output")}}),
        json!({"type":"done","stopReason":"tool_use"})));
    f.write(
        "agent-reply-2",
        &format!(
            "{}\n",
            json!({"type":"error","kind":"context_overflow","message":"context limit exceeded"})
        ),
    );
    let turn = f.session.send("topic0000 FIRST");
    f.wait("selector-started").await;
    f.session
        .queue_message(
            "root",
            "topic0001 UNANSWERED",
            code_config::QueueClass::Steer,
        )
        .unwrap();
    f.write("release", "");
    f.wait("agent-2").await;
    let records = f.records();
    assert_eq!(records.len(), 2);
    // Production retains whole user exchanges. Force a split boundary to test the
    // restore interval with a frame and completed tool exchange already in the tail.
    let history = f.session.control.journal.lock().unwrap().histories["root"].clone();
    let tail_start = history
        .iter()
        .position(|e| {
            matches!(e,
        HistoryEvent::SkillSuggestion {suggestion} if suggestion.id == records[1].id)
        })
        .unwrap();
    let request_at = history
        .iter()
        .rposition(|e| matches!(e, HistoryEvent::User { .. }))
        .unwrap();
    assert!(request_at < tail_start);
    assert!(
        history[tail_start..]
            .iter()
            .any(|e| matches!(e, HistoryEvent::ToolResult {id,..} if id == "retained-read"))
    );
    *f.session
        .control
        .skill_compaction_tail_start
        .lock()
        .unwrap() = Some(tail_start);
    std::fs::remove_file(f.path("hold-agent-2")).unwrap();
    assert_eq!(drain(turn).await, "end_turn");
    let request = f.read("agent-3");
    for record in &records {
        assert_skill_request_frame(&request, "topic0001 UNANSWERED", &record.id);
    }
    let positions: Vec<_> = [
        "topic0001 UNANSWERED",
        &records[0].id,
        &records[1].id,
        "retained-read",
        "RETAINED_TOOL_OUTPUT",
    ]
    .into_iter()
    .map(|s| {
        request
            .find(s)
            .unwrap_or_else(|| panic!("missing {s}: {request}"))
    })
    .collect();
    assert!(positions.windows(2).all(|p| p[0] < p[1]), "{request}");
    let history = f.session.state.lock().await.history();
    assert!(
        history
            .iter()
            .any(|e| matches!(e, HistoryEvent::Compaction { .. }))
    );
    assert_eq!(
        history
            .iter()
            .filter(|e| matches!(e, HistoryEvent::ToolResult {id,..} if id == "retained-read"))
            .count(),
        1
    );
    f.session.shutdown().await.unwrap();
}
