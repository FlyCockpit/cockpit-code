//! Second review regressions: stop semantics, admission and subtree finalization.
use super::{lifecycle::*, *};

#[tokio::test(flavor = "multi_thread")]
async fn child_only_cancellation_before_mail_delivery_stays_stopped() {
    // Mutant: empty startup restores done and re-kicks after the run token was stopped.
    let (scene, id) = finished().await;
    let pause = scene.session.control.pause_mail(&id, "admitted");
    scene.session.steer(&id, "must stay queued").unwrap();
    entered(&pause).await;
    let run = scene.session.control.runtime.agents.lock().unwrap()[&id].clone();
    assert_eq!(scene.child("KID-A").status, "running");
    // Stop inside the former flip-to-runtime-insert gap; scheduler remains enabled.
    let stop = scene.session.stop_agent(&id, "stop in admission gap");
    tokio::pin!(stop);
    assert!(futures_util::poll!(&mut stop).is_pending());
    assert!(
        run.cancel.is_cancelled(),
        "stop must see the replacement handle"
    );
    pause.release.notify_one();
    tokio::time::timeout(LIMIT, stop).await.unwrap().unwrap();
    tokio::time::timeout(LIMIT, run.join())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(scene.child("KID-A").status, "killed");
    assert!(
        !scene
            .session
            .control
            .title_work
            .lock()
            .unwrap()
            .cancel
            .is_cancelled()
    );
    scene.session.control.resume_for_mail(None);
    assert_eq!(scene.session.queued_messages(&id).len(), 1);
    assert!(words(&scene, &id).is_empty());
    assert!(!scene.dir("KID-A", 2).exists());
    assert!(Arc::ptr_eq(
        &run,
        &scene.session.control.runtime.agents.lock().unwrap()[&id]
    ));
    scene.session.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn cancel_all_releases_runtime_before_waiting_for_a_commit() {
    // Mutant: revoke while holding runtime.agents deadlocks the commit's runtime lookup.
    let runtime = Arc::new(Runtime::default());
    for id in ["one", "two"] {
        let child = AgentRun::new("root".into(), &CancellationToken::new());
        runtime.agents.lock().unwrap().insert(id.into(), child);
    }
    // They are cancelled in the map's order. The end of the first proves that cancel_all
    // is at its barriers, where the commit of the second holds it up.
    let [first, committing] = {
        let agents = runtime.agents.lock().unwrap();
        <[_; 2]>::try_from(agents.values().cloned().collect::<Vec<_>>())
            .unwrap_or_else(|_| panic!("two children"))
    };
    let acquired = tokio::task::block_in_place(|| {
        let mut threads = vec![];
        let acquired = committing.barrier.commit(|| {
            let cancelling = runtime.clone();
            threads.push(std::thread::spawn(move || cancelling.cancel_all()));
            let first = tokio::time::timeout(LIMIT, first.cancel.cancelled());
            tokio::runtime::Handle::current().block_on(first)?;
            let looking = runtime.clone();
            let (tx, rx) = std::sync::mpsc::channel();
            threads.push(std::thread::spawn(move || {
                let _agents = looking.agents.lock().unwrap();
                let _ = tx.send(());
            }));
            let acquired = rx.recv_timeout(LIMIT).is_ok();
            assert!(!committing.cancel.is_cancelled(), "it waits for the commit");
            Ok(acquired)
        });
        for thread in threads {
            thread.join().unwrap();
        }
        acquired.unwrap()
    });
    assert!(
        acquired,
        "commit could not acquire runtime.agents while cancel_all revoked its barrier"
    );
    assert!(committing.cancel.is_cancelled());
}

#[tokio::test(flavor = "multi_thread")]
async fn failed_child_mail_cannot_resolve_an_open_roadblock() {
    // Mutants: resolving contracts for mail, or admitting failed children with open roadblocks.
    let (scene, id) = finished().await;
    scene.session.control.agent_status(&id, "failed").unwrap();
    let mut contract = scene.session.contract(&id);
    contract.roadblocks.push(crate::goal::Roadblock {
        id: "blocked".into(),
        criterion_id: None,
        reason: "needs parent".into(),
        options: vec![],
        resolution: None,
        note: None,
        created: sessions::now(),
        updated: sessions::now(),
    });
    scene.session.control.save_contract(&id, contract).unwrap();
    let decisions = scene
        .session
        .control
        .journal
        .lock()
        .unwrap()
        .decisions
        .len();
    let mut events = scene.session.subscribe();
    scene.session.steer(&id, "mail is not a pivot").unwrap();
    assert!(error(&mut events).await.contains("unresolved roadblock"));
    scene.session.control.resume_for_mail(None);
    assert_eq!(scene.child("KID-A").status, "failed");
    assert!(scene.session.contract(&id).roadblock().is_some());
    assert_eq!(
        scene
            .session
            .control
            .journal
            .lock()
            .unwrap()
            .decisions
            .len(),
        decisions
    );
    assert_eq!(launches(&scene, &id), 1);
    assert_eq!(scene.session.queued_messages(&id).len(), 1);
    assert!(words(&scene, &id).is_empty());
    no_errors(&mut events);
    scene.session.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn mail_setup_failure_preserves_the_previous_terminal_status() {
    // Mutants: model validation after flip without restoration, or failed reservation cleanup.
    for model in [None, Some("missing/model")] {
        let (scene, id) = finished().await;
        scene
            .session
            .control
            .journal
            .lock()
            .unwrap()
            .agents
            .get_mut(&id)
            .unwrap()
            .model = model.map(str::to_owned);
        let mut events = scene.session.subscribe();
        scene
            .session
            .steer(&id, "mail after setup is fixed")
            .unwrap();
        let refusal = error(&mut events).await;
        assert!(refusal.contains("still queued"), "{refusal}");
        if model.is_none() {
            assert!(refusal.contains("child model missing"), "{refusal}");
            assert_eq!(
                launches(&scene, &id),
                1,
                "model presence is checked before flip"
            );
        } else {
            assert_eq!(
                launches(&scene, &id),
                2,
                "exercise fallible setup after flip"
            );
        }
        assert_eq!(scene.child("KID-A").status, "done");
        assert_eq!(scene.session.queued_messages(&id).len(), 1);
        assert!(words(&scene, &id).is_empty());
        assert!(!scene.dir("KID-A", 2).exists());
        scene.session.control.resume_for_mail(None);
        no_errors(&mut events);
        scene.session.shutdown().await.unwrap();
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn scope_refused_mail_retries_when_the_conflicting_sibling_finishes() {
    // Mutant: an active scope conflict is permanent and misses the finish-triggered retry.
    let (scene, id) = finished().await;
    // Scopes hold resolved paths, as the session's cwd is (macOS's temp dir is a symlink).
    let src = scene
        .session
        .control
        .journal
        .lock()
        .unwrap()
        .header
        .cwd
        .join("src");
    std::fs::create_dir(&src).unwrap();
    scene
        .session
        .control
        .journal
        .lock()
        .unwrap()
        .scopes
        .get_mut(&id)
        .unwrap()
        .paths = vec![src];
    scene
        .session
        .control
        .journal
        .lock()
        .unwrap()
        .scopes
        .get_mut(&id)
        .unwrap()
        .exclusive = true;
    let mut turn = scene.session.send("ROOT-START blocker");
    let mut sibling = task("b", "KID-B");
    sibling.2["scope"] = json!(["src"]);
    sibling.2["background"] = json!(true);
    scene.call("ROOT-START", 3).await.tools(&[sibling]);
    let blocker = scene.call("KID-B", 1).await;
    scene.call("ROOT-START", 4).await.text("root done");
    end_turn(&mut turn).await;
    // The blocker's job notice would wake idle root into a turn that holds the
    // session state lock the retry needs and whose model call nothing answers.
    scene.session.cancel();
    let mut events = scene.session.subscribe();
    scene.session.steer(&id, "retry scope mail").unwrap();
    let refusal = error(&mut events).await;
    assert!(refusal.contains("overlaps active sibling"), "{refusal}");
    assert_eq!(scene.session.queued_messages(&id).len(), 1);
    assert!(words(&scene, &id).is_empty());
    blocker.text("scope released");
    let reply = scene.call("KID-A", 2).await;
    assert_eq!(reply.count("retry scope mail"), 1);
    reply.text("mail done");
    join(&scene, &id).await;
    assert_eq!(words(&scene, &id), ["retry scope mail"]);
    scene.session.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn finalize_waits_for_detached_mail_without_forwarding_its_report() {
    // Mutants: finalize ignores detached runs, or forwards their private reports.
    for stopped in [false, true] {
        let scene = Scene::new(json!({}));
        let mut turn = scene.session.send("ROOT-START");
        let mut parent_task = task("c", "KID-A");
        parent_task.2["background"] = json!(true);
        scene.call("ROOT-START", 1).await.tools(&[parent_task]);
        scene.call("KID-A", 1).await.tools(&[task("x", "KID-B")]);
        scene.call("KID-B", 1).await.text("first report");
        let parent = scene.call("KID-A", 2).await;
        scene.call("ROOT-START", 2).await.text("root done");
        end_turn(&mut turn).await;
        let c = scene.child("KID-A").agent_id;
        let x = scene.child("KID-B").agent_id;
        published(&scene, &x).await;
        let admitted = scene.session.control.pause_mail(&x, "admitted");
        scene.session.steer(&x, "mail before finalize").unwrap();
        entered(&admitted).await;
        assert!(
            !scene.session.control.runtime.children_pending(&c),
            "ordinary waits ignore mail"
        );
        let wait = scene.session.control.pause_mail(&c, "finalize-wait");
        scene.session.finalize_agent(&c).unwrap();
        assert!(scene.session.control.is_finalizing(&x));
        parent.text("parent prior to finalize");
        entered(&wait).await;
        assert!(!scene.dir("KID-A", 3).exists());
        admitted.release.notify_one();
        let child_final = scene.call("KID-B", 2).await;
        if stopped {
            scene
                .session
                .stop_agent(&x, "stop detached exchange")
                .await
                .unwrap();
            drop(child_final);
        } else {
            child_final.text("DETACHED-FINAL-REPORT");
        }
        join(&scene, &x).await;
        wait.release.notify_one();
        let parent_final = scene.call("KID-A", 3).await;
        assert_eq!(parent_final.count("DETACHED-FINAL-REPORT"), 0);
        assert_eq!(parent_final.count("first report"), 1);
        {
            let j = scene.session.control.journal.lock().unwrap();
            let notices = j.histories[&c]
                .iter()
                .filter_map(|e| match e {
                    HistoryEvent::Message { from, to, text } if from == &x && to == &c => {
                        Some(text)
                    }
                    _ => None,
                })
                .collect::<Vec<_>>();
            assert_eq!(notices.len(), usize::from(stopped));
            if stopped {
                assert!(notices[0].contains("stop detached exchange"));
            }
        }
        parent_final.text("complete subtree report");
        join(&scene, &c).await;
        assert_eq!(scene.child("KID-A").status, "done");
        scene.session.shutdown().await.unwrap();
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn refused_recipient_does_not_import_attachments() {
    // Mutant: attachment import precedes the stopped/existence refusal, leaving orphan assets.
    let (scene, id) = finished().await;
    scene.session.control.agent_status(&id, "killed").unwrap();
    std::fs::write(scene.temp.path().join("orphan.txt"), "must not be imported").unwrap();
    let assets = scene
        .session
        .control
        .journal
        .lock()
        .unwrap()
        .dir
        .join("assets");
    let before = std::fs::read_dir(&assets).unwrap().count();
    for recipient in [&id, "unknown-child"] {
        let refusal = scene
            .session
            .queue_message(
                recipient,
                "<attachment id=\"a\" kind=\"text\">orphan.txt</attachment id=\"a\">",
                QueueClass::NextTurn,
            )
            .unwrap_err();
        assert!(refusal.message.contains(if recipient == id {
            "was stopped"
        } else {
            "not found"
        }));
        assert_eq!(std::fs::read_dir(&assets).unwrap().count(), before);
    }
    scene.session.shutdown().await.unwrap();
}
