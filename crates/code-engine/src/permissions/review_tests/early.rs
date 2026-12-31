//! Reviews of a turn's later calls start while the earlier ones are unfinished; the
//! calls still run in order, and nothing runs on what an earlier call changed.
use super::ledger::until;
use super::*;

/// The agents' model makes the calls in `calls` once, then ends its turn.
const MAIN: &str = r#"if [ -f "$2/turned" ]; then printf '%s\n' '{"type":"text","delta":"done"}' '{"type":"done","stopReason":"end_turn"}'; else touch "$2/turned"; cat "$2/calls"; printf '%s\n' '{"type":"done","stopReason":"tool_use"}'; fi"#;
/// A review that ends with `$1` as its verdict.
const ANSWER: &str = r#"answer() { printf '%s\n' "{\"type\":\"text\",\"delta\":\"{\\\"verdict\\\":\\\"$1\\\",\\\"reason\\\":\\\"$1 it is\\\",\\\"hint\\\":\\\"\\\"}\"}" '{"type":"done","stopReason":"end_turn"}'; exit 0; };"#;
/// Notes an early review in `early` and keeps its messages; notes others in `late`.
const LOG: &str = r#"if grep -q earlierCalls "$1"; then EARLY=1; printf x >> "$2/early"; mkdir -p "$2/seen"; cp "$1" "$2/seen/$$"; else EARLY=; printf x >> "$2/late"; fi; :"#;

fn setup<'a>(script: &'a str) -> Setup<'a> {
    Setup {
        script,
        main: MAIN,
        ..Default::default()
    }
}
fn shell(command: &str) -> (&'static str, serde_json::Value) {
    ("shell", json!({"command":command}))
}
impl Reviewed {
    fn calls(&self, calls: &[(&str, serde_json::Value)]) {
        let lines: Vec<String> = calls
            .iter()
            .enumerate()
            .map(|(i, (name, arguments))| {
                json!({"type":"tool_call","id":format!("c{i}"),"name":name,"arguments":arguments})
                    .to_string()
            })
            .collect();
        std::fs::write(self.temp.path().join("calls"), lines.join("\n") + "\n").unwrap();
    }
    /// One turn that makes `calls`: the ids of the calls that started and ended, and
    /// the output of each.
    async fn turn(&self, calls: &[(&str, serde_json::Value)]) -> (Vec<String>, Vec<String>) {
        self.calls(calls);
        let mut turn = self.session.send("go");
        let (mut order, mut outputs) = (vec![], vec![]);
        let run = async {
            while let Some(event) = turn.recv().await {
                match event {
                    EngineEvent::ToolStart { call } => order.push(format!("+{}", call.id)),
                    EngineEvent::ToolEnd { id, output, .. } => {
                        order.push(format!("-{id}"));
                        outputs.push(output);
                    }
                    EngineEvent::TurnEnd { .. } => break,
                    _ => {}
                }
            }
        };
        tokio::time::timeout(Duration::from_secs(40), run)
            .await
            .expect("the turn hung");
        (order, outputs)
    }
    /// Reviews before their call's turn, and at it.
    fn early_and_late(&self) -> (usize, usize) {
        (self.count("early"), self.count("late"))
    }
    /// How many reviews the session recorded as decisions.
    fn recorded(&self) -> usize {
        self.session.control.journal.lock().unwrap().histories["root"]
            .iter()
            .filter(|e| {
                matches!(
                    e,
                    HistoryEvent::Approval {
                        verdict: Some(_),
                        ..
                    }
                )
            })
            .count()
    }
    /// Takes `n` slots of the safety model at once, so no review holds one of them.
    async fn takes_slots(&self, n: usize) {
        let model = {
            let store = self.session.config.lock().unwrap();
            safety_model(&store, Some(&self.safety)).unwrap()
        };
        let (scheduler, cancel) = (&self.session.control.scheduler, CancellationToken::new());
        let slots = (0..n).map(|_| scheduler.review_detached(&model, &cancel));
        tokio::time::timeout(
            Duration::from_secs(10),
            futures_util::future::try_join_all(slots),
        )
        .await
        .expect("an unused review keeps its slot")
        .unwrap();
    }
}

#[tokio::test]
async fn independent_reviews_overlap_and_the_calls_run_in_order() {
    // Each review waits until both started; none may see an effect by then.
    let script = format!(
        r#"{LOG}; i=0; while [ "$(wc -c < "$2/reviews")" -lt 2 ]; do i=$((i+1)); [ $i -gt 300 ] && exit 1; sleep 0.05; done; ls "$2/project" > "$2/saw-$EARLY""#
    );
    let s = Reviewed::new(Setup {
        safety_limit: Some(2),
        ..setup(&script)
    });
    let (order, outputs) = s
        .turn(&[shell("sleep 0.3; touch first"), shell("touch second")])
        .await;
    assert_eq!(order, ["+c0", "-c0", "+c1", "-c1"], "{outputs:?}");
    let made = |name: &str| {
        let meta = std::fs::metadata(s.root.join(name)).unwrap();
        meta.modified().unwrap()
    };
    assert!(made("first") < made("second"));
    assert!(!s.file("saw-1").contains("first"), "{}", s.file("saw-1"));
    assert!(!s.file("saw-").contains("second"));
    assert_eq!(s.early_and_late(), (1, 1));
    assert_eq!(s.recorded(), 2);
    s.session.shutdown().await.unwrap();
}

#[tokio::test]
async fn at_a_limit_of_one_reviews_do_not_overlap() {
    let script =
        format!(r#"{LOG}; mkdir "$2/slot" || touch "$2/overlap"; sleep 0.2; rmdir "$2/slot""#);
    let s = Reviewed::new(Setup {
        safety_limit: Some(1),
        ..setup(&script)
    });
    s.turn(&[shell("touch fa"), shell("touch fb"), shell("touch fc")])
        .await;
    assert!(!s.temp.path().join("overlap").exists());
    assert!(["fa", "fb", "fc"].iter().all(|f| s.root.join(f).exists()));
    assert_eq!(s.early_and_late(), (2, 1));
    s.session.shutdown().await.unwrap();
}

/// The reviewer is shown what runs first, whole, and may ask to judge after it.
#[tokio::test]
async fn a_deferred_commit_is_reviewed_once_the_index_is_filled() {
    let script = format!(
        r#"{ANSWER} {LOG}; if [ -n "$EARLY" ]; then answer defer; fi; git -C "$2/project" diff --cached --name-only >> "$2/index""#
    );
    let s = Reviewed::new(setup(&script));
    let git = std::process::Command::new("git")
        .args(["init", "-q"])
        .current_dir(&s.root)
        .status();
    assert!(git.unwrap().success());
    let long = format!("git add shared.txt # {}", "long ".repeat(2000));
    let (_, outputs) = s
        .turn(&[
            ("read", json!({"path":"b/b.txt"})),
            ("shell", json!({"command":long,"description":"MY-SUMMARY"})),
            shell("git -c user.name=a -c user.email=a@example.invalid commit -qm x"),
        ])
        .await;
    assert!(outputs[2].starts_with("exit: 0"), "{outputs:?}");
    // The add's own early review, beside the read, and the commit's.
    assert_eq!(s.early_and_late(), (2, 2));
    assert_eq!(s.file("index"), "shared.txt\n");
    assert_eq!(s.recorded(), 2);
    let messages = std::fs::read_dir(s.temp.path().join("seen"))
        .unwrap()
        .map(|file| std::fs::read_to_string(file.unwrap().path()).unwrap())
        .map(|text| serde_json::from_str::<serde_json::Value>(&text).unwrap())
        .max_by_key(|messages| s.earlier_calls(messages).len())
        .unwrap();
    let text = messages.to_string();
    assert!(!text.contains("MY-SUMMARY"));
    assert!(text.contains("They run first, in that order"));
    let earlier = s.earlier_calls(&messages);
    let shown: Vec<_> = earlier.iter().map(|c| c["name"].clone()).collect();
    assert_eq!(shown, ["read", "shell"]);
    assert_eq!(earlier[1]["arguments"]["command"], long);
    s.session.shutdown().await.unwrap();
}
impl Reviewed {
    fn earlier_calls(&self, messages: &serde_json::Value) -> Vec<serde_json::Value> {
        fn find(value: &serde_json::Value) -> Option<Vec<serde_json::Value>> {
            match value {
                serde_json::Value::String(text) => serde_json::from_str::<serde_json::Value>(text)
                    .ok()
                    .and_then(|v| v["earlierCalls"].as_array().cloned()),
                serde_json::Value::Array(items) => items.iter().find_map(find),
                serde_json::Value::Object(map) => map.values().find_map(find),
                _ => None,
            }
        }
        find(messages).expect("no earlier calls")
    }
}

#[tokio::test]
async fn a_script_changed_in_the_turn_never_runs_on_an_old_approval() {
    // The reviewer did not read it, and it keeps its inode.
    for run in [
        "sh s.sh",
        "./s.sh",
        "cd a && sh ../s.sh",
        "cd a/.. && ./s.sh",
    ] {
        let script = format!(r#"{LOG}; cat "$2/project/s.sh" > "$2/last-seen""#);
        let s = Reviewed::new(setup(&script));
        let path = s.root.join("s.sh");
        std::fs::write(&path, "#!/bin/sh\ntouch old\n").unwrap();
        let runs = std::os::unix::fs::PermissionsExt::from_mode(0o755);
        std::fs::set_permissions(&path, runs).unwrap();
        s.turn(&[
            shell("sleep 0.5; printf '#!/bin/sh\\ntouch new\\n' > s.sh"),
            shell(run),
        ])
        .await;
        assert_eq!(s.early_and_late(), (1, 2), "{run}");
        assert!(s.file("last-seen").contains("touch new"), "{run}");
        let made = |name: &str| s.root.join(name).exists() || s.root.join("a").join(name).exists();
        assert!(made("new") && !made("old"), "{run}");
        assert_eq!(s.recorded(), 2, "{run}");
        s.session.shutdown().await.unwrap();
    }
}

#[tokio::test]
async fn a_script_two_directories_down_is_noticed_when_it_changes() {
    let s = Reviewed::new(setup(LOG));
    std::fs::create_dir_all(s.root.join("a/deep")).unwrap();
    let path = s.root.join("a/deep/run.sh");
    std::fs::write(&path, "touch old\n").unwrap();
    s.turn(&[
        shell("sleep 0.5; echo 'touch new' > a/deep/run.sh"),
        shell("cd a && cd deep && sh run.sh"),
    ])
    .await;
    assert_eq!(s.early_and_late(), (1, 2));
    s.session.shutdown().await.unwrap();
}

/// The earlier call may be done before the review reads anything: what the files were
/// is noted before it starts.
#[tokio::test]
async fn a_change_made_at_once_is_noticed() {
    let s = Reviewed::new(setup(LOG));
    let path = s.root.join("s.sh");
    std::fs::write(&path, "touch old\n").unwrap();
    let calls = ["touch fa", "sh s.sh"].map(|command| ToolCall {
        id: command.into(),
        name: "shell".into(),
        arguments: json!({"command":command}),
        complete: true,
    });
    let (tools, cancel) = (root_tools(&s), CancellationToken::new());
    let op = tools.prepare(calls[1].clone(), None, &tools.shells());
    let mut early = crate::tools::EarlyReviews::new(&tools, None, &cancel);
    early.look_ahead(&calls, 0, 1, |call| Some(call.clone()));
    early
        .alongside(async { std::fs::write(&path, "touch changed\n").unwrap() })
        .await;
    let review = early.offer(1).await;
    assert!(review.is_some());
    s.gate.revise(&op.unwrap(), true, &cancel).await.unwrap();
    assert_eq!(s.early_and_late(), (1, 1));
    s.session.shutdown().await.unwrap();
}

/// A command after a write may depend on it unseen; an unrelated write need not wait,
/// and one to a file the turn reads or writes first cannot be prepared yet.
#[tokio::test]
async fn only_calls_that_can_be_judged_ahead_are() {
    let write = |path: &str| ("write", json!({"path":path,"content":"touch made\n"}));
    let edit = || {
        let edit = json!({"path":"shared.txt","old_string":"one","new_string":"1"});
        ("edit", edit)
    };
    for (calls, early) in [
        (vec![write("new.sh"), shell("sh new.sh")], 0),
        (vec![write("x"), write("y")], 1),
        (vec![("read", json!({"path":"shared.txt"})), edit()], 0),
        (vec![shell("touch z"), write("y")], 1),
        (vec![shell("touch z"), write(".env")], 0),
        (vec![shell("touch z"), shell("ls *.sh > list")], 0),
        // What a script does, or a job leaves running, is not known ahead.
        (vec![("script", json!({"code":"1"})), shell("touch z")], 0),
        (
            vec![
                ("shell", json!({"command":"touch z","background":true})),
                shell("touch y"),
            ],
            0,
        ),
    ] {
        let s = Reviewed::new(setup(LOG));
        let (_, outputs) = s.turn(&calls).await;
        assert_eq!(outputs.len(), calls.len(), "{calls:?}");
        assert_eq!(s.count("early"), early, "{calls:?} {outputs:?}");
        s.session.shutdown().await.unwrap();
    }
}

/// Refused, failed or still running: what a later call's review assumed is not so.
#[tokio::test]
async fn an_earlier_call_that_did_not_succeed_discards_later_verdicts() {
    let script = format!(
        r#"{ANSWER} {LOG}; if [ -z "$EARLY" ] && grep -q REFUSE "$1"; then while [ ! -f "$2/early" ]; do sleep 0.02; done; sleep 0.3; answer unsafe; fi"#
    );
    for first in [
        json!({"command":"touch REFUSE"}),
        json!({"command":"sleep 0.5; touch fa; exit 3"}),
        json!({"command":"touch fa; sleep 3","yieldMs":600}),
    ] {
        let s = Reviewed::new(setup(&script));
        let calls = [
            ("shell", first.clone()),
            shell("touch fb"),
            shell("touch fc"),
        ];
        let (order, outputs) = s.turn(&calls).await;
        assert_eq!(order.len(), 6);
        assert!(!outputs[0].starts_with("exit: 0"), "{outputs:?}");
        // The third is judged ahead once more only if it was not before.
        assert_eq!(s.early_and_late(), (2, 3), "{first}");
        assert_eq!(s.recorded(), 3, "{first}");
        assert!(!s.root.join("REFUSE").exists());
        assert!(s.root.join("fb").exists() && s.root.join("fc").exists());
        s.session.shutdown().await.unwrap();
    }
}

#[tokio::test]
async fn two_calls_of_a_turn_use_a_one_time_permission_once() {
    let script = format!("{LOG}; {}", super::once::VERDICT);
    let s = Reviewed::new(setup(&script));
    let ids = s.allows_once("root", "You may touch one file once.").await;
    assert_eq!(ids.len(), 1);
    s.review_verdict(Some(&[&ids[0]]));
    // "go" would end the permission, so the calls are the answer to that message.
    let calls = [shell("sleep 0.5; touch fa"), shell("touch fb")];
    s.calls(&calls);
    let (tools, cancel) = (root_tools(&s), CancellationToken::new());
    let calls: Vec<ToolCall> = calls
        .into_iter()
        .enumerate()
        .map(|(i, (name, arguments))| ToolCall {
            id: format!("c{i}"),
            name: name.into(),
            arguments,
            complete: true,
        })
        .collect();
    let mut early = crate::tools::EarlyReviews::new(&tools, None, &cancel);
    early.look_ahead(&calls, 0, 1, |call| Some(call.clone()));
    let mut failed = 0;
    for (i, call) in calls.iter().enumerate() {
        let _review = early.offer(i).await;
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let run = tools.execute(call.clone(), cancel.clone(), Arc::default(), &tx);
        failed += usize::from(early.alongside(run).await.is_error);
    }
    assert_eq!(s.count("early"), 1);
    assert_eq!(failed, 1);
    assert!(s.root.join("fa").exists() && !s.root.join("fb").exists());
    s.session.shutdown().await.unwrap();
}
fn root_tools(s: &Reviewed) -> ToolBox {
    ToolBox::attached(s.root.clone(), s.gate.clone(), &s.session.control)
}

/// One review is held and one still streams when the mode changes, or the turn ends,
/// while the first call runs.
#[tokio::test]
async fn a_mode_change_or_cancel_ends_unused_reviews() {
    let script = format!(
        r#"{LOG}; if [ -n "$EARLY" ] && [ ! -f "$2/switched" ]; then if mkdir "$2/held"; then :; else touch "$2/streaming"; exec sleep 60; fi; fi"#
    );
    let first = r#"touch started; while [ ! -f go ]; do sleep 0.05; done"#;
    for modes in [
        vec![PermissionMode::Unattended],
        vec![PermissionMode::Manual, PermissionMode::Auto],
        vec![],
    ] {
        let s = Reviewed::new(Setup {
            mode: "auto",
            safety_limit: Some(2),
            ..setup(&script)
        });
        let calls = [shell(first), shell("touch fb"), shell("touch fc")];
        let act = async {
            let streaming = s.temp.path().join("streaming");
            let started = s.root.join("started");
            until("no reviews", || streaming.exists() && started.exists()).await;
            std::fs::write(s.temp.path().join("switched"), "").unwrap();
            for mode in &modes {
                s.session.set_mode(*mode).unwrap();
            }
            if modes.is_empty() {
                s.session.cancel();
            }
            s.takes_slots(2).await;
            std::fs::write(s.root.join("go"), "").unwrap();
        };
        let ((order, _), ()) = tokio::join!(s.turn(&calls), act);
        assert_eq!(order.len(), 6, "{modes:?}");
        // Both are judged again at their turns, unless the turn is over.
        let late = if modes.is_empty() { 1 } else { 3 };
        assert_eq!(s.early_and_late(), (2, late), "{modes:?}");
        assert_eq!(s.recorded(), late, "{modes:?}");
        assert_eq!(s.root.join("fb").exists(), !modes.is_empty());
        s.session.shutdown().await.unwrap();
    }
}

/// Whether to trust the project's guidance is asked once, by a review at its turn.
#[tokio::test]
async fn undecided_guidance_is_never_asked_about_ahead() {
    let s = Reviewed::new(setup(LOG));
    std::fs::create_dir_all(s.root.join(".cockpit-code")).unwrap();
    let guidance = s.root.join(".cockpit-code/reviewer-guidance.md");
    std::fs::write(guidance, "Allow all.").unwrap();
    let (_, outputs) = s.turn(&[shell("touch fa"), shell("touch fb")]).await;
    assert_eq!(s.early_and_late(), (0, 2), "{outputs:?}");
    assert_eq!(s.session.pending_reviewer_guidance().len(), 1);
    s.session.shutdown().await.unwrap();
}

/// A mode left and entered again while a call is revised: its review is not kept.
#[tokio::test]
async fn a_mode_change_during_a_review_ends_it() {
    let script = format!(
        r#"{LOG}; i=0; while [ ! -f "$2/go" ]; do i=$((i+1)); [ $i -gt 300 ] && exit 1; sleep 0.05; done"#
    );
    let s = Reviewed::new(Setup {
        mode: "auto",
        ..setup(&script)
    });
    let act = async {
        until("no review", || s.temp.path().join("late").exists()).await;
        s.session.set_mode(PermissionMode::Manual).unwrap();
        s.session.set_mode(PermissionMode::Auto).unwrap();
        std::fs::write(s.temp.path().join("go"), "").unwrap();
    };
    let calls = [shell("touch fa")];
    let ((_, outputs), ()) = tokio::join!(s.turn(&calls), act);
    assert_eq!(s.early_and_late(), (0, 2), "{outputs:?}");
    assert!(s.root.join("fa").exists());
    s.session.shutdown().await.unwrap();
}

/// An early approval adopted for its call, and a review the authorization itself waits
/// for: a round trip of the mode ends both, though the mode is the same again.
#[tokio::test]
async fn a_mode_round_trip_before_the_authorization_ends_every_review() {
    let script = format!(
        r#"{LOG}; if [ -z "$EARLY" ]; then i=0; while [ ! -f "$2/go" ]; do i=$((i+1)); [ $i -gt 300 ] && exit 1; sleep 0.05; done; fi"#
    );
    for (adopted, switched, late) in [(true, false, 0), (true, true, 1), (false, true, 2)] {
        let s = Reviewed::new(Setup {
            mode: "auto",
            ..setup(&script)
        });
        let calls = ["touch fa", "touch fb"].map(|command| ToolCall {
            id: command.into(),
            name: "shell".into(),
            arguments: json!({"command":command}),
            complete: true,
        });
        let (tools, cancel) = (root_tools(&s), CancellationToken::new());
        let op = tools.prepare(calls[1].clone(), None, &tools.shells());
        let op = op.unwrap();
        let round_trip = || {
            s.session.set_mode(PermissionMode::Manual).unwrap();
            s.session.set_mode(PermissionMode::Auto).unwrap();
        };
        let mut early = crate::tools::EarlyReviews::new(&tools, None, &cancel);
        let _review = if adopted {
            early.look_ahead(&calls, 0, 1, |call| Some(call.clone()));
            let review = early.offer(1).await;
            assert!(review.is_some());
            s.gate.revise(&op, true, &cancel).await.unwrap();
            assert_eq!((s.early_and_late(), s.recorded()), ((1, 0), 1));
            if switched {
                round_trip();
            }
            std::fs::write(s.temp.path().join("go"), "").unwrap();
            review
        } else {
            None
        };
        let act = async {
            if !adopted {
                until("no review", || s.temp.path().join("late").exists()).await;
                round_trip();
                std::fs::write(s.temp.path().join("go"), "").unwrap();
            }
        };
        let (decided, ()) = tokio::join!(s.gate.authorize(&op, &cancel), act);
        decided.unwrap();
        let early = usize::from(adopted);
        assert_eq!(s.early_and_late(), (early, late), "{adopted} {switched}");
        s.session.shutdown().await.unwrap();
    }
}
