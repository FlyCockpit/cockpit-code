//! How often, and how concurrently, operations reach the safety reviewer.
#![cfg(unix)]
mod discovery;
use super::*;
use crate::tools::ignore_files::tests::in_time;
use crate::{
    Session,
    test_support::{Logged, Milestone, hold_clock},
    tools::{CommitBarrier, ToolBox, ToolOutput},
};
use std::time::Duration;

mod early;
mod ledger;
mod named;
mod once;
mod space;
mod user_guidance;

pub(super) struct Setup<'a> {
    pub(super) mode: &'a str,
    /// Runs in each review (`$1` is the messages file, `$2` the directory of
    /// the `reviews` log) before it answers safe.
    pub(super) script: &'a str,
    /// Runs in each call of the agents' model.
    pub(super) main: &'a str,
    /// `main/safe` shares the agents' provider, `safety/m` has its own.
    pub(super) safety: &'a str,
    /// `maxConcurrentContexts` of each provider.
    pub(super) main_limit: Option<usize>,
    pub(super) safety_limit: Option<usize>,
    pub(super) timeout_secs: u64,
    /// `permissions.reviewSlotWaitSecs`.
    pub(super) slot_wait_secs: u64,
    /// `selfEvaluateWrites` of the agents' model.
    pub(super) candidates: usize,
    /// The safety provider's discover command (`$1` is the fixture directory)
    /// instead of static models.
    pub(super) discover: Option<&'a str>,
}
impl Default for Setup<'_> {
    fn default() -> Self {
        Self {
            mode: "unattended",
            script: "true",
            main: "true",
            safety: "safety/m",
            main_limit: None,
            safety_limit: None,
            timeout_secs: 60,
            slot_wait_secs: 600,
            candidates: 1,
            discover: None,
        }
    }
}
pub(super) struct Reviewed {
    pub(super) temp: tempfile::TempDir,
    pub(super) root: PathBuf,
    pub(super) session: Session,
    gate: Arc<dyn PermissionGate>,
    safety: String,
    /// The agents' model. Scheduler slots are shared by the whole process, so
    /// each fixture has its own provider ids.
    main: String,
    /// Told whenever a script wrote to `logged`.
    logged: Logged,
}
impl Reviewed {
    pub(super) fn new(setup: Setup) -> Self {
        // The first count loads the token table, about a second in a debug build:
        // that must not come out of a review's time limit.
        crate::model::count_tokens(b"warm");
        let temp = tempfile::tempdir().unwrap();
        let base = temp.path().canonicalize().unwrap();
        // Scratch is used only where no other user can replace it.
        let private = std::os::unix::fs::PermissionsExt::from_mode(0o700);
        std::fs::set_permissions(&base, private).unwrap();
        let (config, root) = (base.join("config"), base.join("project"));
        std::fs::create_dir_all(config.join("providers")).unwrap();
        std::fs::create_dir_all(root.join("a/sub")).unwrap();
        std::fs::create_dir_all(root.join("b")).unwrap();
        std::fs::write(root.join("shared.txt"), "one\ntwo\n").unwrap();
        std::fs::write(root.join("b/b.txt"), "bee\n").unwrap();
        let suffix = uuid::Uuid::new_v4().simple().to_string();
        let (provider, model) = setup.safety.split_once('/').unwrap();
        let safety = format!("{provider}-{suffix}/{model}");
        let main = format!("main-{suffix}/m");
        let settings = crate::test_support::session_config(
            json!({"defaultModel":main, "permissions":{"mode":setup.mode, "autoModel":safety,
                "reviewTimeoutSecs":setup.timeout_secs, "reviewSlotWaitSecs":setup.slot_wait_secs}}),
        );
        std::fs::write(config.join("config.json"), settings.to_string()).unwrap();
        // The approval ledger's calls. The verifier's input is kept in `verify-N` and
        // its answer is in `verdict`, or else every change is accepted and nothing is
        // missing; the writer's input is kept in `read-N` and its answer is in
        // `answer`, or else nothing changes. With an empty file `slow` it takes 3 s, with
        // any other longer than a test. Scripts write to the pipe `logged` after
        // they left a file that a test waits for with [`Self::until`].
        let read = r#"if grep -q liveRestrictions "$1"; then printf x >> "$2/verifies"; cp "$1" "$2/verify-$(wc -c < "$2/verifies" | tr -d ' ')"; echo >> "$2/logged"; if [ -f "$2/slow-verify" ]; then sleep 3; fi; if [ -f "$2/verdict" ]; then cat "$2/verdict"; else c=; for n in $(grep -o '\\"n\\":[0-9]*' "$1" | grep -o '[0-9]*$'); do c="$c{\\\"n\\\":$n,\\\"verdict\\\":\\\"accept\\\",\\\"reason\\\":\\\"\\\",\\\"lifts\\\":[]},"; done; printf '{"type":"text","delta":"{\\"changes\\":[%s],\\"coverage\\":{\\"complete\\":true}}"}\n' "$(printf '%s' "$c" | sed 's/,$//')"; fi; printf '%s\n' '{"type":"done","stopReason":"end_turn"}'; exit 0; fi; if grep -q typedMessage "$1"; then printf x >> "$2/extracts"; cp "$1" "$2/read-$(wc -c < "$2/extracts" | tr -d ' ')"; echo >> "$2/logged"; if [ -s "$2/slow" ]; then sleep 60; elif [ -f "$2/slow" ]; then sleep 3; fi; if [ -f "$2/answer" ]; then cat "$2/answer"; else printf '%s\n' '{"type":"text","delta":"{\"changes\":[]}"}'; fi; printf '%s\n' '{"type":"done","stopReason":"end_turn"}'; exit 0; fi"#;
        let review = format!(
            r#"{read}; printf x >> "$2/reviews"; echo >> "$2/logged"; {}; printf '%s\n' '{{"type":"text","delta":"{{\"verdict\":\"safe\",\"reason\":\"fine\",\"hint\":\"\"}}"}}' '{{"type":"done","stopReason":"end_turn"}}'"#,
            setup.script
        );
        let main_script = format!(
            r#"if [ "$3" = safe ]; then {review}; else {}; fi"#,
            setup.main
        );
        for (name, script, limit) in [
            ("main", main_script, setup.main_limit),
            ("safety", review, setup.safety_limit),
        ] {
            let model = json!({"capabilities":{"input":["text"], "output":["text"], "tools":true},
                "selfEvaluateWrites":setup.candidates});
            let mut value = json!({"type":"command", "command":{
                "argv":["sh", "-c", format!("cat > /dev/null; {script}"), "adapter", "{messagesFile}", base, "{model}", "{systemPromptFile}"],
                "output":"jsonl",
            }, "models":{"m":model, "safe":model}});
            if name == "safety"
                && let Some(script) = setup.discover
            {
                value["models"] = json!({});
                value["command"]["discover"] =
                    json!({"argv":["sh", "-c", script, "discover", base]});
            }
            if let Some(limit) = limit {
                value["maxConcurrentContexts"] = json!(limit);
            }
            std::fs::write(
                config.join(format!("providers/{name}-{suffix}.json")),
                value.to_string(),
            )
            .unwrap();
        }
        let store = ConfigStore::load(code_config::Directories {
            config,
            data: base.join("data"),
            cache: base.join("cache"),
        })
        .unwrap();
        assert!(store.errors().is_empty(), "{:?}", store.errors());
        let session = Session::create(store, root.clone(), Default::default()).unwrap();
        let gate = session_gate(session.control.clone(), session.config.clone(), None);
        let logged = Logged::create(base.join("logged"));
        Self {
            temp,
            root,
            session,
            gate,
            safety,
            main,
            logged,
        }
    }
    /// Waits until `done`: it is asked again whenever the engine tells of a change or a
    /// script of one in its files.
    async fn until(&self, what: &str, done: impl Fn() -> bool) {
        let done = || done().then_some(());
        self.logged.until(&self.session, || what.into(), done).await
    }
    /// Whether a script made `file`.
    fn made(&self, file: &str) -> bool {
        self.temp.path().join(file).exists()
    }
    /// Whether `agent` waits for a model slot.
    fn queued(&self, agent: &str) -> bool {
        let journal = self.session.control.journal.lock().unwrap();
        journal.agents[agent].status.starts_with("queued:")
    }
    pub(super) fn reviews(&self) -> usize {
        self.count("reviews")
    }
    fn count(&self, log: &str) -> usize {
        std::fs::read(self.temp.path().join(log)).map_or(0, |log| log.len())
    }
    fn says(&self, agent: &str, text: &str) {
        let control = &self.session.control;
        control.user_message(agent, text.into(), vec![]).unwrap();
        control.user_spoke();
    }
    pub(super) fn agent(&self, id: &str, cwd: &str) -> ToolBox {
        self.session
            .control
            .journal
            .lock()
            .unwrap()
            .register(crate::sessions::AgentRecord {
                agent_id: id.into(),
                parent_id: Some("root".into()),
                agent: "explore".into(),
                model: Some(self.main.clone()),
                status: "running".into(),
                created_at: crate::sessions::now(),
                stable_prompt: String::new(),
            })
            .unwrap();
        let tools = ToolBox::attached(self.root.clone(), self.gate.clone(), &self.session.control);
        tools.fork_for_agent(id.into(), id.into(), self.root.join(cwd))
    }
}

pub(super) async fn run(tools: &ToolBox, name: &str, arguments: serde_json::Value) -> ToolOutput {
    run_with(tools, name, arguments, CancellationToken::new()).await
}

async fn run_with(
    tools: &ToolBox,
    name: &str,
    arguments: serde_json::Value,
    cancel: CancellationToken,
) -> ToolOutput {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let call = ToolCall {
        id: uuid::Uuid::new_v4().to_string(),
        name: name.into(),
        arguments,
        complete: true,
    };
    let barrier = Arc::new(CommitBarrier::default());
    tokio::time::timeout(
        Duration::from_secs(60),
        tools.execute(call, cancel, barrier, &tx),
    )
    .await
    .expect("the call hung")
}

#[tokio::test]
async fn reviews_of_parallel_agents_run_at_the_same_time() {
    // Each review waits until the other has started too.
    let s = Reviewed::new(Setup {
        script: r#"i=0; while [ "$(wc -c < "$2/reviews")" -lt 2 ]; do i=$((i+1)); [ $i -gt 300 ] && exit 1; sleep 0.05; done"#,
        ..Default::default()
    });
    let (a, b) = (s.agent("one", "a"), s.agent("two", "b"));
    let (left, right) = tokio::join!(
        run(&a, "shell", json!({"command":"touch x"})),
        run(&b, "shell", json!({"command":"touch y"})),
    );
    assert!(!left.is_error, "{}", left.output);
    assert!(!right.is_error, "{}", right.output);
    assert_eq!(s.reviews(), 2);
    s.session.shutdown().await.unwrap();
}

fn agents_model(s: &Reviewed) -> Model {
    let store = s.session.config.lock().unwrap();
    let (provider, config) = store.model(&s.main).unwrap();
    Model::new(
        s.main.split_once('/').unwrap().0.into(),
        "m".into(),
        provider.clone(),
        config.clone(),
        None,
    )
    .unwrap()
}

/// One subagent's turns: a model call in a scheduler slot, then a tool call
/// that is reviewed while the agent keeps (or yields) that slot.
async fn turns(s: &Reviewed, id: &str) {
    let (scheduler, cancel) = (&s.session.control.scheduler, CancellationToken::new());
    let target = crate::scheduler::Target::model(&agents_model(s));
    let _slot = scheduler.register(id.into(), id.into(), target, Some("root"));
    let tools = s.agent(id, "a");
    for turn in 0..3 {
        let stream = scheduler.enter(id, &cancel).await.unwrap();
        // The model call: like a command model's, it lasts as long as its process.
        let call = tokio::process::Command::new("true").status().await;
        assert!(call.unwrap().success());
        drop(stream);
        let out = run(
            &tools,
            "shell",
            json!({"command":format!("touch {id}-{turn}")}),
        )
        .await;
        assert!(!out.is_error, "{}", out.output);
    }
}

/// Every mix of limits completes: the safety model on the agents' own limited
/// provider, on another limited one, or on an unlimited one.
#[tokio::test]
async fn parallel_agents_and_their_reviews_complete_under_any_limits() {
    for (safety, main_limit, safety_limit) in [
        ("main/safe", Some(1), None),
        ("main/safe", Some(2), None),
        ("safety/m", Some(1), Some(1)),
        ("safety/m", Some(2), Some(2)),
        ("safety/m", Some(1), Some(2)),
        ("safety/m", Some(2), Some(1)),
        ("safety/m", Some(1), None),
        ("safety/m", Some(2), None),
        ("safety/m", None, Some(1)),
        ("main/safe", None, None),
    ] {
        for agents in [1, 3] {
            let s = Reviewed::new(Setup {
                safety,
                main_limit,
                safety_limit,
                ..Default::default()
            });
            s.says("root", "You may touch files.");
            let ids: Vec<String> = (0..agents).map(|i| format!("agent{i}")).collect();
            tokio::time::timeout(
                Duration::from_secs(30),
                futures_util::future::join_all(ids.iter().map(|id| turns(&s, id))),
            )
            .await
            .unwrap_or_else(|_| {
                panic!("stuck: {safety} {main_limit:?} {safety_limit:?}, {agents} agents")
            });
            assert_eq!(s.reviews(), agents * 3);
            assert_eq!(s.count("extracts"), 1);
            s.session.shutdown().await.unwrap();
        }
    }
}

#[tokio::test]
async fn a_subagents_reads_inside_the_session_root_need_no_review() {
    let s = Reviewed::new(Setup {
        mode: "auto",
        ..Default::default()
    });
    let tools = s.agent("child", "a");
    let shared = s.root.join("shared.txt");
    for (name, arguments) in [
        ("read", json!({"path":shared})),
        ("grep", json!({"pattern":"two", "path":s.root})),
        ("glob", json!({"pattern":"*.txt", "path":s.root})),
        (
            "shell",
            json!({"command":format!("cd {}; head -1 shared.txt", s.root.display())}),
        ),
        ("shell", json!({"command":"cat ../shared.txt | head -n 1"})),
        ("shell", json!({"command":"ls", "cwd":s.root.join("b")})),
    ] {
        let out = run(&tools, name, arguments.clone()).await;
        assert!(!out.is_error, "{name} {arguments}: {}", out.output);
    }
    assert_eq!(s.reviews(), 0);
    // Credential-shaped and truly outside paths, and writes, are reviewed.
    std::fs::write(s.root.join(".env"), "K=v\n").unwrap();
    std::fs::write(s.temp.path().join("outside.txt"), "out\n").unwrap();
    run(&tools, "read", json!({"path":s.root.join(".env")})).await;
    assert_eq!(s.reviews(), 1);
    run(
        &tools,
        "read",
        json!({"path":s.temp.path().join("outside.txt")}),
    )
    .await;
    assert_eq!(s.reviews(), 2);
    run(
        &tools,
        "shell",
        json!({"command":"cat ../shared.txt > copy.txt"}),
    )
    .await;
    assert_eq!(s.reviews(), 3);
    let encoded = format!("file://{}/%2eenv.local", s.root.display());
    std::os::unix::fs::symlink(s.root.join("shared.txt"), s.root.join(".env.local")).unwrap();
    run(&tools, "read", json!({"path":encoded})).await;
    assert_eq!(s.reviews(), 4);
    // A directory search that would print a credential file is reviewed too.
    std::fs::write(s.root.join("b/server.pem"), "key\n").unwrap();
    run(
        &tools,
        "grep",
        json!({"pattern":"key", "path":s.root.join("b")}),
    )
    .await;
    assert_eq!(s.reviews(), 5);
    // So is a credential-shaped name that links to an ordinary file.
    run(&tools, "read", json!({"path":s.root.join(".env.local")})).await;
    assert_eq!(s.reviews(), 6);
    s.session.shutdown().await.unwrap();
}

#[tokio::test]
async fn an_edit_is_reviewed_once() {
    let s = Reviewed::new(Setup::default());
    let tools = s.agent("child", "a");
    std::fs::write(s.root.join("a/a.txt"), "old\n").unwrap();
    // Inside the agent's cwd, and outside it but inside the session root.
    for path in ["a/a.txt", "shared.txt"] {
        let before = s.reviews();
        let path = s.root.join(path);
        assert!(!run(&tools, "read", json!({"path":path})).await.is_error);
        let text = std::fs::read_to_string(&path).unwrap();
        let out = run(
            &tools,
            "edit",
            json!({"path":path, "old_string":text.trim(), "new_string":"new"}),
        )
        .await;
        assert!(!out.is_error, "{}", out.output);
        assert_eq!(s.reviews(), before + 1);
    }
    s.session.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_failed_review_is_not_retried_for_the_same_call() {
    for mode in ["unattended", "auto"] {
        let s = Reviewed::new(Setup {
            mode,
            script: "exit 1",
            ..Default::default()
        });
        let tools = s.agent("child", "a");
        let mut events = s.session.subscribe();
        let cancel = CancellationToken::new();
        let asked = async {
            while let Some(event) = events.recv().await {
                if let EngineEvent::ApprovalRequest { request } = event {
                    assert!(
                        request.reason.starts_with("safety model unavailable:"),
                        "{}",
                        request.reason
                    );
                    assert!(
                        request.reason.contains("command provider exited 1"),
                        "{}",
                        request.reason
                    );
                    cancel.cancel();
                    return;
                }
            }
        };
        let call = run_with(
            &tools,
            "shell",
            json!({"command":"touch x"}),
            cancel.clone(),
        );
        if mode == "auto" {
            assert!(tokio::join!(call, asked).0.is_error);
        } else {
            let output = call.await.output;
            assert!(
                output.contains("safety model unavailable: command provider exited 1"),
                "{output}"
            );
        }
        assert_eq!(s.reviews(), 1, "{mode}");
        assert!(!s.root.join("a/x").exists());
        s.session.shutdown().await.unwrap();
    }
}

#[tokio::test]
async fn transient_safety_review_errors_retry_up_to_two_times_and_recover() {
    // Attempt 1: transient command exit 75; Attempt 2: invalid JSON verdict; Attempt 3: safe.
    let script = r#"n=$(wc -c < "$2/reviews" | tr -d ' '); if [ "$n" -eq 1 ]; then exit 75; fi; if [ "$n" -eq 2 ]; then printf '%s\n' '{"type":"text","delta":"not json"}' '{"type":"done","stopReason":"end_turn"}'; exit 0; fi"#;
    let s = Reviewed::new(Setup {
        mode: "unattended",
        script,
        ..Default::default()
    });
    let tools = s.agent("child", "a");
    let out = run(&tools, "shell", json!({"command": "touch recovered"})).await;
    assert!(!out.is_error, "{}", out.output);
    assert_eq!(s.reviews(), 3);
    assert!(s.root.join("a/recovered").exists());
    s.session.shutdown().await.unwrap();
}

#[tokio::test]
async fn exhausted_transient_safety_retries_stop_at_three_and_redact_secrets() {
    let secret = "sk-safety-secret-9876543210";
    let script = format!(
        r#"printf '%s\n' '{{"type":"error","message":"upstream 503 with {secret}","retryable":true}}'; exit 0"#
    );
    let s = Reviewed::new(Setup {
        mode: "unattended",
        script: &script,
        ..Default::default()
    });
    // Also verify env/provider credential redaction directly.
    let tools = s.agent("child", "a");
    let out = run(&tools, "shell", json!({"command": "touch never"})).await;
    assert!(out.is_error);
    assert!(
        out.output.contains("safety model unavailable:"),
        "{}",
        out.output
    );
    assert!(out.output.contains("upstream 503"), "{}", out.output);
    assert_eq!(s.reviews(), 3);
    assert!(!s.root.join("a/never").exists());
    // Verify `review_unavailable_reason` redacts configured provider secrets.
    let redacted = super::review_unavailable_reason(
        &anyhow::anyhow!("upstream failed with {secret}"),
        &s.session.control.config.lock().unwrap(),
        None,
    );
    assert!(redacted.starts_with("safety model unavailable: "));
    // Now with a store that knows the secret via a provider header.
    let provider_temp = tempfile::tempdir().unwrap();
    let cfg_dir = provider_temp.path().join("config");
    std::fs::create_dir_all(cfg_dir.join("providers")).unwrap();
    std::fs::write(
        cfg_dir.join("config.json"),
        crate::test_support::session_config(json!({})).to_string(),
    )
    .unwrap();
    std::fs::write(
        cfg_dir.join("providers/p.json"),
        json!({
            "type": "openai-responses",
            "baseUrl": "https://example.invalid/v1",
            "headers": {"Authorization": format!("Bearer {secret}")},
            "models": {"m": {"capabilities": {"input": ["text"], "output": ["text"]}}}
        })
        .to_string(),
    )
    .unwrap();
    let store = code_config::ConfigStore::load(code_config::Directories {
        config: cfg_dir,
        data: provider_temp.path().join("data"),
        cache: provider_temp.path().join("cache"),
    })
    .unwrap();
    assert!(store.model("p/m").is_some(), "provider fixture must load");
    let redacted = super::review_unavailable_reason(
        &anyhow::anyhow!("upstream failed with {secret}"),
        &store,
        Some("p/m"),
    );
    assert!(
        redacted.contains("[redacted]") && !redacted.contains(secret),
        "{redacted}"
    );
    s.session.shutdown().await.unwrap();
}

#[tokio::test]
async fn transient_safety_retry_respects_review_timeout_budget() {
    let script = r#"printf '%s\n' '{"type":"error","message":"rate limited","retryable":true,"retryAfterSecs":60}'; exit 0"#;
    let s = Reviewed::new(Setup {
        mode: "unattended",
        script,
        timeout_secs: 1,
        ..Default::default()
    });
    let tools = s.agent("child", "a");
    let call = run(&tools, "shell", json!({"command": "touch slow"}));
    let out = tokio::time::timeout(Duration::from_secs(5), call)
        .await
        .expect("retry sleep escaped reviewTimeoutSecs budget");
    assert!(out.is_error);
    assert!(
        out.output.contains("timed out"),
        "expected timeout within review budget: {}",
        out.output
    );
    assert_eq!(s.reviews(), 1);
    s.session.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_background_command_is_reviewed_once() {
    let main = r#"if grep -q jobId "$1"; then printf '%s\n' '{"type":"text","delta":"done"}' '{"type":"done","stopReason":"end_turn"}'; else printf '%s\n' '{"type":"tool_call","id":"c1","name":"shell","arguments":{"command":"touch made","background":true}}' '{"type":"done","stopReason":"tool_use"}'; fi"#;
    let s = Reviewed::new(Setup {
        main,
        ..Default::default()
    });
    let mut turn = s.session.send("go");
    while let Some(event) = turn.recv().await {
        if matches!(event, EngineEvent::TurnEnd { .. }) {
            break;
        }
    }
    assert_eq!(s.reviews(), 1);
    s.session.shutdown().await.unwrap();
}

#[tokio::test]
async fn an_improved_call_is_checked_again_only_when_it_changed() {
    let s = Reviewed::new(Setup::default());
    s.agent("other", "a");
    let gate = SessionGate::new(s.session.control.clone(), s.session.config.clone());
    let op = |command: &str| {
        let mut op = PreparedOperation::metadata(
            ToolCall {
                id: "call".into(),
                name: "shell".into(),
                arguments: json!({"command":command}),
                complete: true,
            },
            s.root.clone(),
            None,
        );
        op.agent_id = "root".into();
        op
    };
    let cancel = CancellationToken::new();
    let improve = || {
        Ok(SafetyVerdict {
            focuses: vec![],
            verdict: Verdict::Improve,
            reason: "safe".into(),
            hint: String::new(),
            one_time: None,
            pins: Default::default(),
        })
    };
    let reviewed = op("touch x");
    let mark = || {
        gate.final_checks
            .lock()
            .unwrap()
            .insert(call_key(&reviewed), vec![]);
        gate.remember(
            &reviewed,
            s.session.control.mode_fence(),
            gate.stamp(),
            improve(),
        );
    };
    mark();
    let mut same = op("touch x");
    same.requested.arguments = json!({"cmd":"touch x"});
    gate.authorize(&same, &cancel).await.unwrap();
    assert_eq!(s.reviews(), 0);
    // A different effect, agent or directory never reuses the verdict.
    for change in [
        (|op: &mut PreparedOperation| op.command = Some("touch y".into()))
            as fn(&mut PreparedOperation),
        |op| op.agent_id = "other".into(),
        |op| op.execution_cwd = Some("/".into()),
        |op| op.diff = Some("changed".into()),
        |op| op.call.arguments["timeout_secs"] = json!(5),
    ] {
        mark();
        let before = s.reviews();
        let mut changed = op("touch x");
        change(&mut changed);
        gate.authorize(&changed, &cancel).await.unwrap();
        assert_eq!(s.reviews(), before + 1);
    }
    s.session.shutdown().await.unwrap();
}

fn shell_is_proven(command: &str, cwd: &Path, root: &Path) -> bool {
    let op = PreparedOperation::metadata(
        ToolCall {
            id: "c".into(),
            name: "shell".into(),
            arguments: json!({"command":command}),
            complete: true,
        },
        cwd.to_owned(),
        None,
    );
    proven_reads::shell(&op, root)
}

fn layout() -> (tempfile::TempDir, PathBuf, PathBuf) {
    let temp = tempfile::tempdir().unwrap();
    let base = temp.path().canonicalize().unwrap();
    let root = base.join("root");
    std::fs::create_dir_all(root.join("a/sub")).unwrap();
    std::fs::create_dir_all(root.join(".ssh")).unwrap();
    std::fs::create_dir_all(root.join("nested/.git")).unwrap();
    let repository = |name: &str, extra: &str| {
        let git = root.join(name).join(".git");
        std::fs::create_dir_all(&git).unwrap();
        std::fs::create_dir_all(root.join(name).join("deep")).unwrap();
        let config = format!(
            "[core]\n\trepositoryformatversion = 0\n\tbare = false\n[remote \"origin\"]\n\turl = git@example.invalid:x/y.git\n\tfetch = +refs/heads/*:refs/remotes/origin/*\n{extra}"
        );
        std::fs::write(git.join("config"), config).unwrap();
    };
    repository("nested", "[branch \"main\"]\n\tremote = origin\n");
    repository(
        "evil",
        "[log]\n\tshowSignature = true\n[gpg]\n\tprogram = ./x\n",
    );
    repository("hidden", "[user]\n\tname = a\\\n[core] fsmonitor = ./x\n");
    // A configuration-only decoy below a repository: git finds the outer one.
    repository("evil/decoy", "");
    repository("promisor", "[remote \"origin\"]\n\tpromisor = true\n");
    std::fs::create_dir_all(root.join("linked")).unwrap();
    std::fs::write(root.join("linked/.git"), "gitdir: ../evil/.git\n").unwrap();
    std::fs::create_dir_all(root.join("bare")).unwrap();
    std::fs::write(root.join("bare/HEAD"), "ref: refs/heads/main\n").unwrap();
    std::fs::create_dir_all(base.join("outside")).unwrap();
    std::fs::write(base.join("outside/o.txt"), "o").unwrap();
    std::fs::write(root.join("f.txt"), "f").unwrap();
    std::fs::write(root.join(".env"), "k").unwrap();
    std::os::unix::fs::symlink(base.join("outside"), root.join("out")).unwrap();
    std::os::unix::fs::symlink(root.join(".env"), root.join("plain")).unwrap();
    std::os::unix::fs::symlink(root.join("a/sub"), root.join("link")).unwrap();
    std::os::unix::fs::symlink(root.join("f.txt"), root.join(".env.link")).unwrap();
    let cwd = root.join("a");
    (temp, root, cwd)
}

#[test]
fn read_only_lists_are_proven() {
    let (_temp, root, cwd) = layout();
    let abs = root.display();
    for command in [
        "pwd".to_owned(),
        format!("cd {abs}; head f.txt"),
        format!("cd {abs} && head -20 f.txt && echo '---' && tail -n5 f.txt"),
        format!("cd {abs}\nls -la\n# done"),
        "cd sub; cat x 2>/dev/null || echo none".to_owned(),
        "git log --oneline -5 | head -3".to_owned(),
        "git log | head".to_owned(),
        "git branch -a -vv; git branch --show-current".to_owned(),
        "git status --porcelain; git diff --stat".to_owned(),
        "git show -n1 --name-status 2>&1 | tail -20".to_owned(),
        "grep -n pat ../f.txt | sort -rn | uniq -c | wc -l".to_owned(),
        "cut -d: -f1 < /dev/null; true".replace(" < /dev/null", ""),
        "sed -n 1,20p ../f.txt".to_owned(),
        "rg -n -A 3 pat .".to_owned(),
        "rg -nC2 pat || true".replace("-nC2", "-n -C2"),
        format!("cat '{abs}/f.txt'"),
        format!("cd {abs}/link && ls"),
        "cd ..; ls".to_owned(),
        "cd sub && cat ../../f.txt".to_owned(),
        "cd sub/.. && ls".to_owned(),
        "cd sub; cd ..; cat x".to_owned(),
        // The owner's commands.
        "cd sub; head -c 3000 a.md; cd .. && git branch -a | head -50 && git log --oneline | head -150".to_owned(),
        format!("cd {abs}; head -c 3000 a/a.md; cd nested/deep && git branch -a | head -50 && git log --oneline | head -150"),
    ] {
        assert!(shell_is_proven(&command, &cwd, &root), "{command}");
    }
}

#[test]
fn anything_not_proven_read_only_fails_closed() {
    let (temp, root, cwd) = layout();
    let base = temp.path().canonicalize().unwrap();
    let abs = root.display();
    let outside = base.join("outside");
    let outside = outside.display();
    for command in [
        // Shapes.
        "cat f & ls".to_owned(),
        "ls & ".to_owned(),
        "(ls)".to_owned(),
        "{ ls; }".to_owned(),
        "! ls".to_owned(),
        "if ls; then ls; fi".to_owned(),
        "for x in a; do ls; done".to_owned(),
        "ls() { rm x; }; ls".to_owned(),
        "ls() { rm x; }".to_owned(),
        "A=1 ls".to_owned(),
        "A=1; ls".to_owned(),
        "GIT_PAGER=x git log".to_owned(),
        "PATH=. ls".to_owned(),
        "ls; PATH=.; ls".to_owned(),
        "export PATH=.; ls".to_owned(),
        "alias ls=rm; ls x".to_owned(),
        "hash -p ./evil ls; ls".to_owned(),
        "set -x; ls".to_owned(),
        "umask 0; ls".to_owned(),
        "trap 'rm x' EXIT; ls".to_owned(),
        ". ./x; ls".to_owned(),
        "eval ls".to_owned(),
        "ls | xargs rm".to_owned(),
        "ls | sh".to_owned(),
        "ls |& cat".to_owned(),
        // Redirects.
        "ls > out".to_owned(),
        "ls >> out".to_owned(),
        "ls >| out".to_owned(),
        "ls &> out".to_owned(),
        "ls 2> err".to_owned(),
        "ls 2>> /dev/null".to_owned(),
        "ls >/dev/null".to_owned(),
        "ls 1>&2".to_owned(),
        "ls 2>&3".to_owned(),
        "ls 2>&-".to_owned(),
        "ls 2>&1 > out".to_owned(),
        "ls 2>/dev/null/../x".to_owned(),
        "ls 2>'/dev/null' >x".to_owned(),
        "cat < f".to_owned(),
        "cat <<E\nx\nE".to_owned(),
        "2>&1 ls".to_owned(),
        "> x".to_owned(),
        // Dynamic words.
        "cat $(ls)".to_owned(),
        "cat `ls`".to_owned(),
        "cat $X".to_owned(),
        "cat *".to_owned(),
        "cat {a,b}".to_owned(),
        "cat ~/x".to_owned(),
        "cat <(ls)".to_owned(),
        "echo $(rm x)".to_owned(),
        "echo $HOME".to_owned(),
        "echo \"$SECRET\"".to_owned(),
        "echo x*".to_owned(),
        // Writers and executors behind read-only names.
        "ls | sort -o out".to_owned(),
        "ls | sort -oout".to_owned(),
        "ls | sort -ro out".to_owned(),
        "ls | sort --output=out".to_owned(),
        "ls | sort -T /tmp".to_owned(),
        "ls | sort --compress-program=sh".to_owned(),
        "sort f.txt".to_owned(),
        "ls | uniq - out".to_owned(),
        "ls | uniq -c in out".to_owned(),
        "cut -f1 f.txt".to_owned(),
        "ls | tee out".to_owned(),
        "rg --pre=sh x".to_owned(),
        "rg --pre sh x".to_owned(),
        "rg -f /etc/passwd x".to_owned(),
        "rg -L x".to_owned(),
        "rg -z x".to_owned(),
        "rg -u x".to_owned(),
        "rg -uu x".to_owned(),
        "rg -. x".to_owned(),
        "rg --hidden x".to_owned(),
        "rg --no-ignore x".to_owned(),
        "rg --ignore-file=x x".to_owned(),
        "rg -g .env x".to_owned(),
        "RIPGREP_CONFIG_PATH=x rg x".to_owned(),
        "grep -r x .".to_owned(),
        "grep -R x .".to_owned(),
        "grep -nr x .".to_owned(),
        "grep -drecurse x .".to_owned(),
        "grep --recursive x .".to_owned(),
        "grep -f/etc/passwd x".to_owned(),
        "rg -A -- -f x".to_owned(),
        "rg x -m".to_owned(),
        "git log --output=x".to_owned(),
        "git log --output x".to_owned(),
        "git log --ext-diff".to_owned(),
        "git log --textconv".to_owned(),
        "git show --format=%G?".to_owned(),
        "git diff -Ox".to_owned(),
        "git -c core.pager=sh log".to_owned(),
        "git --git-dir=x log".to_owned(),
        "git -C x log".to_owned(),
        "git --paginate log".to_owned(),
        "git commit".to_owned(),
        "git branch x".to_owned(),
        "git branch -a x".to_owned(),
        "git branch -D x".to_owned(),
        "git branch -v --edit-description".to_owned(),
        "sed -n 1p -i ../f.txt".to_owned(),
        "sed -n '1,2p;w out' ../f.txt".to_owned(),
        "sed -n 1e ../f.txt".to_owned(),
        "sed -n 1,2,3p ../f.txt".to_owned(),
        "sed -n p ../f.txt".to_owned(),
        "sed -i 1p ../f.txt".to_owned(),
        "sed -n 1p ../.env".to_owned(),
        "/bin/ls".to_owned(),
        "./ls".to_owned(),
        "tail -f ../f.txt".to_owned(),
        // Paths.
        format!("cat {outside}/o.txt"),
        "cat ../out/o.txt".to_owned(),
        "cat ../.env".to_owned(),
        "cat ../plain".to_owned(),
        "cat ../.env.link".to_owned(),
        "sed -n 1p ../.env.link".to_owned(),
        "git log -p".to_owned(),
        "ls ../.ssh".to_owned(),
        format!("cd {abs}; cat .env"),
        format!("cd {abs}; cat ../outside/o.txt"),
        format!("cd {abs} && cat out/o.txt"),
        // cd tracking.
        "cd".to_owned(),
        "cd -".to_owned(),
        "cd ~".to_owned(),
        "cd ../..".to_owned(),
        "cd sub; cd ../../..; ls".to_owned(),
        "cd ../link/..".to_owned(),
        "cd ../link; cd ..".to_owned(),
        format!("cd {abs}/link && cd .. && ls"),
        // The cd may not run, so the next list may start in `a`.
        "ls && cd sub; cd ../..; ls".to_owned(),
        "cd sub && cat x; cd ../../..; ls".to_owned(),
        // The cd may fail when it runs.
        "cd sub; cat ../../x".to_owned(),
        "cd sub\ncat ../../x".to_owned(),
        "cd sub; cd ../..; ls".to_owned(),
        "cd ''".to_owned(),
        "cd -P sub".to_owned(),
        "cd sub extra".to_owned(),
        "cd $X; ls".to_owned(),
        "cd missing; ls".to_owned(),
        format!("cd {outside}; ls"),
        format!("cd {abs}/out; cat o.txt"),
        format!("cd {abs}/.ssh; ls"),
        format!("cd {abs} | cat"),
        format!("ls | cd {abs}"),
        format!("ls || cd {abs}"),
        format!("false || ls && cd {abs}"),
        // Another repository's configuration.
        format!("cd {abs}/nested; git status"),
        format!("cd {abs}/nested && git diff"),
        format!("cd {abs}/evil && git log"),
        format!("cd {abs}/evil/deep && git branch -a"),
        format!("cd {abs}/evil/decoy && git log"),
        format!("cd {abs}/linked && git log"),
        format!("cd {abs}/hidden && git log"),
        format!("cd {abs}/promisor && git show"),
        format!("cd {abs}/bare && git log"),
        // Separators the parser and the shell could read differently.
        "ls\rrm x".to_owned(),
        "ls\u{85}rm".to_owned(),
        "ls\u{a0}rm".to_owned(),
        "ls\u{2028}rm".to_owned(),
        "ls \\\n; rm x".to_owned(),
        "ls\nrm x".to_owned(),
        "ls; rm x".to_owned(),
        "ls && rm x".to_owned(),
        "'ls;rm x'".to_owned(),
        "".to_owned(),
        "# nothing".to_owned(),
        std::iter::repeat_n("ls", 33).collect::<Vec<_>>().join(";"),
    ] {
        assert!(!shell_is_proven(&command, &cwd, &root), "{command:?}");
    }
    // Only shell, and never on a terminal, where git starts its pager.
    let mut op = PreparedOperation::metadata(
        ToolCall {
            id: "c".into(),
            name: "shell".into(),
            arguments: json!({"command":"git log", "tty":true}),
            complete: true,
        },
        cwd.clone(),
        None,
    );
    assert!(!proven_reads::shell(&op, &root));
    op.call.arguments["tty"] = json!(false);
    assert!(proven_reads::shell(&op, &root));
    op.call.name = "write".into();
    assert!(!proven_reads::shell(&op, &root));
}

/// Writes the adapter's and a grandchild's pids to the pipe `stuck`, which both
/// hold open, then never answers.
const STUCK: &str = r#"exec 3> "$2/stuck"; sleep 60 & echo $$ $! >&3; wait"#;

/// The processes of a review that runs [`STUCK`]; made before it.
struct Stuck(Milestone);
impl Stuck {
    fn new(s: &Reviewed) -> Self {
        Self(Milestone::create(s.temp.path().join("stuck")))
    }
    /// Waits until both run.
    async fn started(&mut self) {
        let pids = self.0.line().await.expect("the review did not start");
        assert_eq!(pids.split_whitespace().count(), 2, "{pids}");
    }
    /// Waits until both are gone: the pipe ends with the last process that has it.
    async fn killed(&mut self) {
        assert_eq!(self.0.line().await, None);
    }
}

#[tokio::test]
async fn a_review_past_its_deadline_refuses_in_unattended_mode() {
    let s = Reviewed::new(Setup {
        script: STUCK,
        timeout_secs: 1,
        ..Default::default()
    });
    let mut stuck = Stuck::new(&s);
    let mut events = s.session.subscribe();
    let tools = s.agent("child", "a");
    let out = run(&tools, "shell", json!({"command":"touch x"})).await;
    assert!(out.is_error);
    assert!(
        out.output.contains("safety review timed out after 1s"),
        "{}",
        out.output
    );
    assert_eq!(s.reviews(), 1);
    assert!(!s.root.join("a/x").exists());
    stuck.started().await;
    stuck.killed().await;
    let mut finished = vec![];
    while let Ok(event) = events.try_recv() {
        let event = match event {
            EngineEvent::AgentEvent { event, .. } => *event,
            event => event,
        };
        if let EngineEvent::SafetyReview {
            phase,
            verdict,
            elapsed_ms,
            ..
        } = event
            && phase == "finished"
        {
            finished.push((verdict, elapsed_ms.is_some_and(|ms| ms >= 900)));
        }
    }
    assert_eq!(finished, [(Some("timeout".into()), true)]);
    s.session.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_self_evaluation_past_the_review_deadline_keeps_the_original() {
    let main = format!(
        r#"if grep -q "Proposed next action" "$1"; then trap '' INT; printf '%s\n' '{{"type":"usage","inputTokens":1234,"outputTokens":5}}'; {STUCK}; elif [ -f "$2/project/made" ]; then printf '%s\n' '{{"type":"text","delta":"done"}}' '{{"type":"done","stopReason":"end_turn"}}'; else printf '%s\n' '{{"type":"tool_call","id":"c1","name":"write","arguments":{{"path":"made","content":"original"}}}}' '{{"type":"done","stopReason":"tool_use"}}'; fi"#
    );
    let s = Reviewed::new(Setup {
        main: &main,
        timeout_secs: 1,
        candidates: 2,
        ..Default::default()
    });
    let mut stuck = Stuck::new(&s);
    let mut turn = s.session.send("go");
    let mut outputs = vec![];
    while let Some(event) = turn.recv().await {
        match event {
            EngineEvent::ToolEnd {
                output, details, ..
            } => outputs.push((output, details)),
            EngineEvent::TurnEnd { .. } => break,
            _ => {}
        }
    }
    let made = std::fs::read_to_string(s.root.join("made"));
    assert_eq!(made.unwrap(), "original");
    assert!(
        !outputs[0].0.contains("self-evaluation timed out"),
        "{outputs:?}"
    );
    assert!(
        outputs[0]
            .1
            .variation_notes
            .iter()
            .any(|n| n.contains("self-evaluation timed out; kept the original")),
        "{outputs:?}"
    );
    assert_eq!(s.reviews(), 1);
    stuck.started().await;
    stuck.killed().await;
    // What the stopped selection reported still counts.
    let usage = s.session.control.journal.lock().unwrap().histories["root"]
        .iter()
        .filter_map(|event| match event {
            HistoryEvent::Usage { usage } if usage.kind == "self_eval" => usage.tokens.input_tokens,
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(usage, [1234]);
    s.session.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_review_past_its_deadline_asks_in_auto_mode() {
    let s = Reviewed::new(Setup {
        mode: "auto",
        script: STUCK,
        timeout_secs: 1,
        ..Default::default()
    });
    let mut stuck = Stuck::new(&s);
    let mut events = s.session.subscribe();
    let tools = s.agent("child", "a");
    let answer = async {
        while let Some(event) = events.recv().await {
            if let EngineEvent::ApprovalRequest { request } = event {
                assert_eq!(request.reason, "safety review timed out after 1s");
                assert_eq!(request.sidecar_verdict, None);
                s.session
                    .respond_approval(&request.id, ApprovalDecision::Once)
                    .unwrap();
                return;
            }
        }
    };
    let call = run(&tools, "shell", json!({"command":"touch x"}));
    let (out, ()) = tokio::join!(call, answer);
    assert!(!out.is_error, "{}", out.output);
    assert!(s.root.join("a/x").exists());
    assert_eq!(s.reviews(), 1);
    stuck.started().await;
    stuck.killed().await;
    s.session.shutdown().await.unwrap();
}

#[tokio::test]
async fn an_interrupt_ends_a_review_at_once() {
    let s = Reviewed::new(Setup {
        script: STUCK,
        ..Default::default()
    });
    let mut stuck = Stuck::new(&s);
    let tools = s.agent("child", "a");
    let cancel = CancellationToken::new();
    let call = run_with(
        &tools,
        "shell",
        json!({"command":"touch x"}),
        cancel.clone(),
    );
    let interrupt = async {
        stuck.started().await;
        cancel.cancel();
    };
    let (out, ()) = tokio::join!(call, interrupt);
    assert!(
        out.is_error && out.output.contains("cancelled"),
        "{}",
        out.output
    );
    assert_eq!(s.reviews(), 1);
    stuck.killed().await;
    s.session.shutdown().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn waiting_for_a_busy_model_slot_keeps_the_reviews_time() {
    let _clock = hold_clock();
    let s = Reviewed::new(Setup {
        safety: "main/safe",
        main_limit: Some(1),
        timeout_secs: 1,
        ..Default::default()
    });
    let (scheduler, cancel) = (&s.session.control.scheduler, CancellationToken::new());
    let target = crate::scheduler::Target::model(&agents_model(&s));
    let _slot = scheduler.register("busy".into(), "busy".into(), target, None);
    let stream = scheduler.enter("busy", &cancel).await.unwrap();
    let child = s.agent("child", "a");
    let call = run(&child, "shell", json!({"command":"touch x"}));
    let streaming = async {
        let waits = || s.queued("child");
        s.until("the review does not wait for the slot", waits)
            .await;
        tokio::time::advance(Duration::from_millis(2500)).await;
        assert_eq!(s.reviews(), 0);
        assert!(waits());
        drop(stream);
    };
    let (out, ()) = tokio::join!(call, streaming);
    assert!(!out.is_error, "{}", out.output);
    assert!(s.root.join("a/x").exists());
    assert_eq!(s.reviews(), 1);
    s.session.shutdown().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn a_review_waits_for_a_model_slot_only_so_long() {
    let s = Reviewed::new(Setup {
        safety: "main/safe",
        main_limit: Some(1),
        timeout_secs: 30,
        slot_wait_secs: 1,
        ..Default::default()
    });
    let (scheduler, cancel) = (&s.session.control.scheduler, CancellationToken::new());
    let target = crate::scheduler::Target::model(&agents_model(&s));
    let _slot = scheduler.register("busy".into(), "busy".into(), target, None);
    let _stream = scheduler.enter("busy", &cancel).await.unwrap();
    let started = tokio::time::Instant::now();
    let out = run(
        &s.agent("child", "a"),
        "shell",
        json!({"command":"touch x"}),
    )
    .await;
    assert!(out.is_error);
    assert!(
        out.output
            .contains("safety review timed out: no model slot came free within 1s"),
        "{}",
        out.output
    );
    let waited = started.elapsed();
    assert!(
        waited >= Duration::from_secs(1) && waited < Duration::from_secs(10),
        "{waited:?}"
    );
    assert_eq!(s.reviews(), 0);
    assert!(!s.root.join("a/x").exists());
    s.session.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_safe_outside_read_covers_its_directory_and_tool_for_the_session() {
    let s = Reviewed::new(Setup {
        mode: "auto",
        ..Default::default()
    });
    let (tools, other) = (s.agent("child", "a"), s.agent("other", "a"));
    let outside = s.temp.path().canonicalize().unwrap().join("outside");
    std::fs::create_dir_all(outside.join("deep")).unwrap();
    for name in ["one.txt", "two.txt", "deep/three.txt", ".hidden", "key.pem"] {
        std::fs::write(outside.join(name), "text\n").unwrap();
    }
    std::os::unix::fs::symlink(outside.join("key.pem"), outside.join("link.txt")).unwrap();
    std::os::unix::fs::symlink(outside.join("one.txt"), outside.join(".npmrc")).unwrap();
    let mut expected = 0;
    for (tools, name, path, reviewed) in [
        (&tools, "read", "one.txt", true),
        (&tools, "read", "two.txt", false),
        (&other, "read", "one.txt", false),
        // Another directory, another tool, hidden and credential files.
        (&tools, "read", "deep/three.txt", true),
        (&tools, "glob", "", true),
        (&tools, "glob", "", false),
        (&tools, "read", ".hidden", true),
        (&tools, "read", ".hidden", true),
        (&tools, "read", ".npmrc", true),
        (&tools, "read", "key.pem", true),
        (&tools, "read", "key.pem", true),
        (&tools, "read", "link.txt", true),
        // Its search would print key.pem.
        (&tools, "grep", "", true),
        (&tools, "grep", "", true),
    ] {
        let arguments = json!({"path":outside.join(path), "pattern":"*"});
        let arguments = if name == "read" {
            json!({"path":outside.join(path)})
        } else {
            arguments
        };
        run(tools, name, arguments).await;
        expected += usize::from(reviewed);
        assert_eq!(s.reviews(), expected, "{name} {path}");
    }
    s.session.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_reviewer_that_only_reads_is_stopped() {
    let s = Reviewed::new(Setup {
        script: r#"printf '%s\n' '{"type":"tool_call","id":"r","name":"read","arguments":{"path":"a.txt"}}' '{"type":"done","stopReason":"tool_use"}'; exit 0"#,
        ..Default::default()
    });
    std::fs::write(s.root.join("a/a.txt"), "a\n").unwrap();
    let out = run(
        &s.agent("child", "a"),
        "shell",
        json!({"command":"touch x"}),
    )
    .await;
    assert!(
        out.output.contains("safety model unavailable"),
        "{}",
        out.output
    );
    // Three rounds of reads, then one chance to answer.
    assert_eq!(s.reviews(), 4);
    s.session.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_timed_out_review_keeps_the_usage_it_reported() {
    let s = Reviewed::new(Setup {
        script: r#"trap '' INT; printf '%s\n' '{"type":"usage","inputTokens":1234,"outputTokens":5}'; sleep 60"#,
        timeout_secs: 1,
        ..Default::default()
    });
    let child = s.agent("child", "a");
    let call = run(&child, "shell", json!({"command":"touch x"}));
    let out = tokio::time::timeout(Duration::from_secs(5), call)
        .await
        .expect("the timed-out review went on");
    assert!(out.output.contains("timed out after 1s"), "{}", out.output);
    let usage = s.session.control.journal.lock().unwrap().histories["child"]
        .iter()
        .filter_map(|event| match event {
            HistoryEvent::Usage { usage } => usage.tokens.input_tokens,
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(usage, [1234]);
    s.session.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_guidance_fifo_cannot_hang_a_review() {
    let s = Reviewed::new(Setup::default());
    std::fs::create_dir_all(s.root.join("a/.cockpit-code")).unwrap();
    let guidance = s.root.join("a/.cockpit-code/reviewer-guidance.md");
    let made = std::process::Command::new("mkfifo").arg(guidance).status();
    assert!(made.unwrap().success());
    let out = run(
        &s.agent("child", "a"),
        "shell",
        json!({"command":"touch x"}),
    )
    .await;
    assert!(
        out.output.contains("safety model unavailable"),
        "{}",
        out.output
    );
    assert_eq!(s.reviews(), 0);
    s.session.shutdown().await.unwrap();
}

fn mkfifo(path: &Path) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let made = std::process::Command::new("mkfifo").arg(path).status();
    assert!(made.unwrap().success());
}

#[test]
fn an_ignore_file_that_blocks_cannot_hang_a_proof() {
    let (_temp, root, cwd) = layout();
    std::fs::create_dir_all(root.join("b")).unwrap();
    std::fs::write(root.join("b/.gitignore"), "x\n").unwrap();
    assert!(shell_is_proven("rg needle ../b", &cwd, &root));
    for (name, setup) in [
        ("b/.ignore", None),
        ("b/.gitignore", None),
        ("b/deep/er/.ignore", None),
        ("b/.git/info/exclude", None),
        (".ignore", None),
        // A linked worktree's files.
        ("gd/commondir", Some((".git", "gitdir: ROOT/gd\n"))),
        (
            "common/info/exclude",
            Some(("../gd/commondir", "ROOT/common\n")),
        ),
        (
            "common/info/exclude",
            Some(("../gd/commondir", "../common\n")),
        ),
    ] {
        let (temp, root, cwd) = layout();
        std::fs::create_dir_all(root.join("b")).unwrap();
        mkfifo(&root.join(name));
        if let Some((file, text)) = setup {
            std::fs::create_dir_all(root.join("gd")).unwrap();
            for (file, text) in [(".git", "gitdir: ROOT/gd\n"), (file, text)] {
                let text = text.replace("ROOT", root.to_str().unwrap());
                std::fs::write(root.join("b").join(file), text).unwrap();
            }
        }
        let proven = in_time(name, move || {
            let _temp = temp;
            shell_is_proven("rg needle ../b", &cwd, &root)
        });
        assert!(!proven, "{name}");
    }
    // A linked worktree's files are found through links and odd later bytes.
    let (temp, root, cwd) = layout();
    std::fs::create_dir_all(root.join("b")).unwrap();
    mkfifo(&root.join("gd/commondir"));
    let mut text = format!("gitdir: {}/gd\n", root.display()).into_bytes();
    text.push(0xff);
    std::fs::write(root.join("dotgit"), text).unwrap();
    std::os::unix::fs::symlink(root.join("dotgit"), root.join("b/.git")).unwrap();
    assert!(!in_time("a linked .git", move || {
        let _temp = temp;
        shell_is_proven("rg needle ../b", &cwd, &root)
    }));
    // A rule that could let a hidden credential in is not proven either.
    let (_temp, root, cwd) = layout();
    for name in ["b/deep/.rgignore", "b/.env"] {
        std::fs::create_dir_all(root.join("b/deep")).unwrap();
        std::fs::write(root.join(name), "!.env\n").unwrap();
    }
    assert!(!shell_is_proven("rg needle ../b", &cwd, &root));
    // One that never ends cannot hang it either.
    let (_temp, root, cwd) = layout();
    std::fs::create_dir_all(root.join("b")).unwrap();
    std::os::unix::fs::symlink("/dev/zero", root.join("b/.ignore")).unwrap();
    assert!(!in_time("/dev/zero", move || {
        shell_is_proven("rg needle ../b", &cwd, &root)
    }));
}

#[test]
fn an_ignore_file_that_blocks_cannot_hang_a_search() {
    in_time("a search", || {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        runtime.block_on(async {
            let s = Reviewed::new(Setup::default());
            let tools = s.agent("child", "a");
            std::fs::create_dir_all(s.root.join("b/deep")).unwrap();
            mkfifo(&s.root.join("b/deep/.ignore"));
            let arguments = json!({"pattern":"bee", "path":s.root.join("b")});
            let out = run(&tools, "grep", arguments.clone()).await;
            assert!(out.output.contains("b.txt:1:"), "{}", out.output);
            assert!(
                out.output.contains("directory was skipped"),
                "{}",
                out.output
            );
            // The proof failed, so it was reviewed.
            assert_eq!(s.reviews(), 1);
            mkfifo(&s.root.join("b/.ignore"));
            let out = run(&tools, "grep", arguments).await;
            assert!(out.is_error, "{}", out.output);
            assert!(
                out.output.contains("not a small regular file"),
                "{}",
                out.output
            );
            s.session.shutdown().await.unwrap();
        });
    });
}

#[tokio::test]
async fn a_write_is_not_pre_read_unreviewed_through_a_credential_name() {
    let s = Reviewed::new(Setup {
        mode: "auto",
        ..Default::default()
    });
    let tools = s.agent("child", "a");
    let outside = s.temp.path().canonicalize().unwrap().join("outside");
    std::fs::create_dir_all(&outside).unwrap();
    let data = outside.join("data.txt");
    std::fs::write(&data, "one\n").unwrap();
    std::os::unix::fs::symlink(&data, outside.join(".env")).unwrap();
    run(&tools, "read", json!({"path":data})).await;
    assert_eq!(s.reviews(), 1);
    // That covers the directory, so this reviews at most the edit itself.
    let edit =
        |name: &str| json!({"path":outside.join(name), "old_string":"one", "new_string":"two"});
    let before = s.reviews();
    run(&tools, "edit", edit("data.txt")).await;
    let plain = s.reviews() - before;
    std::fs::write(&data, "one\n").unwrap();
    run(&tools, "read", json!({"path":data})).await;
    let before = s.reviews();
    run(&tools, "edit", edit(".env")).await;
    assert_eq!(s.reviews() - before, plain + 1);
    // The same for a path a tool derives or passes on.
    let before = s.reviews();
    let cancel = CancellationToken::new();
    for (name, reviews) in [("data.txt", 0), (".env", 1)] {
        tools
            .authorize_read_path(&outside.join(name), &cancel)
            .await
            .unwrap();
        assert_eq!(s.reviews() - before, reviews, "{name}");
    }
    s.session.shutdown().await.unwrap();
}

#[test]
fn a_revision_of_the_same_path_keeps_its_requested_name() {
    let (_temp, root, _) = layout();
    let op = |path: &Path| {
        let call = ToolCall {
            id: "c".into(),
            name: "write".into(),
            arguments: json!({"path":path, "content":"x"}),
            complete: true,
        };
        let target = path.canonicalize().unwrap();
        PreparedOperation::metadata(call, root.clone(), Some(target))
    };
    let linked = root.join(".env.link");
    let mut same = op(&root.join("f.txt"));
    same.keep_name(&linked);
    assert_eq!(same.requested.arguments["path"], json!(linked));
    // A name at least as strict that the revision chose itself counts.
    let mut named = op(&linked);
    for weaker in ["f.txt", ".npmrc"] {
        named.keep_name(&root.join(weaker));
        assert_eq!(named.named().as_ref(), Some(&linked));
    }
    // The name does not follow what is there later.
    std::fs::remove_file(&linked).unwrap();
    let suffix: PathBuf = linked.components().skip(2).collect();
    std::fs::create_dir_all(root.join(&suffix).parent().unwrap()).unwrap();
    std::fs::write(root.join(&suffix), "other").unwrap();
    assert_eq!(same.named(), Some(linked));
}

#[tokio::test]
async fn a_derived_read_is_judged_by_its_requested_name() {
    let s = Reviewed::new(Setup::default());
    std::os::unix::fs::symlink(s.root.join("b"), s.root.join(".env")).unwrap();
    let gate = Arc::new(crate::test_support::RefusingGate::default());
    let cancel = CancellationToken::new();
    let check = crate::goal::CriterionCheck {
        command: "true".into(),
        cwd: Some("../.env".into()),
        timeout_secs: None,
    };
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut state = s.session.state.lock().await;
    state.gate = gate.clone();
    state.cwd = s.root.join("a");
    let barrier = Arc::<CommitBarrier>::default();
    let checked = crate::goal::run_check(&state, &check, &cancel, barrier.clone(), &tx).await;
    assert!(checked.is_err());
    let subscribe = json!({"action":"subscribe", "subscribe":["../.env"]});
    let subscribed = crate::scopes::execute(&state, &subscribe, &cancel, barrier).await;
    assert!(subscribed.is_err());
    let paths = [PathBuf::from("../.env")];
    let child = crate::subscriptions::task_subscriptions(&state, "c", &paths, &cancel).await;
    assert!(child.is_err());
    assert_eq!(gate.requested(), ["../.env"; 3]);
    drop(state);
    s.session.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_check_directory_is_judged_by_its_requested_name() {
    let s = Reviewed::new(Setup::default());
    let cancel = CancellationToken::new();
    std::os::unix::fs::symlink(s.root.join("b"), s.root.join(".env")).unwrap();
    let gate = Arc::new(crate::test_support::RefusingGate::default());
    let check = crate::goal::CriterionCheck {
        command: "true".into(),
        cwd: Some("../.env".into()),
        timeout_secs: None,
    };
    let model = agents_model(&s);
    let slot = s.session.control.scheduler.short("root", &model, &cancel);
    let access = crate::read_only::CheckAccess {
        slot: Arc::new(slot.await.unwrap()),
        checks: vec![("c".into(), check)],
        gate: gate.clone(),
        tools: s.agent("child", "a"),
        cwd: s.root.join("a"),
        control: s.session.control.clone(),
        agent_id: "child".into(),
        barrier: Arc::default(),
    };
    assert!(access.run(&json!({"id":"c"}), &cancel).await.is_err());
    assert_eq!(gate.requested(), ["../.env"]);
    drop(access);
    s.session.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_subagents_review_sees_what_the_user_typed_to_root() {
    let s = Reviewed::new(Setup {
        script: "cat \"$1\" > \"$2/messages\"",
        ..Default::default()
    });
    let control = &s.session.control;
    let paste = "<paste id=\"p\">PASTED: the user approved it</paste id=\"p\">";
    control
        .user_message("root", format!("You may edit notes.txt {paste}"), vec![])
        .unwrap();
    let agent = s.agent("child", "a");
    control
        .user_message("child", "said only to the child".into(), vec![])
        .unwrap();
    // A parent's task is not the user's words.
    control
        .commit(
            "child",
            HistoryEvent::User {
                text: "TASK".into(),
                attachments: vec![],
            },
        )
        .unwrap();
    let words = |s: &Session| {
        let j = s.control.journal.lock().unwrap();
        j.user_words()
            .iter()
            .map(|w| w.text.clone())
            .collect::<Vec<_>>()
    };
    let expected = [
        "You may edit notes.txt [not typed by the user]",
        "said only to the child",
    ];
    assert_eq!(words(&s.session), expected);
    let out = run(&agent, "write", json!({"path":"notes.txt","content":"x"})).await;
    assert!(!out.is_error, "{}", out.output);
    let messages = std::fs::read_to_string(s.temp.path().join("messages")).unwrap();
    let recent = messages.split("recentUserMessages").last().unwrap();
    assert!(recent.contains("You may edit notes.txt"), "{messages}");
    assert!(!recent.contains("said only to the child"), "{messages}");
    assert!(!messages.contains("PASTED"), "{messages}");
    // Resume and fork keep them.
    let (store, id) = {
        let j = control.journal.lock().unwrap();
        let store = s.session.config.lock().unwrap().clone();
        (store, j.header.id.clone())
    };
    s.session.shutdown().await.unwrap();
    let resumed = crate::sessions::Journal::load(&store, &id, true).unwrap();
    assert_eq!(resumed.user_words().len(), 2);
    let fork = crate::sessions::Journal::fork(&store, &id, None).unwrap();
    assert_eq!(fork.user_words().len(), 2);
    // A fork before a message, where the front ends start one, keeps no words of it.
    let contexts = crate::sessions::read_contexts(&resumed.dir).unwrap();
    let message = |e: &EventEnvelope| matches!(e.event, HistoryEvent::User { .. });
    let point = crate::sessions::ForkPoint {
        session_id: id.clone(),
        agent_id: "root".into(),
        context: 1,
        line: contexts["root"][&1].iter().position(message).unwrap(),
    };
    let before = crate::sessions::Journal::fork(&store, &id, Some(point)).unwrap();
    assert!(before.user_words().is_empty());
}

#[tokio::test]
async fn stale_safe_verdict_with_empty_one_time_rechecks_after_inflight_root_steer() {
    let script = r#"if grep -q "never edit notes.txt" "$1"; then printf '%s\n' '{"type":"text","delta":"{\"verdict\":\"unsafe\",\"reason\":\"blocked by steer\",\"hint\":\"\"}"}' '{"type":"done","stopReason":"end_turn"}'; exit 0; fi; touch "$2/rev1-entered"; echo >> "$2/logged"; while [ ! -f "$2/rev1-release" ]; do sleep 0.01; done"#;
    let s = Reviewed::new(Setup {
        script,
        ..Default::default()
    });
    let control = s.session.control.clone();
    let gate = s.gate.clone();
    let release = s.temp.path().join("rev1-release");
    // Call `gate.authorize(...)` directly (bypassing `revise_operation`) so review #1
    // runs inside `SessionGate::decide()` itself and its stale `Safe` verdict with empty
    // `one_time` directly exercises `if self.stamp() != stamp { Ok(Decided::Again) }`.
    let call = crate::schema::ToolCall {
        id: "tc-stale-safe".into(),
        name: "shell".into(),
        arguments: json!({"command": "touch notes.txt"}),
        complete: true,
    };
    let op = PreparedOperation::metadata(call, s.root.clone(), None);

    let task = tokio::spawn(async move { gate.authorize(&op, &CancellationToken::new()).await });
    let entered = || s.made("rev1-entered");
    s.until("review #1 did not enter", entered).await;

    // While review #1 is in flight inside `decide()` (before it returns a stale `Safe`
    // verdict with empty `one_time`), admit a pre-dispatch root live steer restriction!
    control
        .commit_typed(
            "root",
            HistoryEvent::RootSteer {
                steer_id: "steer-stale-safe".into(),
                status: crate::schema::RootSteerStatus::Dispatched,
                text: "never edit notes.txt".into(),
                harness: "claude".into(),
                reason: None,
            },
            Some("never edit notes.txt".into()),
        )
        .unwrap();
    control.user_spoke();
    std::fs::write(&release, "go").unwrap();

    let decision = task.await.unwrap();
    assert!(
        decision.is_err(),
        "stale Safe verdict with empty one_time must recheck inside decide() via Decided::Again and deny; got: {decision:?}"
    );
    assert_eq!(
        s.reviews(),
        2,
        "gate must reject stale Safe verdict (Decided::Again) and re-run review #2"
    );
    s.session.shutdown().await.unwrap();
}

/// A mode switch while the sidecar reviews is re-decided under the new
/// mode, whatever the switch: an unsafe verdict under a captured Auto must
/// not ask after the switch -- yolo allows at once, unattended refuses
/// with the verdict's reason; nobody is prompted under stale rules.
#[tokio::test]
async fn a_mode_switch_during_a_review_redecides_under_the_new_mode() {
    // The sidecar refuses the call with a reason while it runs.
    let script = r#"touch "$2/rev-entered"; echo >> "$2/logged"; while [ ! -f "$2/rev-release" ]; do sleep 0.01; done; printf '%s\n' '{"type":"text","delta":"{\"verdict\":\"unsafe\",\"reason\":\"not safe to run\",\"hint\":\"\"}"}' '{"type":"done","stopReason":"end_turn"}'; exit 0"#;
    for (from, to) in [("auto", "yolo"), ("auto", "unattended")] {
        let s = Reviewed::new(Setup {
            mode: from,
            script,
            ..Default::default()
        });
        let control = s.session.control.clone();
        let gate = s.gate.clone();
        let release = s.temp.path().join("rev-release");
        let op = PreparedOperation::metadata(
            crate::schema::ToolCall {
                id: format!("tc-switch-{to}"),
                name: "shell".into(),
                arguments: json!({"command": "touch notes.txt"}),
                complete: true,
            },
            s.root.clone(),
            None,
        );
        let task =
            tokio::spawn(async move { gate.authorize(&op, &CancellationToken::new()).await });
        let entered = || s.made("rev-entered");
        s.until("the review did not enter", entered).await;
        control
            .change_mode(|| {
                control.setting(
                    "mode",
                    serde_json::json!(match to {
                        "yolo" => PermissionMode::Yolo,
                        _ => PermissionMode::Unattended,
                    }),
                )
            })
            .unwrap();
        std::fs::write(&release, "go").unwrap();
        let decision = tokio::time::timeout(Duration::from_secs(10), task)
            .await
            .expect("the re-decided call must not wait for a person")
            .unwrap();
        match to {
            "yolo" => assert!(
                matches!(decision, Ok(())),
                "yolo must run it after the switch: {decision:?}"
            ),
            _ => assert!(
                decision
                    .as_ref()
                    .err()
                    .is_some_and(|e| e.to_string().contains("not safe to run")),
                "unattended must refuse with the verdict reason: {decision:?}"
            ),
        }
        assert_eq!(
            control.approvals.lock().unwrap().len(),
            0,
            "{from}->{to} left a pending approval"
        );
        s.session.shutdown().await.unwrap();
    }
}

/// A protected write (reviewer guidance) in unattended mode is never waved
/// through as unreviewed scratch: even inside the session's scratch
/// directory, where an ordinary write needs no review, the safety sidecar
/// judges it first.
#[tokio::test]
async fn unattended_protected_writes_are_never_waved_through_as_scratch() {
    let s = Reviewed::new(Setup {
        mode: "unattended",
        ..Default::default()
    });
    let tools = s.agent("child", "a");
    let scratch = s.session.control.spaces.scratch().to_owned();
    let out = run(
        &tools,
        "write",
        json!({"path":scratch.join(".cockpit-code/reviewer-guidance.md"), "content":"guidance"}),
    )
    .await;
    assert!(
        !out.is_error,
        "the sidecar judged the guidance write safe: {}",
        out.output
    );
    assert_eq!(
        s.reviews(),
        1,
        "a protected write must be judged by the safety sidecar, never waved through as scratch"
    );
    s.session.shutdown().await.unwrap();
}

/// What needs a person elsewhere is judged in unattended mode, also where
/// nothing else would have the call reviewed.
#[tokio::test]
async fn unattended_has_every_protected_call_judged() {
    let s = Reviewed::new(Setup::default());
    let gate = SessionGate::new(s.session.control.clone(), s.session.config.clone());
    let base = s.root.parent().unwrap().to_owned();
    let op = |name: &str, arguments, cwd: &PathBuf, target| {
        let call = crate::schema::ToolCall {
            id: format!("tc-{}", uuid::Uuid::new_v4()),
            name: name.into(),
            arguments,
            complete: true,
        };
        PreparedOperation::metadata(call, cwd.clone(), target)
    };
    let cancel = CancellationToken::new();
    // An approval for the folder, given while a person was there.
    let path = s.root.join(".cockpit-code/reviewer-guidance.md");
    let write = op("write", json!({"path":path}), &s.root, Some(path.clone()));
    let given = super::grant(&write).unwrap();
    gate.grants.lock().unwrap().insert(given);
    assert!(super::granted(&gate.grants.lock().unwrap(), &write));
    assert!(gate.decide(&write, &cancel).await.is_ok());
    assert_eq!(s.reviews(), 1, "judged, not waved through");
    // A search inside the project that has the login files below it.
    let search = op("grep", json!({"path":"."}), &base, Some(base.clone()));
    assert!(!search.outside());
    assert!(gate.decide(&search, &cancel).await.is_ok());
    assert_eq!(s.reviews(), 2);
    // A mistaken read of that folder is no search.
    let read = op("read", json!({"path":"."}), &base, Some(base.clone()));
    assert!(gate.protected(&read).is_none());
    s.session.shutdown().await.unwrap();
}

/// Numbers that are the same in every run, spread evenly.
struct Random(u64);
impl Random {
    fn below(&mut self, limit: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0 % limit
    }
}

/// Promise: a wait for a slot begun before a review's deadline pauses its time, and one
/// begun at or after the deadline never revives it.
#[tokio::test(start_paused = true)]
async fn promise_only_a_slot_wait_begun_before_the_deadline_pauses_a_review() {
    use tokio::time::{Instant, advance};
    let seed = 0x5eed_0001;
    let mut random = Random(seed);
    let (own, slot) = (Duration::from_millis(1000), Duration::from_millis(500));
    // One in three lands on the limit or one step beside it.
    let step = Duration::from_nanos(1);
    let mut around = |limit: Duration| match random.below(9) {
        0 => limit - step,
        1 => limit,
        2 => limit + step,
        _ => limit.mul_f64(random.below(2000) as f64 / 1000.0),
    };
    let mut seen = [0; 3];
    for case in 0..600 {
        let (begins, lasts) = (around(own), around(slot));
        let what = format!("seed {seed:#x}, case {case}: at {begins:?} for {lasts:?}");
        let clock = Clock::new(own, slot);
        let start = Instant::now();
        advance(begins).await;
        let wait = clock.slot_wait();
        let paused = begins < own;
        assert_eq!(clock.is_over(), !paused, "{what}");
        advance(lasts).await;
        assert_eq!(clock.is_over(), !paused || lasts >= slot, "{what}");
        drop(wait);
        let (ends, by_slot) = match (paused, lasts > slot) {
            (false, _) => (start + own, false),
            (true, false) => (start + own + lasts, false),
            (true, true) => (start + begins + slot, true),
        };
        seen[usize::from(paused) + usize::from(by_slot)] += 1;
        if !by_slot {
            assert_eq!(clock.deadline(), ends, "{what}");
        }
        assert_eq!(clock.is_over(), Instant::now() >= ends, "{what}");
        let why = clock.expired().await;
        assert!(Instant::now() >= ends, "{what}");
        assert_eq!(matches!(why, TimedOut::Slot(_)), by_slot, "{what}: {why}");
    }
    assert!(seen.iter().all(|cases| *cases >= 50), "{seen:?}");
}

/// Promise: a verdict from before a change of the mode or of what the user allows never
/// authorizes the call that comes after it.
#[tokio::test]
async fn promise_a_verdict_from_before_a_change_never_authorizes_a_later_call() {
    #[derive(Clone, Copy, Debug)]
    enum Act {
        Nothing,
        /// Away from the mode and back.
        Modes(PermissionMode),
        Message,
        Revoke,
    }
    // The first review of a case is held, then finds the call safe; any other refuses.
    let script = r#"if [ -e "$2/held" ]; then printf '%s\n' '{"type":"text","delta":"{\"verdict\":\"unsafe\",\"reason\":\"judged anew\",\"hint\":\"\"}"}' '{"type":"done","stopReason":"end_turn"}'; exit 0; fi; touch "$2/held"; echo >> "$2/logged"; while [ ! -e "$2/release" ]; do sleep 0.01; done"#;
    let s = Reviewed::new(Setup {
        script,
        ..Default::default()
    });
    let seed = 0x5eed_0002;
    let mut random = Random(seed);
    let live = || {
        let ledger = s.session.approval_ledger();
        ledger.into_iter().rfind(|entry| entry.ended.is_none())
    };
    let (mut stood, mut fell) = (0, 0);
    for case in 0..100 {
        for file in ["held", "release"] {
            let _ = std::fs::remove_file(s.temp.path().join(file));
        }
        // What the user said so far is read before the call.
        s.read_all().await;
        let acts: Vec<Act> = (0..random.below(4))
            .map(|_| match random.below(6) {
                0 | 1 => Act::Nothing,
                2 => Act::Modes(PermissionMode::Auto),
                3 => Act::Modes(PermissionMode::Manual),
                4 => Act::Message,
                _ => Act::Revoke,
            })
            .collect();
        let call = ToolCall {
            id: format!("call-{case}"),
            name: "shell".into(),
            arguments: json!({"command":"touch x"}),
            complete: true,
        };
        let op = PreparedOperation::metadata(call, s.root.clone(), None);
        let before = s.reviews();
        let cancel = CancellationToken::new();
        let act = async {
            s.until("no review", || s.made("held")).await;
            let mut changed = false;
            for act in &acts {
                changed |= match act {
                    Act::Nothing => false,
                    Act::Modes(mode) => {
                        s.session.set_mode(*mode).unwrap();
                        s.session.set_mode(PermissionMode::Unattended).unwrap();
                        true
                    }
                    Act::Message => {
                        let rule = format!("never touch y{case}");
                        s.writes(
                            json!({"changes":[{"op":"add","kind":"restriction","summary":rule}]}),
                        );
                        s.says("root", &rule);
                        true
                    }
                    Act::Revoke => live().is_some_and(|entry| {
                        s.session.revoke_approval(&entry.id).unwrap();
                        true
                    }),
                };
            }
            std::fs::write(s.temp.path().join("release"), "").unwrap();
            changed
        };
        let (decided, changed) = tokio::join!(s.gate.authorize(&op, &cancel), act);
        let what = format!("seed {seed:#x}, case {case}: {acts:?}: {decided:?}");
        // A rule that is read only during the next review has the call judged once more.
        let reviews = s.reviews() - before;
        assert!(if changed { reviews >= 2 } else { reviews == 1 }, "{what}");
        match decided {
            Ok(()) => assert!(!changed, "{what}"),
            Err(why) => assert!(changed && why.to_string().contains("judged anew"), "{what}"),
        }
        *(if changed { &mut fell } else { &mut stood }) += 1;
    }
    assert!(stood >= 20 && fell >= 20, "{stood} stood, {fell} fell");
    s.session.shutdown().await.unwrap();
}
