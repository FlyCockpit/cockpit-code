//! A session fork replays its ancestor's checkpoints; every fork of one, at
//! every site that makes one, is the new session's: its usage, conversation
//! and attachments, while it still shares the author's prefix bytes.
use crate::{
    Session,
    compaction::fork_tests::{Provider, answer, configured, errors},
    model::PreparedRequest,
    schema::*,
    sessions::AgentRecord,
};
use serde_json::{Value, json};
use std::{path::PathBuf, sync::Arc};
use tokio::sync::mpsc::UnboundedReceiver;
use tokio_util::sync::CancellationToken;

/// An ancestor session that made one request, and a session forked from it.
struct Forked {
    _server: Provider,
    dir: tempfile::TempDir,
    ancestor: Session,
    own: Session,
}

impl Forked {
    /// `provider` is merged into the provider, `config` into the fork's
    /// config; `before` runs on the ancestor before it is forked.
    async fn new(provider: Value, config: Value, before: impl FnOnce(&Session, &PathBuf)) -> Self {
        let server = Provider::start("openai-chat", answer).await;
        let (dir, ancestor) = configured("openai-chat", &server.base, 1_000_000, "m", provider);
        assert_eq!(errors(ancestor.send("start")).await, Vec::<String>::new());
        let config_dir = dir.path().join("config");
        before(&ancestor, &config_dir);
        let path = config_dir.join("config.json");
        let mut saved: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        for (key, value) in config.as_object().unwrap() {
            saved[key] = value.clone();
        }
        std::fs::write(&path, saved.to_string()).unwrap();
        let store = code_config::ConfigStore::load(code_config::Directories {
            config: config_dir,
            data: dir.path().join("data"),
            cache: dir.path().join("cache"),
        })
        .unwrap();
        let own = Session::fork(store, &ancestor.id(), None, Default::default()).unwrap();
        assert_ne!(own.id(), ancestor.id());
        Self {
            _server: server,
            dir,
            ancestor,
            own,
        }
    }
    /// The ancestor's checkpoint of `agent`: the author every fork of it shares.
    fn author(&self, agent: &str) -> PreparedRequest {
        self.ancestor
            .control
            .journal
            .lock()
            .unwrap()
            .checkpoint(agent)
            .unwrap()
            .request
            .clone()
    }
    fn own_dir(&self) -> PathBuf {
        self.own.control.journal.lock().unwrap().dir.clone()
    }
    /// `request` is this session's, as made for `agent`'s conversation.
    fn assert_own(&self, request: &PreparedRequest, agent: &str) {
        let (own, ancestor) = (self.own.id(), self.ancestor.id());
        assert_eq!(request.session_id, own);
        assert_eq!(request.conversation_id, format!("{own}:{agent}"));
        assert_eq!(request.assets_dir, Some(self.own_dir().join("assets")));
        for field in [&request.session_id, &request.conversation_id] {
            assert!(!field.contains(&ancestor), "{field}");
        }
    }
    async fn shutdown(self) {
        self.own.shutdown().await.unwrap();
        self.ancestor.shutdown().await.unwrap();
        drop(self.dir);
    }
}

/// `fork` starts with the author's very bytes, under its cache key.
fn assert_shares(author: &PreparedRequest, fork: &PreparedRequest) {
    assert_eq!(fork.prefix, author.prefix);
    assert_eq!(fork.cache_key, author.cache_key);
    assert!(author.shares_author_prefix(fork));
    assert_ne!(fork.body, author.body);
}

/// The hidden forks prepared since the last call, of `purpose`.
fn prepared(purpose: &str) -> Vec<PreparedRequest> {
    crate::hidden_fork::PREPARED
        .with_borrow_mut(std::mem::take)
        .into_iter()
        .filter(|r| r.kind == purpose)
        .collect()
}

/// The usage of `kind` among `events` so far: there is some, and all of it
/// is billed to `own`, none to its ancestor.
fn assert_billed(events: &mut UnboundedReceiver<EngineEvent>, kind: &str, own: &str) {
    let mut billed = 0;
    while let Ok(event) = events.try_recv() {
        if let EngineEvent::Usage { usage } = event
            && usage.kind == kind
        {
            assert_eq!(usage.session_id, own, "{kind} usage billed elsewhere");
            billed += 1;
        }
    }
    assert!(billed > 0, "no {kind} usage");
}

/// Registers `child` under root with a copy of root's checkpoint.
fn child_with_checkpoint(session: &Session, child: &str) {
    let (checkpoint, history) = {
        let mut journal = session.control.journal.lock().unwrap();
        journal
            .register(AgentRecord {
                agent_id: child.into(),
                parent_id: Some("root".into()),
                agent: "worker".into(),
                model: Some("p/m".into()),
                status: "running".into(),
                created_at: crate::sessions::now(),
                stable_prompt: String::new(),
            })
            .unwrap();
        let mut checkpoint = journal.checkpoint("root").unwrap().clone();
        // As a command provider's child request names its parent.
        checkpoint.request.command_context.parent_conversation_id =
            format!("{}:root", journal.header.id);
        let history = journal.histories["root"][..checkpoint.history_len].to_vec();
        (checkpoint, history)
    };
    // Restore the checkpoint's history without giving its notices new IDs.
    session
        .control
        .commit(
            child,
            HistoryEvent::HistoryReplace {
                history,
                reason: "copy checkpoint history".into(),
            },
        )
        .unwrap();
    session
        .control
        .commit(
            child,
            HistoryEvent::AgentRequest {
                checkpoint: Box::new(checkpoint),
            },
        )
        .unwrap();
}

/// Waits until the fork chat `id` is idle; the usage events stay in `events`.
async fn until_idle(events: &mut UnboundedReceiver<EngineEvent>, id: &str) -> Vec<EngineEvent> {
    let mut seen = vec![];
    tokio::time::timeout(std::time::Duration::from_secs(30), async {
        while let Some(event) = events.recv().await {
            if let EngineEvent::ForkChat {
                fork_id: chat,
                kind,
                ..
            } = &event
                && chat == id
                && matches!(kind.as_str(), "idle" | "closed")
            {
                break;
            }
            seen.push(event);
        }
    })
    .await
    .expect("the fork chat did not finish");
    seen
}

/// Replays `seen` into a channel for `assert_billed`.
fn replay(seen: Vec<EngineEvent>) -> UnboundedReceiver<EngineEvent> {
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    for event in seen {
        tx.send(event).unwrap();
    }
    rx
}

/// The saved fork-chat record `id`: its checkpoint's and first request.
fn record(forked: &Forked, id: &str) -> (PreparedRequest, PreparedRequest, Value) {
    let path = forked
        .own_dir()
        .join("fork-chats")
        .join(format!("{id}.json"));
    let saved: Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
    (
        serde_json::from_value(saved["checkpoint"]["request"].clone()).unwrap(),
        serde_json::from_value(saved["request"].clone()).unwrap(),
        saved,
    )
}

/// The chokepoint: every checkpoint a session fork replays is the new
/// session's; its sent bytes stay the ancestor's.
#[tokio::test]
async fn a_session_forks_checkpoints_are_its_own() {
    let forked = Forked::new(json!({}), json!({}), |ancestor, _| {
        child_with_checkpoint(ancestor, "child")
    })
    .await;
    let ancestor = forked
        .ancestor
        .control
        .journal
        .lock()
        .unwrap()
        .checkpoints()
        .clone();
    let own = forked
        .own
        .control
        .journal
        .lock()
        .unwrap()
        .checkpoints()
        .clone();
    assert_eq!(
        own.keys().collect::<Vec<_>>(),
        ancestor.keys().collect::<Vec<_>>()
    );
    assert_eq!(own.len(), 2);
    for (agent, checkpoint) in &own {
        let request = &checkpoint.request;
        forked.assert_own(request, agent);
        assert_eq!(request.agent_id, *agent);
        let parent = match agent.as_str() {
            "child" => format!("{}:root", forked.own.id()),
            _ => String::new(),
        };
        assert_eq!(request.command_context.parent_conversation_id, parent);
        let author = &ancestor[agent].request;
        assert_eq!(request.body, author.body);
        assert_eq!(request.prefix, author.prefix);
        assert_eq!(request.cache_key, author.cache_key);
    }
    forked.shutdown().await;
}

/// `agents ask` forks the descendant's checkpoint.
#[tokio::test]
async fn an_agent_ask_in_a_session_fork_is_its_own() {
    let forked = Forked::new(json!({}), json!({}), |ancestor, _| {
        child_with_checkpoint(ancestor, "child")
    })
    .await;
    let mut events = forked.own.subscribe();
    prepared("agent_ask");
    // A plain "done" is no reported answer; the fork ran all the same.
    let _ = forked
        .own
        .ask_agent("child", "how is it going?", &CancellationToken::new())
        .await;
    let forks = prepared("agent_ask");
    assert_eq!(forks.len(), 1);
    forked.assert_own(&forks[0], "child");
    assert_shares(&forked.author("child"), &forks[0]);
    assert_billed(&mut events, "agent_ask", &forked.own.id());
    forked.shutdown().await;
}

/// A question fork's saved record and its replies are the session's own.
#[tokio::test]
async fn a_question_fork_in_a_session_fork_is_its_own() {
    let forked = Forked::new(json!({}), json!({}), |_, _| {}).await;
    let question: QuestionRecord = serde_json::from_value(json!({
        "id":"Q1", "asker":"root", "recipient":null, "breadcrumb":"root",
        "text":"Proceed?", "answer":null, "note":null,
        "questions":[{"id":"q1", "text":"Proceed?", "kind":"text"}]
    }))
    .unwrap();
    forked
        .own
        .control
        .commit("root", HistoryEvent::Question { question })
        .unwrap();
    let id = forked.own.open_question_fork("Q1").unwrap();
    let (checkpoint, request, _) = record(&forked, &id);
    forked.assert_own(&checkpoint, "root");
    forked.assert_own(&request, "root");
    assert_shares(&forked.author("root"), &request);
    let mut events = forked.own.subscribe();
    forked.own.fork_chat_send(&id, "why?").unwrap();
    let seen = until_idle(&mut events, &id).await;
    assert_billed(&mut replay(seen), "question_fork", &forked.own.id());
    forked.shutdown().await;
}

/// A `/btw` side chat's saved record and its replies are the session's own.
#[tokio::test]
async fn a_side_chat_in_a_session_fork_is_its_own() {
    let forked = Forked::new(json!({}), json!({}), |_, _| {}).await;
    let id = forked.own.open_side_chat("root").unwrap();
    let (checkpoint, request, _) = record(&forked, &id);
    forked.assert_own(&checkpoint, "root");
    forked.assert_own(&request, "root");
    assert_shares(&forked.author("root"), &request);
    let mut events = forked.own.subscribe();
    forked.own.fork_chat_send(&id, "by the way").unwrap();
    let seen = until_idle(&mut events, &id).await;
    assert_billed(&mut replay(seen), "side_chat", &forked.own.id());
    forked.shutdown().await;
}

/// A side chat of a run's final turn, whose saved request turned tools off,
/// is saved and answered with callable tools: its record's request differs
/// from its checkpoint only in the re-enabled choice, which is allowed.
#[tokio::test]
async fn a_side_chat_of_a_final_turn_offers_callable_tools() {
    let server = Provider::start("openai-chat", answer).await;
    let (_dir, session) = configured("openai-chat", &server.base, 1_000_000, "m", json!({}));
    assert_eq!(errors(session.send("start")).await, Vec::<String>::new());
    let mut checkpoint = session
        .control
        .journal
        .lock()
        .unwrap()
        .checkpoint("root")
        .unwrap()
        .clone();
    // As the final turn of a run saves it.
    checkpoint.request.disable_tools().unwrap();
    let checkpoint = Box::new(checkpoint);
    let event = HistoryEvent::AgentRequest { checkpoint };
    session.control.commit("root", event).unwrap();
    let id = session.open_side_chat("root").unwrap();
    let mut events = session.subscribe();
    session.fork_chat_send(&id, "by the way").unwrap();
    let seen = until_idle(&mut events, &id).await;
    for event in &seen {
        if let EngineEvent::Error { error } = event {
            assert!(
                !error.message.contains("changed the author request prefix"),
                "{}",
                error.message
            );
        }
    }
    let sent: Value = serde_json::from_slice(&server.sent().last().unwrap().body).unwrap();
    assert!(sent["messages"].to_string().contains("by the way"));
    assert_eq!(sent["tool_choice"], "auto");
    session.shutdown().await.unwrap();
}

/// A side chat saved before checkpoints were bound (its record holds the
/// ancestor's identity) is the session's own once read again.
#[tokio::test]
async fn a_legacy_side_chat_record_is_bound_when_read() {
    let forked = Forked::new(json!({}), json!({}), |_, _| {}).await;
    let id = forked.own.open_side_chat("root").unwrap();
    let (_, _, mut saved) = record(&forked, &id);
    let (ancestor, own) = (forked.ancestor.id(), forked.own.id());
    let ancestor_assets = forked
        .ancestor
        .control
        .journal
        .lock()
        .unwrap()
        .dir
        .join("assets");
    for pointer in ["/checkpoint/request", "/request"] {
        let request = saved.pointer_mut(pointer).unwrap();
        request["session_id"] = json!(ancestor);
        request["conversation_id"] = json!(format!("{ancestor}:root"));
        request["assets_dir"] = json!(ancestor_assets);
    }
    let path = forked
        .own_dir()
        .join("fork-chats")
        .join(format!("{id}.json"));
    std::fs::write(&path, saved.to_string()).unwrap();
    // Reopened (the newest side chat of the same context), then answered.
    assert_eq!(forked.own.open_side_chat("root").unwrap(), id);
    let mut events = forked.own.subscribe();
    forked.own.fork_chat_send(&id, "by the way").unwrap();
    let seen = until_idle(&mut events, &id).await;
    assert_billed(&mut replay(seen), "side_chat", &own);
    // The reply saved the record again, bound.
    let (checkpoint, request, _) = record(&forked, &id);
    forked.assert_own(&checkpoint, "root");
    forked.assert_own(&request, "root");
    assert_shares(&forked.author("root"), &request);
    forked.shutdown().await;
}

/// The two models a guidance test session offers.
fn two_models() -> Value {
    let model = json!({"contextWindow":1_000_000,"capabilities":{"input":["text"],"output":["text"],"tools":true}});
    json!({"models":{"m":model, "m2":model}})
}

fn seed_guidance_library(config: &std::path::Path) {
    let (name, text) = crate::guidance_library::starter_files()[0];
    std::fs::create_dir_all(config.join("guidance")).unwrap();
    std::fs::write(config.join("guidance").join(name), text).unwrap();
}

fn applied_write(path: PathBuf) -> crate::tools::ToolOutput {
    crate::tools::ToolOutput {
        details: ToolResultDetails {
            edits: vec![FileEdit {
                path,
                hunks: vec![],
            }],
            ..Default::default()
        },
        output: "written".into(),
        is_error: false,
        canonical_call: ToolCall {
            id: "w1".into(),
            name: "write".into(),
            arguments: json!({}),
            complete: true,
        },
    }
}

/// Runs the guidance selector after a write in the fork, with `guidance` config.
async fn guidance_fork(guidance: Value) -> (Forked, Vec<PreparedRequest>) {
    let forked = Forked::new(two_models(), json!({"guidance":guidance}), |_, config| {
        seed_guidance_library(config);
    })
    .await;
    let mut output = applied_write(forked.own.cwd().join("src/lib.rs"));
    let mut events = forked.own.subscribe();
    prepared("guidance");
    {
        let state = forked.own.state.lock().await;
        crate::guidance_selector::after_write(&state, &mut output, &CancellationToken::new()).await;
    }
    let forks = prepared("guidance");
    assert_billed(&mut events, "guidance", &forked.own.id());
    (forked, forks)
}

/// Guidance on the author's model forks its checkpoint.
#[tokio::test]
async fn guidance_in_a_session_fork_is_its_own() {
    let (forked, forks) = guidance_fork(json!({"enabled":true})).await;
    assert_eq!(forks.len(), 1);
    forked.assert_own(&forks[0], "root");
    assert_shares(&forked.author("root"), &forks[0]);
    forked.shutdown().await;
}

/// Guidance on another model prepares the checkpoint's history anew for it.
#[tokio::test]
async fn guidance_on_another_model_in_a_session_fork_is_its_own() {
    let (forked, forks) = guidance_fork(json!({"enabled":true, "model":"p/m2"})).await;
    assert_eq!(forks.len(), 1);
    forked.assert_own(&forks[0], "root");
    let author = forked.author("root");
    assert_eq!(forks[0].cache_key, author.cache_key);
    assert!(contains(&forks[0].body, r#""model":"m2""#));
    forked.shutdown().await;
}

#[cfg(unix)]
#[tokio::test]
async fn guidance_command_override_uses_the_forked_child_context() {
    let capture_dir = tempfile::tempdir().unwrap();
    let capture = capture_dir.path().join("argv");
    let helper = r#"cp "$1" "$0.messages"
shift
printf '%s\n' "$@" > "$0"
printf '%s\n' '{"type":"tool_call","id":"select","name":"script","arguments":{"code":"inject(ids=[], reason=\"checked\")"}}' '{"type":"done","stopReason":"tool_use"}'"#;
    let provider = json!({
        "type":"command",
        "command":{
            "argv":["sh","-c",helper,capture,"{messagesFile}","{conversationId}","{parentConversationId}",
                "{depth}","{isSubagent}","{cwd}","{permissionMode}","{model}","{cacheKey}"],
            "output":"jsonl"
        },
        "models":{"m":{"contextWindow":1_000_000,"capabilities":{"input":["text"],"output":["text"],"tools":true}}}
    });
    let forked = Forked::new(
        json!({}),
        json!({"guidance":{"enabled":true,"model":"selector/m"}}),
        |ancestor, config| {
            child_with_checkpoint(ancestor, "child");
            seed_guidance_library(config);
            std::fs::write(config.join("providers/selector.json"), provider.to_string()).unwrap();
        },
    )
    .await;
    let cwd = forked.own.cwd().join("child-workspace");
    std::fs::create_dir(&cwd).unwrap();
    let path = cwd.join("lib.rs");
    let mut output = applied_write(path.clone());
    let request: crate::scopes::ScopeRequest = serde_json::from_value(json!({
        "id":"scope-test", "requester":"child", "owner":"root", "path":path,
        "cwd":cwd, "call":output.canonical_call, "status":"applied", "wait":false,
        "created":"", "updated":""
    }))
    .unwrap();
    let tools = forked.own.state.lock().await.tools.clone();
    let mut events = forked.own.subscribe();
    crate::guidance_selector::after_scope_apply(
        forked.own.control.clone(),
        forked.own.gate.clone(),
        tools,
        &request,
        &mut output,
        &CancellationToken::new(),
    )
    .await;

    let selections = forked.own.guidance_selections(Some("child"));
    assert_eq!(selections.len(), 1);
    assert_eq!(selections[0].error, None);
    let id = forked.own.id();
    let captured = std::fs::read_to_string(&capture).unwrap();
    assert_eq!(
        captured.lines().collect::<Vec<_>>(),
        [
            &format!("{id}:child"),
            &format!("{id}:root"),
            "1",
            "true",
            cwd.to_str().unwrap(),
            "yolo",
            "m",
            forked.author("child").cache_identity(),
        ]
    );
    assert_billed(&mut events, "guidance", &id);

    // A legacy continuation could stamp the new provider wire onto a checkpoint
    // that still contained the old HTTP request for the same provider and model.
    forked.own.set_model("selector/m").unwrap();
    let legacy = {
        let mut journal = forked.own.control.journal.lock().unwrap();
        let checkpoint = journal.checkpoint_mut("root").unwrap();
        checkpoint.provider_id = "selector".into();
        checkpoint.config.kind = Some(code_config::ProviderType::Command);
        checkpoint.clone()
    };
    let cwd = forked.own.cwd();
    let mut output = applied_write(cwd.join("lib.rs"));
    {
        let mut state = forked.own.state.lock().await;
        let model = state.model().unwrap();
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let cancel = CancellationToken::new();
        let error = model
            .stream(&legacy.request, &tx, &cancel)
            .await
            .err()
            .unwrap();
        assert_eq!(
            error.message,
            "prepared request wire does not match selected model"
        );
        state.continuing = true;
        state.child_profile = Some(legacy.clone());
        let resumed = state
            .prepare(&model, &legacy.request.offered_tools, &state.history())
            .unwrap();
        let body: Value = serde_json::from_slice(&resumed.body).unwrap();
        assert!(
            body["system"].is_string(),
            "continuation must rebuild for Command"
        );
        state.continuing = false;
        state.child_profile = None;
        crate::guidance_selector::after_write(&state, &mut output, &CancellationToken::new()).await;
    }
    let selections = forked.own.guidance_selections(Some("root"));
    assert_eq!(selections.len(), 1);
    assert_eq!(selections[0].error, None);
    let captured = std::fs::read_to_string(&capture).unwrap();
    assert_eq!(
        captured.lines().collect::<Vec<_>>(),
        [
            &format!("{id}:root"),
            "",
            "0",
            "false",
            cwd.to_str().unwrap(),
            "yolo",
            "m",
            forked.author("root").cache_identity(),
        ]
    );
    let messages = capture.with_extension("messages");
    let messages: Vec<Value> = serde_json::from_slice(&std::fs::read(messages).unwrap()).unwrap();
    let handoff = messages.last().unwrap();
    assert_eq!(handoff["kind"], "user");
    assert!(
        handoff["text"]
            .as_str()
            .unwrap()
            .contains("guidance selector")
    );
    assert_billed(&mut events, "guidance", &id);
    forked.shutdown().await;
}

fn contains(haystack: &[u8], needle: &str) -> bool {
    haystack
        .windows(needle.len())
        .any(|w| w == needle.as_bytes())
}

/// The goal review panel forks the author's checkpoint.
#[tokio::test]
async fn a_goal_review_in_a_session_fork_is_its_own() {
    let forked = Forked::new(json!({}), json!({}), |_, _| {}).await;
    let mut contract = forked.own.control.contract("root");
    contract.acceptance.push(crate::goal::Criterion {
        text: "the work is done".into(),
        ..Default::default()
    });
    forked.own.control.save_contract("root", contract).unwrap();
    let mut events = forked.own.subscribe();
    prepared("goal_review");
    {
        let state = forked.own.state.lock().await;
        // A plain "done" is no verdict; the evaluator ran all the same.
        let _ = crate::goal_review::panel(
            &state,
            &CancellationToken::new(),
            Arc::new(crate::tools::CommitBarrier::default()),
        )
        .await;
    }
    let forks = prepared("goal_review");
    assert!(!forks.is_empty());
    for fork in &forks {
        forked.assert_own(fork, "root");
        assert_shares(&forked.author("root"), fork);
    }
    assert_billed(&mut events, "goal_review", &forked.own.id());
    forked.shutdown().await;
}

/// Best-of-N candidates fork the author's checkpoint.
#[tokio::test]
async fn variations_in_a_session_fork_are_its_own() {
    let forked = Forked::new(json!({}), json!({}), |_, _| {}).await;
    let cwd = forked.own.cwd();
    let op = crate::tools::PreparedOperation::metadata(
        ToolCall {
            id: "w1".into(),
            name: "write".into(),
            arguments: json!({"path":"a.txt", "content":"x"}),
            complete: true,
        },
        cwd.clone(),
        Some(cwd.join("a.txt")),
    );
    let snapshot = forked.own.config.lock().unwrap().clone();
    let mut events = forked.own.subscribe();
    prepared("self_eval");
    // A plain "done" proposes nothing; the candidate ran all the same.
    let _ = crate::variations::select(
        &forked.own.control,
        &snapshot,
        &op,
        2,
        "",
        &[],
        "self_eval",
        &CancellationToken::new(),
    )
    .await;
    let forks = prepared("self_eval");
    assert!(!forks.is_empty());
    for fork in &forks {
        forked.assert_own(fork, "root");
        assert_shares(&forked.author("root"), fork);
    }
    assert_billed(&mut events, "self_eval", &forked.own.id());
    forked.shutdown().await;
}
