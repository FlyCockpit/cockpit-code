//! Goals, scope escalations and mode switches never wait for a person in yolo
//! and unattended mode. Manual and auto wait as before.
use super::*;
use crate::{ApprovalDecision, PendingApproval, UNATTENDED_DENIED, scopes::ScopeRequest};
use tokio::sync::oneshot;

const NEVER_WAIT: [PermissionMode; 2] = [PermissionMode::Yolo, PermissionMode::Unattended];

type Events = tokio::sync::mpsc::UnboundedReceiver<EngineEvent>;
/// A scene whose goal has been drafted. Dropping the events cancels its turn.
async fn drafted(mode: PermissionMode) -> (Scene, Events) {
    let scene = Scene::new(json!({"permissions":{"mode":mode}}));
    let turn = scene.session.goal_start("ROOT-START").unwrap();
    scene.call("ROOT-START", 1).await.tools(&[(
        "add",
        "criteria",
        json!({"action":"add","kind":"acceptance","text":"it works"}),
    )]);
    scene.call("ROOT-START", 2).await.text("drafted");
    (scene, turn)
}
fn roadblock() -> [(&'static str, &'static str, Value); 1] {
    [(
        "rb",
        "criteria",
        json!({"action":"roadblock","reason":"cannot reach the server"}),
    )]
}
async fn stop(scene: Scene) {
    scene.session.cancel();
    tokio::time::timeout(LIMIT, scene.session.shutdown())
        .await
        .expect("shutdown is not held up")
        .unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn never_waits_goal_starts_and_goes_on_past_a_roadblock() {
    for mode in NEVER_WAIT {
        let (scene, _turn) = drafted(mode).await;
        let mut events = scene.session.subscribe();
        // Nobody approves the draft.
        let call = scene.call("ROOT-START", 3).await;
        assert!(call.count("Continue the active goal") > 0, "{mode:?}");
        let run = scene.session.goal_status().unwrap();
        assert_eq!((&*run.phase, &*run.disposition), ("executing", "running"));
        let contract = scene.session.contract("root");
        assert!(contract.acceptance.iter().all(|c| c.owner == "user"));
        call.tools(&roadblock());
        // The same turn goes on, and its tools work.
        let call = scene.call("ROOT-START", 4).await;
        assert!(call.result("rb").contains("does not wait for a person"));
        call.tools(&[
            ("look", "read", json!({"path":"missing"})),
            (
                "step",
                "criteria",
                json!({"action":"set_objective","text":"it works"}),
            ),
        ]);
        let call = scene.call("ROOT-START", 5).await;
        assert!(!call.result("look").contains("roadblocked"), "{mode:?}");
        // So does the goal, with the next turn.
        call.text("worked around it");
        let _next = scene.call("ROOT-START", 6).await;
        assert!(scene.session.contract("root").roadblock().is_some());
        assert_eq!(scene.session.goal_status().unwrap().disposition, "running");
        let mut asked = 0;
        while let Ok(event) = events.try_recv() {
            assert!(!matches!(event, EngineEvent::GoalDraft { .. }), "{mode:?}");
            asked += usize::from(matches!(event, EngineEvent::RoadblockRequest { .. }));
        }
        assert_eq!(asked, 1, "{mode:?}: the user is told once");
        stop(scene).await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_goal_waits_for_approval_and_at_a_roadblock_in_auto() {
    let (scene, _turn) = drafted(PermissionMode::Auto).await;
    scene.session.wait_until_idle().await.unwrap();
    let run = scene.session.goal_status().unwrap();
    assert_eq!((&*run.phase, &*run.disposition), ("draft", "paused"));
    let _turn = scene.session.goal_approve(run.contract).unwrap();
    scene.call("ROOT-START", 3).await.tools(&roadblock());
    scene.session.wait_until_idle().await.unwrap();
    let run = scene.session.goal_status().unwrap();
    assert_eq!(run.disposition, "roadblocked");
    stop(scene).await;
}

/// A goal that already waits for the user goes on when the mode stops waiting.
#[tokio::test(flavor = "multi_thread")]
async fn never_waits_switch_starts_a_parked_goal() {
    for mode in NEVER_WAIT {
        let (scene, _turn) = drafted(PermissionMode::Auto).await;
        scene.session.wait_until_idle().await.unwrap();
        // Another attended mode leaves the draft to the user.
        scene.session.set_mode(PermissionMode::Manual).unwrap();
        assert!(!scene.session.control.goal_parked());
        assert_eq!(scene.session.goal_status().unwrap().phase, "draft");
        // Nobody approves it.
        scene.session.set_mode(mode).unwrap();
        let call = scene.call("ROOT-START", 3).await;
        assert!(call.count("Continue the active goal") > 0, "{mode:?}");
        let run = scene.session.goal_status().unwrap();
        assert_eq!((&*run.phase, &*run.disposition), ("executing", "running"));
        let contract = scene.session.contract("root");
        assert!(contract.acceptance.iter().all(|c| c.owner == "user"));

        // Nor does anybody answer the roadblock it stops at.
        scene.session.set_mode(PermissionMode::Manual).unwrap();
        call.tools(&roadblock());
        scene.session.wait_until_idle().await.unwrap();
        let run = scene.session.goal_status().unwrap();
        assert_eq!(run.disposition, "roadblocked");
        scene.session.set_mode(mode).unwrap();
        let _call = scene.call("ROOT-START", 4).await;
        assert_eq!(scene.session.goal_status().unwrap().disposition, "running");
        // It stays open for the user.
        assert!(scene.session.contract("root").roadblock().is_some());
        stop(scene).await;
    }
}

/// Whoever stopped the goal at its roadblock meant it, in every mode.
#[tokio::test(flavor = "multi_thread")]
async fn a_goal_the_user_stopped_stays_stopped_in_yolo() {
    let (scene, _turn) = drafted(PermissionMode::Auto).await;
    let session = &scene.session;
    session.wait_until_idle().await.unwrap();
    let contract = session.goal_status().unwrap().contract;
    let _turn = session.goal_approve(contract).unwrap();
    scene.call("ROOT-START", 3).await.tools(&roadblock());
    session.wait_until_idle().await.unwrap();
    let id = session.contract("root").roadblock().unwrap().id.clone();
    let turn = session.resolve_roadblock(&id, "stop", None, false, None);
    assert!(turn.unwrap().is_none());
    session.set_mode(PermissionMode::Yolo).unwrap();
    assert!(!session.control.goal_parked());
    session.wait_until_idle().await.unwrap();
    assert_eq!(session.goal_status().unwrap().disposition, "roadblocked");
    stop(scene).await;
}

/// A child's roadblock is its parent's to answer, in every mode.
#[tokio::test(flavor = "multi_thread")]
async fn a_childs_roadblock_still_returns_to_its_parent_in_yolo() {
    let scene = Scene::new(json!({"permissions":{"mode":"yolo"}}));
    let _turn = scene.session.send("ROOT-START");
    let (id, name, mut child) = task("a", "KID-A");
    child["acceptance"] = json!([{"text":"it works"}]);
    scene
        .call("ROOT-START", 1)
        .await
        .tools(&[(id, name, child)]);
    scene.call("KID-A", 1).await.tools(&roadblock());
    let root = scene.call("ROOT-START", 2).await;
    assert!(root.result("a").contains("cannot reach the server"));
    assert_eq!(scene.child("KID-A").status, "roadblocked");
    drop(root);
    stop(scene).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn never_waits_switch_decides_every_open_approval() {
    for mode in NEVER_WAIT {
        let scene = Scene::new(json!({"permissions":{"mode":"manual"}}));
        let session = &scene.session;
        let (decision, decided) = oneshot::channel();
        let pending = PendingApproval {
            decision,
            safety: None,
            agent: "root".into(),
        };
        let approvals = || session.control.approvals.lock().unwrap();
        approvals().insert("a".into(), pending);
        // Protected: this one asked in unattended sessions too.
        let guidance = scene.temp.path().join(".cockpit-code/reviewer-guidance.md");
        let ask = |id: &str| {
            let call = crate::ToolCall {
                id: id.into(),
                name: "write".into(),
                arguments: json!({}),
                complete: true,
            };
            let cwd = session.cwd();
            let op = crate::tools::PreparedOperation::metadata(call, cwd, Some(guidance.clone()));
            let gate = session.gate.clone();
            tokio::spawn(async move { gate.authorize(&op, &CancellationToken::new()).await })
        };
        // The second waits behind the first and has not asked yet.
        let asked = [ask("first"), ask("second")];
        scene
            .until("the approval", || (approvals().len() == 2).then_some(()))
            .await;
        session.set_mode(mode).unwrap();
        assert!(approvals().is_empty());
        let yolo = mode == PermissionMode::Yolo;
        match decided.await.unwrap() {
            ApprovalDecision::Once => assert!(yolo),
            ApprovalDecision::Deny { feedback } => {
                assert!(!yolo && feedback == UNATTENDED_DENIED);
            }
            other => panic!("{other:?}"),
        }
        for call in asked {
            let result = tokio::time::timeout(LIMIT, call).await.unwrap().unwrap();
            assert_eq!(result.is_ok(), yolo, "{mode:?}: {result:?}");
        }
        stop(scene).await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn never_waits_switch_releases_blocking_questions() {
    for mode in NEVER_WAIT {
        let scene = Scene::new(json!({"permissions":{"mode":"manual"}}));
        let control = scene.session.control.clone();
        let questions = json!({"questions":[{"text":"which?","kind":"text"}]});
        let ask = || {
            let questions = crate::questions::parse(&questions).unwrap();
            control
                .ask_questions("root", None, questions, true)
                .unwrap()
        };
        let blocking = |id: &str| control.journal.lock().unwrap().questions[id].blocking;
        let id = ask();
        let waiter = tokio::spawn({
            let (control, id) = (control.clone(), id.clone());
            async move {
                let cancel = CancellationToken::new();
                control.wait_question("root", &id, &cancel).await
            }
        });
        scene
            .until("the parked agent", || {
                let journal = control.journal.lock().unwrap();
                (journal.agents["root"].status == "waiting").then_some(())
            })
            .await;
        assert!(blocking(&id));
        scene.session.set_mode(mode).unwrap();
        assert!(!blocking(&id), "{mode:?}");
        let answer = tokio::time::timeout(LIMIT, waiter).await;
        assert_eq!(answer.unwrap().unwrap().unwrap(), None, "{mode:?}");
        // One that was asked just before the switch is not waited for either.
        let late = ask();
        let cancel = CancellationToken::new();
        let answer = control.wait_question("root", &late, &cancel);
        let answer = tokio::time::timeout(LIMIT, answer).await.unwrap();
        assert_eq!(answer.unwrap(), None, "{mode:?}");
        // Both stay open for the user.
        assert_eq!(scene.session.pending_questions().len(), 2);
        // An answer that beats the waiter comes as mail, and only once.
        control.answer_question(&late, "blue".into()).unwrap();
        let answer = control.wait_question("root", &late, &cancel);
        let answer = tokio::time::timeout(LIMIT, answer).await.unwrap();
        assert_eq!(answer.unwrap(), None, "{mode:?}");
        stop(scene).await;
    }
}

/// A root's write to `path` that waits, escalated to the user if `escalated`.
fn request(scene: &Scene, escalated: bool) -> (String, PathBuf) {
    let id = uuid::Uuid::new_v4().to_string();
    // Resolved, as in a real request: the temp folder of macOS is a link.
    let folder = std::fs::canonicalize(scene.temp.path()).unwrap();
    let path = folder.join(format!("{id}.txt"));
    std::fs::write(&path, "before").unwrap();
    let request = ScopeRequest {
        id: id.clone(),
        requester: "root".into(),
        owner: "root".into(),
        path: path.clone(),
        cwd: scene.temp.path().to_owned(),
        call: crate::ToolCall {
            id: "call".into(),
            name: "write".into(),
            arguments: json!({"path":path,"content":"after"}),
            complete: true,
        },
        requested_old_string: None,
        requested_path: None,
        expected_hash: Some(crate::context::digest(b"before")),
        job_id: None,
        parent_call_id: None,
        status: "pending".into(),
        resolved_by: None,
        escalation: escalated.then(|| "the user must decide".into()),
        wait: false,
        reason: None,
        output: None,
        created: sessions::now(),
        updated: sessions::now(),
    };
    let event = HistoryEvent::ScopeRequest { request };
    scene.session.control.commit("root", event).unwrap();
    (id, path)
}
async fn answered(scene: &Scene, id: &str) -> ScopeRequest {
    scene
        .until("the answered request", || {
            let journal = scene.session.control.journal.lock().unwrap();
            let request = &journal.scope_requests[id];
            let open = matches!(&*request.status, "pending" | "applying");
            (!open).then(|| request.clone())
        })
        .await
}

#[tokio::test(flavor = "multi_thread")]
async fn never_waits_escalated_scope_is_answered_by_the_mode() {
    for (mode, status, by, content) in [
        (PermissionMode::Yolo, "applied", "yolo", "after"),
        (
            PermissionMode::Unattended,
            "rejected",
            "unattended",
            "before",
        ),
    ] {
        let scene = Scene::new(json!({"permissions":{"mode":"manual"}}));
        let check = |request: ScopeRequest, path: &PathBuf| {
            assert_eq!(request.status, status, "{:?}", request.output);
            assert_eq!(request.resolved_by.as_deref(), Some(by));
            assert_eq!(std::fs::read_to_string(path).unwrap(), content);
            if by == "unattended" {
                assert!(request.reason.unwrap().contains("inside your own scope"));
            }
        };
        // Tools need an agent that has had a turn.
        let _turn = scene.session.send("ROOT-START");
        scene.call("ROOT-START", 1).await.text("ready");
        scene.session.wait_until_idle().await.unwrap();
        // The answer is also mail: its turn would take the session from this test.
        scene.session.coordinator.lock().unwrap().mail_suspended = true;
        // Open when the mode changes.
        let (id, path) = request(&scene, true);
        scene.session.set_mode(mode).unwrap();
        check(answered(&scene, &id).await, &path);
        // Escalated in the mode.
        let (id, path) = request(&scene, false);
        let escalate = crate::ToolCall {
            id: "escalate".into(),
            name: "scope".into(),
            arguments: json!({"action":"resolve","requestId":id,"decision":"escalate","why":"unsure"}),
            complete: true,
        };
        let state = scene.session.state.lock().await;
        let (tx, _events) = tokio::sync::mpsc::unbounded_channel();
        let cancel = CancellationToken::new();
        let output = crate::execute(&state, escalate, cancel, Default::default(), &tx);
        let output = tokio::time::timeout(LIMIT, output).await.unwrap();
        assert!(!output.is_error, "{}", output.output);
        drop(state);
        check(answered(&scene, &id).await, &path);
        stop(scene).await;
    }
}

/// What cannot be applied is refused, so its requester does not wait for ever.
#[tokio::test(flavor = "multi_thread")]
async fn never_waits_escalated_scope_that_cannot_be_applied_is_refused() {
    let scene = Scene::new(json!({"permissions":{"mode":"manual"}}));
    let (id, path) = request(&scene, true);
    // No file can be compared with the one the request was made for.
    std::fs::remove_file(&path).unwrap();
    std::fs::create_dir(&path).unwrap();
    scene.session.set_mode(PermissionMode::Yolo).unwrap();
    let request = answered(&scene, &id).await;
    assert_ne!(request.status, "applied");
    assert!(request.reason.is_some());
    stop(scene).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn an_escalated_scope_waits_for_the_user_in_auto() {
    let scene = Scene::new(json!({"permissions":{"mode":"manual"}}));
    let (id, _path) = request(&scene, true);
    scene.session.set_mode(PermissionMode::Auto).unwrap();
    // Nothing was started that could answer it later.
    let answers = &scene.session.control.terminals.work;
    assert!(answers.lock().unwrap().tasks.is_empty());
    let pending = scene.session.pending_scope_requests();
    assert!(pending.iter().any(|r| r.id == id && r.status == "pending"));
    stop(scene).await;
}
