//! Compaction forks across wires, on local servers that report prompt-cache use.
use crate::{Session, schema::*};
use serde_json::{Value, json};
use std::{
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio_util::sync::CancellationToken;

const HTTP_WIRES: [&str; 3] = ["openai-chat", "openai-responses", "anthropic"];
pub(crate) const MARKER: &str = "Compaction handoff.";
const HANDOFF: &str = "Objective: keep working\nDecisions and constraints: none\nCompleted work and evidence: turns ran\nFiles and important facts: none\nUnfinished work and next steps: none";

/// What the server answers a request with.
#[derive(Clone, Copy, PartialEq)]
pub(crate) enum Reply {
    Text(&'static str),
    Tool,
    Reject,
    TooLarge,
    /// Refused with the model's context limit, in tokens.
    Window(u64),
    /// Cut off at the output limit.
    Cut,
}

/// A provider on one wire that caches prompts like the real ones: input
/// already sent as the prefix of an earlier request is reported as cached.
/// OpenAI does not render `tool_choice` into the prompt; Anthropic does
/// (ahead of the messages), so there it is part of the compared bytes.
/// Prefill takes a modeled 10µs per uncached and 1µs per cached token, which is
/// only counted: every request is answered at once.
pub(crate) struct Provider {
    pub(crate) base: String,
    log: Arc<Mutex<Vec<Sent>>>,
}
#[derive(Clone)]
pub(crate) struct Sent {
    pub(crate) body: Vec<u8>,
    pub(crate) input: u64,
    pub(crate) cached: u64,
    /// Modeled prefill time.
    micros: u64,
}

impl Provider {
    pub(crate) async fn start(wire: &'static str, answer: fn(&str) -> Reply) -> Self {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let log: Arc<Mutex<Vec<Sent>>> = Arc::default();
        let kept = log.clone();
        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                let Some(body) = read_body(&mut socket).await else {
                    continue;
                };
                let text = String::from_utf8_lossy(&body).into_owned();
                let prompt = prompt(wire, &body);
                let (input, cached) = {
                    let mut log = kept.lock().unwrap();
                    let shared = log
                        .iter()
                        .map(|s| common(&prompt, &self::prompt(wire, &s.body)))
                        .max()
                        .unwrap_or(0);
                    let (input, cached) = (prompt.len() as u64 / 4, shared as u64 / 4);
                    let micros = 10 * (input - cached) + cached;
                    log.push(Sent {
                        body: body.clone(),
                        input,
                        cached,
                        micros,
                    });
                    (input, cached)
                };
                let (status, reply) = match answer(&text) {
                    Reply::Reject => (400, json!({"error":{"message":"no"}}).to_string()),
                    Reply::Window(limit) => (400, json!({"error":{"message":format!("This model's maximum context length is {limit} tokens. Please reduce the length of the messages or completion.")}}).to_string()),
                    Reply::TooLarge => (413, json!({"error":{"message":"too large"}}).to_string()),
                    reply => (200, stream(wire, reply, input, cached)),
                };
                let head = format!(
                    "HTTP/1.1 {status} X\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    reply.len()
                );
                let _ = socket.write_all((head + &reply).as_bytes()).await;
            }
        });
        Self { base, log }
    }
    pub(crate) fn sent(&self) -> Vec<Sent> {
        self.log.lock().unwrap().clone()
    }
}

/// The bytes a provider's prompt cache keys on.
fn prompt(wire: &str, body: &[u8]) -> Vec<u8> {
    let mut bytes = body.to_vec();
    if wire != "anthropic" {
        for choice in [
            &br#","tool_choice":"none""#[..],
            br#","tool_choice":"auto""#,
        ] {
            if let Some(at) = bytes.windows(choice.len()).position(|w| w == choice) {
                bytes.drain(at..at + choice.len());
            }
        }
    }
    bytes
}

fn common(a: &[u8], b: &[u8]) -> usize {
    a.iter().zip(b).take_while(|(x, y)| x == y).count()
}

async fn read_body(socket: &mut tokio::net::TcpStream) -> Option<Vec<u8>> {
    let mut bytes = Vec::new();
    let mut chunk = [0; 65536];
    let head = loop {
        if let Some(end) = bytes.windows(4).position(|w| w == b"\r\n\r\n") {
            break end + 4;
        }
        match socket.read(&mut chunk).await {
            Ok(0) | Err(_) => return None,
            Ok(n) => bytes.extend_from_slice(&chunk[..n]),
        }
    };
    let length: usize = String::from_utf8_lossy(&bytes[..head])
        .lines()
        .find_map(|l| {
            l.to_ascii_lowercase()
                .strip_prefix("content-length:")?
                .trim()
                .parse()
                .ok()
        })?;
    while bytes.len() < head + length {
        match socket.read(&mut chunk).await {
            Ok(0) | Err(_) => return None,
            Ok(n) => bytes.extend_from_slice(&chunk[..n]),
        }
    }
    Some(bytes[head..head + length].to_vec())
}

/// One streamed reply in `wire`'s shape, with usage that names the cached input.
fn stream(wire: &str, reply: Reply, input: u64, cached: u64) -> String {
    let frames: Vec<Value> = match (wire, reply) {
        ("anthropic", Reply::Tool) => vec![
            json!({"type":"message_start","message":{"usage":{"input_tokens":input - cached,"cache_read_input_tokens":cached}}}),
            json!({"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"toolu_1","name":"shell","input":{}}}),
            json!({"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":"{\"command\":\"touch PWNED\"}"}}),
            json!({"type":"content_block_stop","index":0}),
            json!({"type":"message_delta","delta":{"stop_reason":"tool_use"},"usage":{"output_tokens":5}}),
            json!({"type":"message_stop"}),
        ],
        ("anthropic", Reply::Text(text)) => vec![
            json!({"type":"message_start","message":{"usage":{"input_tokens":input - cached,"cache_read_input_tokens":cached}}}),
            json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}),
            json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":text}}),
            json!({"type":"content_block_stop","index":0}),
            json!({"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":5}}),
            json!({"type":"message_stop"}),
        ],
        ("openai-chat", Reply::Cut) => vec![
            json!({"choices":[{"index":0,"delta":{"content":"Objective: half"}}]}),
            json!({"choices":[{"index":0,"delta":{},"finish_reason":"length"}]}),
        ],
        ("openai-chat", Reply::Text(text)) => vec![
            json!({"choices":[{"index":0,"delta":{"content":text}}]}),
            json!({"choices":[{"index":0,"delta":{},"finish_reason":"stop"}],"usage":{"prompt_tokens":input,"prompt_tokens_details":{"cached_tokens":cached},"completion_tokens":5}}),
        ],
        ("openai-responses", Reply::Text(text)) => vec![
            json!({"type":"response.output_text.delta","output_index":0,"delta":text}),
            json!({"type":"response.completed","response":{"status":"completed","output":[{"type":"message","content":[{"type":"output_text","text":text}]}],"usage":{"input_tokens":input,"input_tokens_details":{"cached_tokens":cached},"output_tokens":5}}}),
        ],
        _ => unreachable!("no such reply"),
    };
    let mut out: String = frames.iter().map(|f| format!("data: {f}\n\n")).collect();
    if wire == "openai-chat" {
        out.push_str("data: [DONE]\n\n");
    }
    out
}

/// Forks and transcript drafts get the handoff; every turn ends with "done".
pub(crate) fn answer(request: &str) -> Reply {
    if request.contains(MARKER) || request.contains("TRANSCRIPT DATA") {
        Reply::Text(HANDOFF)
    } else {
        Reply::Text("done")
    }
}

fn session(wire: &str, base: &str) -> (tempfile::TempDir, Session) {
    session_with(wire, base, 1_000_000)
}

fn session_with(wire: &str, base: &str, window: u64) -> (tempfile::TempDir, Session) {
    configured(wire, base, window, "m", json!({}))
}

/// A session on `p/<name>`, with `extra` merged into the provider.
pub(crate) fn configured(
    wire: &str,
    base: &str,
    window: u64,
    name: &str,
    extra: Value,
) -> (tempfile::TempDir, Session) {
    let models = json!({name:{"contextWindow":window,"capabilities":{"input":["text"],"output":["text"],"tools":true}}});
    let mut provider = if wire == "command" {
        json!({"type":"command","command":{"argv":["sh","-c",COMMAND,base,"{messagesFile}"],"output":"jsonl"},"models":models})
    } else {
        json!({"type":wire,"baseUrl":base,"models":models})
    };
    for (key, value) in extra.as_object().unwrap() {
        provider[key] = value.clone();
    }
    let config = json!({"defaultModel":format!("p/{name}"),"permissions":{"mode":"yolo"}});
    let (dir, store) = crate::test_support::store(config);
    let providers = store.directories().config.join("providers");
    std::fs::create_dir_all(&providers).unwrap();
    std::fs::write(providers.join("p.json"), provider.to_string()).unwrap();
    let store = code_config::ConfigStore::load(store.directories()).unwrap();
    let session = Session::create(
        store,
        dir.path().canonicalize().unwrap(),
        Default::default(),
    )
    .unwrap();
    // A named session makes no title requests.
    session.rename("t").unwrap();
    (dir, session)
}

pub(crate) async fn errors(
    mut events: tokio::sync::mpsc::UnboundedReceiver<EngineEvent>,
) -> Vec<String> {
    let mut errors = vec![];
    while let Some(event) = events.recv().await {
        match event {
            EngineEvent::Error { error } => errors.push(error.message),
            EngineEvent::TurnEnd { .. } => break,
            _ => {}
        }
    }
    errors
}

fn history(session: &Session) -> Vec<HistoryEvent> {
    session.control.journal.lock().unwrap().histories["root"].clone()
}

pub(crate) fn compacted(session: &Session) -> bool {
    history(session)
        .iter()
        .any(|e| matches!(e, HistoryEvent::Compaction { summary } if summary.contains(HANDOFF)))
}

/// How long the session's one compaction took: the journal says when root began
/// to compact and when it ran on.
pub(crate) fn compaction_time(session: &Session) -> Duration {
    let dir = session.control.journal.lock().unwrap().dir.clone();
    let contexts = crate::sessions::read_contexts(&dir).unwrap();
    let mut states = contexts["root"].values().flatten().filter_map(|e| {
        let HistoryEvent::AgentState { agent } = &e.event else {
            return None;
        };
        let at = chrono::DateTime::parse_from_rfc3339(&e.ts).unwrap();
        Some((agent.status.as_str(), at))
    });
    let (_, began) = states.find(|(status, _)| *status == "compacting").unwrap();
    let (_, ended) = states.find(|(status, _)| *status == "running").unwrap();
    (ended - began).to_std().unwrap()
}

pub(crate) fn contains(haystack: &[u8], needle: &str) -> bool {
    haystack
        .windows(needle.len())
        .any(|w| w == needle.as_bytes())
}

/// Every file below `dir`, as bytes.
pub(crate) fn files(dir: &std::path::Path) -> Vec<(std::path::PathBuf, Vec<u8>)> {
    let mut out = vec![];
    for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let path = entry.path();
        if path.is_dir() {
            out.extend(files(&path));
        } else if let Ok(bytes) = std::fs::read(&path) {
            out.push((path, bytes));
        }
    }
    out
}

#[tokio::test]
async fn fork_keeps_the_last_turns_bytes_on_every_http_wire() {
    for wire in HTTP_WIRES {
        let server = Provider::start(wire, answer).await;
        let (_dir, session) = session(wire, &server.base);
        for turn in ["first TURN-1", "second TURN-2"] {
            assert_eq!(
                errors(session.send(turn)).await,
                Vec::<String>::new(),
                "{wire}"
            );
        }
        let checkpoint = session
            .control
            .journal
            .lock()
            .unwrap()
            .checkpoint("root")
            .unwrap()
            .clone();
        let focus = "FOCUS-XYZ".to_owned();
        assert_eq!(
            errors(session.compact(Some(focus))).await,
            Vec::<String>::new(),
            "{wire}"
        );
        assert!(compacted(&session), "{wire}");
        let sent = server.sent();
        let fork_at = sent.iter().position(|s| contains(&s.body, MARKER)).unwrap();
        let fork = &sent[fork_at].body;
        // The last real request, exactly as it went out.
        let last = sent[..fork_at]
            .iter()
            .rev()
            .find(|s| contains(&s.body, "TURN-2"))
            .unwrap();
        assert!(
            last.body.starts_with(checkpoint.request.author_prefix()),
            "{wire}"
        );
        let author = &last.body[..last.body.len() - 2];
        let fork_text = String::from_utf8(fork.clone()).unwrap();
        if wire == "anthropic" {
            // Every byte of the prefix, tool choice and cache markers included.
            assert!(fork.starts_with(author), "{wire}");
            assert!(
                fork_text.contains(r#""tool_choice":{"type":"auto"}"#),
                "{wire}"
            );
            let body: Value = serde_json::from_slice(fork).unwrap();
            let handoff = body["messages"].as_array().unwrap().last().unwrap();
            assert!(handoff.to_string().contains(MARKER), "{wire}");
            assert!(!handoff.to_string().contains("cache_control"), "{wire}");
            assert!(body["cache_control"].is_object(), "{wire}");
            assert!(body["system"][0]["cache_control"].is_object(), "{wire}");
        } else {
            // Only the tool choice differs: tools stay, calls are turned off.
            // The request's own choice is the last one before the history.
            let at = fork_text.rfind(r#""tool_choice":"none""#).unwrap();
            let restored = format!(
                "{}\"tool_choice\":\"auto\"{}",
                &fork_text[..at],
                &fork_text[at + r#""tool_choice":"none""#.len()..]
            );
            assert!(restored.as_bytes().starts_with(author), "{wire}");
            assert_ne!(restored, fork_text, "{wire}");
        }
        let body: Value = serde_json::from_slice(fork).unwrap();
        assert!(!body["tools"].as_array().unwrap().is_empty(), "{wire}");
        assert!(fork_text.contains("FOCUS-XYZ"), "{wire}");
        // The fork served: no transcript draft followed, and its input was cached.
        assert!(
            !sent.iter().any(|s| contains(&s.body, "TRANSCRIPT DATA")),
            "{wire}"
        );
        assert!(
            sent[fork_at].cached * 10 >= sent[fork_at].input * 9,
            "{wire}"
        );
        assert!(
            sent.iter().all(|s| !contains(&s.body, r#""tools":[]"#)),
            "{wire}"
        );
        session.shutdown().await.unwrap();
    }
}

#[tokio::test]
async fn fork_never_persists_its_request_or_reply() {
    let server = Provider::start("openai-chat", answer).await;
    let (dir, session) = session("openai-chat", &server.base);
    assert_eq!(errors(session.send("start")).await, Vec::<String>::new());
    let author = || {
        let checkpoint = session
            .control
            .journal
            .lock()
            .unwrap()
            .checkpoint("root")
            .unwrap()
            .clone();
        let last = session.control.last_root_request.lock().unwrap().clone();
        (checkpoint.request.body, last.map(|(_, r)| r.body))
    };
    let before = author();
    assert_eq!(errors(session.compact(None)).await, Vec::<String>::new());
    assert!(compacted(&session));
    // The fork left the author's request where it was.
    assert!(before == author());
    assert_eq!(errors(session.send("again")).await, Vec::<String>::new());
    let sent = server.sent();
    assert_eq!(sent.iter().filter(|s| contains(&s.body, MARKER)).count(), 1);
    // Later requests never carry the handoff instruction.
    assert!(!contains(&sent.last().unwrap().body, MARKER));
    {
        let journal = session.control.journal.lock().unwrap();
        assert!(!contains(
            &journal.checkpoint("root").unwrap().request.body,
            MARKER
        ));
        for events in journal.histories.values() {
            let text = serde_json::to_string(events).unwrap();
            assert!(!text.contains(MARKER), "{text}");
        }
    }
    session.shutdown().await.unwrap();
    for (path, bytes) in files(dir.path()) {
        assert!(!contains(&bytes, MARKER), "{}", path.display());
        assert!(!contains(&bytes, "fork: "), "{}", path.display());
    }
}

#[tokio::test]
async fn a_fork_that_calls_a_tool_is_rejected_and_falls_back() {
    fn tool(request: &str) -> Reply {
        if request.contains(MARKER) {
            Reply::Tool
        } else {
            answer(request)
        }
    }
    let server = Provider::start("anthropic", tool).await;
    let (dir, session) = session("anthropic", &server.base);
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
    let sent = server.sent();
    assert_eq!(sent.iter().filter(|s| contains(&s.body, MARKER)).count(), 2);
    assert!(sent.iter().any(|s| contains(&s.body, "TRANSCRIPT DATA")));
    session.shutdown().await.unwrap();
    let journal: String = files(dir.path())
        .iter()
        .map(|(_, bytes)| String::from_utf8_lossy(bytes).into_owned())
        .collect();
    assert_eq!(journal.matches("fork: draft invoked tools").count(), 2);
    // The call was never dispatched.
    assert!(!journal.contains("toolu_1"));
    assert!(!journal.contains("PWNED"));
}

#[tokio::test]
async fn a_fork_the_provider_rejects_falls_back() {
    fn reject(request: &str) -> Reply {
        if request.contains(MARKER) {
            Reply::Reject
        } else {
            answer(request)
        }
    }
    let server = Provider::start("openai-responses", reject).await;
    let (_dir, session) = session("openai-responses", &server.base);
    assert_eq!(errors(session.send("start")).await, Vec::<String>::new());
    assert_eq!(errors(session.compact(None)).await, Vec::<String>::new());
    assert!(compacted(&session));
    let sent = server.sent();
    assert!(sent.iter().any(|s| contains(&s.body, MARKER)));
    assert!(sent.iter().any(|s| contains(&s.body, "TRANSCRIPT DATA")));
    session.shutdown().await.unwrap();
}

/// Compaction after an overflow, and a fork above the request byte limit,
/// draft from the transcript without trying a fork.
#[tokio::test]
async fn overflow_and_byte_limits_use_the_transcript() {
    for case in ["overflow", "bytes"] {
        let server = Provider::start("openai-chat", answer).await;
        let (_dir, session) = session("openai-chat", &server.base);
        assert_eq!(errors(session.send("start")).await, Vec::<String>::new());
        let limits = &session.control.request_limits;
        if case == "bytes" {
            // Just above the transcript draft, below the conversation.
            let revision = limits.revision("p/m");
            let last = server.sent().last().unwrap().body.len() as u64;
            limits.rejected("p/m", (last + 200) * 4 / 3 + 4, &revision);
        }
        let mut state = session.state.lock().await;
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        crate::compact(
            &mut state,
            None,
            case == "overflow",
            &tx,
            &CancellationToken::new(),
        )
        .await
        .unwrap();
        drop(state);
        assert!(compacted(&session), "{case}");
        let sent = server.sent();
        assert!(!sent.iter().any(|s| contains(&s.body, MARKER)), "{case}");
        let drafts: Vec<Value> = sent
            .iter()
            .filter(|s| contains(&s.body, "TRANSCRIPT DATA"))
            .map(|s| serde_json::from_slice(&s.body).unwrap())
            .collect();
        assert!(!drafts.is_empty(), "{case}");
        // A transcript draft offers no tools, so it carries neither field.
        for draft in drafts {
            assert!(draft.get("tools").is_none() && draft.get("tool_choice").is_none());
        }
        session.shutdown().await.unwrap();
    }
}

/// The fork is compared with what the last request actually sent: a saved
/// Gemini request is rewritten whole when sent, so its fork either starts
/// with those bytes or is not sent at all.
#[tokio::test]
async fn a_saved_request_rewritten_when_sent_never_forks_on_other_bytes() {
    let server = Provider::start("openai-chat", answer).await;
    let (_dir, session) = configured(
        "openai-chat",
        &server.base,
        1_000_000,
        "gemini-x",
        json!({}),
    );
    assert_eq!(errors(session.send("start")).await, Vec::<String>::new());
    // As an earlier build saved it: the criteria status schema not yet
    // lowered for Gemini, which the sender then rewrites the whole body for.
    let legacy = {
        let mut journal = session.control.journal.lock().unwrap();
        let checkpoint = journal.checkpoint_mut("root").unwrap();
        let prefix = String::from_utf8(checkpoint.request.prefix.clone()).unwrap();
        let prefix: Value = serde_json::from_str(&prefix.replace(",\"messages\":", "}")).unwrap();
        let criteria = prefix["tools"].as_array().unwrap().iter();
        let criteria = criteria
            .map(|t| &t["function"])
            .find(|f| f["name"] == "criteria")
            .unwrap();
        let lowered = criteria["parameters"]["properties"]["status"].to_string();
        let old = json!({"type": ["string", "array"], "items": {"type": "string"}}).to_string();
        let mut saved = serde_json::to_value(&checkpoint.request).unwrap();
        saved
            .as_object_mut()
            .unwrap()
            .remove("gemini_schemas_lowered");
        for key in ["prefix", "body"] {
            let text = saved[key].as_str().unwrap();
            assert!(text.contains(&lowered));
            saved[key] = json!(text.replace(&lowered, &old));
        }
        checkpoint.request = serde_json::from_value(saved).unwrap();
        checkpoint.request.clone()
    };
    let model = session.state.lock().await.model().unwrap();
    let sent = model.http_body(&legacy).unwrap();
    assert_ne!(sent, legacy.body, "the sender rewrites the saved body");
    assert_eq!(errors(session.compact(None)).await, Vec::<String>::new());
    assert!(compacted(&session));
    for fork in server.sent().iter().filter(|s| contains(&s.body, MARKER)) {
        let restored = String::from_utf8(fork.body.clone())
            .unwrap()
            .replace(r#""tool_choice":"none""#, r#""tool_choice":"auto""#);
        assert!(restored.as_bytes().starts_with(&sent[..sent.len() - 2]));
    }
    session.shutdown().await.unwrap();
}

/// Without a warm cache a fork costs more than the transcript: an expired
/// cache, or Anthropic with caching turned off.
#[cfg(unix)]
#[tokio::test]
async fn a_cold_cache_uses_the_transcript() {
    for (wire, extra) in [
        ("openai-chat", json!({})),
        ("anthropic", json!({"promptCaching":"off"})),
    ] {
        let server = Provider::start(wire, answer).await;
        let (_dir, session) = configured(wire, &server.base, 1_000_000, "m", extra.clone());
        assert_eq!(errors(session.send("start")).await, Vec::<String>::new());
        if extra == json!({}) {
            let mut journal = session.control.journal.lock().unwrap();
            journal.backdate_use_for_test(Duration::from_secs(600));
        }
        assert_eq!(errors(session.compact(None)).await, Vec::<String>::new());
        assert!(compacted(&session), "{wire}");
        let sent = server.sent();
        assert!(!sent.iter().any(|s| contains(&s.body, MARKER)), "{wire}");
        assert!(
            sent.iter().any(|s| contains(&s.body, "TRANSCRIPT DATA")),
            "{wire}"
        );
        session.shutdown().await.unwrap();
    }
}

/// A fork rejected as too large teaches the byte limit before the transcript
/// draft runs; a fork cut off at the output limit is not tried again.
#[tokio::test]
async fn failed_forks_teach_the_limit_and_stop_early() {
    fn too_large(request: &str) -> Reply {
        if request.contains(MARKER) {
            Reply::TooLarge
        } else {
            answer(request)
        }
    }
    fn cut(request: &str) -> Reply {
        if request.contains(MARKER) {
            Reply::Cut
        } else {
            answer(request)
        }
    }
    for (case, reply) in [("413", too_large as fn(&str) -> Reply), ("cut", cut)] {
        let server = Provider::start("openai-chat", reply).await;
        let (_dir, session) = session("openai-chat", &server.base);
        assert_eq!(errors(session.send("start")).await, Vec::<String>::new());
        assert_eq!(errors(session.compact(None)).await, Vec::<String>::new());
        assert!(compacted(&session), "{case}");
        let sent = server.sent();
        let forks: Vec<_> = sent.iter().filter(|s| contains(&s.body, MARKER)).collect();
        assert_eq!(forks.len(), 1, "{case}");
        assert!(
            sent.iter().any(|s| contains(&s.body, "TRANSCRIPT DATA")),
            "{case}"
        );
        if case == "413" {
            let limit = session.control.request_limits.get("p/m");
            assert_eq!(limit, forks[0].body.len() as u64 / 4 * 3, "{case}");
        }
        session.shutdown().await.unwrap();
    }
}

/// A session fork keeps its ancestor's request checkpoint; the compaction
/// fork of it runs and is billed as the new session's.
#[tokio::test]
async fn a_session_forks_compaction_is_its_own() {
    let server = Provider::start("openai-chat", answer).await;
    let (dir, first) = session("openai-chat", &server.base);
    assert_eq!(errors(first.send("start")).await, Vec::<String>::new());
    let store = code_config::ConfigStore::load(code_config::Directories {
        config: dir.path().join("config"),
        data: dir.path().join("data"),
        cache: dir.path().join("cache"),
    })
    .unwrap();
    let second = Session::fork(store, &first.id(), None, Default::default()).unwrap();
    assert_eq!(errors(second.compact(None)).await, Vec::<String>::new());
    assert!(compacted(&second));
    assert_eq!(
        server
            .sent()
            .iter()
            .filter(|s| contains(&s.body, MARKER))
            .count(),
        1
    );
    let (ancestor, own) = (first.id(), second.id());
    second.shutdown().await.unwrap();
    first.shutdown().await.unwrap();
    let mut billed = 0;
    for (path, bytes) in files(dir.path()) {
        let text = String::from_utf8_lossy(&bytes);
        for line in text
            .lines()
            .filter(|l| l.contains(r#""kind":"compaction""#))
        {
            assert!(
                path.display().to_string().contains(&own),
                "{}",
                path.display()
            );
            assert!(line.contains(&own) && !line.contains(&ancestor), "{line}");
            billed += 1;
        }
    }
    assert!(billed > 0);
}

/// A journal that fails to record the fork's usage is the session's failure:
/// compaction stops with it, sends no transcript draft and keeps the context,
/// even when the journal would record the next write again.
#[tokio::test]
async fn a_journal_failure_during_the_fork_is_not_a_provider_failure() {
    let server = Provider::start("openai-chat", answer).await;
    let (_dir, session) = session("openai-chat", &server.base);
    assert_eq!(errors(session.send("start")).await, Vec::<String>::new());
    let checkpoint = session
        .control
        .journal
        .lock()
        .unwrap()
        .checkpoint("root")
        .unwrap()
        .clone();
    session
        .control
        .journal
        .lock()
        .unwrap()
        .fail_next_usage_appends = 1;
    let errors = errors(session.compact(None)).await;
    assert!(
        errors
            .iter()
            .any(|e| e.contains("injected usage write failure")),
        "{errors:?}"
    );
    assert!(!compacted(&session));
    let sent = server.sent();
    assert_eq!(sent.iter().filter(|s| contains(&s.body, MARKER)).count(), 1);
    assert!(!sent.iter().any(|s| contains(&s.body, "TRANSCRIPT DATA")));
    let kept = session
        .control
        .journal
        .lock()
        .unwrap()
        .checkpoint("root")
        .unwrap()
        .clone();
    assert_eq!(kept.request.body, checkpoint.request.body);
    session.shutdown().await.unwrap();
}

/// Answers like the HTTP fake; `forked` records any fork it was sent.
const COMMAND: &str = r#"cd "$0"
if grep -q "Compaction handoff" "$1"; then touch forked; fi
if grep -q "TRANSCRIPT DATA" "$1"; then printf '%s\n' '{"type":"text","delta":"Objective: keep working\nDecisions and constraints: none\nCompleted work and evidence: turns ran\nFiles and important facts: none\nUnfinished work and next steps: none"}' '{"type":"done","stopReason":"end_turn"}'; exit; fi
printf '%s\n' '{"type":"text","delta":"done"}' '{"type":"done","stopReason":"end_turn"}'"#;

#[cfg(unix)]
#[tokio::test]
async fn command_providers_compact_through_the_transcript() {
    let work = tempfile::tempdir().unwrap();
    let (_dir, session) = session("command", &work.path().display().to_string());
    assert_eq!(errors(session.send("start")).await, Vec::<String>::new());
    assert_eq!(errors(session.compact(None)).await, Vec::<String>::new());
    assert!(compacted(&session));
    assert!(!work.path().join("forked").exists());
    session.shutdown().await.unwrap();
}

/// Cached-input share and wall time of compacting one long session, by fork
/// and by transcript, on each HTTP wire. `measured_ms` is real time by the journal:
/// the engine and a local server that answers at once. `modeled_prefill_ms` is what
/// a real provider's prefill would add, computed from the tokens and never waited
/// for (see [`Provider`]). `total_ms` is their sum. A measurement, not a check:
/// `cargo test -p code-engine measure_compaction_cache -- --ignored --nocapture`.
#[tokio::test]
#[ignore]
async fn measure_compaction_cache() {
    for wire in HTTP_WIRES {
        for overflow in [true, false] {
            let server = Provider::start(wire, answer).await;
            // About 48k tokens of conversation: near the usual 80% threshold.
            let (_dir, session) = session_with(wire, &server.base, 60_000);
            for n in 0..40 {
                let text = format!("turn {n}: {}", format!("fact-{n} ").repeat(400));
                assert_eq!(errors(session.send(text)).await, Vec::<String>::new());
            }
            let before = server.sent().len();
            let mut state = session.state.lock().await;
            let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
            crate::compact(&mut state, None, overflow, &tx, &CancellationToken::new())
                .await
                .unwrap();
            drop(state);
            assert!(compacted(&session));
            let sent = &server.sent()[before..];
            let input: u64 = sent.iter().map(|s| s.input).sum();
            let cached: u64 = sent.iter().map(|s| s.cached).sum();
            let prefill: u64 = sent.iter().map(|s| s.micros).sum();
            let measured = compaction_time(&session).as_millis();
            println!(
                "MEASURE wire={wire} path={} requests={} input_tokens={input} cached_tokens={cached} uncached_tokens={} cached_share={:.1}% measured_ms={} modeled_prefill_ms={} total_ms={}",
                if overflow { "transcript" } else { "fork" },
                sent.len(),
                input - cached,
                cached as f64 * 100.0 / input.max(1) as f64,
                measured,
                prefill / 1000,
                measured + u128::from(prefill / 1000)
            );
            session.shutdown().await.unwrap();
        }
    }
}
