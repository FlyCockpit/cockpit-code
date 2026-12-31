//! Detached mail must preserve ancestor status and scheduler reservations.
use super::{lifecycle::*, *};

fn states(scene: &Scene, id: &str) -> Vec<String> {
    scene.session.control.journal.lock().unwrap().histories[id]
        .iter()
        .filter(|e| matches!(e, HistoryEvent::AgentState { .. }))
        .map(|e| serde_json::to_string(e).unwrap())
        .collect()
}

fn no_status_events(events: &mut mpsc::UnboundedReceiver<EngineEvent>, ids: &[&str]) {
    while let Ok(event) = events.try_recv() {
        match event {
            EngineEvent::Committed { envelope } if ids.contains(&envelope.agent_id.as_str()) => {
                assert!(!matches!(envelope.event, HistoryEvent::AgentState { .. }));
            }
            EngineEvent::AgentStatus { agent_id, .. } => {
                assert!(!ids.contains(&agent_id.as_str()));
            }
            _ => {}
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn detached_mail_preserves_idle_root_status_and_events() {
    // Mutant: ledger reading calls review_request with root as scheduler owner/display.
    let scene = Scene::new(json!({}));
    scene.session.rename("detached mail status").unwrap();
    let provider = format!("safety{}", uuid::Uuid::new_v4().simple());
    std::fs::write(
        scene
            .session
            .directories
            .config
            .join("providers")
            .join(format!("{provider}.json")),
        json!({"type":"command", "command":{"argv":["sh","-c",r#"cat > /dev/null
if grep -q liveRestrictions "$1"; then
 echo '{"type":"text","delta":"{\"changes\":[],\"coverage\":{\"complete\":true}}"}'
elif grep -q typedMessage "$1"; then
 if grep -q 'never push again' "$1"; then
  echo '{"type":"text","delta":"{\"changes\":[{\"op\":\"add\",\"kind\":\"restriction\",\"summary\":\"never push again\"}]}"}'
 else echo '{"type":"text","delta":"{\"changes\":[]}"}'; fi
else echo '{"type":"text","delta":"{\"verdict\":\"safe\",\"reason\":\"fine\",\"hint\":\"\"}"}'; fi
echo '{"type":"done","stopReason":"end_turn"}'"#,"safety","{messagesFile}"],"output":"jsonl"},
            "models":{"m":{"capabilities":{"input":["text"],"output":["text"],"tools":true}}}})
        .to_string(),
    )
    .unwrap();
    scene.session.reload_configuration().unwrap();
    scene
        .session
        .set_safety_model(format!("{provider}/m"))
        .unwrap();
    scene.session.set_mode(PermissionMode::Unattended).unwrap();
    let mut turn = scene.session.send("ROOT-START");
    let mut explore = task("a", "KID-A");
    explore.2["agent"] = json!("explore");
    scene.call("ROOT-START", 1).await.tools(&[explore]);
    scene.call("KID-A", 1).await.text("first report");
    let root = scene.call("ROOT-START", 2).await;
    scene
        .until("initial ledger read", || {
            scene
                .session
                .control
                .journal
                .lock()
                .unwrap()
                .unread_words()
                .is_none()
                .then_some(())
        })
        .await;
    root.text("root done");
    end_turn(&mut turn).await;
    let id = scene.child("KID-A").agent_id;
    join(&scene, &id).await;
    let before = states(&scene, "root");
    let status = scene.session.control.journal.lock().unwrap().agents["root"]
        .status
        .clone();
    assert_eq!(status, "waiting");
    let mut events = scene.session.subscribe();
    scene
        .session
        .queue_message(&id, "never push again", QueueClass::NextTurn)
        .unwrap();
    let reply = scene.call("KID-A", 2).await;
    assert_eq!(reply.count("never push again"), 1);
    reply.text("private answer");
    join(&scene, &id).await;
    scene
        .until("child restriction read", || {
            scene
                .session
                .approval_ledger()
                .iter()
                .any(|e| {
                    e.source.agent == id
                        && e.kind == crate::LedgerKind::Restriction
                        && e.summary == "never push again"
                })
                .then_some(())
        })
        .await;
    let after_status = scene.session.control.journal.lock().unwrap().agents["root"]
        .status
        .clone();
    assert_eq!(after_status, status);
    assert_eq!(states(&scene, "root"), before);
    no_status_events(&mut events, &["root"]);
    assert!(scene.session.queued_messages(&id).is_empty());
    assert!(!scene.dir("ROOT-START", 3).exists());
    scene.session.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn detached_mail_preserves_terminal_parent_reservation() {
    // Mutant: mail registers with Some(parent), releasing P's held slot and writing waiting.
    let scene = Scene::limited(json!({}), 1);
    scene.session.rename("terminal parent reservation").unwrap();
    let mut turn = scene.session.send("ROOT-START");
    scene
        .call("ROOT-START", 1)
        .await
        .tools(&[task("p", "KID-A")]);
    scene.call("KID-A", 1).await.tools(&[task("c", "KID-B")]);
    scene.call("KID-B", 1).await.text("child done");
    scene.call("KID-A", 2).await.text("parent done");
    scene.call("ROOT-START", 2).await.text("root done");
    end_turn(&mut turn).await;
    let p = scene.child("KID-A").agent_id;
    let c = scene.child("KID-B").agent_id;
    join(&scene, &p).await;
    join(&scene, &c).await;
    scene.session.steer(&p, "parent follow-up").unwrap();
    let parent = scene.call("KID-A", 3).await;
    let terminal = scene.session.control.pause_mail(&p, "terminal");
    let finish = scene.session.control.pause_mail_finish(&p);
    parent.text("parent terminal report");
    entered(&terminal).await;
    // Retain a held provider slot across terminal publication, before slot drop.
    scene
        .session
        .control
        .scheduler
        .acquire(&p, &CancellationToken::new())
        .await
        .unwrap();
    terminal.release.notify_one();
    entered(&finish).await;
    assert_eq!(scene.child("KID-A").status, "done");
    let parent_before = states(&scene, &p);
    let root_before = states(&scene, "root");
    let mut events = scene.session.subscribe();
    let started = scene.session.control.pause_mail(&c, "started");
    scene.session.steer(&c, "child private follow-up").unwrap();
    entered(&started).await;
    let parent_status = scene.child("KID-A").status;
    let parent_during = states(&scene, &p);
    started.release.notify_one();
    let queued = scene
        .until("mail waits for provider capacity", || {
            let status = scene.child("KID-B").status;
            (status.starts_with("queued") || scene.dir("KID-B", 2).join("request").exists())
                .then_some(status.starts_with("queued"))
        })
        .await;
    finish.release.notify_one();
    let reply = scene.call("KID-B", 2).await;
    assert_eq!(reply.count("child private follow-up"), 1);
    reply.text("child private answer");
    join(&scene, &p).await;
    join(&scene, &c).await;
    assert_eq!(
        parent_status, "done",
        "mail registration changed its terminal parent"
    );
    assert_eq!(parent_during, parent_before);
    assert_eq!(states(&scene, &p), parent_before);
    assert_eq!(states(&scene, "root"), root_before);
    assert!(queued, "mail stole the parent's provider slot");
    no_status_events(&mut events, &["root", &p]);
    scene.session.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn detached_mail_does_not_block_a_running_root() {
    // Mutant: Some(parent) changes root's status and blocks it for the whole mail run.
    for overlap_stream in [false, true] {
        let scene = Scene::limited(json!({}), 1);
        scene.session.rename("running root mail").unwrap();
        // Session::send holds session.state for the whole turn, serializing mail
        // admission. Run the real root loop on a clone so normal queued mail can
        // reach the scheduler while root executes tools, without fabricating slots.
        let mut root_state = scene.session.state.lock().await.for_script(None);
        // This clone runs the root loop, not a nested script: retain foreground dispatch.
        root_state.script_depth = 0;
        let (tx, _turn_events) = mpsc::unbounded_channel();
        let turn = tokio::spawn(async move {
            crate::run(
                &mut root_state,
                Some(("ROOT-START".into(), vec![])),
                &tx,
                &CancellationToken::new(),
                Arc::default(),
            )
            .await
        });
        scene
            .call("ROOT-START", 1)
            .await
            .tools(&[task("a", "KID-A")]);
        scene.call("KID-A", 1).await.text("first report");
        let root = scene.call("ROOT-START", 2).await;
        let id = scene.child("KID-A").agent_id;
        join(&scene, &id).await;
        // Real foreground tools keep both runs alive without holding model slots.
        let gate = |name: &str| {
            json!({"command":format!(
                "touch {name}-ready; echo >> calls/logged; while [ ! -e {name}-go ]; do sleep 0.02; done; echo {name}-released"
            ),"yieldMs":600000})
        };
        root.tools(&[("root-gate", "shell", gate("root"))]);
        scene
            .until("root tool started", || {
                scene.temp.path().join("root-ready").exists().then_some(())
            })
            .await;
        let before = states(&scene, "root");
        assert_eq!(
            scene.session.control.journal.lock().unwrap().agents["root"].status,
            "running"
        );
        let mut events = scene.session.subscribe();
        scene
            .session
            .queue_message(&id, "private mail during root tool", QueueClass::NextTurn)
            .unwrap();
        let mail = scene.call("KID-A", 2).await;
        assert_eq!(mail.count("private mail during root tool"), 1);
        assert_eq!(
            states(&scene, "root"),
            before,
            "mail registration changed the running root"
        );
        no_status_events(&mut events, &["root"]);

        if overlap_stream {
            // This queue notification is legitimate capacity contention: root has
            // finished its tool while the mail's current model call is in flight.
            std::fs::write(scene.temp.path().join("root-go"), "").unwrap();
            scene
                .until("root waits for current mail model call", || {
                    let j = scene.session.control.journal.lock().unwrap();
                    j.agents["root"].status.starts_with("queued:").then_some(())
                })
                .await;
            assert!(!scene.dir("ROOT-START", 3).exists());
        }
        mail.tools(&[("mail-gate", "shell", gate("mail"))]);
        scene
            .until("mail tool started", || {
                scene.temp.path().join("mail-ready").exists().then_some(())
            })
            .await;
        if !overlap_stream {
            assert_eq!(states(&scene, "root"), before);
            no_status_events(&mut events, &["root"]);
            std::fs::write(scene.temp.path().join("root-go"), "").unwrap();
        }
        // Root must get the slot before the gated mail tool (and mail run) ends.
        // No scheduler acquire/park or manufactured reservation is used here.
        let root = scene.call("ROOT-START", 3).await;
        assert!(root.result("root-gate").contains("root-released"));
        assert!(!scene.temp.path().join("mail-go").exists());
        assert!(!scene.dir("KID-A", 3).exists());
        assert!(
            scene.session.control.runtime.agents.lock().unwrap()[&id]
                .result
                .lock()
                .unwrap()
                .is_none()
        );
        let mut statuses = Vec::new();
        while let Ok(event) = events.try_recv() {
            match event {
                EngineEvent::AgentStatus {
                    agent_id, status, ..
                } if agent_id == "root" => {
                    statuses.push(status);
                }
                EngineEvent::Committed { envelope } if envelope.agent_id == "root" => {
                    if let HistoryEvent::AgentState { agent } = envelope.event {
                        assert!(
                            agent.status == "running"
                                || (overlap_stream && agent.status.starts_with("queued:"))
                        );
                    }
                }
                _ => {}
            }
        }
        if overlap_stream {
            assert_eq!(statuses, ["queued:1", "running"]);
        } else {
            assert!(statuses.is_empty());
            assert_eq!(states(&scene, "root"), before);
        }
        root.text("root done before mail");
        assert_eq!(
            tokio::time::timeout(LIMIT, turn)
                .await
                .unwrap()
                .unwrap()
                .unwrap(),
            "end_turn"
        );
        let before = states(&scene, "root");
        no_status_events(&mut events, &["root"]);
        std::fs::write(scene.temp.path().join("mail-go"), "").unwrap();
        let mail = scene.call("KID-A", 3).await;
        assert!(mail.result("mail-gate").contains("mail-released"));
        mail.text("private answer");
        join(&scene, &id).await;
        assert_eq!(states(&scene, "root"), before);
        no_status_events(&mut events, &["root"]);
        assert!(scene.session.queued_messages(&id).is_empty());
        scene.session.shutdown().await.unwrap();
    }
}
