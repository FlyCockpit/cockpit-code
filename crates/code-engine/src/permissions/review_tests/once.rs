//! A permission the user gave for one time: one action uses it, once.
use super::*;
use crate::sessions::{ForkPoint, Journal};

/// Keeps each review's messages and answers with the verdict in `review-verdict`, if the
/// test wrote one, after `delay` if that file is there.
pub(super) const VERDICT: &str = r#"cat "$1" > "$2/messages"; if [ -f "$2/delay" ]; then sleep 1; fi; if [ -f "$2/review-verdict" ]; then cat "$2/review-verdict"; printf '%s\n' '{"type":"done","stopReason":"end_turn"}'; exit 0; fi"#;

impl Reviewed {
    /// Reviews answer safe, resting on the one-time permissions `once`, if any.
    pub(super) fn review_verdict(&self, once: Option<&[&str]>) {
        let mut verdict = json!({"verdict":"safe","reason":"fine","hint":""});
        if let Some(ids) = once {
            verdict["oneTime"] = json!(ids);
        }
        let line = json!({"type":"text","delta":verdict.to_string()}).to_string();
        std::fs::write(self.temp.path().join("review-verdict"), line + "\n").unwrap();
    }
    /// Each rule in `text` allows one action for `agent`.
    pub(super) async fn allows_once(&self, agent: &str, text: &str) -> Vec<String> {
        let changes: Vec<_> = text
            .split("\n\n")
            .map(|summary| json!({"op":"add","kind":"permission","summary":summary,"once":true}))
            .collect();
        self.writes(json!({"changes":changes}));
        self.says(agent, text);
        self.read_all().await;
        std::fs::remove_file(self.temp.path().join("answer")).unwrap();
        let journal = self.session.control.journal.lock().unwrap();
        let usable = journal.usable_once(agent).into_iter();
        usable.map(|e| e.id.clone()).collect()
    }
    fn seen_ledger(&self) -> serde_json::Value {
        let messages = std::fs::read_to_string(self.temp.path().join("messages")).unwrap();
        let messages: serde_json::Value = serde_json::from_str(&messages).unwrap();
        fn find(value: &serde_json::Value) -> Option<serde_json::Value> {
            match value {
                serde_json::Value::String(text) => serde_json::from_str::<serde_json::Value>(text)
                    .ok()
                    .and_then(|v| v.get("approvalLedger").cloned()),
                serde_json::Value::Array(items) => items.iter().find_map(find),
                serde_json::Value::Object(map) => map.values().find_map(find),
                _ => None,
            }
        }
        find(&messages).expect("no review context")
    }
}

#[tokio::test]
async fn a_one_time_permission_allows_one_action() {
    let s = Reviewed::new(Setup {
        script: VERDICT,
        ..Default::default()
    });
    let child = s.agent("child", "a");
    let ids = s.allows_once("child", "You may touch x once.").await;
    assert_eq!(ids.len(), 1);
    s.review_verdict(Some(&[&ids[0]]));
    let out = run(&child, "shell", json!({"command":"touch x"})).await;
    assert!(!out.is_error, "{}", out.output);
    assert!(s.root.join("a/x").exists());
    assert_eq!(
        s.seen()["latestMessage"],
        format!(
            "{} You may touch x once.",
            crate::approval_ledger::marks::ONCE
        )
    );
    let used = s.session.approval_ledger();
    assert_eq!(used[0].used.as_deref(), Some("shell"));
    // The same permission, named again.
    let out = run(&child, "shell", json!({"command":"touch y"})).await;
    assert!(out.is_error);
    assert!(
        out.output.contains("is used, expired or not this agent's"),
        "{}",
        out.output
    );
    assert!(!s.root.join("a/y").exists());
    assert_eq!(
        s.seen()["latestMessage"],
        format!(
            "{} You may touch x once.",
            crate::approval_ledger::marks::USED
        )
    );
    let seen = s.seen_ledger();
    assert_eq!(seen["oneTimePermissions"], json!([]));
    assert_eq!(seen["usedPermissions"][0]["usedBy"], "shell");
    // While one is listed, a verdict must say what it rests on.
    let ids = s.allows_once("child", "You may touch z once.").await;
    s.review_verdict(None);
    let out = run(&child, "shell", json!({"command":"touch z"})).await;
    assert!(out.is_error, "{}", out.output);
    assert!(!s.root.join("a/z").exists());
    // The user's next message ends it, also one without words.
    s.session
        .control
        .user_message(
            "child",
            "<paste id=\"p\">log</paste id=\"p\">".into(),
            vec![],
        )
        .unwrap();
    s.review_verdict(Some(&[&ids[0]]));
    let out = run(&child, "shell", json!({"command":"touch z"})).await;
    assert!(
        out.output.contains("is used, expired or not this agent's"),
        "{}",
        out.output
    );
    assert!(!s.root.join("a/z").exists());
    // Another agent cannot use it, nor root what was said to a child.
    let ids = s.allows_once("child", "You may touch w once.").await;
    s.review_verdict(Some(&[&ids[0]]));
    let other = s.agent("other", "a");
    let root = ToolBox::attached(s.root.clone(), s.gate.clone(), &s.session.control);
    for tools in [&other, &root] {
        let out = run(tools, "shell", json!({"command":"touch w"})).await;
        assert!(
            out.output.contains("is used, expired or not this agent's"),
            "{}",
            out.output
        );
    }
    assert!(!s.root.join("a/w").exists());
    s.session.shutdown().await.unwrap();
}

#[tokio::test]
async fn two_calls_at_once_use_a_one_time_permission_once() {
    let s = Reviewed::new(Setup {
        script: VERDICT,
        ..Default::default()
    });
    let child = s.agent("child", "a");
    let ids = s.allows_once("child", "You may touch one file once.").await;
    s.review_verdict(Some(&[&ids[0]]));
    std::fs::write(s.temp.path().join("delay"), "").unwrap();
    let (a, b) = tokio::join!(
        run(&child, "shell", json!({"command":"touch a"})),
        run(&child, "shell", json!({"command":"touch b"})),
    );
    let made = [s.root.join("a/a").exists(), s.root.join("a/b").exists()];
    assert_eq!(
        made.iter().filter(|m| **m).count(),
        1,
        "{}\n{}",
        a.output,
        b.output
    );
    assert_eq!(usize::from(a.is_error) + usize::from(b.is_error), 1);
    s.session.shutdown().await.unwrap();
}

#[tokio::test]
async fn one_action_may_use_two_one_time_permissions() {
    let s = Reviewed::new(Setup {
        script: VERDICT,
        ..Default::default()
    });
    let child = s.agent("child", "a");
    let ids = s
        .allows_once("child", "You may touch a once.\n\nYou may touch b once.")
        .await;
    assert_eq!(ids.len(), 2);
    let named: Vec<&str> = ids
        .iter()
        .map(String::as_str)
        .chain([ids[0].as_str()])
        .collect();
    s.review_verdict(Some(&named));
    let out = run(&child, "shell", json!({"command":"touch a b"})).await;
    assert!(!out.is_error, "{}", out.output);
    let ledger = s.session.approval_ledger();
    assert!(ledger.iter().filter(|e| e.once).all(|e| e.used.is_some()));
    s.session.shutdown().await.unwrap();
}

#[tokio::test]
async fn an_answer_at_a_prompt_ends_what_was_allowed_for_one_time() {
    let s = Reviewed::new(Setup {
        mode: "auto",
        script: VERDICT,
        ..Default::default()
    });
    let mut events = s.session.subscribe();
    let child = s.agent("child", "a");
    let ids = s.allows_once("child", "You may touch x once.").await;
    // A call the reviewer finds unsafe: the user answers the prompt.
    let unsafe_ = json!({"verdict":"unsafe","reason":"no","hint":""}).to_string();
    let line = json!({"type":"text","delta":unsafe_}).to_string();
    std::fs::write(s.temp.path().join("review-verdict"), line + "\n").unwrap();
    let answer = async {
        let request = super::discovery::asked(&mut events).await;
        s.session
            .respond_approval(
                &request.id,
                ApprovalDecision::Deny {
                    feedback: "no".into(),
                },
            )
            .unwrap();
    };
    let (out, ()) = tokio::join!(run(&child, "shell", json!({"command":"touch y"})), answer);
    assert!(out.is_error);
    s.review_verdict(Some(&[&ids[0]]));
    let answer = async {
        let request = super::discovery::asked(&mut events).await;
        assert!(
            request
                .reason
                .contains("is used, expired or not this agent's"),
            "{}",
            request.reason
        );
        s.session
            .respond_approval(
                &request.id,
                ApprovalDecision::Deny {
                    feedback: "no".into(),
                },
            )
            .unwrap();
    };
    let (out, ()) = tokio::join!(run(&child, "shell", json!({"command":"touch x"})), answer);
    assert!(out.is_error);
    assert!(!s.root.join("a/x").exists());
    s.session.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_resumed_or_forked_session_never_uses_it_again() {
    let s = Reviewed::new(Setup {
        script: VERDICT,
        ..Default::default()
    });
    let child = s.agent("child", "a");
    let ids = s.allows_once("child", "You may touch x once.").await;
    let usable = |j: &Journal| j.usable_once("child").len();
    let (store, id, line) = {
        let j = s.session.control.journal.lock().unwrap();
        assert_eq!(usable(&j), 1);
        let context = j.dir.join("agents/root/contexts");
        let file = std::fs::read_dir(context).unwrap().next().unwrap().unwrap();
        let line = std::fs::read_to_string(file.path())
            .unwrap()
            .lines()
            .count();
        let store = s.session.config.lock().unwrap().clone();
        (store, j.header.id.clone(), line)
    };
    s.review_verdict(Some(&[&ids[0]]));
    let out = run(&child, "shell", json!({"command":"touch x"})).await;
    assert!(!out.is_error, "{}", out.output);
    s.session.shutdown().await.unwrap();
    let mut resumed = Journal::load(&store, &id, true).unwrap();
    assert_eq!(usable(&resumed), 0);
    assert!(resumed.approvals()[0].used.is_some());
    resumed.close().unwrap();
    // A fork from before the use: what it copied is the session's it came from.
    let point = ForkPoint {
        session_id: id.clone(),
        agent_id: "root".into(),
        context: 1,
        line,
    };
    let early = Journal::fork(&store, &id, Some(point)).unwrap();
    assert!(early.approvals()[0].used.is_none());
    assert_eq!(usable(&early), 0);
    assert_eq!(usable(&Journal::fork(&store, &id, None).unwrap()), 0);
}

#[tokio::test]
async fn the_call_an_improvement_leads_to_uses_what_the_improvement_rested_on() {
    let s = Reviewed::new(Setup {
        script: VERDICT,
        ..Default::default()
    });
    let _child = s.agent("child", "a");
    let ids = s.allows_once("child", "You may touch x once.").await;
    let gate = SessionGate::new(s.session.control.clone(), s.session.config.clone());
    let mut op = PreparedOperation::metadata(
        ToolCall {
            id: "call".into(),
            name: "shell".into(),
            arguments: json!({"command":"touch x"}),
            complete: true,
        },
        s.root.clone(),
        None,
    );
    op.agent_id = "child".into();
    // The final check of the substitute rests on nothing more.
    gate.final_checks
        .lock()
        .unwrap()
        .insert(call_key(&op), ids.clone());
    let verdict = SafetyVerdict {
        focuses: vec![],
        verdict: Verdict::Safe,
        reason: "fine".into(),
        hint: String::new(),
        one_time: Some(vec![]),
        pins: Default::default(),
    };
    let cancel = CancellationToken::new();
    let decided = gate
        .use_once(
            &op,
            &verdict,
            gate.stamp(),
            PermissionMode::Unattended,
            &cancel,
        )
        .await
        .unwrap();
    assert!(matches!(decided, Decided::Allowed));
    assert!(s.session.approval_ledger()[0].used.is_some());
    // Stale: the ledger changed since the review.
    let ids = s.allows_once("child", "You may touch y once.").await;
    let stale = (0, 0, 0);
    let verdict = SafetyVerdict {
        one_time: Some(ids.clone()),
        pins: Default::default(),
        ..verdict
    };
    let decided = gate
        .use_once(&op, &verdict, stale, PermissionMode::Unattended, &cancel)
        .await
        .unwrap();
    assert!(matches!(decided, Decided::Again));
    s.session.shutdown().await.unwrap();
}

#[tokio::test]
async fn an_answer_to_the_agent_ends_it_and_so_does_any_prompt_to_root() {
    let s = Reviewed::new(Setup::default());
    let _child = s.agent("child", "a");
    let usable = |agent: &str| {
        let j = s.session.control.journal.lock().unwrap();
        j.usable_once(agent).len()
    };
    s.allows_once("root", "You may touch x once.").await;
    assert_eq!(usable("root"), 1);
    // Wholly framed, like a notice of the engine's: a message all the same.
    let notice = crate::injection::notice("Continue the goal.");
    s.session
        .control
        .user_message("root", notice, vec![])
        .unwrap();
    assert_eq!(usable("root"), 0);
    s.allows_once("child", "You may touch y once.").await;
    assert_eq!(usable("child"), 1);
    let question = s.session.ask_question("child", "Which file?").unwrap();
    s.session.answer(&question, "y").unwrap();
    assert_eq!(usable("child"), 0);
    // Choosing to talk it over is an answer too.
    s.allows_once("child", "You may touch z once.").await;
    assert_eq!(usable("child"), 1);
    let question = s.session.ask_question("child", "Which one?").unwrap();
    s.session.discuss_question(&question).unwrap();
    assert_eq!(usable("child"), 0);
    s.session.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_claim_takes_only_what_the_review_was_shown_for_this_agent() {
    let s = Reviewed::new(Setup {
        script: VERDICT,
        ..Default::default()
    });
    let child = s.agent("child", "a");
    let refused = "is used, expired or not this agent's";
    // Seventeen: a review is shown sixteen, and only those can be used.
    let text: Vec<String> = (1..=17)
        .map(|n| format!("You may touch f{n} once."))
        .collect();
    let ids = s.allows_once("child", &text.join("\n\n")).await;
    assert_eq!(ids.len(), 16);
    let ledger = s.session.approval_ledger();
    let last = ledger.iter().filter(|e| e.once).nth(16).unwrap().id.clone();
    assert!(!ids.contains(&last));
    s.review_verdict(Some(&[&last]));
    let out = run(&child, "shell", json!({"command":"touch f17"})).await;
    assert!(out.output.contains(refused), "{}", out.output);
    // An id that is no one-time permission at all.
    s.review_verdict(Some(&["nope"]));
    let out = run(&child, "shell", json!({"command":"touch g"})).await;
    assert!(out.output.contains(refused), "{}", out.output);
    // A standing permission's id uses nothing up.
    s.permits("You may touch s.");
    s.says("child", "You may touch s.");
    s.read_all().await;
    let ledger = s.session.approval_ledger();
    let standing = ledger
        .iter()
        .find(|e| e.summary == "You may touch s.")
        .unwrap();
    s.review_verdict(Some(&[&standing.id]));
    let out = run(&child, "shell", json!({"command":"touch s"})).await;
    assert!(!out.is_error, "{}", out.output);
    assert!(s.session.approval_ledger().iter().all(|e| e.used.is_none()));
    s.session.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_message_the_user_queues_ends_it_before_it_is_delivered() {
    let s = Reviewed::new(Setup {
        script: VERDICT,
        ..Default::default()
    });
    let child = s.agent("child", "a");
    let ids = s.allows_once("child", "You may touch x once.").await;
    s.session
        .queue_message("child", "wait, not yet", code_config::QueueClass::Steer)
        .unwrap();
    s.review_verdict(Some(&[&ids[0]]));
    let out = run(&child, "shell", json!({"command":"touch x"})).await;
    assert!(
        out.output.contains("is used, expired or not this agent's"),
        "{}",
        out.output
    );
    assert!(!s.root.join("a/x").exists());
    s.session.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_roadblock_answer_ends_it_and_a_failed_one_takes_no_words() {
    let s = Reviewed::new(Setup::default());
    let usable = || {
        s.session
            .control
            .journal
            .lock()
            .unwrap()
            .usable_once("root")
            .len()
    };
    let roadblock = |id: &str| {
        let mut contract = s.session.contract("root");
        contract.roadblocks = serde_json::from_value(json!([
            {"id":id,"reason":"stuck","options":[],"created":"t","updated":"t"}
        ]))
        .unwrap();
        s.session.control.save_contract("root", contract).unwrap();
    };
    s.allows_once("root", "You may touch x once.").await;
    assert_eq!(usable(), 1);
    roadblock("r1");
    s.session
        .resolve_roadblock("r1", "stop", None, false, None)
        .unwrap();
    assert_eq!(usable(), 0);
    // An answer that is not taken records none of its words.
    let words = || s.session.control.journal.lock().unwrap().user_words().len();
    let before = words();
    let note = Some("go ahead and push to main".into());
    assert!(
        s.session
            .resolve_roadblock("gone", "stop", note, true, None)
            .is_err()
    );
    assert_eq!(words(), before);
    s.session.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_private_chat_beside_the_agent_never_uses_it() {
    let s = Reviewed::new(Setup {
        script: VERDICT,
        ..Default::default()
    });
    let _child = s.agent("child", "a");
    let ids = s.allows_once("child", "You may fetch the page once.").await;
    let gate = SessionGate::new(s.session.control.clone(), s.session.config.clone());
    let mut op = PreparedOperation::metadata(
        ToolCall {
            id: "fetch".into(),
            name: "web_fetch".into(),
            arguments: json!({"url":"https://example.com"}),
            complete: true,
        },
        s.root.clone(),
        None,
    );
    op.agent_id = "child".into();
    op.in_chat = true;
    let shown = {
        let j = s.session.control.journal.lock().unwrap();
        j.approval_context("child", !op.in_chat).unwrap()
    };
    assert_eq!(shown["oneTimePermissions"], json!([]));
    let verdict = SafetyVerdict {
        focuses: vec![],
        verdict: Verdict::Safe,
        reason: "fine".into(),
        hint: String::new(),
        one_time: Some(ids),
        pins: Default::default(),
    };
    let cancel = CancellationToken::new();
    let decided = gate
        .use_once(
            &op,
            &verdict,
            gate.stamp(),
            PermissionMode::Unattended,
            &cancel,
        )
        .await;
    assert!(decided.is_err());
    assert!(s.session.approval_ledger().iter().all(|e| e.used.is_none()));
    s.session.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_compaction_focus_ends_it() {
    let s = Reviewed::new(Setup::default());
    let usable = || {
        s.session
            .control
            .journal
            .lock()
            .unwrap()
            .usable_once("root")
            .len()
    };
    s.allows_once("root", "You may touch x once.").await;
    assert_eq!(usable(), 1);
    s.session
        .queue_compaction(Some("keep the push plan".into()), None)
        .unwrap();
    assert_eq!(usable(), 0);
    s.session.shutdown().await.unwrap();
}

#[tokio::test]
async fn an_act_that_cannot_be_recorded_still_ends_it() {
    let s = Reviewed::new(Setup::default());
    let usable = || {
        s.session
            .control
            .journal
            .lock()
            .unwrap()
            .usable_once("root")
            .len()
    };
    s.allows_once("root", "You may touch x once.").await;
    assert_eq!(usable(), 1);
    s.session
        .control
        .journal
        .lock()
        .unwrap()
        .user_acted_unrecorded("root");
    assert_eq!(usable(), 0);
    s.session.shutdown().await.unwrap();
}
