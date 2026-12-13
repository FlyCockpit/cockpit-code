use super::*;

#[tokio::test]
async fn skill_suggestions_are_disabled_in_session_test_harnesses() {
    for script in [None, Some("cat > /dev/null")] {
        let (_dir, engine, _) = test_support::engine_with(script);
        assert!(!engine.store.config().skills.suggest);
    }
}

#[test]
fn queue_hints_describe_each_child_state() {
    // Mutant: generic class hints promise delivery for a stopped or blocked child.
    for class in [
        QueueClass::NextTurn,
        QueueClass::Steer,
        QueueClass::Interrupt,
    ] {
        for status in ["done", "failed"] {
            assert_eq!(
                queue_effect("child", Some(status), class),
                "starts its next turn"
            );
        }
        assert_eq!(
            queue_effect("child", Some("roadblocked"), class),
            "sent when its parent continues it"
        );
        assert_eq!(
            queue_effect("child", Some("killed"), class),
            "not sent: it was stopped"
        );
    }
    for status in ["running", "waiting", "compacting", "queued:context"] {
        assert_eq!(
            queue_effect("child", Some(status), QueueClass::NextTurn),
            "sent when it finishes"
        );
    }
    assert_eq!(
        queue_effect("root", None, QueueClass::NextTurn),
        "sent when the turn ends"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn permanent_mail_refusal_changes_the_queue_hint() {
    // Mutant: the persistent queue hint ignores the engine's permanent refusal.
    let (_dir, mut engine, _) = test_support::engine_with(Some(
        r#"cat > /dev/null
reason=end_turn
if grep -q NESTED-CHILD "$1"; then
 echo '{"type":"text","delta":"child done"}'
elif grep -q PARENT-TASK "$1" && ! grep -q tool_result "$1"; then
 reason=tool_use
 echo '{"type":"tool_call","id":"x","name":"task","arguments":{"agent":"explore","title":"child","prompt":"NESTED-CHILD"}}'
elif grep -q ROOT-START "$1" && ! grep -q tool_result "$1"; then
 reason=tool_use
 echo '{"type":"tool_call","id":"c","name":"task","arguments":{"agent":"explore","title":"parent","prompt":"PARENT-TASK","maxDescendants":1}}'
else echo '{"type":"text","delta":"done"}'; fi
 echo '{"type":"done","stopReason":"'"$reason"'"}'"#,
    ));
    engine.session.rename("refusal hints").unwrap();
    let mut turn = engine.session.send("ROOT-START");
    while turn.recv().await.is_some() {}
    let id = engine
        .agents()
        .into_iter()
        .find(|a| a.task == "NESTED-CHILD")
        .unwrap()
        .id;
    engine
        .queue_message(&id, "refused mail".into(), QueueClass::NextTurn)
        .unwrap();
    tokio::time::timeout(
        std::time::Duration::from_secs(20),
        engine.session.wait_until_idle(),
    )
    .await
    .unwrap()
    .unwrap();
    for class in [
        QueueClass::NextTurn,
        QueueClass::Steer,
        QueueClass::Interrupt,
    ] {
        let hint = engine.queue_effect(&id, class);
        assert!(
            hint.starts_with("not sent: ") && hint.contains("maxDescendants"),
            "{hint}"
        );
        assert!(hint.contains("edit, delete or ask its parent"), "{hint}");
    }
    engine.close().await;
}

#[tokio::test]
async fn replay_leaves_finished_contexts_on_disk_and_reads_stable_pages() {
    let (_dir, engine, _) = test_support::paged_session(205).await;
    let replay = engine.replay();
    assert_eq!(replay.older, [1]);
    assert_eq!(replay.current.len(), 81);
    let last = engine
        .load_page("root", 1, None)
        .recv_timeout(std::time::Duration::from_secs(5))
        .unwrap();
    assert_eq!((last.part, last.of, last.items.len()), (2, 3, 5));
    assert!(matches!(&last.items[0], ReplayItem::User(text, _) if text == "history-00200"));
    let first = engine
        .load_page("root", 1, Some(0))
        .recv_timeout(std::time::Duration::from_secs(5))
        .unwrap();
    assert_eq!(
        (first.part, first.of, first.items.len()),
        (0, 3, PAGE_ITEMS)
    );
    assert!(matches!(&first.items[0], ReplayItem::User(text, _) if text == "history-00000"));
    assert!(
        engine
            .load_page("root", 99, None)
            .recv_timeout(std::time::Duration::from_secs(5))
            .is_err()
    );
}

#[test]
fn compacted_replay_uses_the_frozen_shell_alias_without_a_request() {
    let envelope = |sequence, event| EventEnvelope {
        version: 1,
        id: format!("event-{sequence}"),
        session_id: "session".into(),
        agent_id: "root".into(),
        turn_id: None,
        attempt_id: None,
        sequence,
        ts: "2026-12-13T00:00:00Z".into(),
        words: None,
        root_steer_transition: None,
        event,
    };
    let context = serde_json::from_value(serde_json::json!({
        "cwd": ".", "sharedPrompt": "", "rolePrompt": "", "skills": [], "sourceHashes": {},
        "toolOverrides": {"": {"shell": {"name": "bash"}}}
    }))
    .unwrap();
    let context = envelope(1, HistoryEvent::PromptContext { context });
    let assistant = envelope(
        2,
        HistoryEvent::Assistant {
            text: String::new(),
            reasoning: vec![],
            tool_calls: vec![ToolCall {
                id: "call".into(),
                name: "bash".into(),
                arguments: serde_json::json!({"command": "pwd"}),
                complete: true,
            }],
            replay: None,
            status: code_engine::schema::CompletionStatus::ToolUse,
            native_reason: "tool_use".into(),
        },
    );
    let replay = replay_items("root", &[context, assistant], Path::new("."));
    assert!(matches!(&replay[..], [ReplayItem::ToolCall { name, .. }] if name == "shell"));
}

#[test]
fn a_calls_updates_stay_on_its_page_and_pages_stay_small() {
    let call = |id: &str| ReplayItem::ToolCall {
        id: id.into(),
        name: "script".into(),
        args: serde_json::json!({}),
    };
    let result = |id: &str| ReplayItem::ToolResult {
        id: id.into(),
        output: String::new(),
        is_error: false,
        details: Default::default(),
    };
    let record = |n: usize| ReplayItem::ScriptCall {
        parent: Some("job".into()),
        call: ToolCall {
            id: format!("inner-{n}"),
            name: "read".into(),
            arguments: serde_json::json!({}),
            complete: true,
        },
        result: None,
    };
    let mut items = vec![call("job"), call("b"), result("job")];
    // A background script reports while 10,000 other entries come in.
    for i in 0..10_000 {
        items.push(ReplayItem::Notice(format!("{i}")));
        if i % 1000 == 0 {
            items.push(record(i));
        }
    }
    items.extend([
        ReplayItem::Moved {
            id: "b".into(),
            reason: "steer".into(),
        },
        result("b"),
    ]);
    let total = items.len();
    let pages = pages(items);
    assert_eq!(pages.iter().map(Vec::len).sum::<usize>(), total);
    assert!(pages.iter().all(|page| page.len() <= PAGE_ITEMS));
    let updates = |page: &[ReplayItem]| {
        page.iter()
            .filter(|item| !matches!(item, ReplayItem::Notice(_)))
            .count()
    };
    assert_eq!(updates(&pages[0]), 15);
    assert!(pages[1..].iter().all(|page| updates(page) == 0));
    // A script with very many calls, one inside another, takes several bounded rows.
    let inner = |id: String, parent: &str| ReplayItem::ScriptCall {
        parent: Some(parent.into()),
        call: ToolCall {
            id,
            name: "read".into(),
            arguments: serde_json::json!({}),
            complete: true,
        },
        result: None,
    };
    let mut items = vec![call("a"), inner("b".into(), "a")];
    for i in 0..5000 {
        items.push(inner(format!("c{i}"), "b"));
        items.push(inner(format!("c{i}"), "b"));
    }
    items.push(result("a"));
    let parts = super::pages(items);
    assert!(parts.len() > 50);
    let mut ids = std::collections::HashSet::new();
    for page in &parts {
        assert!(page.len() <= 2 * PAGE_ITEMS);
        assert!(matches!(&page[0], ReplayItem::ToolCall { id, .. } if id == "a"));
        assert!(matches!(page.last(), Some(ReplayItem::ToolResult { id, .. }) if id == "a"));
        for item in page {
            if let ReplayItem::ScriptCall { parent, call, .. } = item {
                assert_eq!(parent.as_deref(), Some("a"));
                ids.insert(call.id.clone());
            }
        }
    }
    assert_eq!(ids.len(), 5001);
    // A repeated id belongs to the latest call before it.
    let again = super::pages(vec![call("x"), result("x"), call("x"), result("x")]);
    assert!(matches!(again[0][1], ReplayItem::ToolResult { .. }));
    assert!(super::pages(vec![]).is_empty());
}

#[tokio::test]
async fn empty_and_unreadable_journals_have_different_page_results() {
    let (dir, engine, _) = test_support::paged_session(1).await;
    let path = dir
        .0
        .join("data/sessions")
        .join(engine.session_id())
        .join("agents/root/contexts/0001.jsonl");
    std::fs::write(&path, "").unwrap();
    let empty = engine
        .load_page("root", 1, None)
        .recv_timeout(std::time::Duration::from_secs(5))
        .unwrap();
    assert_eq!(empty.of, 0);
    assert!(empty.items.is_empty());
    std::fs::write(&path, "broken record\n").unwrap();
    assert!(
        engine
            .load_page("root", 1, None)
            .recv_timeout(std::time::Duration::from_secs(5))
            .is_err()
    );
}

#[test]
fn queued_attachment_survives_composer_edit_and_replay() {
    let assets = Path::new("/session/assets");
    let item = code_engine::QueuedMessage {
        id: 7,
        agent: "root".into(),
        text: "look here".into(),
        attachments: vec![code_engine::schema::Attachment {
            path: "image.png".into(),
            name: "image.png".into(),
            mime_type: "image/png".into(),
            placeholder: None,
        }],
        class: code_config::QueueClass::NextTurn,
    };
    let queued = queued_view(item.clone(), assets);
    let mut composer = crate::composer::Composer::default();
    composer.set_wire(&queued.text);
    assert!(composer.chip(1).is_none());
    assert_eq!(composer.chip(0).unwrap().full, "/session/assets/image.png");
    assert_eq!(composer.chip(0).unwrap().attach.as_deref(), Some("image"));
    assert_eq!(
        crate::paste::attachments(&composer.wire()),
        crate::paste::attachments(&user_wire(&item.text, &item.attachments, assets))
    );
    composer.insert(" edited");
    let wire = composer.wire();
    composer.set_wire(&wire);
    assert!(composer.chip(1).is_none());
    assert_eq!(composer.chip(0).unwrap().full, "/session/assets/image.png");
    assert!(composer.text().ends_with(" edited"));
}

#[test]
fn repeated_harness_tool_call_updates_stay_on_original_page() {
    let mut items = vec![ReplayItem::ToolCall {
        id: "hc-1".into(),
        name: "harness.execute".into(),
        args: serde_json::json!({ "title": "Run tests", "kind": "execute" }),
    }];
    // Push enough intervening items to cross multiple scrollback pages.
    for i in 0..(PAGE_ITEMS * 2 + 5) {
        items.push(ReplayItem::Notice(format!("n-{i}")));
    }
    items.push(ReplayItem::ToolCall {
        id: "hc-1".into(),
        name: "harness.execute".into(),
        args: serde_json::json!({
            "title": "Run tests",
            "kind": "execute",
            "rawInput": { "command": "cargo test" }
        }),
    });
    items.push(ReplayItem::ToolResult {
        id: "hc-1".into(),
        output: "all passed".into(),
        is_error: false,
        details: Default::default(),
    });
    let paged = pages(items);
    assert!(paged.len() >= 2, "expected multiple pages");
    let first_page = &paged[0];
    let call_count = first_page
        .iter()
        .filter(|item| matches!(item, ReplayItem::ToolCall { id, .. } if id == "hc-1"))
        .count();
    let result_count = first_page
        .iter()
        .filter(|item| matches!(item, ReplayItem::ToolResult { id, .. } if id == "hc-1"))
        .count();
    assert_eq!(call_count, 2, "both ToolCall updates belong on page 0");
    assert_eq!(result_count, 1, "ToolResult belongs on page 0");
    for page in &paged[1..] {
        assert!(
            !page.iter().any(|item| matches!(
                item,
                ReplayItem::ToolCall { id, .. } | ReplayItem::ToolResult { id, .. } if id == "hc-1"
            )),
            "later pages must not receive split hc-1 items"
        );
    }
}
