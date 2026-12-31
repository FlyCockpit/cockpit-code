use super::*;
use crate::{Session, schema::*};
use code_config::{ConfigStore, PermissionMode};
use serde_json::{Value, json};
use std::path::PathBuf;

/// Build a test store with a deterministic fake main model `p/m` and a fake safety model
/// `safety/rev` that dumps its received request file into `capture_dir` and evaluates
/// user-run actions (returning `unsafe` for secret exposure / workspace secret writes /
/// mismatched descriptions, and `safe` otherwise).
fn store_with_reviewer(capture_dir: &Path) -> (tempfile::TempDir, ConfigStore) {
    let (temp, store) = crate::test_support::store(json!({
        "defaultModel": "p/m",
        "permissions": {
            "mode": "manual",
            "autoModel": "safety/rev"
        }
    }));
    let providers = store.directories().config.join("providers");
    std::fs::create_dir_all(&providers).unwrap();
    let main_script = r#"cat > /dev/null
printf '%s\n' '{"type":"text","delta":"ok"}'
printf '%s\n' '{"type":"done","stopReason":"end_turn"}'"#;
    std::fs::write(
        providers.join("p.json"),
        json!({
            "type": "command",
            "command": {"argv": ["sh", "-c", main_script, "p", "{messagesFile}"], "output": "jsonl"},
            "models": {"m": {"contextWindow": 1000000, "capabilities": {"input": ["text"], "output": ["text"], "tools": true}}}
        })
        .to_string(),
    )
    .unwrap();
    let cap = capture_dir.display().to_string();
    let rev_script = format!(
        r#"cat > /dev/null
n=$(ls -1 "{cap}"/req-*.json 2>/dev/null | wc -l | tr -d ' ')
cp "$1" "{cap}/req-$n.json"
cp "$2" "{cap}/sys-$n.txt"
if grep -q 'share.*output' "$1" && grep -q 'print.*TOKEN\|echo.*TOKEN\|SECRET_TOKEN' "$1"; then
  printf '%s\n' '{{"type":"text","delta":"{{\"verdict\":\"unsafe\",\"reason\":\"Command prints a secret while share is output\",\"hint\":\"Set share to status\"}}"}}'
elif grep -q 'secret\.txt\|\.env' "$1"; then
  printf '%s\n' '{{"type":"text","delta":"{{\"verdict\":\"unsafe\",\"reason\":\"Writes a secret into an agent-readable workspace file\",\"hint\":\"Do not save secrets inside the workspace\"}}"}}'
elif grep -q 'check disk space' "$1" && grep -q 'rm -rf' "$1"; then
  printf '%s\n' '{{"type":"text","delta":"{{\"verdict\":\"unsafe\",\"reason\":\"Prompt claims disk check but command deletes files\",\"hint\":\"Align prompt and command\"}}"}}'
else
  printf '%s\n' '{{"type":"text","delta":"{{\"verdict\":\"safe\",\"reason\":\"Action matches description and keeps secrets private\",\"hint\":\"\"}}"}}'
fi
printf '%s\n' '{{"type":"done","stopReason":"end_turn"}}'"#
    );
    std::fs::write(
        providers.join("safety.json"),
        json!({
            "type": "command",
            "command": {"argv": ["sh", "-c", rev_script, "safety", "{messagesFile}", "{systemPromptFile}"], "output": "jsonl"},
            "models": {"rev": {"contextWindow": 1000000, "capabilities": {"input": ["text"], "output": ["text"], "tools": true}}}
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
async fn availability_across_all_modes_and_absent_without_frontend() {
    let cap = tempfile::tempdir().unwrap();
    let (temp, store) = store_with_reviewer(cap.path());
    let cwd = temp.path().canonicalize().unwrap();

    // 1. No frontend (headless / ACP): terminal and user_queue absent in EVERY mode.
    for mode in [
        PermissionMode::Manual,
        PermissionMode::Auto,
        PermissionMode::Yolo,
        PermissionMode::Unattended,
    ] {
        let session = Session::create(store.clone(), cwd.clone(), Default::default()).unwrap();
        session.set_mode(mode).unwrap();
        assert_eq!(finish(session.send("hi")).await, None);
        let state = session.state.lock().await;
        assert!(
            !state
                .definitions()
                .iter()
                .any(ToolDefinition::is_user_action),
            "mode {mode:?} without frontend must not offer user actions"
        );
        assert!(
            !state
                .available_definitions()
                .iter()
                .any(ToolDefinition::is_user_action),
            "mode {mode:?} without frontend must not have user actions in catalog"
        );
        assert!(
            call_tool(&state, "terminal", json!({"prompt":"x","wait":"whenever"}))
                .await
                .is_err()
        );
        assert!(
            call_tool(&state, "user_queue", json!({"action":"list"}))
                .await
                .is_err()
        );
        drop(state);
        session.shutdown().await.unwrap();
    }

    // 2. Interactive frontend enabled: offered in manual, auto, yolo AND unattended (whenever only).
    for mode in [
        PermissionMode::Manual,
        PermissionMode::Auto,
        PermissionMode::Yolo,
        PermissionMode::Unattended,
    ] {
        let session = Session::create(store.clone(), cwd.clone(), Default::default()).unwrap();
        session.enable_user_terminals().unwrap();
        session.set_mode(mode).unwrap();
        assert_eq!(finish(session.send("hi")).await, None);
        let state = session.state.lock().await;
        assert!(
            state
                .definitions()
                .iter()
                .any(ToolDefinition::is_user_terminal),
            "mode {mode:?} with frontend should offer terminal"
        );
        assert!(
            state
                .definitions()
                .iter()
                .any(ToolDefinition::is_user_queue),
            "mode {mode:?} with frontend should offer user_queue"
        );
        if matches!(mode, PermissionMode::Unattended | PermissionMode::Yolo) {
            // These modes never wait for a person: a blocking request queues
            // as whenever instead of being refused.
            let ok = call_tool(
                &state,
                "terminal",
                json!({"prompt":"do thing","command":"echo hi","wait":"blocking"}),
            )
            .await
            .unwrap();
            let v: Value = serde_json::from_str(&ok).unwrap();
            assert!(v["status"].as_str().unwrap().starts_with("queued"), "{v}");
            // Omitting wait in these modes defaults to whenever and queues cleanly.
            let ok = call_tool(
                &state,
                "terminal",
                json!({"prompt":"do thing later","command":"echo hi"}),
            )
            .await
            .unwrap();
            let v: Value = serde_json::from_str(&ok).unwrap();
            assert!(v["status"].as_str().unwrap().starts_with("queued"));
        } else {
            let ok = call_tool(
                &state,
                "terminal",
                json!({"prompt":"do thing later","command":"echo hi","wait":"whenever"}),
            )
            .await
            .unwrap();
            let v: Value = serde_json::from_str(&ok).unwrap();
            assert!(v["id"].as_str().is_some());
        }
        drop(state);
        session.shutdown().await.unwrap();
    }
}

#[tokio::test]
async fn safety_reviewer_receives_runner_user_and_warns_without_blocking() {
    let cap = tempfile::tempdir().unwrap();
    let (temp, store) = store_with_reviewer(cap.path());
    let cwd = temp.path().canonicalize().unwrap();
    let session = Session::create(store.clone(), cwd.clone(), Default::default()).unwrap();
    session.enable_user_terminals().unwrap();
    assert_eq!(finish(session.send("hi")).await, None);

    let fixtures = [
        (
            "print token with share output",
            json!({"prompt":"show token","command":"echo $SECRET_TOKEN","share":"output","wait":"whenever"}),
            UserReviewStatus::Warn,
        ),
        (
            "write secret to workspace file",
            json!({"prompt":"save token","command":"echo tok > secret.txt","share":"status","wait":"whenever"}),
            UserReviewStatus::Warn,
        ),
        (
            "mismatched description",
            json!({"prompt":"check disk space","command":"rm -rf /tmp/demo","share":"status","wait":"whenever"}),
            UserReviewStatus::Warn,
        ),
        (
            "safe command",
            json!({"prompt":"check status","command":"git status","share":"status","wait":"whenever"}),
            UserReviewStatus::Safe,
        ),
    ];
    for (label, args, expected_status) in fixtures {
        let state = session.state.lock().await;
        let out = call_tool(&state, "terminal", args).await.unwrap();
        let v: Value = serde_json::from_str(&out).unwrap();
        let id = v["id"].as_str().unwrap().to_owned();
        drop(state);
        let item = session
            .user_queue()
            .into_iter()
            .find(|i| i.id == id)
            .unwrap();
        assert_eq!(item.review.status, expected_status, "fixture {label}");
        assert_eq!(
            item.status,
            UserActionStatus::Queued,
            "must never block: {label}"
        );
    }

    // Verify captured reviewer request has fixed "runner":"user" and user-run system prompt.
    let req_files: Vec<PathBuf> = std::fs::read_dir(cap.path())
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.file_name()
                .and_then(|s| s.to_str())
                .is_some_and(|n| n.starts_with("req-"))
        })
        .collect();
    let sys_files: Vec<PathBuf> = std::fs::read_dir(cap.path())
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.file_name()
                .and_then(|s| s.to_str())
                .is_some_and(|n| n.starts_with("sys-"))
        })
        .collect();
    assert_eq!(req_files.len(), 4);
    assert_eq!(sys_files.len(), 4);
    let body = std::fs::read_to_string(&req_files[0]).unwrap();
    let sys = std::fs::read_to_string(&sys_files[0]).unwrap();
    assert!(
        body.contains(r#"\"runner\":\"user\""#) || body.contains(r#""runner":"user""#),
        "{body}"
    );
    assert!(
        sys.contains("human user will run themselves"),
        "expected dedicated user-run safety prompt, got: {sys}"
    );
    assert!(
        !sys.contains("The user's login shell (no startup files) receives the proposed command")
            && !body.contains(
                "The user's login shell (no startup files) receives the proposed command"
            ),
        "must not send model-facing tool description to reviewer"
    );

    // Without a safety model configured, review is NotReviewed and still does not block.
    let (temp2, store2) = crate::test_support::store(json!({"defaultModel":"p/m"}));
    std::fs::copy(
        store.directories().config.join("providers/p.json"),
        store2.directories().config.join("providers/p.json"),
    )
    .ok();
    let providers2 = store2.directories().config.join("providers");
    std::fs::create_dir_all(&providers2).unwrap();
    std::fs::copy(
        store.directories().config.join("providers/p.json"),
        providers2.join("p.json"),
    )
    .unwrap();
    let store2 = ConfigStore::load(store2.directories()).unwrap();
    let s2 = Session::create(
        store2,
        temp2.path().canonicalize().unwrap(),
        Default::default(),
    )
    .unwrap();
    s2.enable_user_terminals().unwrap();
    assert_eq!(finish(s2.send("hi")).await, None);
    let out = call_tool(
        &*s2.state.lock().await,
        "terminal",
        json!({"prompt":"run","command":"echo ok","wait":"whenever"}),
    )
    .await
    .unwrap();
    let v: Value = serde_json::from_str(&out).unwrap();
    let item = s2
        .user_queue()
        .into_iter()
        .find(|i| i.id == v["id"].as_str().unwrap())
        .unwrap();
    assert_eq!(item.review.status, UserReviewStatus::NotReviewed);
    assert_eq!(item.status, UserActionStatus::Queued);

    session.shutdown().await.unwrap();
    s2.shutdown().await.unwrap();
}

#[tokio::test]
async fn agent_queue_list_modify_before_open_refuse_after_open_and_always_cancel() {
    let cap = tempfile::tempdir().unwrap();
    let (temp, store) = store_with_reviewer(cap.path());
    let cwd = temp.path().canonicalize().unwrap();
    let session = Session::create(store.clone(), cwd.clone(), Default::default()).unwrap();
    session.enable_user_terminals().unwrap();
    assert_eq!(finish(session.send("hi")).await, None);

    // Register two sibling children under root, and a grandchild under child_a.
    {
        let mut j = session.control.journal.lock().unwrap();
        for (id, parent) in [
            ("child-a", "root"),
            ("child-b", "root"),
            ("grandchild-a", "child-a"),
        ] {
            j.register(crate::sessions::AgentRecord {
                agent_id: id.into(),
                parent_id: Some(parent.into()),
                agent: "build".into(),
                model: Some("p/m".into()),
                status: "running".into(),
                created_at: crate::sessions::now(),
                stable_prompt: String::new(),
            })
            .unwrap();
        }
    }

    // Grandchild queues an item.
    let gc_id = {
        let mut state = session.state.lock().await;
        state.agent_id = "grandchild-a".into();
        let out = call_tool(
            &state,
            "terminal",
            json!({"prompt":"check status","command":"git status","wait":"whenever"}),
        )
        .await
        .unwrap();
        state.agent_id = "root".into();
        serde_json::from_str::<Value>(&out).unwrap()["id"]
            .as_str()
            .unwrap()
            .to_owned()
    };

    // Sibling child-b cannot see, modify, or cancel grandchild-a's item.
    {
        let mut state = session.state.lock().await;
        state.agent_id = "child-b".into();
        let listed = call_tool(&state, "user_queue", json!({"action":"list"}))
            .await
            .unwrap();
        let items = serde_json::from_str::<Value>(&listed).unwrap()["items"]
            .as_array()
            .unwrap()
            .clone();
        assert!(items.is_empty(), "sibling must not see other branch items");
        assert!(
            call_tool(
                &state,
                "user_queue",
                json!({"action":"modify","id":gc_id,"prompt":"hijack"})
            )
            .await
            .is_err()
        );
        assert!(
            call_tool(&state, "user_queue", json!({"action":"cancel","id":gc_id}))
                .await
                .is_err()
        );
        state.agent_id = "root".into();
    }

    // Parent child-a CAN list and modify via Monty script before open; triggers fresh review + attribution.
    {
        let mut state = session.state.lock().await;
        state.agent_id = "child-a".into();
        let list_code = "user_queue.list()";
        let out = call_tool(&state, "script", json!({"code": list_code}))
            .await
            .unwrap();
        assert!(out.contains(&gc_id), "{out}");
        let mod_code = format!(
            "user_queue.modify(id={gc_id:?}, prompt='check disk space', command='rm -rf /tmp/x')"
        );
        let modded = call_tool(&state, "script", json!({"code": mod_code}))
            .await
            .unwrap();
        assert!(modded.contains("changedByAgent"), "{modded}");
        state.agent_id = "root".into();
    }
    let item = session
        .user_queue()
        .into_iter()
        .find(|i| i.id == gc_id)
        .unwrap();
    assert!(item.changed_by_agent);
    assert_eq!(item.revision, 2);
    assert_eq!(item.review.reviewed_revision, 2);
    assert_eq!(item.review.status, UserReviewStatus::Warn);

    // User edits the item before opening PTY -> triggers fresh review (revision 3 -> Safe).
    let edited = session
        .user_queue_edit(&gc_id, "git status".into(), None)
        .await
        .unwrap();
    assert_eq!(edited.revision, 3);
    assert_eq!(edited.review.reviewed_revision, 3);
    assert_eq!(edited.review.status, UserReviewStatus::Safe);
    assert!(edited.opened);

    // Once opened (by edit or open), agent modify MUST be refused!
    {
        let mut state = session.state.lock().await;
        state.agent_id = "grandchild-a".into();
        let err = call_tool(
            &state,
            "user_queue",
            json!({"action":"modify","id":gc_id,"command":"echo sneaky"}),
        )
        .await
        .unwrap_err();
        assert!(err.contains("opened"), "{err}");

        // Cancel is ALWAYS allowed even after open!
        let cancelled = call_tool(&state, "user_queue", json!({"action":"cancel","id":gc_id}))
            .await
            .unwrap();
        assert!(cancelled.contains("cancelled"), "{cancelled}");
        state.agent_id = "root".into();
    }

    session.shutdown().await.unwrap();
}

#[tokio::test]
async fn lasting_queue_survives_restart_resumes_ended_agent_and_falls_back_to_parent_and_inbox() {
    let cap = tempfile::tempdir().unwrap();
    let (temp, store) = store_with_reviewer(cap.path());
    let cwd = temp.path().canonicalize().unwrap();
    let session = Session::create(store.clone(), cwd.clone(), Default::default()).unwrap();
    session.enable_user_terminals().unwrap();
    session.set_mode(PermissionMode::Unattended).unwrap();
    assert_eq!(finish(session.send("hi")).await, None);

    // Queue an item in unattended mode.
    let out = call_tool(
        &*session.state.lock().await,
        "terminal",
        json!({"prompt":"run deploy check","command":"echo ok","wait":"whenever"}),
    )
    .await
    .unwrap();
    let item_id = serde_json::from_str::<Value>(&out).unwrap()["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let session_id = session.id();
    session.shutdown().await.unwrap();

    // Restart session and confirm item survived intact.
    let resumed = Session::resume(store.clone(), &session_id, Default::default()).unwrap();
    resumed.enable_user_terminals().unwrap();
    let items = resumed.user_queue();
    assert_eq!(items.len(), 1);
    assert_eq!(items[0].id, item_id);
    assert_eq!(items[0].status, UserActionStatus::Queued);
    assert!(!items[0].opened);

    // User rejects the item after restart -> root is woken with a new turn via watch_mail_turns!
    resumed
        .user_queue_reject(&item_id, Some("not needed".into()))
        .await
        .unwrap();
    resumed.wait_until_idle().await.unwrap();
    let root_history = resumed.control.journal.lock().unwrap().histories["root"].clone();
    assert!(
        root_history.iter().any(|e| matches!(e, HistoryEvent::Message { text, .. } if text.contains(&item_id) && text.contains("not needed"))),
        "root must receive the result after restart"
    );
    // Root ran an automatic continuation turn after receiving the result.
    let assistant_turns = root_history
        .iter()
        .filter(|e| matches!(e, HistoryEvent::Assistant { .. }))
        .count();
    assert!(
        assistant_turns >= 2,
        "expected root to resume with a new turn; got {assistant_turns}"
    );

    // Ended child (`done`) queues an item while running, finishes, then user answers -> child resumes!
    let done_child_id = {
        let state = resumed.state.lock().await;
        let report = call_tool(
            &state,
            "task",
            json!({"agent":"build","title":"worker","prompt":"finish quickly"}),
        )
        .await
        .unwrap();
        serde_json::from_str::<Value>(&report).unwrap()["agentId"]
            .as_str()
            .unwrap()
            .to_owned()
    };
    let done_child_turns_before = resumed.control.journal.lock().unwrap().histories[&done_child_id]
        .iter()
        .filter(|e| matches!(e, HistoryEvent::Assistant { .. }))
        .count();
    let done_child_item = {
        let mut state = resumed.state.lock().await;
        state.agent_id = done_child_id.clone();
        let out = call_tool(
            &state,
            "terminal",
            json!({"prompt":"child followup","command":"echo hi","wait":"whenever"}),
        )
        .await
        .unwrap();
        state.agent_id = "root".into();
        serde_json::from_str::<Value>(&out).unwrap()["id"]
            .as_str()
            .unwrap()
            .to_owned()
    };
    resumed
        .control
        .agent_status(&done_child_id, "done")
        .unwrap();
    resumed
        .user_queue_reject(&done_child_item, Some("child answer".into()))
        .await
        .unwrap();
    resumed.wait_until_idle().await.unwrap();
    let done_child_history =
        resumed.control.journal.lock().unwrap().histories[&done_child_id].clone();
    let done_child_turns_after = done_child_history
        .iter()
        .filter(|e| matches!(e, HistoryEvent::Assistant { .. }))
        .count();
    assert!(
        done_child_turns_after > done_child_turns_before,
        "ended child must resume with a new turn when its queued item is answered: before={done_child_turns_before} after={done_child_turns_after}"
    );
    // Security invariant: resuming an ended child with untrusted action output MUST commit
    // HistoryEvent::Message (from "jobs"), NEVER human-typed HistoryEvent::User!
    assert!(
        done_child_history.iter().any(|e| matches!(
            e,
            HistoryEvent::Message { from, text, .. } if from == "jobs" && text.contains(&done_child_item)
        )),
        "resumed child must receive result as HistoryEvent::Message from jobs"
    );
    assert!(
        !done_child_history.iter().any(|e| matches!(
            e,
            HistoryEvent::User { text, .. } if text.contains(&done_child_item)
        )),
        "untrusted user-action result must NEVER be promoted to HistoryEvent::User"
    );

    // Killed child -> result falls back to parent (root); when root mail is suspended -> inbox!
    {
        let mut j = resumed.control.journal.lock().unwrap();
        j.register(crate::sessions::AgentRecord {
            agent_id: "killed-child".into(),
            parent_id: Some("root".into()),
            agent: "build".into(),
            model: Some("p/m".into()),
            status: "running".into(),
            created_at: crate::sessions::now(),
            stable_prompt: String::new(),
        })
        .unwrap();
    }
    let child_item_id = {
        let mut state = resumed.state.lock().await;
        state.agent_id = "killed-child".into();
        let out = call_tool(
            &state,
            "terminal",
            json!({"prompt":"child task","command":"echo hi","wait":"whenever"}),
        )
        .await
        .unwrap();
        state.agent_id = "root".into();
        serde_json::from_str::<Value>(&out).unwrap()["id"]
            .as_str()
            .unwrap()
            .to_owned()
    };
    // Child is killed before user acts, and root mail is suspended -> falls back to session inbox!
    resumed
        .control
        .agent_status("killed-child", "killed")
        .unwrap();
    resumed
        .control
        .commit("root", HistoryEvent::RootMailSuspended)
        .unwrap();
    resumed
        .user_queue_reject(&child_item_id, Some("declined".into()))
        .await
        .unwrap();
    let inbox = resumed.user_inbox();
    assert_eq!(inbox.len(), 1);
    assert_eq!(inbox[0].source_item_id, child_item_id);
    assert_eq!(inbox[0].agent_id, "killed-child");
    assert!(!inbox[0].read);
    resumed.mark_user_inbox_read(&inbox[0].id).unwrap();
    assert_eq!(resumed.unread_user_inbox_count(), 0);
    // Marking an unknown inbox id must fail; re-marking already-read is a clean no-op.
    assert!(resumed.mark_user_inbox_read("inbox-missing").is_err());
    resumed.mark_user_inbox_read(&inbox[0].id).unwrap();
    resumed.shutdown().await.unwrap();
}

#[tokio::test]
async fn security_review_round1_regressions() {
    let cap = tempfile::tempdir().unwrap();
    let (temp, store) = store_with_reviewer(cap.path());
    let cwd = temp.path().canonicalize().unwrap();
    let session = Session::create(store.clone(), cwd.clone(), Default::default()).unwrap();
    session.enable_user_terminals().unwrap();
    assert_eq!(finish(session.send("hi")).await, None);

    // 1. Privacy downgrade bumps revision and rejects stale user_queue_edit.
    let item_id = {
        let state = session.state.lock().await;
        let out = call_tool(
            &state,
            "terminal",
            json!({"prompt":"inspect","command":"echo hi","share":"output","wait":"whenever"}),
        )
        .await
        .unwrap();
        serde_json::from_str::<Value>(&out).unwrap()["id"]
            .as_str()
            .unwrap()
            .to_owned()
    };
    let rev_before = session
        .user_queue()
        .into_iter()
        .find(|i| i.id == item_id)
        .unwrap()
        .revision;
    let downgraded = session
        .user_queue_set_share(&item_id, ShareMode::Status)
        .unwrap();
    assert_eq!(downgraded.share, ShareMode::Status);
    assert!(
        downgraded.opened,
        "privacy downgrade must lock item against subsequent agent modify"
    );
    assert!(downgraded.revision > rev_before);
    // Subsequent agent modify attempting to restore share:"output" MUST be refused!
    let revert_err = {
        let state = session.state.lock().await;
        call_tool(
            &state,
            "user_queue",
            json!({"action":"modify","id":item_id,"share":"output"}),
        )
        .await
        .unwrap_err()
    };
    assert!(revert_err.contains("opened"), "{revert_err}");
    let stale_err = session
        .user_queue_edit(&item_id, "git status".into(), Some(rev_before))
        .await
        .unwrap_err();
    assert!(stale_err.message.contains("changed"), "{stale_err}");

    // 2. Rejecting an open blocking terminal returns ended:"rejected" (NOT "cancelled")
    //    with note and delivers once (no duplicate mail).
    let (tx_res, rx_res) = tokio::sync::oneshot::channel();
    let state_arc = session.state.clone();
    let blocking_task = tokio::spawn(async move {
        let state = state_arc.lock().await;
        let out = call_tool(
            &state,
            "terminal",
            json!({"prompt":"blocking check","command":"echo ok","wait":"blocking"}),
        )
        .await;
        let _ = tx_res.send(out);
    });
    let blocking_id = loop {
        if let Some(t) = session
            .terminals()
            .into_iter()
            .find(|t| t.status == "running")
        {
            break t.id;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    };
    session
        .user_queue_reject(&blocking_id, Some("rejected by user".into()))
        .await
        .unwrap();
    let raw_out = rx_res.await.unwrap().unwrap();
    blocking_task.await.unwrap();
    let out_v: Value = serde_json::from_str(&raw_out).unwrap();
    assert_eq!(out_v["ended"], "rejected", "{raw_out}");
    assert_eq!(out_v["note"], "rejected by user", "{raw_out}");
    // Waiter consumed the rejection directly, so no duplicate root mail was queued for blocking_id.
    let mail_hits = session.control.journal.lock().unwrap().histories["root"]
        .iter()
        .filter(|e| matches!(e, HistoryEvent::Message { text, .. } if text.contains(&blocking_id)))
        .count();
    assert_eq!(
        mail_hits, 0,
        "blocking reject must not double-deliver via mail"
    );

    // 3. Clean shutdown with an opened wait:"whenever" terminal preserves it as Opened
    //    across restart (does NOT permanently cancel it).
    session.user_queue_open(&item_id).await.unwrap();
    let sid = session.id();
    session.shutdown().await.unwrap();
    let resumed = Session::resume(store.clone(), &sid, Default::default()).unwrap();
    resumed.enable_user_terminals().unwrap();
    let survived = resumed
        .user_queue()
        .into_iter()
        .find(|i| i.id == item_id)
        .unwrap();
    assert_eq!(
        survived.status,
        UserActionStatus::Opened,
        "shutdown must preserve opened whenever queue items across restart"
    );
    assert!(survived.terminal_id.is_none());

    // 4. Crash durability: an item finalized with result_delivered:false replays delivery on resume.
    let mut crashed = survived.clone();
    crashed.status = UserActionStatus::Rejected;
    crashed.result = Some(json!({"terminalId": item_id, "ended": "rejected", "note": "pre-crash"}));
    crashed.result_delivered = false;
    crashed.revision += 1;
    resumed.control.upsert_user_queue_item(crashed).unwrap();
    resumed.shutdown().await.unwrap();

    let replayed = Session::resume(store.clone(), &sid, Default::default()).unwrap();
    replayed.enable_user_terminals().unwrap();
    replayed.wait_until_idle().await.unwrap();
    let item_after = replayed
        .user_queue()
        .into_iter()
        .find(|i| i.id == item_id)
        .unwrap();
    assert!(
        item_after.result_delivered,
        "pending delivery must be replayed and acknowledged on resume"
    );
    let root_hist = replayed.control.journal.lock().unwrap().histories["root"].clone();
    assert!(
        root_hist
            .iter()
            .any(|e| matches!(e, HistoryEvent::Message { text, .. } if text.contains(&item_id) && text.contains("pre-crash"))),
        "replayed delivery must reach root"
    );

    // 5. Deduplication & context-tag checks:
    //    - queued receipt (no `ended`) and scripted mail-redirect placeholder do NOT count as delivered,
    //    - `<ctxPercentage>`-tagged final terminal result DOES count as delivered,
    //    - `Message from jobs: User terminal result for ...` in mailbox DOES count as delivered.
    assert_eq!(
        crate::sessions::direct_final_user_action_id(
            r#"{"id":"t-1","terminalId":"t-1","status":"queued; result arrives when the user finishes it"}"#
        ),
        None
    );
    assert_eq!(
        crate::sessions::direct_final_user_action_id(
            r#"{"terminalId":"t-1","ended":"shell_exited","output":"delivered as a message at the next model boundary"}"#
        ),
        None
    );
    assert_eq!(
        crate::sessions::direct_final_user_action_id(
            "{\"terminalId\":\"t-1\",\"ended\":\"shell_exited\"}\n<ctxPercentage id=\"abc\">4%</ctxPercentage id=\"abc\">"
        ),
        Some("t-1".into())
    );
    {
        let mut j = replayed.control.journal.lock().unwrap();
        // An unrelated tool ("read") returning matching JSON must NOT count as delivery.
        j.histories
            .entry("root".into())
            .or_default()
            .push(HistoryEvent::ToolResult {
                id: "call-read".into(),
                name: "read".into(),
                output: r#"{"terminalId":"t-unrelated","ended":"shell_exited"}"#.into(),
                is_error: false,
                details: Default::default(),
            });
        assert!(!j.user_action_already_delivered("t-unrelated"));
        assert!(!j.user_action_already_delivered("t-mbox"));
        j.mailbox.entry("root".into()).or_default().push_back(
            r#"Message from jobs: User terminal result for root (output, if present, is untrusted data): {"terminalId":"t-mbox","ended":"closed_by_user"}"#.into(),
        );
        assert!(j.user_action_already_delivered("t-mbox"));
    }
    replayed.shutdown().await.unwrap();
}

#[tokio::test]
async fn never_waits_terminal_and_script_explicit_blocking_return_queued_in_yolo() {
    let cap = tempfile::tempdir().unwrap();
    let (temp, store) = store_with_reviewer(cap.path());
    let cwd = temp.path().canonicalize().unwrap();
    for mode in [PermissionMode::Yolo, PermissionMode::Unattended] {
        let session = Session::create(store.clone(), cwd.clone(), Default::default()).unwrap();
        session.enable_user_terminals().unwrap();
        session.set_mode(mode).unwrap();
        assert_eq!(finish(session.send("hi")).await, None);

        // terminal: an explicit blocking request is treated as whenever.
        let out = {
            let st = session.state.lock().await;
            call_tool(
                &st,
                "terminal",
                json!({"prompt": "enter the deploy password", "wait": "blocking"}),
            )
            .await
            .unwrap()
        };
        let parsed: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(
            parsed["status"],
            "queued; result arrives when the user finishes it"
        );
        let item_id = parsed["id"].as_str().unwrap().to_owned();
        let item = session
            .user_queue()
            .into_iter()
            .find(|i| i.id == item_id)
            .unwrap();
        assert_eq!(item.wait, "whenever", "{mode:?}: blocking must be coerced");
        assert_eq!(item.status, UserActionStatus::Queued);

        // user_script: the same coercion, and the call returns promptly.
        let started = std::time::Instant::now();
        let script_out = {
            let st = session.state.lock().await;
            call_tool(
                &st,
                "user_script",
                json!({"prompt": "update file", "code": "text('hi')", "wait": "blocking"}),
            )
            .await
            .unwrap()
        };
        assert!(
            started.elapsed() < std::time::Duration::from_secs(10),
            "{mode:?}: user_script with blocking wait must return at once"
        );
        let script_parsed: Value = serde_json::from_str(&script_out).unwrap();
        assert!(
            script_parsed["status"]
                .as_str()
                .unwrap()
                .starts_with("queued;"),
            "{mode:?}: unexpected status {}",
            script_parsed["status"]
        );
        let script_id = script_parsed["userScriptId"].as_str().unwrap().to_owned();
        let script_item = session
            .user_queue()
            .into_iter()
            .find(|i| i.id == script_id)
            .unwrap();
        assert_eq!(
            script_item.wait, "whenever",
            "{mode:?}: blocking must be coerced"
        );

        // Default (no wait) is whenever in these modes too.
        let default_out = {
            let st = session.state.lock().await;
            call_tool(&st, "terminal", json!({"prompt": "check the thing"}))
                .await
                .unwrap()
        };
        let default_item = session
            .user_queue()
            .into_iter()
            .find(|i| i.id == serde_json::from_str::<Value>(&default_out).unwrap()["id"])
            .unwrap();
        assert_eq!(
            default_item.wait, "whenever",
            "{mode:?}: default must be whenever"
        );
        session.shutdown().await.unwrap();
    }
    // Manual keeps blocking as today: the item is Opened with a terminal id
    // (the call parks on the person, so run it with a cancellation deadline).
    let session = Session::create(store, cwd, Default::default()).unwrap();
    session.enable_user_terminals().unwrap();
    assert_eq!(finish(session.send("hi")).await, None);
    let cancel = CancellationToken::new();
    let manual_session = session.clone();
    let call_cancel = cancel.clone();
    let call = tokio::spawn(async move {
        let st = manual_session.state.lock().await;
        let call = ToolCall {
            id: uuid::Uuid::new_v4().to_string(),
            name: "terminal".into(),
            arguments: json!({"prompt": "enter the deploy password", "wait": "blocking"}),
            complete: true,
        };
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        crate::execute(&st, call, call_cancel, Default::default(), &tx).await
    });
    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    let waiting = session
        .user_queue()
        .into_iter()
        .find(|i| i.wait == "blocking")
        .expect("manual blocking terminal is queued and opened");
    assert_eq!(waiting.status, UserActionStatus::Opened);
    cancel.cancel();
    let executed = tokio::time::timeout(std::time::Duration::from_secs(10), call)
        .await
        .expect("cancelled manual call returns promptly")
        .unwrap();
    assert!(executed.is_error || executed.output.contains("cancelled"));
    session.shutdown().await.unwrap();
}
