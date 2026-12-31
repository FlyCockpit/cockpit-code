//! Root's own compaction at `compactAt`, between the rounds of a working turn.
use super::*;

const FILES: [&str; 3] = ["one", "two", "three"];

/// A yolo scene with files that together pass the threshold of its model.
fn scene() -> Scene {
    let model = json!({"contextWindow":24_000,"maxOutputTokens":1024,"compactAt":0.6});
    let scene = Scene::on_model(json!({}), usize::MAX, model);
    scene.session.rename("fixed").unwrap();
    for name in FILES {
        let text = format!("FILE-{name}\n{}", "some words here\n".repeat(1500));
        std::fs::write(scene.temp.path().join(name), text).unwrap();
    }
    scene
}
fn reads() -> [(&'static str, &'static str, Value); 3] {
    FILES.map(|name| (name, "read", json!({"path":name})))
}

#[tokio::test(flavor = "multi_thread")]
async fn a_goal_goes_on_in_the_turn_that_compacts() {
    let scene = scene();
    let _turn = scene.session.goal_start("ROOT-START").unwrap();
    scene.call("ROOT-START", 1).await.tools(&[(
        "add",
        "criteria",
        json!({"action":"add","kind":"acceptance","text":"IT-WORKS"}),
    )]);
    scene.call("ROOT-START", 2).await.text("drafted");
    let work = scene.call("ROOT-START", 3).await;
    assert!(work.count("Continue the active goal") > 0);
    assert_eq!(scene.session.context_numbers("root"), [1]);
    work.tools(&reads());
    // All results are in before the compaction starts.
    let draft = scene.call("ROOT-START", 4).await;
    assert!(draft.count("TRANSCRIPT DATA") > 0, "{}", scene.seen());
    {
        let journal = scene.session.control.journal.lock().unwrap();
        for name in FILES {
            assert!(
                journal.histories["root"]
                    .iter()
                    .any(|e| matches!(e, HistoryEvent::ToolResult { id, output, .. }
                    if id == name && output.contains(&format!("FILE-{name}"))))
            );
        }
    }
    draft.text(HANDOFF);
    // The same turn goes on, with the contract.
    let next = scene.call("ROOT-START", 5).await;
    assert_eq!(next.count("TRANSCRIPT DATA"), 0);
    assert!(next.count("HANDOFF") > 0);
    assert!(next.count("authoritative after compaction") > 0 && next.count("IT-WORKS") > 0);
    assert_eq!(scene.session.context_numbers("root"), [1, 2]);
    let run = scene.session.goal_status().unwrap();
    assert_eq!((&*run.phase, &*run.disposition), ("executing", "running"));
    next.tools(&[("look", "read", json!({"path":"missing"}))]);
    let next = scene.call("ROOT-START", 6).await;
    assert_eq!(next.count("TRANSCRIPT DATA"), 0);
    assert!(!next.result("look").is_empty());
    scene.session.cancel();
    drop(next);
    scene.session.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn cancelling_the_compaction_cancels_the_turn() {
    let scene = scene();
    let mut turn = scene.session.send("ROOT-START");
    scene.call("ROOT-START", 1).await.tools(&reads());
    let draft = scene.call("ROOT-START", 2).await;
    assert!(draft.count("TRANSCRIPT DATA") > 0, "{}", scene.seen());
    scene.session.cancel();
    let mut stopped = None;
    while let Some(event) = turn.recv().await {
        if let EngineEvent::TurnEnd { stop_reason } = event {
            stopped = Some(stop_reason);
            break;
        }
    }
    assert_eq!(stopped.as_deref(), Some("cancelled"));
    assert_eq!(scene.session.context_numbers("root"), [1]);
    assert!(!scene.dir("ROOT-START", 3).exists());
    drop(draft);
    scene.session.shutdown().await.unwrap();
}
