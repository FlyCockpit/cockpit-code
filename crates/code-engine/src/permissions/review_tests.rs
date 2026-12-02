//! How often, and how concurrently, operations reach the safety reviewer.
#![cfg(unix)]
use super::*;
use crate::{
    Session,
    tools::{CommitBarrier, ToolBox, ToolOutput},
};
use std::time::Duration;

struct Setup<'a> {
    mode: &'a str,
    /// Runs in each review (`$1` is the messages file, `$2` the directory of
    /// the `reviews` log) before it answers safe.
    script: &'a str,
    /// Runs in each call of the agents' model.
    main: &'a str,
    /// `main/safe` shares the agents' provider, `safety/m` has its own.
    safety: &'a str,
    /// `maxConcurrentContexts` of each provider.
    main_limit: Option<usize>,
    safety_limit: Option<usize>,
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
        }
    }
}
struct Reviewed {
    temp: tempfile::TempDir,
    root: PathBuf,
    session: Session,
    gate: Arc<dyn PermissionGate>,
    /// The agents' model. Scheduler slots are shared by the whole process, so
    /// each fixture has its own provider ids.
    main: String,
}
impl Reviewed {
    fn new(setup: Setup) -> Self {
        let temp = tempfile::tempdir().unwrap();
        let base = temp.path().canonicalize().unwrap();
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
        let settings = json!({"defaultModel":main, "skillsDirs":[],
            "permissions":{"mode":setup.mode, "autoModel":safety}});
        std::fs::write(config.join("config.json"), settings.to_string()).unwrap();
        let review = format!(
            r#"printf x >> "$2/reviews"; {}; printf '%s\n' '{{"type":"text","delta":"{{\"verdict\":\"safe\",\"reason\":\"fine\",\"hint\":\"\"}}"}}' '{{"type":"done","stopReason":"end_turn"}}'"#,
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
            let model = json!({"capabilities":{"input":["text"], "output":["text"], "tools":true}});
            let mut value = json!({"type":"command", "command":{
                "argv":["sh", "-c", format!("cat > /dev/null; {script}"), "adapter", "{messagesFile}", base, "{model}"],
                "output":"jsonl",
            }, "models":{"m":model, "safe":model}});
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
        let session = Session::create(store, root.clone(), Default::default()).unwrap();
        let gate = session_gate(session.control.clone(), session.config.clone(), None);
        Self {
            temp,
            root,
            session,
            gate,
            main,
        }
    }
    fn reviews(&self) -> usize {
        std::fs::read(self.temp.path().join("reviews")).map_or(0, |log| log.len())
    }
    fn agent(&self, id: &str, cwd: &str) -> ToolBox {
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

async fn run(tools: &ToolBox, name: &str, arguments: serde_json::Value) -> ToolOutput {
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
        run(&a, "bash", json!({"command":"touch x"})),
        run(&b, "bash", json!({"command":"touch y"})),
    );
    assert!(!left.is_error, "{}", left.output);
    assert!(!right.is_error, "{}", right.output);
    assert_eq!(s.reviews(), 2);
    s.session.shutdown().await.unwrap();
}

/// One subagent's turns: a model call in a scheduler slot, then a tool call
/// that is reviewed while the agent keeps (or yields) that slot.
async fn turns(s: &Reviewed, id: &str) {
    let (scheduler, cancel) = (&s.session.control.scheduler, CancellationToken::new());
    let (provider, config) = {
        let store = s.session.config.lock().unwrap();
        let (provider, config) = store.model(&s.main).unwrap();
        (provider.clone(), config.clone())
    };
    let model = Model::new(
        s.main.split_once('/').unwrap().0.into(),
        "m".into(),
        provider,
        config,
        None,
    )
    .unwrap();
    let target = crate::scheduler::Target::model(&model);
    let _slot = scheduler.register(id.into(), id.into(), target, Some("root"));
    let tools = s.agent(id, "a");
    for turn in 0..3 {
        let stream = scheduler.enter(id, &cancel).await.unwrap();
        tokio::time::sleep(Duration::from_millis(5)).await;
        drop(stream);
        let out = run(
            &tools,
            "bash",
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
            s.session.shutdown().await.unwrap();
        }
    }
}
