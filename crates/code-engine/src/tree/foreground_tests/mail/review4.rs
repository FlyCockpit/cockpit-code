//! Final review: every admitted exit releases queued work, and stops survive setup.
use super::{lifecycle::*, *};

#[tokio::test(flavor = "multi_thread")]
async fn failed_delivery_releases_capacity_for_another_recipients_mail() {
    // Mutant: skipping the global completion kick on a delivery failure strands B.
    let scene = Scene::new(json!({"subagents":{"maxConcurrentChildren":1}}));
    let mut turn = scene.session.send("ROOT-START");
    scene
        .call("ROOT-START", 1)
        .await
        .tools(&[task("a", "KID-A")]);
    scene.call("KID-A", 1).await.text("A done");
    scene
        .call("ROOT-START", 2)
        .await
        .tools(&[task("b", "KID-B")]);
    scene.call("KID-B", 1).await.text("B done");
    scene.call("ROOT-START", 3).await.text("root done");
    end_turn(&mut turn).await;
    let a = scene.child("KID-A").agent_id;
    let b = scene.child("KID-B").agent_id;
    published(&scene, &a).await;
    published(&scene, &b).await;
    let started = scene.session.control.pause_mail(&a, "started");
    scene.session.steer(&a, "A held mail").unwrap();
    entered(&started).await;
    let mut events = scene.session.subscribe();
    scene.session.steer(&b, "B waiting mail").unwrap();
    assert!(error(&mut events).await.contains("maxConcurrentChildren"));
    scene.session.control.queue.lock().unwrap().fail_delivery = Some(0);
    started.release.notify_one();
    assert!(
        error(&mut events)
            .await
            .contains("injected mail commit failure")
    );
    let call = scene.call("KID-B", 2).await;
    assert_eq!(call.count("B waiting mail"), 1);
    call.text("B answered");
    scene.session.wait_until_idle().await.unwrap();
    assert_eq!(words(&scene, &b), ["B waiting mail"]);
    assert_eq!(scene.session.queued_messages(&a).len(), 1);
    assert!(words(&scene, &a).is_empty());
    assert_eq!(launches(&scene, &a), 2);
    scene.session.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn explicit_retry_racing_delivery_failure_is_not_swallowed() {
    // Mutants: latching outside the delivery lock swallows the pending=false action;
    // ignoring explicit_retry swallows pending=true; skipping the publication kick.
    for pending in [true, false] {
        let (scene, id) = finished().await;
        let started = scene.session.control.pause_mail(&id, "started");
        let attempted = scene.session.control.pause_mail(&id, "attempted");
        let failure = scene.session.control.pause_mail(&id, "delivery-failed");
        let message = scene
            .session
            .queue_message(&id, "racing retry", QueueClass::NextTurn)
            .unwrap();
        entered(&started).await;
        entered(&attempted).await;
        if !pending {
            attempted.release.notify_one();
            scene
                .until("driver no longer pending", || {
                    (!scene.session.control.mail_pending()).then_some(())
                })
                .await;
        }
        scene.session.control.queue.lock().unwrap().fail_delivery = Some(0);
        started.release.notify_one();
        entered(&failure).await;
        scene
            .session
            .reclassify(message, QueueClass::Steer)
            .unwrap();
        failure.release.notify_one();
        if pending {
            // Keep the driver pending through publication so its explicit retry survives.
            published(&scene, &id).await;
            attempted.release.notify_one();
        }
        let call = scene.call("KID-A", 2).await;
        assert_eq!(call.count("racing retry"), 1);
        assert!(scene.session.mail_refusal(&id).is_none());
        call.text("retry answered");
        scene.session.wait_until_idle().await.unwrap();
        assert_eq!(words(&scene, &id), ["racing retry"]);
        assert_eq!(launches(&scene, &id), 3);
        scene.session.shutdown().await.unwrap();
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn ordinary_admission_failure_kicks_mail_and_preserves_a_racing_stop() {
    // Mutants: reservation drop kicks only mail runs; let stopped = false; installing
    // the admitted AgentRun only for mail lets an ordinary continuation evade stop.
    for (invalid, stop) in [(true, false), (true, true), (false, true)] {
        let (scene, id) = finished().await;
        let admitted = scene.session.control.pause_mail(&id, "admitted");
        let mut args = json!({"continue":id,"prompt":"ordinary followup"});
        if invalid {
            args["subscribe"] = json!("invalid");
        }
        // Call directly: the model tool layer repairs string subscribe into a list.
        let session = scene.session.clone();
        let continuation = tokio::spawn(async move {
            let state = session.state.lock().await;
            continue_child(
                &state,
                &args,
                "ordinary",
                &CancellationToken::new(),
                None,
                false,
            )
            .await
        });
        entered(&admitted).await;
        scene
            .session
            .queue_message(&id, "mail during preparation", QueueClass::NextTurn)
            .unwrap();
        let run = scene.session.control.runtime.agents.lock().unwrap()[&id].clone();
        assert!(!scene.session.control.runtime.result_published(&id));
        let stop_task = stop.then(|| {
            let session = scene.session.clone();
            let id = id.clone();
            tokio::spawn(async move { session.stop_agent(&id, "stop in ordinary admission").await })
        });
        if let Some(stop_task) = &stop_task {
            tokio::time::timeout(LIMIT, run.cancel.cancelled())
                .await
                .unwrap();
            assert!(!stop_task.is_finished(), "stop must join the admitted run");
        }
        admitted.release.notify_one();
        if let Some(stop_task) = stop_task {
            tokio::time::timeout(LIMIT, stop_task)
                .await
                .unwrap()
                .unwrap()
                .unwrap();
        }
        let result = tokio::time::timeout(LIMIT, continuation)
            .await
            .unwrap()
            .unwrap();
        if invalid {
            assert!(result.unwrap_err().to_string().contains("invalid type"));
        } else {
            result.unwrap();
        }
        if stop {
            let status = scene.session.control.journal.lock().unwrap().agents[&id]
                .status
                .clone();
            assert_eq!(status, "killed");
            assert_eq!(scene.session.queued_messages(&id).len(), 1);
            assert!(words(&scene, &id).is_empty());
            assert!(!scene.dir("KID-A", 2).exists());
        } else {
            let call = scene.call("KID-A", 2).await;
            assert_eq!(call.count("mail during preparation"), 1);
            call.text("mail answered after failed preparation");
            scene.session.wait_until_idle().await.unwrap();
            assert_eq!(words(&scene, &id), ["mail during preparation"]);
            assert!(scene.session.queued_messages(&id).is_empty());
        }
        scene.session.shutdown().await.unwrap();
    }
}
