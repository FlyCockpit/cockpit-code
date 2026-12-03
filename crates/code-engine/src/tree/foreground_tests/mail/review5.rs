//! Final pass: ordinary partial delivery and stop/finish serialization.
use super::{lifecycle::*, *};

#[tokio::test(flavor = "multi_thread")]
async fn partial_delivery_with_interrupt_answers_words_without_looping() {
    // Mutant: deferring remaining delivery while Interrupt still cancels streams
    // loops instead of answering. The remainder must commit exactly once.
    let (scene, id) = finished().await;
    let mut events = scene.session.subscribe();
    let mut delivered_events = scene.session.subscribe();
    let state = scene.session.state.lock().await;
    scene
        .session
        .queue_message(&id, "first delivery", QueueClass::NextTurn)
        .unwrap();
    scene
        .session
        .queue_message(&id, "second delivery", QueueClass::Interrupt)
        .unwrap();
    scene.session.control.queue.lock().unwrap().fail_delivery = Some(1);
    drop(state);
    let notice = error(&mut events).await;
    assert!(
        notice.contains("1 of 2 messages delivered") && notice.contains("rest stay queued"),
        "{notice}"
    );
    let call = scene.call("KID-A", 2).await;
    assert_eq!(call.count("first delivery"), 1);
    assert_eq!(call.count("second delivery"), 1);
    call.text("answer to both delivered messages");
    tokio::time::timeout(LIMIT, scene.session.wait_until_idle())
        .await
        .unwrap()
        .unwrap();
    assert!(
        !scene.dir("KID-A", 3).exists(),
        "model calls must be bounded"
    );
    assert_eq!(words(&scene, &id), ["first delivery", "second delivery"]);
    assert!(scene.session.queued_messages(&id).is_empty());
    let mut deliveries = Vec::new();
    while let Ok(event) = delivered_events.try_recv() {
        if let EngineEvent::QueuedMessageDelivered { message } = event {
            deliveries.push(message.text);
        }
    }
    assert_eq!(deliveries, ["first delivery", "second delivery"]);
    assert_eq!(
        scene.session.control.journal.lock().unwrap().agent_reports[&id],
        "answer to both delivered messages"
    );
    scene.session.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn stop_between_terminal_snapshot_and_write_keeps_mail_queued() {
    // Mutant: using the pre-stop terminal snapshot publishes done after stop won.
    let (scene, id) = finished().await;
    scene.session.steer(&id, "finish this exchange").unwrap();
    let call = scene.call("KID-A", 2).await;
    let terminal = scene.session.control.pause_mail(&id, "terminal");
    call.text("completed exchange");
    entered(&terminal).await;
    scene
        .session
        .queue_message(&id, "keep this queued", QueueClass::NextTurn)
        .unwrap();
    let run = scene.session.control.runtime.agents.lock().unwrap()[&id].clone();
    let stop = {
        let session = scene.session.clone();
        let id = id.clone();
        tokio::spawn(async move { session.stop_agent(&id, "stop before terminal write").await })
    };
    until("stop serialized before terminal write", || {
        run.cancel.is_cancelled().then_some(())
    })
    .await;
    assert!(!stop.is_finished(), "stop joins the finishing runner");
    terminal.release.notify_one();
    tokio::time::timeout(LIMIT, stop)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    until("mail driver settled", || {
        (!scene.session.control.mail_pending()).then_some(())
    })
    .await;
    assert_eq!(scene.child("KID-A").status, "killed");
    assert_eq!(
        run.result
            .lock()
            .unwrap()
            .as_ref()
            .unwrap()
            .as_ref()
            .unwrap()["status"],
        "killed"
    );
    assert_eq!(scene.session.queued_messages(&id).len(), 1);
    assert_eq!(words(&scene, &id), ["finish this exchange"]);
    scene.session.control.resume_for_mail(None);
    assert!(!scene.session.control.mail_pending());
    assert_eq!(launches(&scene, &id), 2);
    assert!(!scene.dir("KID-A", 3).exists());
    scene.session.shutdown().await.unwrap();
}
