//! Third review: pending work, durable outcomes and explicit retries.
use super::{lifecycle::*, *};

#[tokio::test(flavor = "multi_thread")]
async fn idle_wait_includes_pending_mail_but_not_permanent_refusals() {
    // Mutants: ignoring Queue.pending or failing to notify when an attempt clears.
    for refused in [false, true] {
        let (scene, id) = finished().await;
        let state = scene.session.state.lock().await;
        if refused {
            scene
                .session
                .control
                .journal
                .lock()
                .unwrap()
                .finalizing
                .insert(id.clone());
        }
        scene.session.steer(&id, "mail before idle wait").unwrap();
        let idle = scene.session.wait_until_idle();
        tokio::pin!(idle);
        assert!(futures_util::poll!(&mut idle).is_pending());
        drop(state);
        if !refused {
            let call = scene.call("KID-A", 2).await;
            assert_eq!(call.count("mail before idle wait"), 1);
            assert!(futures_util::poll!(&mut idle).is_pending());
            call.text("mail settled");
        }
        tokio::time::timeout(LIMIT, idle).await.unwrap().unwrap();
        assert_eq!(
            scene.session.queued_messages(&id).len(),
            usize::from(refused)
        );
        scene.session.shutdown().await.unwrap();
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn failed_mail_delivery_preserves_report_and_requires_explicit_retry() {
    // Mutants: zero delivery overwrites the report or retries without user action.
    let (scene, id) = finished().await;
    let mut events = scene.session.subscribe();
    let state = scene.session.state.lock().await;
    scene.session.steer(&id, "first delivery").unwrap();
    scene.session.steer(&id, "second delivery").unwrap();
    scene.session.control.queue.lock().unwrap().fail_delivery = Some(0);
    drop(state);
    let notice = error(&mut events).await;
    assert!(notice.contains("Could not start") && notice.contains("still queued"));
    scene.session.wait_until_idle().await.unwrap();
    assert_eq!(scene.child("KID-A").status, "done");
    {
        let j = scene.session.control.journal.lock().unwrap();
        assert_eq!(j.agent_reports[&id], "first report");
        assert_eq!(
            j.histories[&id]
                .iter()
                .filter(|e| matches!(e, HistoryEvent::AgentReport { .. }))
                .count(),
            1
        );
    }
    assert!(words(&scene, &id).is_empty());
    assert_eq!(scene.session.queued_messages(&id).len(), 2);
    assert!(
        scene
            .session
            .mail_refusal(&id)
            .unwrap()
            .contains("injected mail commit failure")
    );
    scene.session.control.resume_for_mail(None);
    assert_eq!(launches(&scene, &id), 2);
    let message = scene.session.queued_messages(&id)[0].id;
    scene
        .session
        .reclassify(message, QueueClass::Steer)
        .unwrap();
    let call = scene.call("KID-A", 2).await;
    assert!(scene.session.mail_refusal(&id).is_none());
    assert_eq!(words(&scene, &id), ["first delivery", "second delivery"]);
    call.text("delivered after retry");
    join(&scene, &id).await;
    scene.session.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn inspection_prefers_the_newest_job_or_agent_report() {
    // Mutant: the original background job masks a later detached mail report.
    let scene = Scene::new(json!({}));
    let mut turn = scene.session.send("ROOT-START");
    let mut child = task("a", "KID-A");
    child.2["background"] = json!(true);
    scene.call("ROOT-START", 1).await.tools(&[child]);
    let first = scene.call("KID-A", 1).await;
    let root = scene.call("ROOT-START", 2).await;
    let job = root.value("a")["jobId"].as_str().unwrap().to_owned();
    root.tools(&[("collect", "jobs", json!({"action":"wait","jobId":job}))]);
    scene
        .until("original job wait", || scene.session.job_wait())
        .await;
    first.text("original job report");
    let root = scene.call("ROOT-START", 3).await;
    assert_eq!(root.value("collect")["report"], "original job report");
    root.text("root done");
    end_turn(&mut turn).await;
    let id = scene.child("KID-A").agent_id;
    join(&scene, &id).await;
    scene.session.steer(&id, "new report please").unwrap();
    scene.call("KID-A", 2).await.text("new mail report");
    join(&scene, &id).await;
    let show = crate::agents::show(&scene.session.control, "root", &id).unwrap();
    assert!(show.to_string().contains("new mail report"), "{show}");
    let rows = scene
        .session
        .agent_rows(json!({"query":"new mail report"}))
        .unwrap();
    assert_eq!(rows.as_array().unwrap().len(), 1, "{rows}");
    assert_eq!(rows[0]["agentId"], id);
    // A later job-only outcome still wins by event order.
    let mut job = scene
        .session
        .control
        .journal
        .lock()
        .unwrap()
        .jobs
        .values()
        .find(|job| job.agent_id.as_deref() == Some(&id))
        .unwrap()
        .clone();
    job.report = Some("later job outcome".into());
    scene
        .session
        .control
        .commit("root", HistoryEvent::JobUpdate { job })
        .unwrap();
    assert!(
        crate::agents::show(&scene.session.control, "root", &id)
            .unwrap()
            .to_string()
            .contains("later job outcome")
    );
    scene.session.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn parent_continuation_clears_roadblocked_mail_refusal() {
    // Mutant: parent's ordinary admission leaves the permanent-refusal latch set.
    for raced in [false, true] {
        let (scene, id) = finished().await;
        let mut contract = scene.session.contract(&id);
        contract.roadblocks.push(crate::goal::Roadblock {
            id: "blocked".into(),
            criterion_id: None,
            reason: "need parent".into(),
            options: vec![],
            resolution: None,
            note: None,
            created: sessions::now(),
            updated: sessions::now(),
        });
        scene.session.control.save_contract(&id, contract).unwrap();
        let mut events = scene.session.subscribe();
        let attempted = raced.then(|| scene.session.control.pause_mail(&id, "attempted"));
        scene
            .session
            .steer(&id, "mail for parent continuation")
            .unwrap();
        if let Some(pause) = &attempted {
            entered(pause).await;
        } else {
            assert!(error(&mut events).await.contains("roadblock"));
            assert!(scene.session.mail_refusal(&id).is_some());
        }
        let mut turn = scene.session.send("parent should continue");
        scene.call("ROOT-START", 3).await.tools(&[(
            "continue",
            "task",
            json!({"continue":id,"prompt":"parent pivot"}),
        )]);
        let call = scene.call("KID-A", 2).await;
        assert_eq!(call.count("mail for parent continuation"), 1);
        if let Some(pause) = attempted {
            pause.release.notify_one();
            scene
                .until("racing refusal cleared", || {
                    (!scene.session.control.mail_pending()).then_some(())
                })
                .await;
        }
        assert!(scene.session.mail_refusal(&id).is_none());
        no_errors(&mut events);
        call.text("continued report");
        scene.call("ROOT-START", 4).await.text("root done again");
        end_turn(&mut turn).await;
        assert!(scene.session.queued_messages(&id).is_empty());
        scene.session.shutdown().await.unwrap();
    }
}
