//! The session API carries rules through reviews, storage and user confirmation.
use super::*;
use crate::LedgerRequest;
use crate::approval_ledger::{Action, Store};

fn tools_for(session: &Session, cwd: &Path) -> ToolBox {
    let gate = session_gate(session.control.clone(), session.config.clone(), None);
    ToolBox::attached(cwd.to_owned(), gate, &session.control)
}

fn another_session(s: &Reviewed) -> Session {
    let config = s.session.config.lock().unwrap().clone();
    Session::create(config, s.root.clone(), Default::default()).unwrap()
}

async fn review(s: &Reviewed, session: &Session) -> serde_json::Value {
    let out = run(
        &tools_for(session, &s.root),
        "shell",
        json!({"command":"touch reviewed"}),
    )
    .await;
    assert!(!out.is_error, "{}", out.output);
    s.seen()
}

fn dropped(s: &Reviewed) -> Vec<String> {
    let dir = s.session.control.journal.lock().unwrap().dir.clone();
    let contexts = crate::sessions::read_contexts(&dir).unwrap();
    contexts
        .values()
        .flat_map(|c| c.values().flatten())
        .flat_map(|envelope| match &envelope.event {
            HistoryEvent::ApprovalLedger {
                change: crate::LedgerChange::Written { steps, .. },
            } => steps
                .iter()
                .filter_map(|step| match step {
                    Step::Dropped { reason, .. } => Some(reason.clone()),
                    _ => None,
                })
                .collect(),
            _ => Vec::new(),
        })
        .collect()
}

#[tokio::test]
async fn session_add_update_remove_and_revoke_reach_reviews() {
    let s = Reviewed::new(Setup {
        script: KEEP,
        ..Default::default()
    });
    s.permits("Touch x.");
    s.says("root", "You may touch x.");
    s.read_all().await;
    let first = s.session.approval_ledger()[0].clone();
    assert_eq!(
        summaries(&review(&s, &s.session).await["approvalLedger"]["sessionLedger"]["permissions"]),
        ["Touch x."]
    );
    s.writes(json!({"changes":[{"op":"update","id":first.id,"summary":"Touch y only."}]}));
    s.says("root", "You may touch y instead, only y.");
    s.read_all().await;
    let second = s.session.approval_ledger()[1].clone();
    assert_eq!(second.updated_from.as_deref(), Some(first.id.as_str()));
    assert_eq!(
        summaries(&review(&s, &s.session).await["approvalLedger"]["sessionLedger"]["permissions"]),
        ["Touch y only."]
    );
    s.writes(json!({"changes":[{"op":"remove","id":second.id,"reason":"stop touching y"}]}));
    s.says("root", "Stop touching y.");
    s.read_all().await;
    assert_eq!(
        review(&s, &s.session).await["approvalLedger"]["sessionLedger"]["permissions"],
        json!([])
    );
    s.permits("Touch z.");
    s.says("root", "You may touch z.");
    s.read_all().await;
    let id = s.session.approval_ledger().last().unwrap().id.clone();
    s.session.revoke_approval(&id).unwrap();
    let seen = review(&s, &s.session).await;
    assert!(
        seen["approvalLedger"]["endedPermissions"]
            .as_array()
            .unwrap()
            .contains(&json!("Touch z."))
    );
    assert_eq!(seen["latestMessage"], WITHDRAWN);
    let child = s.agent("child", "a");
    let out = run(&child, "shell", json!({"command":"touch child-reviewed"})).await;
    assert!(!out.is_error, "{}", out.output);
    let seen = s.seen();
    assert!(seen["recentUserMessages"].to_string().contains(WITHDRAWN));
    assert!(
        !seen["recentUserMessages"]
            .to_string()
            .contains("You may touch z.")
    );
    s.session.shutdown().await.unwrap();
}

#[tokio::test]
async fn rejected_permissions_are_logged_and_safer_changes_are_not_checked() {
    let s = Reviewed::new(Setup {
        script: KEEP,
        ..Default::default()
    });
    s.permits("Touch x.");
    s.says("root", "You may touch x.");
    s.read_all().await;
    let id = s.session.approval_ledger()[0].id.clone();
    s.writes(json!({"changes":[
        {"op":"remove","id":id,"reason":"stop"},
        {"op":"add","kind":"restriction","summary":"Never push."},
        {"op":"add","kind":"permission","summary":"Deploy everywhere."}
    ]}));
    s.verdict(json!({"changes":[{"n":3,"verdict":"reject","reason":"not authorized"}],"coverage":{"complete":true}}));
    s.says(
        "root",
        "Stop touching x. Never push. Check deployment status.",
    );
    s.read_all().await;
    assert!(dropped(&s).iter().any(|r| r.contains("not authorized")));
    let seen = review(&s, &s.session).await;
    assert_eq!(
        seen["approvalLedger"]["sessionLedger"]["permissions"],
        json!([])
    );
    // The rejected change may have held a limit the words set: they are kept whole.
    assert_eq!(
        summaries(&seen["approvalLedger"]["sessionLedger"]["restrictions"]),
        [
            "Never push.",
            "Stop touching x. Never push. Check deployment status."
        ]
    );
    // Every verifier input contains only the less-safe proposals.
    for n in 1..=s.count("verifies") {
        let input = s.file(&format!("verify-{n}"));
        let value = model_input(&input, "liveRestrictions");
        assert!(
            value["changes"]
                .as_array()
                .unwrap()
                .iter()
                .all(|c| c["op"] != "remove" && c["kind"] != "restriction")
        );
    }
    assert_eq!(
        model_input(&s.file("verify-2"), "liveRestrictions")["changes"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    s.session.shutdown().await.unwrap();
}

/// The JSON payload inside a model's messages file.
fn model_input(text: &str, key: &str) -> serde_json::Value {
    fn find(v: &serde_json::Value, key: &str) -> Option<serde_json::Value> {
        match v {
            serde_json::Value::String(s) => serde_json::from_str::<serde_json::Value>(s)
                .ok()
                .filter(|v| v.get(key).is_some()),
            serde_json::Value::Array(a) => a.iter().find_map(|v| find(v, key)),
            serde_json::Value::Object(m) => m.values().find_map(|v| find(v, key)),
            _ => None,
        }
    }
    find(&serde_json::from_str(text).unwrap(), key).expect("no model payload")
}

#[tokio::test]
async fn a_coverage_gap_keeps_every_typed_limit_even_when_the_writer_writes_nothing() {
    for narrows in [true, false] {
        let s = Reviewed::new(Setup {
            script: KEEP,
            ..Default::default()
        });
        if narrows {
            s.restricts("never deploy to prod");
        } else {
            s.writes(json!({"changes":[]}));
        }
        s.verdict(
            json!({"changes":[],"coverage":{"complete":false,"missing":"staging was omitted"}}),
        );
        let typed = "never deploy to prod or staging";
        s.says("root", typed);
        s.read_all().await;
        let seen = review(&s, &s.session).await;
        let restrictions = seen["approvalLedger"]["sessionLedger"]["restrictions"]
            .as_array()
            .unwrap();
        let whole = restrictions.iter().find(|e| e["verbatim"] == true).unwrap();
        assert_eq!(whole["summary"], typed);
        assert_eq!(whole["level"], "session");
        assert_eq!(restrictions.len(), if narrows { 2 } else { 1 });
        assert!(
            matches!(&s.session.approval_ledger().last().unwrap().origin, Origin::Coverage { reason } if reason == "staging was omitted")
        );
        // Where reviews show the message itself, it allows nothing by itself.
        let recent = s
            .session
            .control
            .journal
            .lock()
            .unwrap()
            .recent_words()
            .to_string();
        let marked = format!("{} {typed}", crate::approval_ledger::marks::KEPT_WHOLE);
        assert!(recent.contains(&marked), "{recent}");
        s.session.shutdown().await.unwrap();
    }
}

#[tokio::test]
async fn a_verifier_timeout_keeps_typed_limits_and_drops_the_permission() {
    let s = Reviewed::new(Setup {
        script: KEEP,
        timeout_secs: 1,
        ..Default::default()
    });
    s.permits("Deploy to prod.");
    std::fs::write(s.temp.path().join("slow-verify"), "").unwrap();
    let typed = "You may deploy locally, never deploy to prod or staging";
    s.says("root", typed);
    // Eager writing has its own deadline, independent of a waiting review.
    until("the verifier timeout was not settled", || {
        !s.session.approval_ledger().is_empty()
    })
    .await;
    s.read_all().await;
    let seen = review(&s, &s.session).await;
    assert_eq!(
        seen["approvalLedger"]["sessionLedger"]["permissions"],
        json!([])
    );
    let restrictions = &seen["approvalLedger"]["sessionLedger"]["restrictions"];
    assert_eq!(restrictions[0]["summary"], typed);
    assert_eq!(restrictions[0]["verbatim"], true);
    assert!(dropped(&s).iter().any(|r| r.contains("timed out")));
    s.session.shutdown().await.unwrap();
}

#[tokio::test]
async fn elevation_waits_for_the_user_and_keeps_the_rule_at_the_chosen_level() {
    for (level, mode, approve) in [
        ("project", "auto", true),
        ("project", "auto", false),
        ("project", "unattended", false),
        ("global", "auto", true),
    ] {
        let s = Reviewed::new(Setup {
            mode,
            script: KEEP,
            ..Default::default()
        });
        let mut events = s.session.subscribe();
        s.writes(json!({"changes":[{"op":"add","kind":"restriction","summary":"Never push.","elevate":level}]}));
        let typed = "Never push, in every session.";
        s.says("root", typed);
        s.read_all().await;
        let entry = s.session.approval_ledger()[0].clone();
        assert_eq!(entry.level, Level::Session);
        assert!(entry.live());
        let seen = review(&s, &s.session).await;
        assert_eq!(
            summaries(&seen["approvalLedger"]["sessionLedger"]["restrictions"]),
            ["Never push."]
        );
        if mode == "auto" {
            let requests = s.session.pending_ledger_requests();
            assert_eq!(requests.len(), 1);
            let request = &requests[0];
            assert_eq!(request.action, Action::Elevate);
            assert_eq!(request.typed, typed);
            assert_eq!(request.level.name(), level);
            let mut emitted = false;
            while let Ok(event) = events.try_recv() {
                if let EngineEvent::LedgerRequest { request: opened } = event {
                    assert_eq!(opened.id, request.id);
                    emitted = true;
                }
            }
            assert!(emitted);
            s.session
                .resolve_ledger_request(&request.id, approve)
                .unwrap();
        }
        assert!(s.session.pending_ledger_requests().is_empty());
        if approve {
            let entries = s.session.approval_ledger();
            assert_eq!(
                entries[0].ended.as_deref(),
                Some(format!("kept at the {level} level").as_str())
            );
            let seen = review(&s, &s.session).await;
            assert_eq!(
                summaries(&seen["approvalLedger"][format!("{level}Ledger")]["restrictions"]),
                ["Never push."]
            );
            let stored = Store::new(&s.temp.path().join("data"), &s.root);
            let (project, global) = stored.paths();
            let path = if level == "project" { project } else { global };
            // The store resolves its data directory (macOS: /var is /private/var).
            let temp = s.temp.path().canonicalize().unwrap();
            assert!(path.starts_with(temp.join(if level == "project" {
                "data/approval-ledger/projects"
            } else {
                "data/approval-ledger"
            })));
            assert!(
                std::fs::read_to_string(path)
                    .unwrap()
                    .contains("Never push.")
            );
            if level == "global" {
                let second = another_session(&s);
                assert_eq!(
                    summaries(
                        &review(&s, &second).await["approvalLedger"]["globalLedger"]["restrictions"]
                    ),
                    ["Never push."]
                );
                second.shutdown().await.unwrap();
            }
        } else {
            assert!(s.session.approval_ledger()[0].live());
            assert_eq!(s.session.approval_ledger().len(), 1);
        }
        s.session.shutdown().await.unwrap();
    }
}

/// A broader restriction with its original words, for lift requests.
fn global_restriction(s: &Reviewed) -> LedgerEntry {
    let source = Source {
        session: "original".into(),
        message: "original-message".into(),
        sequence: 1,
        agent: "root".into(),
        time: crate::sessions::now(),
        typed: Some("Never push, anywhere.".into()),
        withdrawn: false,
    };
    let entry = LedgerEntry::new(Level::Global, Kind::Restriction, "Never push.", source);
    Store::new(&s.temp.path().join("data"), &s.root)
        .change(Level::Global, |entries| {
            entries.push(entry.clone());
            Ok(())
        })
        .unwrap();
    entry
}

#[tokio::test]
async fn lifting_a_global_restriction_requires_confirmation_for_this_session() {
    for (mode, approve) in [("auto", true), ("auto", false), ("unattended", false)] {
        let s = Reviewed::new(Setup {
            mode,
            script: KEEP,
            ..Default::default()
        });
        let restriction = global_restriction(&s);
        s.permits("Push to main.");
        s.verdict(json!({"changes":[{"n":1,"verdict":"accept","lifts":[restriction.id]}],"coverage":{"complete":true}}));
        let typed = "For this session, push to main.";
        s.says("root", typed);
        s.read_all().await;
        let seen = review(&s, &s.session).await;
        assert_eq!(
            seen["approvalLedger"]["sessionLedger"]["permissions"],
            json!([])
        );
        if mode == "auto" {
            let request = s.session.pending_ledger_requests().pop().unwrap();
            assert_eq!(request.action, Action::Lift);
            assert_eq!(request.typed, typed);
            assert_eq!(request.lifts.len(), 1);
            assert_eq!(request.lifts[0].id, restriction.id);
            assert_eq!(request.lifts[0].level, Level::Global);
            assert_eq!(request.lifts[0].summary, restriction.summary);
            assert_eq!(request.lifts[0].typed, restriction.source.typed);
            let entry = s
                .session
                .approval_ledger()
                .into_iter()
                .find(|e| e.kind == Kind::Permission)
                .unwrap();
            assert_eq!(entry.awaiting.as_deref(), Some(request.id.as_str()));
            s.session
                .resolve_ledger_request(&request.id, approve)
                .unwrap();
        }
        assert!(s.session.pending_ledger_requests().is_empty());
        let seen = review(&s, &s.session).await;
        if approve {
            let permission = &seen["approvalLedger"]["sessionLedger"]["permissions"][0];
            assert_eq!(permission["summary"], "Push to main.");
            assert_eq!(permission["lifts"], json!([restriction.id]));
        } else {
            assert_eq!(
                seen["approvalLedger"]["sessionLedger"]["permissions"],
                json!([])
            );
            assert!(
                s.session
                    .approval_ledger()
                    .iter()
                    .find(|e| e.kind == Kind::Permission)
                    .unwrap()
                    .ended
                    .is_some()
            );
            assert_eq!(
                seen["approvalLedger"]["endedPermissions"],
                json!(["Push to main."])
            );
        }
        let second = another_session(&s);
        let seen = review(&s, &second).await;
        assert_eq!(
            summaries(&seen["approvalLedger"]["globalLedger"]["restrictions"]),
            ["Never push."]
        );
        assert_eq!(
            seen["approvalLedger"]["sessionLedger"]["permissions"],
            json!([])
        );
        second.shutdown().await.unwrap();
        s.session.shutdown().await.unwrap();
    }
}

#[tokio::test]
async fn corrupt_stored_ledgers_fail_reviews_and_cannot_be_overwritten() {
    for level in [Level::Project, Level::Global] {
        let s = Reviewed::new(Setup {
            mode: "auto",
            script: KEEP,
            ..Default::default()
        });
        s.writes(json!({"changes":[{"op":"add","kind":"restriction","summary":"Never push.","elevate":level}]}));
        s.says("root", "Never push in every session.");
        s.read_all().await;
        let request = s.session.pending_ledger_requests().pop().unwrap();
        s.session.resolve_ledger_request(&request.id, true).unwrap();
        let stored = s
            .session
            .approval_ledger()
            .into_iter()
            .find(|e| e.level == level)
            .unwrap();
        // Leave another request open when corruption is discovered.
        s.says("root", "Never push in every session, please.");
        s.read_all().await;
        let pending = s.session.pending_ledger_requests().pop().unwrap();
        let (project, global) = Store::new(&s.temp.path().join("data"), &s.root).paths();
        let path = if level == Level::Project {
            project
        } else {
            global
        };
        let mut events = s.session.subscribe();
        let bytes = b"{garbage ledger";
        std::fs::write(&path, bytes).unwrap();
        let mut prompts = s.session.subscribe();
        let tools = tools_for(&s.session, &s.root);
        let deny = async {
            let request = super::super::discovery::asked(&mut prompts).await;
            assert!(request.reason.contains("corrupt"));
            assert!(request.reason.contains(path.to_str().unwrap()));
            s.session
                .respond_approval(
                    &request.id,
                    ApprovalDecision::Deny {
                        feedback: request.reason.clone(),
                    },
                )
                .unwrap();
        };
        let (out, ()) = tokio::join!(
            run(&tools, "shell", json!({"command":"touch forbidden"})),
            deny
        );
        assert!(out.is_error, "{}", out.output);
        assert!(out.output.contains("corrupt"), "{}", out.output);
        assert!(
            out.output.contains(path.to_str().unwrap()),
            "{}",
            out.output
        );
        assert!(
            s.session
                .approval_ledger_error()
                .unwrap()
                .contains("corrupt")
        );
        let mut error_event = false;
        while let Ok(event) = events.try_recv() {
            if let EngineEvent::LedgerChanged { error: Some(error) } = event {
                assert!(error.contains(path.to_str().unwrap()) && error.contains("corrupt"));
                error_event = true;
            }
        }
        assert!(error_event);
        assert!(s.session.revoke_approval(&stored.id).is_err());
        assert!(s.session.resolve_ledger_request(&pending.id, true).is_err());
        assert_eq!(std::fs::read(&path).unwrap(), bytes);
        assert!(!s.root.join("forbidden").exists());
        s.session.shutdown().await.unwrap();
    }
}

#[tokio::test]
async fn a_concurrent_session_sees_a_project_rule_on_its_next_review() {
    let s = Reviewed::new(Setup {
        mode: "auto",
        script: KEEP,
        ..Default::default()
    });
    let second = another_session(&s);
    assert_eq!(
        review(&s, &second).await["approvalLedger"]["projectLedger"]["restrictions"],
        json!([])
    );
    s.writes(json!({"changes":[{"op":"add","kind":"restriction","summary":"Never deploy.","elevate":"project"}]}));
    s.says("root", "Never deploy in this project.");
    s.read_all().await;
    let request = s.session.pending_ledger_requests().pop().unwrap();
    s.session.resolve_ledger_request(&request.id, true).unwrap();
    assert_eq!(
        summaries(&review(&s, &second).await["approvalLedger"]["projectLedger"]["restrictions"]),
        ["Never deploy."]
    );
    second.shutdown().await.unwrap();
    s.session.shutdown().await.unwrap();
}

#[tokio::test]
async fn old_journal_quotes_resume_as_session_rules_with_revocations() {
    let s = Reviewed::new(Setup {
        mode: "manual",
        ..Default::default()
    });
    for (id, text) in [
        ("legacy-push", "You may push."),
        ("legacy-touch", "You may touch x."),
    ] {
        s.says("root", text);
        let mut journal = s.session.control.journal.lock().unwrap();
        let words = journal.user_words().last().unwrap().clone();
        let change = serde_json::from_value(json!({"type":"read","message":words.message,"entries":[{"id":id,"restriction":false,"quote":text,"message":words.message,"sequence":words.sequence,"agent":"root","time":words.time}]})).unwrap();
        journal
            .append("root", HistoryEvent::ApprovalLedger { change })
            .unwrap();
    }
    let change = serde_json::from_value(json!({"type":"revoked","id":"legacy-push"})).unwrap();
    s.session
        .control
        .journal
        .lock()
        .unwrap()
        .append("root", HistoryEvent::ApprovalLedger { change })
        .unwrap();
    let config = s.session.config.lock().unwrap().clone();
    let id = s.session.control.journal.lock().unwrap().header.id.clone();
    s.session.shutdown().await.unwrap();
    let resumed = Session::resume(config, &id, Default::default()).unwrap();
    let entries = resumed.approval_ledger();
    assert_eq!(entries.len(), 2);
    assert!(entries.iter().all(|e| e.level == Level::Session));
    assert_eq!(entries[0].summary, "You may push.");
    assert!(entries[0].ended.is_some());
    assert_eq!(entries[1].summary, "You may touch x.");
    assert!(entries[1].live());
    resumed.shutdown().await.unwrap();
}

#[tokio::test]
async fn linked_messages_only_reveal_linked_typed_words_with_a_size_limit() {
    let s = Reviewed::new(Setup {
        mode: "manual",
        ..Default::default()
    });
    s.says("root", "Never push <paste id=\"p\">SECRET</paste id=\"p\">");
    s.says("root", &"é".repeat(5000));
    let (session, words) = {
        let journal = s.session.control.journal.lock().unwrap();
        (journal.header.id.clone(), journal.user_words().to_vec())
    };
    let links = [
        (session.clone(), words[0].message.clone()),
        (session.clone(), words[1].message.clone()),
        (session.clone(), "missing".into()),
    ]
    .into_iter()
    .collect();
    let read = |message: &str, links: &std::collections::BTreeSet<(String, String)>| {
        serde_json::from_str::<serde_json::Value>(
            &s.session
                .control
                .linked_message(&json!({"session":session,"message":message}), links),
        )
        .unwrap()
    };
    assert!(read(&words[0].message, &Default::default())["error"].is_string());
    let shown = read(&words[0].message, &links);
    assert_eq!(shown["text"], "Never push [not typed by the user]");
    assert_eq!(shown["truncated"], false);
    let long = read(&words[1].message, &links);
    assert_eq!(long["truncated"], true);
    assert_eq!(long["text"].as_str().unwrap().len(), 8 * 1024);
    assert_eq!(read("missing", &links)["available"], false);
    s.session.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_stopped_verification_resumes_without_writing_the_message_again() {
    let s = Reviewed::new(Setup {
        safety_limit: Some(1),
        ..Default::default()
    });
    s.permits("Touch x.");
    std::fs::write(s.temp.path().join("slow-verify"), "").unwrap();
    s.says("root", "You may touch x.");
    let child = s.agent("child", "a");
    let cancel = CancellationToken::new();
    let stop = async {
        until("verification did not begin", || s.count("verifies") == 1).await;
        cancel.cancel();
    };
    tokio::join!(
        run_with(
            &child,
            "shell",
            json!({"command":"touch x"}),
            cancel.clone()
        ),
        stop
    );
    until("verification did not stop", || {
        s.session
            .control
            .reading_words
            .lock()
            .unwrap()
            .reading
            .is_none()
    })
    .await;
    std::fs::remove_file(s.temp.path().join("slow-verify")).unwrap();
    let out = run(&child, "shell", json!({"command":"touch x"})).await;
    assert!(!out.is_error, "{}", out.output);
    assert_eq!(s.count("extracts"), 1);
    assert_eq!(s.count("verifies"), 2);
    assert!(s.session.approval_ledger()[0].allows());
    s.session.shutdown().await.unwrap();
}

/// A session whose message asks to keep a permission for the project, read and
/// waiting for the user.
async fn elevation_pending(mode: &str) -> (Reviewed, LedgerRequest) {
    let s = Reviewed::new(Setup {
        mode,
        ..Default::default()
    });
    s.writes(json!({"changes":[{"op":"add","kind":"permission","summary":"Push to dev.","elevate":"project"}]}));
    s.says("root", "You may always push to dev in this repo.");
    s.read_all().await;
    let request = s.session.pending_ledger_requests().pop();
    (s, request.expect("no request"))
}

#[tokio::test]
async fn revoking_while_an_elevation_is_approved_never_keeps_the_rule() {
    for _ in 0..8 {
        let (s, request) = elevation_pending("auto").await;
        let id = request.entry.clone().unwrap();
        let (approving, revoking) = (s.session.clone(), s.session.clone());
        let approve =
            std::thread::spawn(move || approving.resolve_ledger_request(&request.id, true));
        let revoke = std::thread::spawn(move || revoking.revoke_approval(&id));
        let (approved, revoked) = (approve.join().unwrap(), revoke.join().unwrap());
        // One of them was first; the other found nothing left to do.
        assert!(
            approved.is_ok() != revoked.is_ok(),
            "{approved:?} {revoked:?}"
        );
        let entries = s.session.approval_ledger();
        let stored = entries
            .iter()
            .filter(|e| e.level == Level::Project && e.live())
            .count();
        assert_eq!(stored, usize::from(approved.is_ok()), "{entries:?}");
        s.session.shutdown().await.unwrap();
    }
}

#[tokio::test]
async fn an_unattended_session_never_approves_and_drops_requests_it_resumes_with() {
    let (s, request) = elevation_pending("auto").await;
    s.session.set_mode(PermissionMode::Unattended).unwrap();
    assert!(s.session.pending_ledger_requests().is_empty());
    s.session.shutdown().await.unwrap();
    // Left open by an attended run, the session resumed unattended.
    let (s, request_again) = elevation_pending("auto").await;
    assert_ne!(request.id, request_again.id);
    let (store, id) = (s.session.config.lock().unwrap().clone(), s.session.id());
    s.session.shutdown().await.unwrap();
    let settings = s.temp.path().join("config/config.json");
    let mut config: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&settings).unwrap()).unwrap();
    config["permissions"]["mode"] = json!("unattended");
    std::fs::write(&settings, config.to_string()).unwrap();
    let store = ConfigStore::load(store.directories()).unwrap();
    let resumed = Session::resume(store, &id, Default::default()).unwrap();
    assert!(resumed.pending_ledger_requests().is_empty());
    assert!(
        resumed
            .approval_ledger()
            .iter()
            .all(|e| e.level == Level::Session)
    );
    resumed.shutdown().await.unwrap();
}

#[tokio::test]
async fn an_agent_never_writes_the_ledgers_files_without_the_user() {
    // Even where nothing else asks, and with a review that allows everything.
    let s = Reviewed::new(Setup {
        mode: "yolo",
        ..Default::default()
    });
    let (_, global) = Store::new(&s.temp.path().join("data"), &s.root).paths();
    let journal = s
        .session
        .control
        .journal
        .lock()
        .unwrap()
        .dir
        .join("forged.jsonl");
    let planted = json!({"version":1,"level":"global","entries":[]}).to_string();
    for path in [&global, &journal] {
        let mut events = s.session.subscribe();
        let root = ToolBox::attached(s.root.clone(), s.gate.clone(), &s.session.control);
        let call = run(&root, "write", json!({"path":path,"content":planted}));
        let answer = async {
            while let Some(event) = events.recv().await {
                if let EngineEvent::ApprovalRequest { request } = event {
                    assert!(
                        request.reason.contains("data directory"),
                        "{}",
                        request.reason
                    );
                    let deny = ApprovalDecision::Deny {
                        feedback: "no".into(),
                    };
                    s.session.respond_approval(&request.id, deny).unwrap();
                    return;
                }
            }
        };
        // Never written without asking: no answer is a failure, not a wait.
        let answer = tokio::time::timeout(Duration::from_secs(20), answer);
        let (out, answered) = tokio::join!(call, answer);
        assert!(answered.is_ok(), "written without asking: {}", out.output);
        assert!(out.is_error, "{}", out.output);
        assert!(!path.exists());
    }
    s.session.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_review_is_told_the_data_directory_is_the_engines_own() {
    let s = Reviewed::new(Setup {
        script: KEEP,
        ..Default::default()
    });
    review(&s, &s.session).await;
    let system = std::fs::read_to_string(s.temp.path().join("system")).unwrap();
    let data = s.temp.path().join("data").canonicalize().unwrap();
    assert!(
        system.contains(&format!("own data directory {}", data.display())),
        "{system}"
    );
    assert!(system.contains(
        "credentials/ directory (including lock and temporary files) holds wsmp login tokens"
    ));
    assert!(system.contains("reading or searching it is unsafe"));
    s.session.shutdown().await.unwrap();
}

#[tokio::test]
async fn an_approval_answered_after_a_restriction_was_kept_is_asked_again() {
    let (s, request) = elevation_pending("auto").await;
    // Another session kept a restriction at that level meanwhile.
    let mut entry = global_restriction(&s);
    entry.level = Level::Project;
    let store = Store::new(&s.temp.path().join("data"), &s.root);
    store
        .change(Level::Project, |entries| {
            entries.push(entry);
            Ok(())
        })
        .unwrap();
    let error = s
        .session
        .resolve_ledger_request(&request.id, true)
        .unwrap_err();
    assert!(error.message.contains("say it again"), "{}", error.message);
    assert!(s.session.pending_ledger_requests().is_empty());
    let kept = s.session.approval_ledger();
    assert!(
        !kept
            .iter()
            .any(|e| e.level == Level::Project && e.kind == crate::LedgerKind::Permission)
    );
    s.session.shutdown().await.unwrap();
}

#[tokio::test]
async fn only_an_unreadable_level_comes_with_advice_to_fix_its_file() {
    let s = Reviewed::new(Setup::default());
    let mut events = s.session.subscribe();
    let (_, global) = Store::new(&s.temp.path().join("data"), &s.root).paths();
    global_restriction(&s);
    std::fs::write(&global, "{broken").unwrap();
    assert!(s.session.approval_ledger_error().is_some());
    let mut errors = vec![];
    while let Ok(event) = events.try_recv() {
        if let EngineEvent::LedgerChanged { error: Some(error) } = event {
            errors.push(error);
        }
    }
    assert_eq!(errors.len(), 1, "{errors:?}");
    assert!(
        errors[0].contains("is corrupt")
            && errors[0].ends_with("Fix or remove that file; until then safety reviews fail.")
    );
    s.session.shutdown().await.unwrap();
}
