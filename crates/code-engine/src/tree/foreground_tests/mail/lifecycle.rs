//! Mail admission, ownership and startup races.
use super::*;

pub(super) async fn finished() -> (Scene, String) {
    let scene = Scene::new(json!({}));
    scene.session.rename("mail lifecycle").unwrap();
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
    (scene, id)
}
pub(super) async fn join(scene: &Scene, id: &str) {
    let run = scene.session.control.runtime.agents.lock().unwrap()[id].clone();
    tokio::time::timeout(LIMIT, run.join())
        .await
        .unwrap()
        .unwrap();
}
pub(super) async fn entered(pause: &crate::queue::FinishPause) {
    tokio::time::timeout(LIMIT, pause.entered.notified())
        .await
        .unwrap();
}
fn reports(scene: &Scene, id: &str) -> usize {
    scene.session.control.journal.lock().unwrap().histories[id]
        .iter()
        .filter(|e| matches!(e, HistoryEvent::AgentReport { .. }))
        .count()
}
pub(super) fn no_errors(events: &mut mpsc::UnboundedReceiver<EngineEvent>) {
    while let Ok(event) = events.try_recv() {
        match event {
            EngineEvent::Error { error } => panic!("{error}"),
            EngineEvent::AgentEvent { event, .. } => {
                assert!(!matches!(*event, EngineEvent::Error { .. }), "{event:?}")
            }
            _ => {}
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn mail_is_detached_from_its_running_parent() {
    // Mutant: a mail run owned by C is cancelled when C finishes, or creates a job notice.
    let scene = Scene::new(json!({}));
    let mut turn = scene.session.send("ROOT-START");
    let mut parent_task = task("c", "KID-A");
    parent_task.2["background"] = json!(true);
    scene.call("ROOT-START", 1).await.tools(&[parent_task]);
    scene.call("KID-A", 1).await.tools(&[task("x", "KID-B")]);
    scene.call("KID-B", 1).await.text("X first report");
    let parent = scene.call("KID-A", 2).await;
    scene.call("ROOT-START", 2).await.text("root done");
    end_turn(&mut turn).await;
    let c = scene.child("KID-A").agent_id;
    let x = scene.child("KID-B").agent_id;
    published(&scene, &x).await;
    let jobs = scene.session.control.journal.lock().unwrap().jobs.len();
    scene.session.steer(&x, "private mail").unwrap();
    let reply = scene.call("KID-B", 2).await;
    assert_eq!(reply.count("private mail"), 1);
    assert_eq!(
        scene.session.control.journal.lock().unwrap().executions[&x].task,
        "KID-B"
    );
    assert_eq!(
        scene.session.control.journal.lock().unwrap().jobs.len(),
        jobs
    );
    parent.text("C done");
    join(&scene, &c).await;
    assert!(
        !scene.session.control.runtime.agents.lock().unwrap()[&x]
            .cancel
            .is_cancelled()
    );
    reply.text("private answer");
    join(&scene, &x).await;
    {
        let j = scene.session.control.journal.lock().unwrap();
        assert_eq!(j.agents[&x].status, "done");
        assert!(!j.jobs.values().any(|job| job.owner == c));
        assert!(
            !j.mailbox
                .get(&c)
                .is_some_and(|mail| mail.iter().any(|m| m.contains("Job ")))
        );
    }
    assert_eq!(words(&scene, &x), ["private mail"]);
    scene.session.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn root_child_mail_finishes_without_waking_root() {
    // Mutant: background job completion generates root mailbox input and a model turn.
    let (scene, id) = finished().await;
    let jobs = scene.session.control.journal.lock().unwrap().jobs.len();
    scene.session.steer(&id, "private mail").unwrap();
    scene.call("KID-A", 2).await.text("private answer");
    join(&scene, &id).await;
    assert!(!scene.session.has_pending_mail());
    tokio::time::timeout(LIMIT, scene.session.wait_until_idle())
        .await
        .unwrap()
        .unwrap();
    assert!(!scene.dir("ROOT-START", 3).exists());
    assert_eq!(
        scene.session.control.journal.lock().unwrap().jobs.len(),
        jobs
    );
    scene.session.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn old_runner_exit_preserves_the_new_scheduler_reservation() {
    // Mutant: keeping the old slot until task exit removes the new registration.
    let scene = Scene::new(json!({}));
    let mut turn = scene.session.send("ROOT-START");
    scene
        .call("ROOT-START", 1)
        .await
        .tools(&[task("a", "KID-A")]);
    let first = scene.call("KID-A", 1).await;
    let id = scene.child("KID-A").agent_id;
    let old = scene.session.control.runtime.agents.lock().unwrap()[&id].clone();
    let pause = scene.session.control.pause_mail(&id, "published");
    first.text("first report");
    entered(&pause).await;
    // Publication is deliberately paused before the usual notification/kick.
    scene.session.control.changed.notify_waiters();
    old.done.notify_waiters();
    scene.call("ROOT-START", 2).await.text("root done");
    end_turn(&mut turn).await;
    scene.session.steer(&id, "new reservation").unwrap();
    let second = scene.call("KID-A", 2).await;
    pause.release.notify_one();
    tokio::time::timeout(LIMIT, old.join())
        .await
        .unwrap()
        .unwrap();
    // A direct boundary acquire proves the registration survived the old drop.
    scene
        .session
        .control
        .scheduler
        .acquire(&id, &CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(second.count("new reservation"), 1);
    second.text("second report");
    join(&scene, &id).await;
    scene.session.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn mail_removed_or_cancelled_after_flip_makes_no_empty_turn() {
    // Mutants: no atomic delivery-count check, or delivery despite pre-start cancellation.
    for cancel in [false, true] {
        let (scene, id) = finished().await;
        let before = reports(&scene, &id);
        let mut events = scene.session.subscribe();
        let pause = scene.session.control.pause_mail(&id, "started");
        let message = scene
            .session
            .queue_message(&id, "editable mail", QueueClass::NextTurn)
            .unwrap();
        entered(&pause).await;
        assert_eq!(scene.child("KID-A").status, "running");
        if cancel {
            scene
                .session
                .control
                .title_work
                .lock()
                .unwrap()
                .cancel
                .cancel();
        } else {
            scene.session.unqueue(message).unwrap();
        }
        pause.release.notify_one();
        let status = if cancel { "killed" } else { "done" };
        scene
            .until("empty mail startup finished", || {
                (scene.child("KID-A").status == status).then_some(())
            })
            .await;
        join(&scene, &id).await;
        assert!(!scene.dir("KID-A", 2).exists());
        assert!(words(&scene, &id).is_empty());
        assert_eq!(reports(&scene, &id), before + usize::from(cancel));
        assert_eq!(
            scene.session.queued_messages(&id).len(),
            usize::from(cancel)
        );
        if !cancel {
            no_errors(&mut events);
        }
        scene.session.shutdown().await.unwrap();
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn cancellation_after_state_lock_is_checked_at_admission() {
    // Mutant: deleting continue_child's in-lock cancellation check still emits AgentStarted.
    let (scene, id) = finished().await;
    let pause = scene.session.control.pause_mail(&id, "admit");
    let mut events = scene.session.subscribe();
    scene.session.steer(&id, "cancel before flip").unwrap();
    entered(&pause).await;
    let continuation = scene
        .session
        .control
        .title_work
        .lock()
        .unwrap()
        .tasks
        .pop()
        .unwrap();
    scene
        .session
        .control
        .title_work
        .lock()
        .unwrap()
        .cancel
        .cancel();
    pause.release.notify_one();
    tokio::time::timeout(LIMIT, continuation)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(launches(&scene, &id), 1);
    assert_eq!(scene.child("KID-A").status, "done");
    assert!(words(&scene, &id).is_empty());
    assert_eq!(scene.session.queued_messages(&id).len(), 1);
    no_errors(&mut events);
    scene.session.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn permanent_mail_refusals_wait_for_explicit_user_retry() {
    // Mutants: omitting child finalizing refusal, or retrying permanent failures on finishes.
    for reason in ["child", "subtree", "budget", "parent"] {
        let (scene, id) = finished().await;
        {
            let mut j = scene.session.control.journal.lock().unwrap();
            match reason {
                "child" => {
                    j.finalizing.insert(id.clone());
                }
                "subtree" => {
                    j.finalizing.insert("root".into());
                }
                "budget" => {
                    let mut execution = j.executions[&id].clone();
                    execution.agent_id = "root".into();
                    execution.max_descendants = Some(0);
                    j.executions.insert("root".into(), execution);
                }
                "parent" => {
                    j.agents.remove("root");
                }
                _ => unreachable!(),
            }
        }
        let mut events = scene.session.subscribe();
        let mail = scene
            .session
            .queue_message(&id, "refused mail", QueueClass::NextTurn)
            .unwrap();
        let refusal = error(&mut events).await;
        assert!(
            refusal.contains(match reason {
                "budget" => "maxDescendants",
                "parent" => "parent is missing",
                _ => "finalizing",
            }),
            "{refusal}"
        );
        assert_eq!(scene.session.queued_messages(&id).len(), 1);
        assert!(words(&scene, &id).is_empty());
        // The exact global scan used by every unrelated child completion.
        scene.session.control.resume_for_mail(None);
        assert!(
            !scene
                .session
                .control
                .queue
                .lock()
                .unwrap()
                .continuation_pending(&id)
        );
        no_errors(&mut events);
        scene.session.reclassify(mail, QueueClass::Steer).unwrap();
        assert!(error(&mut events).await.contains("still queued"));
        scene.session.steer(&id, "new user action").unwrap();
        assert!(error(&mut events).await.contains("still queued"));
        assert_eq!(launches(&scene, &id), 1);
        scene.session.shutdown().await.unwrap();
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn live_child_takes_over_a_pending_mail_attempt_silently() {
    // Mutant: status races produce a false continuation-refusal error.
    for status in ["running", "waiting", "compacting", "queued:context"] {
        let (scene, id) = finished().await;
        let state = scene.session.state.lock().await;
        let mut events = scene.session.subscribe();
        scene.session.steer(&id, "live run owns delivery").unwrap();
        let continuation = scene
            .session
            .control
            .title_work
            .lock()
            .unwrap()
            .tasks
            .pop()
            .unwrap();
        scene.session.control.agent_status(&id, status).unwrap();
        drop(state);
        tokio::time::timeout(LIMIT, continuation)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(launches(&scene, &id), 1);
        no_errors(&mut events);
        scene.session.shutdown().await.unwrap();
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn steer_states_and_stopped_reclassification_preserve_queued_mail() {
    // Mutants: steer accepts roadblocked/root/killed, or reclassify promotes killed mail.
    let (scene, id) = finished().await;
    let state = scene.session.state.lock().await;
    for status in [
        "running",
        "waiting",
        "compacting",
        "queued:context",
        "done",
        "failed",
    ] {
        scene.session.control.agent_status(&id, status).unwrap();
        scene.session.steer(&id, status).unwrap();
    }
    let message = scene.session.queued_messages(&id)[0].id;
    scene
        .session
        .control
        .agent_status(&id, "roadblocked")
        .unwrap();
    assert!(scene.session.steer(&id, "no").is_err());
    assert!(scene.session.steer("root", "no").is_err());
    scene.session.control.agent_status(&id, "killed").unwrap();
    let enqueue_error = scene
        .session
        .queue_message(&id, "no", QueueClass::Steer)
        .unwrap_err();
    let reclassify_error = scene
        .session
        .reclassify(message, QueueClass::Interrupt)
        .unwrap_err();
    assert_eq!(enqueue_error.message, reclassify_error.message);
    assert!(scene.session.steer(&id, "no").is_err());
    assert_eq!(scene.session.queued_messages(&id).len(), 6);
    assert_eq!(
        scene.session.queued_messages(&id)[0].class,
        QueueClass::Steer
    );
    scene.session.unqueue(message).unwrap();
    assert_eq!(scene.session.queued_messages(&id).len(), 5);
    scene.session.shutdown().await.unwrap();
    drop(state);
}

#[tokio::test(flavor = "multi_thread")]
async fn shutdown_cancels_and_joins_detached_mail() {
    // Mutant: shutdown joins root-owned runs but leaves the detached user run alive.
    let (scene, id) = finished().await;
    scene
        .session
        .steer(&id, "mail interrupted by quit")
        .unwrap();
    let _call = scene.call("KID-A", 2).await;
    let run = scene.session.control.runtime.agents.lock().unwrap()[&id].clone();
    let task = run.task.lock().await.as_ref().unwrap().abort_handle();
    tokio::time::timeout(LIMIT, scene.session.shutdown())
        .await
        .unwrap()
        .unwrap();
    assert!(run.cancel.is_cancelled());
    assert!(task.is_finished(), "shutdown must join the detached runner");
    assert_eq!(words(&scene, &id), ["mail interrupted by quit"]);
}
