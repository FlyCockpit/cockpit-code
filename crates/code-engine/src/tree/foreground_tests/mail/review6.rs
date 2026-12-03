//! Narrow final regressions: finish wins, atomic mail delivery and truthful stopped reports.
use super::{lifecycle::*, *};

#[tokio::test(flavor = "multi_thread")]
async fn finished_background_child_takes_mail_after_root_turn_cancel() {
    // Mutant: readiness requires an uncancelled retained run token, stranding finished mail.
    let scene = Scene::new(json!({}));
    scene.session.rename("root cancellation").unwrap();
    let mut turn = scene.session.send("ROOT-START");
    let mut child = task("a", "KID-A");
    child.2["background"] = json!(true);
    scene.call("ROOT-START", 1).await.tools(&[child]);
    let root = scene.call("ROOT-START", 2).await;
    scene.call("KID-A", 1).await.text("finished before Esc");
    let id = scene.child("KID-A").agent_id;
    join(&scene, &id).await;
    let old = scene.session.control.runtime.agents.lock().unwrap()[&id].clone();
    assert_eq!(scene.child("KID-A").status, "done");
    assert!(!old.cancel.is_cancelled());
    scene.session.cancel();
    end_turn(&mut turn).await;
    drop(root);
    assert!(old.cancel.is_cancelled());
    scene.session.steer(&id, "mail after Esc").unwrap();
    let reply = scene.call("KID-A", 2).await;
    assert_eq!(reply.count("mail after Esc"), 1);
    reply.text("answered after Esc");
    join(&scene, &id).await;
    assert_eq!(words(&scene, &id), ["mail after Esc"]);
    assert_eq!(launches(&scene, &id), 2);
    assert!(scene.session.queued_messages(&id).is_empty());
    assert_eq!(scene.child("KID-A").status, "done");
    scene.session.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn stopping_parent_preserves_finished_child_and_its_mail() {
    // Mutants: stop cancels terminal descendants; readiness requires uncancelled tokens.
    let scene = Scene::new(json!({}));
    scene.session.rename("parent stop").unwrap();
    let mut turn = scene.session.send("ROOT-START");
    let mut parent_task = task("p", "KID-A");
    parent_task.2["background"] = json!(true);
    scene.call("ROOT-START", 1).await.tools(&[parent_task]);
    let mut child_task = task("c", "KID-B");
    child_task.2["background"] = json!(true);
    scene.call("KID-A", 1).await.tools(&[child_task]);
    scene.call("KID-B", 1).await.text("child finished");
    let parent = scene.call("KID-A", 2).await;
    scene.call("ROOT-START", 2).await.text("root done");
    end_turn(&mut turn).await;
    // Suspend automatic root turns on stop notices while this exchange targets C.
    scene.session.cancel();
    let p = scene.child("KID-A").agent_id;
    let c = scene.child("KID-B").agent_id;
    join(&scene, &c).await;
    let old = scene.session.control.runtime.agents.lock().unwrap()[&c].clone();
    assert!(!old.cancel.is_cancelled());
    tokio::time::timeout(LIMIT, scene.session.stop_agent(&p, "stop parent only"))
        .await
        .unwrap()
        .unwrap();
    drop(parent);
    assert_eq!(scene.child("KID-A").status, "killed");
    assert_eq!(scene.child("KID-B").status, "done");
    // Parent-token propagation can still cancel the retained token. The terminal
    // child's own barrier must stay intact: stop must skip that runtime handle.
    assert!(old.cancel.is_cancelled());
    old.barrier.commit(|| Ok(())).unwrap();
    scene.session.steer(&c, "mail after parent stop").unwrap();
    let reply = scene.call("KID-B", 2).await;
    assert_eq!(reply.count("mail after parent stop"), 1);
    reply.text("answered after parent stop");
    join(&scene, &c).await;
    assert_eq!(words(&scene, &c), ["mail after parent stop"]);
    assert_eq!(launches(&scene, &c), 2);
    assert!(scene.session.queued_messages(&c).is_empty());
    assert_eq!(scene.child("KID-B").status, "done");
    scene.session.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn stop_between_mail_check_and_each_user_append_keeps_remaining_mail() {
    // Mutant: checking cancellation only before delivery consumes mail after stop won.
    for committed in [0, 1] {
        let (scene, id) = finished().await;
        let state = scene.session.state.lock().await;
        let mut events = scene.session.subscribe();
        let texts = ["first queued word", "second queued word"];
        for text in texts {
            scene
                .session
                .queue_message(&id, text, QueueClass::NextTurn)
                .unwrap();
        }
        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        scene
            .session
            .control
            .queue
            .lock()
            .unwrap()
            .before_mail_commit = Some((committed, entered_tx, release_rx));
        drop(state);
        tokio::time::timeout(LIMIT, entered_rx)
            .await
            .unwrap()
            .unwrap();
        let run = scene.session.control.runtime.agents.lock().unwrap()[&id].clone();
        let stop = scene
            .session
            .stop_agent(&id, "stop before next User append");
        tokio::pin!(stop);
        assert!(futures_util::poll!(&mut stop).is_pending());
        assert!(run.cancel.is_cancelled());
        release_tx.send(()).unwrap();
        tokio::time::timeout(LIMIT, stop).await.unwrap().unwrap();
        assert_eq!(scene.child("KID-A").status, "killed");
        assert_eq!(words(&scene, &id), texts[..committed]);
        let remaining = scene.session.queued_messages(&id);
        assert_eq!(
            remaining
                .iter()
                .map(|m| m.text.as_str())
                .collect::<Vec<_>>(),
            texts[committed..]
        );
        let mut delivered = Vec::new();
        while let Ok(event) = events.try_recv() {
            if let EngineEvent::QueuedMessageDelivered { message } = event {
                delivered.push(message.text);
            }
        }
        assert_eq!(delivered, texts[..committed]);
        assert!(!scene.dir("KID-A", 2).exists());
        scene.session.shutdown().await.unwrap();
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn cancellation_before_report_uses_the_committed_killed_status() {
    // Mutants: composing from the old terminal snapshot; silently restoring an empty/failed
    // mail start even when its guarded terminal write observes cancellation.
    for mode in ["answer", "empty", "failed"] {
        let (scene, id) = finished().await;
        let terminal = scene.session.control.pause_mail(&id, "terminal");
        let started = (mode == "empty").then(|| scene.session.control.pause_mail(&id, "started"));
        if mode == "failed" {
            scene.session.control.queue.lock().unwrap().fail_delivery = Some(0);
        }
        let mut events = scene.session.subscribe();
        let message = scene
            .session
            .queue_message(&id, "new exchange", QueueClass::NextTurn)
            .unwrap();
        if let Some(started) = started {
            entered(&started).await;
            scene.session.unqueue(message).unwrap();
            started.release.notify_one();
        } else if mode == "answer" {
            scene.call("KID-A", 2).await.text("completed exchange");
        }
        entered(&terminal).await;
        let run = scene.session.control.runtime.agents.lock().unwrap()[&id].clone();
        let stop = scene.session.stop_agent(&id, "cancel before report");
        tokio::pin!(stop);
        assert!(futures_util::poll!(&mut stop).is_pending());
        assert!(run.cancel.is_cancelled());
        terminal.release.notify_one();
        tokio::time::timeout(LIMIT, stop).await.unwrap().unwrap();
        assert_eq!(scene.child("KID-A").status, "killed");
        let result = run
            .result
            .lock()
            .unwrap()
            .as_ref()
            .unwrap()
            .as_ref()
            .unwrap()
            .clone();
        assert_eq!(result["status"], "killed");
        let report = result["report"]
            .as_str()
            .expect("killed starts also publish a report");
        assert!(
            report.contains("Partial progress (from the child's durable journal)"),
            "{mode}: {report}"
        );
        assert_eq!(
            scene.session.control.journal.lock().unwrap().agent_reports[&id],
            report
        );
        let mut finished_report = None;
        while let Ok(event) = events.try_recv() {
            if let EngineEvent::AgentFinished {
                agent_id,
                status,
                report,
                ..
            } = event
                && agent_id == id
            {
                assert_eq!(status, "killed");
                finished_report = Some(report);
            }
        }
        assert_eq!(finished_report.as_deref(), Some(report));
        if mode != "answer" {
            assert!(!scene.dir("KID-A", 2).exists());
        }
        scene.session.shutdown().await.unwrap();
    }
}
