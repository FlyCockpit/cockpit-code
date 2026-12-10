//! Compaction forks on command providers: only for helpers that declare and
//! are passed `{toolChoice}` and `{ephemeral}`, and never kept by either side.
use super::fork_tests::{MARKER, Provider, answer, compacted, configured, contains, errors, files};
use crate::{Session, schema::*};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::time::Instant;
use tokio_util::sync::CancellationToken;

/// A helper that keeps its own provider-side conversation, keyed by
/// `{conversationId}`, and records every request in `calls/N/`. It honors
/// `{ephemeral}`; a fork that arrives without the flag leaves `violation`.
/// With a `tool-mode` file it answers forks with a tool call, with a
/// `slow-mode` file it never answers forks or transcript drafts.
const HELPER: &str = r#"cd "$0"
mkdir -p calls; n=$(ls calls | wc -l | tr -d ' '); mkdir "calls/$n"
cp "$1" "calls/$n/messages.json"; cp "$2" "calls/$n/tools.json"; cp "$3" "calls/$n/system.txt"; cp "$8" "calls/$n/delta.json"
printf '%s\n' "$4" "$5" "$6" "$7" "$9" > "calls/$n/args"
fork=; if grep -q "Compaction handoff" "$1"; then fork=1; fi
if [ -n "$fork" ] && [ "$5" != true ]; then touch violation; fi
key=$(printf %s "$6" | cksum | cut -d' ' -f1)
id=$9
if [ "$5" != true ]; then if [ -z "$id" ]; then id="remote-$n"; fi; cat "$8" >> "conversation-$key"; echo "$id" > "remote-$key"; fi
if [ -n "$id" ]; then printf '{"type":"start","model":"m","providerConversationId":"%s"}\n' "$id"; else printf '%s\n' '{"type":"start","model":"m"}'; fi
if [ -n "$fork" ] && [ -f slow-mode ]; then touch fork-started; exec sleep 30; fi
if [ -f slow-mode ] && grep -q "TRANSCRIPT DATA" "$1"; then touch transcript-started; exec sleep 30; fi
if [ -n "$fork" ] && [ -f tool-mode ]; then printf '%s\n' '{"type":"tool_call","id":"c1","name":"shell","arguments":{"command":"touch PWNED"}}' '{"type":"done","stopReason":"tool_use"}'; exit; fi
if [ -n "$fork" ] || grep -q "TRANSCRIPT DATA" "$1"; then printf '%s\n' '{"type":"text","delta":"Objective: keep working\nDecisions and constraints: none\nCompleted work and evidence: turns ran\nFiles and important facts: none\nUnfinished work and next steps: none"}' '{"type":"usage","inputTokens":1000,"outputTokens":5,"cacheReadTokens":990,"contextUsed":777777,"contextWindow":1000000}' '{"type":"done","stopReason":"end_turn"}'; exit; fi
printf '%s\n' '{"type":"text","delta":"done"}' '{"type":"done","stopReason":"end_turn"}'
"#;

/// One request as the helper received it.
struct Call {
    messages: Vec<u8>,
    tools: Vec<u8>,
    system: Vec<u8>,
    delta: Value,
    tool_choice: String,
    ephemeral: String,
    conversation: String,
    cache_key: String,
    remote: String,
}
impl Call {
    fn fork(&self) -> bool {
        contains(&self.messages, MARKER)
    }
    fn transcript(&self) -> bool {
        contains(&self.messages, "TRANSCRIPT DATA")
    }
}

fn calls(work: &Path) -> Vec<Call> {
    let count = std::fs::read_dir(work.join("calls")).map_or(0, |d| d.count());
    (0..count)
        .map(|n| {
            let dir = work.join("calls").join(n.to_string());
            let read = |name: &str| std::fs::read(dir.join(name)).unwrap();
            let args = String::from_utf8(read("args")).unwrap();
            let args: Vec<_> = args.lines().map(str::to_owned).collect();
            Call {
                messages: read("messages.json"),
                tools: read("tools.json"),
                system: read("system.txt"),
                delta: serde_json::from_slice(&read("delta.json")).unwrap(),
                tool_choice: args[0].clone(),
                ephemeral: args[1].clone(),
                conversation: args[2].clone(),
                cache_key: args[3].clone(),
                remote: args[4].clone(),
            }
        })
        .collect()
}

/// A session whose command provider runs `HELPER` in `work`.
fn helper_session(
    work: &Path,
    history: &str,
    features: Value,
    argv: &[&str],
) -> (tempfile::TempDir, Session) {
    let mut command = vec!["sh", "-c", HELPER, work.to_str().unwrap()];
    command.extend(argv);
    let command = json!({"argv":command,"output":"jsonl","history":history,"features":features});
    configured("command", "", 1_000_000, "m", json!({"command":command}))
}

/// Every value the helper needs to tell a fork, in `HELPER`'s positions.
const PASSED: [&str; 9] = [
    "{messagesFile}",
    "{toolsFile}",
    "{systemPromptFile}",
    "{toolChoice}",
    "{ephemeral}",
    "{conversationId}",
    "{cacheKey}",
    "{deltaFile}",
    "{providerConversationId}",
];

/// Files below `dir` whose names start with one of `prefixes`, as bytes.
fn state(dir: &Path, prefixes: &[&str]) -> Vec<(PathBuf, Vec<u8>)> {
    let mut found = files(dir);
    found.retain(|(path, _)| {
        let name = path.file_name().unwrap().to_string_lossy();
        prefixes.iter().any(|p| name.starts_with(p))
            || path
                .components()
                .any(|c| c.as_os_str() == "command-conversations")
    });
    found.sort();
    found
}

#[tokio::test]
async fn command_helpers_without_both_features_compact_through_the_transcript() {
    let both = json!(["toolChoice", "ephemeral"]);
    let mut unpassed = PASSED;
    unpassed[4] = "no-ephemeral";
    for (features, argv) in [
        (Value::Null, PASSED),
        (json!(["toolChoice"]), PASSED),
        (both.clone(), unpassed),
    ] {
        let work = tempfile::tempdir().unwrap();
        let (_dir, session) = helper_session(work.path(), "full", features.clone(), &argv);
        assert_eq!(errors(session.send("start")).await, Vec::<String>::new());
        assert_eq!(errors(session.compact(None)).await, Vec::<String>::new());
        assert!(compacted(&session), "{features}");
        let calls = calls(work.path());
        assert!(calls.iter().any(Call::transcript), "{features}");
        assert!(!calls.iter().any(Call::fork), "{features}");
        assert!(calls.iter().all(|c| c.ephemeral != "true"), "{features}");
        session.shutdown().await.unwrap();
    }
}

#[tokio::test]
async fn command_fork_repeats_the_last_request_with_tool_choice_none() {
    let work = tempfile::tempdir().unwrap();
    let features = json!(["toolChoice", "ephemeral"]);
    let (_dir, session) = helper_session(work.path(), "full", features, &PASSED);
    for turn in ["first TURN-1", "second TURN-2"] {
        assert_eq!(errors(session.send(turn)).await, Vec::<String>::new());
    }
    assert_eq!(errors(session.compact(None)).await, Vec::<String>::new());
    assert!(compacted(&session));
    let calls = calls(work.path());
    assert_eq!(
        calls.len(),
        3,
        "two turns and one fork, no transcript draft"
    );
    let (last, fork) = (&calls[1], &calls[2]);
    assert!(fork.fork() && !last.fork() && !calls.iter().any(Call::transcript));
    // Everything the helper builds its upstream request from is the last turn's.
    assert_eq!(fork.tools, last.tools);
    assert!(fork.tools.len() > 2);
    assert_eq!(fork.system, last.system);
    assert_eq!(
        (&fork.conversation, &fork.cache_key),
        (&last.conversation, &last.cache_key)
    );
    assert!(
        fork.messages
            .starts_with(&last.messages[..last.messages.len() - 1])
    );
    // ...grown by the reply since and the handoff, as one user message.
    let grown: Vec<Value> = serde_json::from_slice(&fork.messages).unwrap();
    let before: Vec<Value> = serde_json::from_slice(&last.messages).unwrap();
    assert_eq!(grown.len(), before.len() + 2);
    assert_eq!(grown[before.len()]["kind"], "assistant");
    assert_eq!(grown[before.len() + 1]["kind"], "user");
    // Only the choice and the ephemeral flag differ.
    assert_eq!(
        (last.tool_choice.as_str(), last.ephemeral.as_str()),
        ("auto", "")
    );
    assert_eq!(
        (fork.tool_choice.as_str(), fork.ephemeral.as_str()),
        ("none", "true")
    );
    assert!(!work.path().join("violation").exists());
    session.shutdown().await.unwrap();
}

#[tokio::test]
async fn command_fork_leaves_both_conversations_unchanged() {
    let work = tempfile::tempdir().unwrap();
    let features = json!(["toolChoice", "ephemeral"]);
    let (dir, session) = helper_session(work.path(), "latest", features, &PASSED);
    for turn in ["first TURN-1", "second TURN-2"] {
        assert_eq!(errors(session.send(turn)).await, Vec::<String>::new());
    }
    let helper = || state(work.path(), &["conversation-", "remote-"]);
    let engine = || state(&dir.path().join("data"), &[]);
    let (helper_before, engine_before) = (helper(), engine());
    assert_eq!(helper_before.len(), 2);
    assert_eq!(engine_before.len(), 1);
    let mut events = session.compact(None);
    let mut meters = vec![];
    while let Some(event) = events.recv().await {
        match event {
            EngineEvent::Context { meter } => meters.push(meter.used),
            EngineEvent::Error { error } => panic!("{}", error.message),
            EngineEvent::TurnEnd { .. } => break,
            _ => {}
        }
    }
    // The fork's reply (which reports 777777) set no context meter: only
    // the conversation's own turns report a latest helper's context.
    assert!(!meters.contains(&777777), "{meters:?}");
    assert!(compacted(&session));
    // Neither the helper's conversation nor the engine's cursor moved.
    assert!(helper() == helper_before);
    assert!(engine() == engine_before);
    assert!(!work.path().join("violation").exists());
    let calls = calls(work.path());
    let (last, fork) = (&calls[1], &calls[2]);
    assert!(fork.fork() && !calls.iter().any(Call::transcript));
    // The fork resumed the author's remote conversation with only its handoff
    // as new input (the helper already owns its own last reply).
    assert_eq!(last.remote, "remote-0");
    assert_eq!(fork.remote, last.remote);
    assert_eq!(fork.delta.as_array().unwrap().len(), 1);
    assert!(fork.delta[0]["text"].as_str().unwrap().contains(MARKER));
    assert_eq!(
        (fork.tool_choice.as_str(), fork.ephemeral.as_str()),
        ("none", "true")
    );
    // The conversation goes on after the compaction.
    assert_eq!(errors(session.send("third")).await, Vec::<String>::new());
    session.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_command_fork_that_calls_a_tool_falls_back() {
    let work = tempfile::tempdir().unwrap();
    std::fs::write(work.path().join("tool-mode"), "").unwrap();
    let features = json!(["toolChoice", "ephemeral"]);
    let (dir, session) = helper_session(work.path(), "full", features, &PASSED);
    assert_eq!(errors(session.send("start")).await, Vec::<String>::new());
    let mut events = session.compact(None);
    while let Some(event) = events.recv().await {
        // The attempted calls never reach the frontend.
        assert!(!matches!(
            event,
            EngineEvent::ToolCallDelta { .. } | EngineEvent::Error { .. }
        ));
        if matches!(event, EngineEvent::TurnEnd { .. }) {
            break;
        }
    }
    assert!(compacted(&session));
    let calls = calls(work.path());
    assert_eq!(calls.iter().filter(|c| c.fork()).count(), 2);
    assert!(calls.iter().any(Call::transcript));
    session.shutdown().await.unwrap();
    let journal: String = files(dir.path())
        .iter()
        .map(|(_, bytes)| String::from_utf8_lossy(bytes).into_owned())
        .collect();
    assert_eq!(journal.matches("fork: draft invoked tools").count(), 2);
    // The call was never dispatched.
    assert!(!dir.path().join("PWNED").exists() && !work.path().join("PWNED").exists());
}

/// A cancelled fork stops the compaction, as on HTTP wires: a command
/// answers cancellation with a cancelled completion, never a rejected draft.
#[tokio::test]
async fn a_cancelled_command_fork_stops_the_compaction() {
    let work = tempfile::tempdir().unwrap();
    std::fs::write(work.path().join("slow-mode"), "").unwrap();
    let features = json!(["toolChoice", "ephemeral"]);
    let (dir, session) = helper_session(work.path(), "full", features, &PASSED);
    assert_eq!(errors(session.send("start")).await, Vec::<String>::new());
    let mut events = session.compact(None);
    let started = Instant::now();
    while !work.path().join("fork-started").exists() {
        assert!(started.elapsed().as_secs() < 30, "the fork never started");
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    session.cancel();
    while let Some(event) = events.recv().await {
        if matches!(event, EngineEvent::TurnEnd { .. }) {
            break;
        }
    }
    assert!(!compacted(&session));
    let calls = calls(work.path());
    assert_eq!(calls.iter().filter(|c| c.fork()).count(), 1);
    assert!(!calls.iter().any(Call::transcript));
    session.shutdown().await.unwrap();
    for (path, bytes) in files(dir.path()) {
        assert!(!contains(&bytes, "fork: "), "{}", path.display());
    }
}

/// Cancelling a transcript draft on a command provider stops it too.
#[tokio::test]
async fn a_cancelled_command_transcript_draft_stops_the_compaction() {
    let work = tempfile::tempdir().unwrap();
    std::fs::write(work.path().join("slow-mode"), "").unwrap();
    let (dir, session) = helper_session(work.path(), "full", Value::Null, &PASSED);
    assert_eq!(errors(session.send("start")).await, Vec::<String>::new());
    let mut events = session.compact(None);
    let started = Instant::now();
    while !work.path().join("transcript-started").exists() {
        assert!(started.elapsed().as_secs() < 30, "the draft never started");
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    session.cancel();
    while let Some(event) = events.recv().await {
        if matches!(event, EngineEvent::TurnEnd { .. }) {
            break;
        }
    }
    assert!(!compacted(&session));
    assert_eq!(
        calls(work.path()).iter().filter(|c| c.transcript()).count(),
        1
    );
    session.shutdown().await.unwrap();
    for (path, bytes) in files(dir.path()) {
        assert!(!contains(&bytes, "completion status"), "{}", path.display());
    }
}

/// A `history: latest` helper resumes its own conversation or does not fork:
/// without the engine's cursor there is nothing to resume, and a fork would
/// have to start a conversation it must not keep.
#[tokio::test]
async fn a_latest_helper_without_a_conversation_to_resume_uses_the_transcript() {
    let work = tempfile::tempdir().unwrap();
    let features = json!(["toolChoice", "ephemeral"]);
    let (dir, session) = helper_session(work.path(), "latest", features, &PASSED);
    assert_eq!(errors(session.send("start")).await, Vec::<String>::new());
    // What the fork would send: the author's request as an ephemeral one.
    let (model, fork) = {
        let state = session.state.lock().await;
        let mut fork = state
            .control
            .journal
            .lock()
            .unwrap()
            .checkpoint("root")
            .unwrap()
            .request
            .clone();
        fork.command_context = state.command_context(&state.model().unwrap());
        fork.command_context.ephemeral = true;
        (state.model().unwrap(), fork)
    };
    assert!(model.command_resumes(&fork));
    std::fs::remove_dir_all(dir.path().join("data/command-conversations")).unwrap();
    assert!(!model.command_resumes(&fork));
    assert_eq!(errors(session.compact(None)).await, Vec::<String>::new());
    assert!(compacted(&session));
    let calls = calls(work.path());
    assert!(!calls.iter().any(Call::fork));
    assert!(calls.iter().any(Call::transcript));
    session.shutdown().await.unwrap();
}

/// The bundled helper, `examples/command-provider/openai_compatible.py`,
/// in front of a chat server that caches prompts like OpenAI's.
fn reference_session(
    base: &str,
    state_dir: &Path,
    audit: &Path,
    history: &str,
    features: Value,
    window: u64,
) -> (tempfile::TempDir, Session) {
    let helper = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../examples/command-provider/openai_compatible.py");
    let mut argv = vec![
        json!("python3"),
        json!(helper),
        json!("--model"),
        json!("{model}"),
        json!("--system"),
        json!("@{systemPromptFile}"),
        json!("--tools"),
        json!("{toolsFile}"),
        json!("--conversation-id"),
        json!("{conversationId}"),
        json!("--tool-choice"),
        json!("{toolChoice}"),
        json!("{ephemeral?--ephemeral}"),
    ];
    if history == "latest" {
        argv.extend([
            json!("--delta"),
            json!("{deltaFile}"),
            json!("--state-dir"),
            json!(state_dir),
            json!("--provider-conversation-id"),
            json!("{providerConversationId}"),
        ]);
    } else {
        argv.extend([json!("--messages"), json!("{messagesFile}")]);
    }
    let env = json!({"OPENAI_BASE_URL":base,"OPENAI_API_KEY":"fake-key-for-a-local-server","COMMAND_PROVIDER_AUDIT":audit});
    let command =
        json!({"argv":argv,"output":"jsonl","history":history,"env":env,"features":features});
    configured("command", "", window, "m", json!({"command":command}))
}

fn compaction_usage(dir: &Path) -> Vec<UsageRecord> {
    crate::sessions::usage_records(&dir.join("data"))
        .into_iter()
        .map(|(_, usage)| usage)
        .filter(|usage| usage.kind == "compaction")
        .collect()
}

#[tokio::test]
async fn the_reference_helper_forks_compaction() {
    let helper = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../examples/command-provider/openai_compatible.py");
    let discovered = std::process::Command::new("python3")
        .arg(&helper)
        .arg("--discover")
        .output()
        .unwrap();
    let discovered: Value = serde_json::from_slice(&discovered.stdout).unwrap();
    assert_eq!(discovered["features"], json!(code_config::FORK_FEATURES));
    for history in ["full", "latest"] {
        let server = Provider::start("openai-chat", answer).await;
        let work = tempfile::tempdir().unwrap();
        let (state_dir, audit) = (work.path().join("state"), work.path().join("audit.jsonl"));
        let (dir, session) = reference_session(
            &server.base,
            &state_dir,
            &audit,
            history,
            discovered["features"].clone(),
            1_000_000,
        );
        for turn in ["first TURN-1", "second TURN-2"] {
            assert_eq!(
                errors(session.send(turn)).await,
                Vec::<String>::new(),
                "{history}"
            );
        }
        let kept = files(&state_dir);
        assert_eq!(kept.len(), usize::from(history == "latest"), "{history}");
        assert_eq!(
            errors(session.compact(None)).await,
            Vec::<String>::new(),
            "{history}"
        );
        assert!(compacted(&session), "{history}");
        // The helper kept nothing of the fork.
        assert!(files(&state_dir) == kept, "{history}");
        let sent = server.sent();
        assert_eq!(sent.len(), 3, "{history}: two turns and one fork");
        let body = |n: usize| serde_json::from_slice::<Value>(&sent[n].body).unwrap();
        let (last, fork) = (body(1), body(2));
        assert!(contains(&sent[2].body, MARKER), "{history}");
        assert_eq!(last["tool_choice"], "auto", "{history}");
        assert_eq!(fork["tool_choice"], "none", "{history}");
        assert_eq!(fork["tools"], last["tools"], "{history}");
        let (grown, before) = (
            fork["messages"].as_array().unwrap(),
            last["messages"].as_array().unwrap(),
        );
        assert_eq!(&grown[..before.len()], before.as_slice(), "{history}");
        assert_eq!(grown.len(), before.len() + 2, "{history}");
        // The server served the fork from its cache, the helper reported
        // that, and it reached the session's usage record.
        assert!(sent[2].cached * 10 > sent[2].input * 9, "{history}");
        let usage = compaction_usage(dir.path());
        assert_eq!(usage.len(), 1, "{history}");
        assert_eq!(
            usage[0].tokens.cache_read_tokens,
            Some(sent[2].cached),
            "{history}"
        );
        assert_eq!(
            usage[0].tokens.input_tokens,
            Some(sent[2].input),
            "{history}"
        );
        let audit: Vec<Value> = std::fs::read_to_string(&audit)
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(audit[2]["ephemeral"], true, "{history}");
        assert_eq!(audit[2]["toolChoice"], "none", "{history}");
        assert_eq!(audit[1]["ephemeral"], false, "{history}");
        assert_eq!(
            audit[2]["conversationId"], audit[1]["conversationId"],
            "{history}"
        );
        if history == "latest" {
            assert_eq!(
                audit[2]["previousProviderConversationId"],
                audit[1]["providerConversationId"]
            );
        }
        session.shutdown().await.unwrap();
    }
}

/// A `history: latest` reference helper that lost its saved conversation
/// refuses the ephemeral fork rather than summarize the handoff alone, and
/// compaction drafts from the transcript.
#[tokio::test]
async fn the_reference_helper_refuses_a_fork_it_cannot_resume() {
    let server = Provider::start("openai-chat", answer).await;
    let work = tempfile::tempdir().unwrap();
    let (state_dir, audit) = (work.path().join("state"), work.path().join("audit.jsonl"));
    let features = json!(code_config::FORK_FEATURES);
    let (_dir, session) = reference_session(
        &server.base,
        &state_dir,
        &audit,
        "latest",
        features,
        1_000_000,
    );
    assert_eq!(
        errors(session.send("first TURN-1")).await,
        Vec::<String>::new()
    );
    std::fs::remove_dir_all(&state_dir).unwrap();
    let before = server.sent().len();
    assert_eq!(errors(session.compact(None)).await, Vec::<String>::new());
    assert!(compacted(&session));
    let sent = &server.sent()[before..];
    assert!(!sent.iter().any(|s| contains(&s.body, MARKER)));
    assert!(sent.iter().any(|s| contains(&s.body, "TRANSCRIPT DATA")));
    // The refusal kept nothing either (the transcript draft keeps its own).
    for (path, bytes) in files(&state_dir) {
        assert!(!contains(&bytes, MARKER), "{}", path.display());
    }
    session.shutdown().await.unwrap();
    // The refusal, as the helper process reports it: one protocol error and
    // a failing exit, before any upstream call (none is reachable here).
    let helper = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../examples/command-provider/openai_compatible.py");
    let scratch = tempfile::tempdir().unwrap();
    let file = |name: &str| {
        let path = scratch.path().join(name);
        std::fs::write(&path, "[]").unwrap();
        path
    };
    let (delta, tools) = (file("delta.json"), file("tools.json"));
    let run = |args: &[&std::ffi::OsStr], key: bool| {
        let mut command = std::process::Command::new("python3");
        command
            .arg(&helper)
            .args(args)
            .env_remove("OPENAI_API_KEY")
            .env_remove("OPENROUTER_API_KEY");
        command.env("OPENAI_BASE_URL", "http://127.0.0.1:9");
        if key {
            command.env("OPENAI_API_KEY", "fake-key-for-a-local-server");
        }
        command.output().unwrap()
    };
    let refused = run(
        &[
            "--model".as_ref(),
            "m".as_ref(),
            "--tools".as_ref(),
            tools.as_os_str(),
            "--delta".as_ref(),
            delta.as_os_str(),
            "--state-dir".as_ref(),
            scratch.path().join("state").as_os_str(),
            "--provider-conversation-id".as_ref(),
            "gone".as_ref(),
            "--tool-choice".as_ref(),
            "none".as_ref(),
            "--ephemeral".as_ref(),
        ],
        true,
    );
    // Without a key the helper reports that, the same way.
    let unauthorized = run(
        &[
            "--model".as_ref(),
            "m".as_ref(),
            "--messages".as_ref(),
            "[]".as_ref(),
        ],
        false,
    );
    for (output, kind) in [(refused, "bad_request"), (unauthorized, "auth")] {
        let stdout = String::from_utf8(output.stdout).unwrap();
        let event: Value = serde_json::from_str(stdout.trim()).unwrap();
        assert_eq!(
            (event["type"].as_str(), event["kind"].as_str()),
            (Some("error"), Some(kind))
        );
        assert_eq!(output.status.code(), Some(1));
        assert!(!String::from_utf8_lossy(&output.stderr).contains("Traceback"));
    }
    assert!(!scratch.path().join("state").exists());
}

/// Cached-input share and wall time of compacting one long session through
/// the reference helper, by transcript (a helper without the features) and
/// by fork. Cached tokens are what the helper reported (`cacheReadTokens`)
/// and the session recorded. A measurement, not a check:
/// `cargo test -p code-engine measure_command_compaction_cache -- --ignored --nocapture`.
#[tokio::test]
#[ignore]
async fn measure_command_compaction_cache() {
    for features in [Value::Null, json!(code_config::FORK_FEATURES)] {
        let server = Provider::start("openai-chat", answer).await;
        let work = tempfile::tempdir().unwrap();
        let (state_dir, audit) = (work.path().join("state"), work.path().join("audit.jsonl"));
        // About 48k tokens of conversation: near the usual 80% threshold.
        let (dir, session) = reference_session(
            &server.base,
            &state_dir,
            &audit,
            "full",
            features.clone(),
            60_000,
        );
        for n in 0..40 {
            let text = format!("turn {n}: {}", format!("fact-{n} ").repeat(400));
            assert_eq!(errors(session.send(text)).await, Vec::<String>::new());
        }
        let before = server.sent().len();
        let mut state = session.state.lock().await;
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let start = Instant::now();
        crate::compact(&mut state, None, false, &tx, &CancellationToken::new())
            .await
            .unwrap();
        let elapsed = start.elapsed();
        drop(state);
        assert!(compacted(&session));
        let usage = compaction_usage(dir.path());
        let input: u64 = usage.iter().filter_map(|u| u.tokens.input_tokens).sum();
        let cached: u64 = usage
            .iter()
            .filter_map(|u| u.tokens.cache_read_tokens)
            .sum();
        let prefill: u64 = server.sent()[before..]
            .iter()
            .map(|s| 10 * (s.input - s.cached) + s.cached)
            .sum();
        println!(
            "MEASURE wire=command(reference helper, openai-chat upstream) path={} requests={} input_tokens={input} cached_tokens={cached} uncached_tokens={} cached_share={:.1}% modeled_prefill_ms={} compaction_wall_ms={}",
            if features.is_null() {
                "transcript"
            } else {
                "fork"
            },
            usage.len(),
            input - cached,
            cached as f64 * 100.0 / input.max(1) as f64,
            prefill / 1000,
            elapsed.as_millis()
        );
        session.shutdown().await.unwrap();
    }
}
