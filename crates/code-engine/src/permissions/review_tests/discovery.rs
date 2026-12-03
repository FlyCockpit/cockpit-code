//! The safety model of a command provider whose model list is not known yet.
use super::*;

/// Logs each run in `runs`.
const LOG: &str = r#"printf x >> "$1/runs"; "#;
const LIST: &str = r#"echo '{"protocol":"cockpit-code.provider/1","models":{"m":{"capabilities":{"input":["text"],"output":["text"]}}}}'"#;
/// Lists the model once the test made `go`.
fn slow() -> String {
    format!(
        r#"{LOG}i=0; while [ ! -e "$1/go" ]; do i=$((i+1)); [ $i -gt 600 ] && exit 1; sleep 0.05; done; {LIST}"#
    )
}
/// Fails until the test made `go`.
fn broken() -> String {
    format!(r#"{LOG}[ -e "$1/go" ] || exit 3; {LIST}"#)
}
fn setup<'a>(mode: &'a str, discover: &'a str) -> Reviewed {
    Reviewed::new(Setup {
        mode,
        discover: Some(discover),
        ..Default::default()
    })
}
fn go(s: &Reviewed) {
    std::fs::write(s.temp.path().join("go"), "").unwrap();
}
fn runs(s: &Reviewed) -> usize {
    std::fs::read(s.temp.path().join("runs")).map_or(0, |log| log.len())
}
/// Another safety model, without discovery.
fn other(s: &Reviewed) -> String {
    s.main.replace("/m", "/safe")
}
fn unchanged(s: &Reviewed, mode: &str) {
    assert_eq!(s.session.safety_model(), Some(s.safety.clone()));
    assert_eq!(s.session.settings().mode, None);
    let config = s.session.configuration();
    assert_eq!(json!(config.config().permissions.mode), json!(mode));
}
pub(super) async fn asked(
    events: &mut tokio::sync::mpsc::UnboundedReceiver<EngineEvent>,
) -> ApprovalRequest {
    tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            match events.recv().await.expect("the session ended") {
                EngineEvent::ApprovalRequest { request } => return request,
                EngineEvent::AgentEvent { event, .. } => {
                    if let EngineEvent::ApprovalRequest { request } = *event {
                        return request;
                    }
                }
                _ => {}
            }
        }
    })
    .await
    .expect("nothing was asked")
}
/// The phases reviews went through so far.
fn phases(events: &mut tokio::sync::mpsc::UnboundedReceiver<EngineEvent>) -> Vec<String> {
    let mut phases = vec![];
    while let Ok(event) = events.try_recv() {
        let event = match event {
            EngineEvent::AgentEvent { event, .. } => *event,
            event => event,
        };
        if let EngineEvent::SafetyReview { phase, .. } = event {
            phases.push(phase);
        }
    }
    phases
}

#[tokio::test]
async fn a_cold_cache_is_discovered_before_the_first_review() {
    let discover = slow();
    for mode in ["unattended", "auto"] {
        let s = setup(mode, &discover);
        let mut events = s.session.subscribe();
        let tools = s.agent("child", "a");
        let call = run(&tools, "shell", json!({"command":"touch x"}));
        tokio::pin!(call);
        let early = tokio::time::timeout(Duration::from_millis(300), &mut call).await;
        assert!(early.is_err(), "decided before discovery ended");
        assert_eq!(phases(&mut events), ["discovering"]);
        assert!(!s.root.join("a/x").exists());
        go(&s);
        let out = call.await;
        assert!(!out.is_error, "{mode}: {}", out.output);
        assert_eq!(phases(&mut events), ["queued", "started", "finished"]);
        assert_eq!((s.reviews(), runs(&s)), (1, 1));
        unchanged(&s, mode);
        s.session.shutdown().await.unwrap();
    }
}

#[tokio::test]
async fn unattended_refuses_when_the_safety_model_cannot_be_found() {
    let missing = format!(
        r#"{LOG}echo '{{"protocol":"cockpit-code.provider/1","models":{{"other":{{}}}}}}'"#
    );
    for (discover, why) in [
        (broken(), "discovery exited unsuccessfully"),
        (missing, "provider did not advertise the requested model"),
    ] {
        let s = setup("unattended", &discover);
        let tools = s.agent("child", "a");
        for _ in 0..2 {
            let out = run(&tools, "shell", json!({"command":"touch x"})).await;
            assert!(out.is_error);
            assert!(
                out.output.contains("safety model unavailable") && out.output.contains(why),
                "{}",
                out.output
            );
        }
        assert!(!s.root.join("a/x").exists());
        // Neither a failure nor a list without it is asked again per call.
        assert_eq!((s.reviews(), runs(&s)), (0, 1));
        unchanged(&s, "unattended");
        s.session.shutdown().await.unwrap();
    }
}

#[tokio::test]
async fn only_unattended_counts_discovery_against_the_review_deadline() {
    let discover = slow();
    let start = |mode| {
        Reviewed::new(Setup {
            mode,
            timeout_secs: 1,
            discover: Some(&discover),
            ..Default::default()
        })
    };
    let s = start("unattended");
    let out = run(
        &s.agent("child", "a"),
        "shell",
        json!({"command":"touch x"}),
    )
    .await;
    assert!(
        out.output
            .contains("safety review timed out after 1s: still discovering safety model"),
        "{}",
        out.output
    );
    assert!(!s.root.join("a/x").exists());
    unchanged(&s, "unattended");
    s.session.shutdown().await.unwrap();

    let s = start("auto");
    let tools = s.agent("child", "a");
    let call = run(&tools, "shell", json!({"command":"touch x"}));
    tokio::pin!(call);
    let early = tokio::time::timeout(Duration::from_millis(2500), &mut call).await;
    assert!(early.is_err(), "not queued until discovery ended");
    go(&s);
    let out = call.await;
    assert!(!out.is_error, "{}", out.output);
    s.session.shutdown().await.unwrap();

    // Nor does a session that becomes unattended wait on.
    let s = start("auto");
    let tools = s.agent("child", "a");
    let call = run(&tools, "shell", json!({"command":"touch x"}));
    tokio::pin!(call);
    let early = tokio::time::timeout(Duration::from_millis(300), &mut call).await;
    assert!(early.is_err());
    s.session.set_mode(PermissionMode::Unattended).unwrap();
    let out = call.await;
    assert!(out.is_error && !s.root.join("a/x").exists());
    s.session.shutdown().await.unwrap();
}

#[tokio::test]
async fn attended_the_user_may_retry_the_discovery() {
    let discover = broken();
    let s = setup("auto", &discover);
    let mut events = s.session.subscribe();
    let tools = s.agent("child", "a");
    let call = run(&tools, "shell", json!({"command":"touch x"}));
    let answers = async {
        for retry in [false, true] {
            let request = asked(&mut events).await;
            assert!(request.safety_unavailable);
            assert!(
                request.reason.contains("discovery exited unsuccessfully"),
                "{}",
                request.reason
            );
            if retry {
                go(&s);
            }
            s.session
                .respond_approval(&request.id, ApprovalDecision::Retry)
                .unwrap();
        }
    };
    let (out, ()) = tokio::join!(call, answers);
    assert!(!out.is_error, "{}", out.output);
    assert_eq!((s.reviews(), runs(&s)), (1, 3));
    unchanged(&s, "auto");
    s.session.shutdown().await.unwrap();
}

#[tokio::test]
async fn attended_the_user_may_choose_another_safety_model() {
    let discover = broken();
    let s = setup("auto", &discover);
    let mut events = s.session.subscribe();
    let (a, b) = (s.agent("one", "a"), s.agent("two", "b"));
    let choose = async {
        let request = asked(&mut events).await;
        assert!(request.safety_unavailable);
        s.session.set_safety_model(other(&s)).unwrap();
    };
    // Both calls are decided by the one choice.
    let (left, right, ()) = tokio::join!(
        run(&a, "shell", json!({"command":"touch x"})),
        run(&b, "shell", json!({"command":"touch y"})),
        choose,
    );
    assert!(!left.is_error, "{}", left.output);
    assert!(!right.is_error, "{}", right.output);
    assert_eq!(s.reviews(), 2);
    while let Ok(event) = events.try_recv() {
        assert!(!matches!(event, EngineEvent::ApprovalRequest { .. }));
    }
    s.session.shutdown().await.unwrap();
}

#[tokio::test]
async fn attended_the_user_may_switch_to_manual_approvals() {
    let discover = broken();
    let s = setup("auto", &discover);
    let mut events = s.session.subscribe();
    let tools = s.agent("child", "a");
    let call = run(&tools, "shell", json!({"command":"touch x"}));
    let answers = async {
        assert!(asked(&mut events).await.safety_unavailable);
        s.session.set_mode(PermissionMode::Manual).unwrap();
        let request = asked(&mut events).await;
        assert_eq!(request.reason, "manual permission mode");
        assert!(!request.safety_unavailable);
        s.session
            .respond_approval(
                &request.id,
                ApprovalDecision::Deny {
                    feedback: "not now".into(),
                },
            )
            .unwrap();
    };
    let (out, ()) = tokio::join!(call, answers);
    assert!(out.output.contains("not now"), "{}", out.output);
    assert!(!s.root.join("a/x").exists());
    assert_eq!(s.reviews(), 0);
    s.session.shutdown().await.unwrap();
}

/// Nor does a model chosen along with manual mode decide in the user's place.
#[tokio::test]
async fn a_model_chosen_with_manual_mode_does_not_decide() {
    let discover = slow();
    let s = setup("auto", &discover);
    let mut events = s.session.subscribe();
    s.agent("child", "a");
    let call = ToolCall {
        id: "c".into(),
        name: "shell".into(),
        arguments: json!({"command":"touch x"}),
        complete: true,
    };
    let op = PreparedOperation::metadata(call, s.root.clone(), None);
    // Straight to the authorization, with no review before it.
    let cancel = CancellationToken::new();
    let authorize = s.gate.authorize(&op, &cancel);
    tokio::pin!(authorize);
    let early = tokio::time::timeout(Duration::from_millis(300), &mut authorize).await;
    assert!(early.is_err());
    s.session.set_safety_model(other(&s)).unwrap();
    s.session.set_mode(PermissionMode::Manual).unwrap();
    let answer = async {
        let request = asked(&mut events).await;
        assert_eq!(request.reason, "manual permission mode");
        s.session
            .respond_approval(
                &request.id,
                ApprovalDecision::Deny {
                    feedback: "no".into(),
                },
            )
            .unwrap();
    };
    let (decided, ()) = tokio::join!(authorize, answer);
    decided.unwrap_err();
    assert_eq!(s.reviews(), 0);
    s.session.shutdown().await.unwrap();
}

/// A review under way when the user switches to manual does not decide either.
#[tokio::test]
async fn a_review_does_not_decide_once_the_user_approves_calls() {
    let s = Reviewed::new(Setup {
        mode: "auto",
        script: r#"i=0; while [ ! -e "$2/go" ]; do i=$((i+1)); [ $i -gt 600 ] && exit 1; sleep 0.05; done"#,
        ..Default::default()
    });
    let mut events = s.session.subscribe();
    let call = ToolCall {
        id: "c".into(),
        name: "shell".into(),
        arguments: json!({"command":"touch x"}),
        complete: true,
    };
    let op = PreparedOperation::metadata(call, s.root.clone(), None);
    let cancel = CancellationToken::new();
    let authorize = s.gate.authorize(&op, &cancel);
    let answer = async {
        while s.reviews() == 0 {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        s.session.set_mode(PermissionMode::Manual).unwrap();
        go(&s);
        let request = asked(&mut events).await;
        assert_eq!(request.reason, "manual permission mode");
        s.session
            .respond_approval(&request.id, ApprovalDecision::Once)
            .unwrap();
    };
    let (decided, ()) = tokio::join!(authorize, answer);
    decided.unwrap();
    assert_eq!(s.reviews(), 1);
    s.session.shutdown().await.unwrap();
}

/// A choice made while a call waits for the discovery is not kept waiting.
#[tokio::test]
async fn a_choice_ends_the_wait_for_the_discovery() {
    let discover = slow();
    let s = setup("auto", &discover);
    let tools = s.agent("child", "a");
    let call = run(&tools, "shell", json!({"command":"touch x"}));
    tokio::pin!(call);
    let early = tokio::time::timeout(Duration::from_millis(300), &mut call).await;
    assert!(early.is_err());
    s.session.set_safety_model(other(&s)).unwrap();
    let out = call.await;
    assert!(!out.is_error, "{}", out.output);
    assert_eq!(s.reviews(), 1);
    s.session.set_safety_model(s.safety.clone()).unwrap_err();
    s.session.shutdown().await.unwrap();

    let s = setup("auto", &discover);
    let mut waiting = s.session.subscribe();
    let tools = s.agent("child", "a");
    let call = run(&tools, "shell", json!({"command":"touch x"}));
    tokio::pin!(call);
    let early = tokio::time::timeout(Duration::from_millis(300), &mut call).await;
    assert!(early.is_err());
    s.session.set_mode(PermissionMode::Manual).unwrap();
    let answer = async {
        let request = asked(&mut waiting).await;
        assert_eq!(request.reason, "manual permission mode");
        s.session
            .respond_approval(&request.id, ApprovalDecision::Once)
            .unwrap();
    };
    let (out, ()) = tokio::join!(call, answer);
    assert!(!out.is_error, "{}", out.output);
    assert_eq!(s.reviews(), 0);
    s.session.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_cache_invalidated_mid_session_is_discovered_again() {
    let discover = broken();
    let s = setup("auto", &discover);
    go(&s);
    let tools = s.agent("child", "a");
    for file in ["x", "y"] {
        let out = run(&tools, "shell", json!({"command":format!("touch {file}")})).await;
        assert!(!out.is_error, "{}", out.output);
        std::fs::remove_dir_all(s.temp.path().join("cache/discover")).unwrap();
        s.session.reload_configuration().unwrap();
    }
    assert_eq!((s.reviews(), runs(&s)), (2, 2));
    unchanged(&s, "auto");
    s.session.shutdown().await.unwrap();
}

/// A list that is not out of date but lacks the model is asked for it once.
#[tokio::test]
async fn a_fresh_list_without_the_model_is_discovered_once_more() {
    let discover = format!(
        r#"{LOG}if [ -e "$1/go" ]; then {LIST}; else echo '{{"protocol":"cockpit-code.provider/1","models":{{"other":{{}}}}}}'; fi"#
    );
    let s = setup("unattended", &discover);
    let tools = s.agent("child", "a");
    let out = run(&tools, "shell", json!({"command":"touch x"})).await;
    assert!(out.is_error && runs(&s) == 1, "{}", out.output);
    let store = ConfigStore::load(s.session.configuration().directories()).unwrap();
    s.session.shutdown().await.unwrap();
    go(&s);
    let session = Session::create(store, s.root.clone(), Default::default()).unwrap();
    session.await_model(&s.safety).await.unwrap();
    assert!(session.configuration().model(&s.safety).is_some());
    assert_eq!(runs(&s), 2);
    session.shutdown().await.unwrap();
}
