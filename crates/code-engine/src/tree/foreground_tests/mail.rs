//! Finished-child user mail: every test names the lost-mail mutant it excludes.
use super::*;

mod lifecycle;
mod review2;
mod review3;
mod review4;
mod review5;
mod review6;
mod status;

async fn end_turn(turn: &mut mpsc::UnboundedReceiver<EngineEvent>) {
    while let Some(event) = turn.recv().await {
        if matches!(event, EngineEvent::TurnEnd { .. }) {
            return;
        }
    }
    panic!("turn ended without TurnEnd");
}
async fn published(scene: &Scene, id: &str) {
    scene
        .until("child result published", || {
            scene
                .session
                .control
                .runtime
                .result_published(id)
                .then_some(())
        })
        .await;
}
fn words(scene: &Scene, id: &str) -> Vec<String> {
    scene
        .session
        .control
        .journal
        .lock()
        .unwrap()
        .user_words()
        .iter()
        .filter(|w| w.agent == id)
        .map(|w| w.text.clone())
        .collect()
}
fn launches(scene: &Scene, id: &str) -> usize {
    scene.session.control.journal.lock().unwrap().histories[id]
        .iter()
        .filter(|e| matches!(e, HistoryEvent::AgentStarted { .. }))
        .count()
}
async fn error(events: &mut mpsc::UnboundedReceiver<EngineEvent>) -> String {
    tokio::time::timeout(LIMIT, async {
        loop {
            match events.recv().await {
                Some(EngineEvent::Error { error }) => return error.message,
                Some(EngineEvent::AgentEvent { event, .. }) => {
                    if let EngineEvent::Error { error } = *event {
                        return error.message;
                    }
                }
                _ => {}
            }
        }
    })
    .await
    .expect("no continuation refusal")
}

#[tokio::test(flavor = "multi_thread")]
async fn next_turn_mail_left_at_finish_starts_one_continuation() {
    // Mutant: only enqueue kicks; a running child's NextTurn mail stays stranded.
    let scene = Scene::new(json!({}));
    let mut turn = scene.session.send("ROOT-START");
    scene
        .call("ROOT-START", 1)
        .await
        .tools(&[task("a", "KID-A")]);
    let first = scene.call("KID-A", 1).await;
    let id = scene.child("KID-A").agent_id;
    scene
        .session
        .queue_message(&id, "mail after task", QueueClass::NextTurn)
        .unwrap();
    assert!(words(&scene, &id).is_empty());
    first.text("first report");
    scene.call("ROOT-START", 2).await.text("root done");
    end_turn(&mut turn).await;
    let second = scene.call("KID-A", 2).await;
    assert_eq!(second.count("mail after task"), 1);
    assert_eq!(words(&scene, &id), ["mail after task"]);
    assert!(scene.session.queued_messages(&id).is_empty());
    second.text("second report");
    published(&scene, &id).await;
    assert_eq!(launches(&scene, &id), 2);
    scene.session.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn mail_in_the_done_before_result_window_is_delivered_once() {
    // Mutant: status snapshots or missing post-result kick lose this exact race.
    let scene = Scene::new(json!({}));
    let mut turn = scene.session.send("ROOT-START");
    scene
        .call("ROOT-START", 1)
        .await
        .tools(&[task("a", "KID-A")]);
    let first = scene.call("KID-A", 1).await;
    let id = scene.child("KID-A").agent_id;
    let pause = scene.session.control.pause_mail_finish(&id);
    first.text("first report");
    tokio::time::timeout(LIMIT, pause.entered.notified())
        .await
        .unwrap();
    assert_eq!(
        scene.session.control.journal.lock().unwrap().agents[&id].status,
        "done"
    );
    assert!(!scene.session.control.runtime.result_published(&id));
    scene
        .session
        .queue_message(&id, "window mail", QueueClass::Interrupt)
        .unwrap();
    // Mutant: deleting result_published from readiness reserves too early,
    // even though the state lock prevents the continuation from launching yet.
    assert!(
        !scene
            .session
            .control
            .queue
            .lock()
            .unwrap()
            .continuation_pending(&id)
    );
    assert_eq!(launches(&scene, &id), 1);
    assert!(words(&scene, &id).is_empty());
    pause.release.notify_one();
    scene.call("ROOT-START", 2).await.text("root done");
    end_turn(&mut turn).await;
    let second = scene.call("KID-A", 2).await;
    assert_eq!(second.count("window mail"), 1);
    assert_eq!(words(&scene, &id), ["window mail"]);
    second.text("second report");
    published(&scene, &id).await;
    assert_eq!(launches(&scene, &id), 2);
    scene.session.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn rapid_finished_child_mail_waits_together_and_imports_attachments() {
    // Mutants: one continuation per steer, pre-delivery user_prompted, and skipping import.
    let scene = Scene::new(json!({}));
    let mut events = scene.session.subscribe();
    let mut turn = scene.session.send("ROOT-START");
    scene
        .call("ROOT-START", 1)
        .await
        .tools(&[task("a", "KID-A")]);
    scene.call("KID-A", 1).await.text("first report");
    let root = scene.call("ROOT-START", 2).await;
    let id = scene.child("KID-A").agent_id;
    published(&scene, &id).await;
    scene.session.control.agent_status(&id, "failed").unwrap();
    std::fs::write(scene.temp.path().join("note.txt"), "ATTACHED-CONTENT").unwrap();
    scene.session.steer(&id, "first mail").unwrap();
    scene.session.steer(&id, "second mail").unwrap();
    scene
        .session
        .queue_message(
            &id,
            "third mail <attachment id=\"a\" kind=\"text\">note.txt</attachment id=\"a\">",
            QueueClass::NextTurn,
        )
        .unwrap();
    assert_eq!(scene.session.queued_messages(&id).len(), 3);
    assert!(words(&scene, &id).is_empty());
    root.text("root done");
    end_turn(&mut turn).await;
    let call = scene.call("KID-A", 2).await;
    let shown = serde_json::to_string(&call.request).unwrap();
    for text in ["first mail", "second mail", "third mail"] {
        assert_eq!(call.count(text), 1, "{shown}");
    }
    // Command providers receive an asset reference, with the imported bytes on disk.
    let attached = call
        .request
        .iter()
        .find(|e| e["attachments"].is_array())
        .unwrap();
    let attachment: Attachment =
        serde_json::from_value(attached["attachments"][0].clone()).unwrap();
    let assets = scene
        .session
        .control
        .journal
        .lock()
        .unwrap()
        .dir
        .join("assets");
    assert_eq!(
        crate::attachments::read(Some(&assets), &attachment).unwrap(),
        b"ATTACHED-CONTENT"
    );
    assert!(shown.find("first mail") < shown.find("second mail"));
    assert!(shown.find("second mail") < shown.find("third mail"));
    assert_eq!(
        words(&scene, &id),
        ["first mail", "second mail", "third mail"]
    );
    assert!(scene.session.queued_messages(&id).is_empty());
    {
        let j = scene.session.control.journal.lock().unwrap();
        assert!(j.histories[&id].iter().any(|e| matches!(e,
            HistoryEvent::User { attachments, .. } if attachments.len() == 1)));
        assert!(!j.histories[&id].iter().any(|e| matches!(e,
            HistoryEvent::Message { from, .. } if from == "user")));
    }
    call.text("second report");
    published(&scene, &id).await;
    assert_eq!(launches(&scene, &id), 2);
    while let Ok(event) = events.try_recv() {
        match event {
            EngineEvent::Error { error } => panic!("{error}"),
            EngineEvent::AgentEvent { event, .. } => {
                assert!(!matches!(*event, EngineEvent::Error { .. }), "{event:?}")
            }
            _ => {}
        }
    }
    scene.session.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn refused_mail_survives_and_retries_on_reclassify_or_another_finish() {
    // Mutants: removing/recording refused mail, omitting reclassify kick or only kicking self.
    for retry in ["reclassify", "finish", "racing"] {
        let scene = Scene::new(json!({"subagents":{"maxConcurrentChildren":1}}));
        let mut turn = scene.session.send("ROOT-START");
        scene
            .call("ROOT-START", 1)
            .await
            .tools(&[task("a", "KID-A")]);
        scene.call("KID-A", 1).await.text("first report");
        let root = scene.call("ROOT-START", 2).await;
        let id = scene.child("KID-A").agent_id;
        published(&scene, &id).await;
        let mut b = task("b", "KID-B");
        b.2["background"] = json!(true);
        root.tools(&[b]);
        let other = scene.call("KID-B", 1).await;
        scene.call("ROOT-START", 3).await.text("root done");
        end_turn(&mut turn).await;
        // B's finish posts a job notice that wakes idle root after a short batching
        // window. That turn holds the session state lock A's continuation needs, and
        // nothing here answers its model call: suspend automatic root turns.
        scene.session.cancel();
        let mut events = scene.session.subscribe();
        let racing =
            (retry == "racing").then(|| scene.session.control.pause_mail(&id, "attempted"));
        let mail = scene
            .session
            .queue_message(&id, "retry mail", QueueClass::NextTurn)
            .unwrap();
        if let Some(pause) = racing {
            // Mutant: emitting a refusal even when a capacity-releasing finish has
            // already requested the retry that will immediately follow it.
            tokio::time::timeout(LIMIT, pause.entered.notified())
                .await
                .unwrap();
            let other_id = scene.child("KID-B").agent_id;
            other.text("other done");
            lifecycle::join(&scene, &other_id).await;
            pause.release.notify_one();
            let call = scene.call("KID-A", 2).await;
            assert_eq!(call.count("retry mail"), 1);
            call.text("retry report");
            lifecycle::join(&scene, &id).await;
            lifecycle::no_errors(&mut events);
        } else {
            let refusal = error(&mut events).await;
            assert!(
                refusal.contains("maxConcurrentChildren") && refusal.contains("still queued"),
                "{refusal}"
            );
            assert!(words(&scene, &id).is_empty());
            assert_eq!(scene.session.queued_messages(&id)[0].id, mail);
            if retry == "reclassify" {
                // Finish B with its final kick paused: only reclassify can retry A.
                let other_id = scene.child("KID-B").agent_id;
                let pause = scene.session.control.pause_mail_finish(&other_id);
                other.text("other done");
                tokio::time::timeout(LIMIT, pause.entered.notified())
                    .await
                    .unwrap();
                scene
                    .session
                    .reclassify(mail, QueueClass::Interrupt)
                    .unwrap();
                let call = scene.call("KID-A", 2).await;
                assert_eq!(call.count("retry mail"), 1);
                call.text("retry report");
                published(&scene, &id).await;
                pause.release.notify_one();
                published(&scene, &other_id).await;
            } else {
                other.text("other done");
                let call = scene.call("KID-A", 2).await;
                assert_eq!(call.count("retry mail"), 1);
                call.text("retry report");
                published(&scene, &id).await;
            }
        }
        assert_eq!(words(&scene, &id), ["retry mail"]);
        assert!(scene.session.queued_messages(&id).is_empty());
        assert_eq!(launches(&scene, &id), 2);
        scene.session.shutdown().await.unwrap();
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn shutdown_awaits_pending_mail_without_delivery() {
    // Mutant: untracked/non-cancellable state-lock wait or user_prompted before delivery.
    let scene = Scene::new(json!({}));
    let mut turn = scene.session.send("ROOT-START");
    scene
        .call("ROOT-START", 1)
        .await
        .tools(&[task("a", "KID-A")]);
    scene.call("KID-A", 1).await.text("first report");
    scene.call("ROOT-START", 2).await.text("root done");
    end_turn(&mut turn).await;
    let id = scene.child("KID-A").agent_id;
    published(&scene, &id).await;
    let mut events = scene.session.subscribe();
    let state = scene.session.state.lock().await;
    let before: std::collections::HashSet<_> = scene
        .session
        .control
        .title_work
        .lock()
        .unwrap()
        .tasks
        .iter()
        .map(|task| task.id())
        .collect();
    let mail = scene
        .session
        .queue_message(&id, "cancelled mail", QueueClass::Steer)
        .unwrap();
    assert!(
        scene
            .session
            .control
            .queue
            .lock()
            .unwrap()
            .continuation_pending(&id)
    );
    let handles: Vec<_> = scene
        .session
        .control
        .title_work
        .lock()
        .unwrap()
        .tasks
        .iter()
        .filter(|task| !before.contains(&task.id()))
        .map(|task| task.abort_handle())
        .collect();
    assert_eq!(
        handles.len(),
        1,
        "the continuation must be registered for shutdown"
    );
    tokio::time::timeout(LIMIT, scene.session.shutdown())
        .await
        .unwrap()
        .unwrap();
    assert!(
        handles[0].is_finished(),
        "shutdown returned before the continuation ended"
    );
    assert!(
        !scene
            .session
            .control
            .queue
            .lock()
            .unwrap()
            .continuation_pending(&id)
    );
    assert!(words(&scene, &id).is_empty());
    assert_eq!(scene.session.queued_messages(&id)[0].id, mail);
    assert_eq!(launches(&scene, &id), 1);
    assert!(
        scene
            .session
            .control
            .title_work
            .lock()
            .unwrap()
            .tasks
            .is_empty()
    );
    while let Ok(event) = events.try_recv() {
        assert!(
            !matches!(event, EngineEvent::AgentEvent { event, .. }
            if matches!(*event, EngineEvent::Error { .. })),
            "shutdown must not claim mail is still queued"
        );
    }
    drop(state);
}

#[tokio::test(flavor = "multi_thread")]
async fn edited_away_mail_does_not_start_an_empty_turn_and_killed_refuses_mail() {
    // Mutants: checking mail before waiting on state; allowing a killed child's mail.
    let scene = Scene::new(json!({}));
    let mut turn = scene.session.send("ROOT-START");
    scene
        .call("ROOT-START", 1)
        .await
        .tools(&[task("a", "KID-A")]);
    scene.call("KID-A", 1).await.text("first report");
    let root = scene.call("ROOT-START", 2).await;
    let id = scene.child("KID-A").agent_id;
    published(&scene, &id).await;
    let mail = scene
        .session
        .queue_message(&id, "edited away", QueueClass::NextTurn)
        .unwrap();
    scene.session.unqueue(mail).unwrap();
    // Capture only this continuation; the root's title worker is launched later.
    let continuation = scene
        .session
        .control
        .title_work
        .lock()
        .unwrap()
        .tasks
        .pop()
        .unwrap();
    root.text("root done");
    end_turn(&mut turn).await;
    // Await the registered continuation, without timing assumptions.
    tokio::time::timeout(LIMIT, continuation)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(launches(&scene, &id), 1);
    assert!(words(&scene, &id).is_empty());
    scene.session.control.agent_status(&id, "killed").unwrap();
    let error = scene.session.steer(&id, "too late").unwrap_err();
    assert!(
        error
            .message
            .contains("was stopped and cannot take messages")
    );
    assert!(scene.session.queued_messages(&id).is_empty());
    scene.session.shutdown().await.unwrap();
}
