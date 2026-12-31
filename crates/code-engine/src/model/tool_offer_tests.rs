//! A request carries `tools` and `tool_choice` only when it offers tools.
use super::*;
use crate::{Session, permissions::Clock};
use std::sync::Mutex;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

const WIRES: [&str; 4] = ["openai-chat", "openai-responses", "anthropic", "command"];
/// vLLM's answer to `"tools":[]`, as the owner's server sent it.
const EMPTY_TOOLS: &str = "`tools` must not be an empty array. Either provide at least one tool or omit the field entirely. (parameter=tools)";
const HANDOFF: &str = "Objective: keep working\nDecisions and constraints: none\nCompleted work and evidence: none\nFiles and important facts: none\nUnfinished work and next steps: none";

/// A tool-capable `m` on `wire`.
fn provider(wire: &str, base: &str) -> Value {
    let models = json!({"m":{"capabilities":{"input":["text"],"output":["text"],"tools":true}}});
    if wire == "command" {
        json!({"type":wire, "command":{"argv":["true"],"output":"jsonl"}, "models":models})
    } else {
        json!({"type":wire, "baseUrl":base, "models":models})
    }
}

/// `provider` as `p`, and `config` as the session settings.
fn configured(provider: Value, config: Value) -> (tempfile::TempDir, code_config::ConfigStore) {
    let (dir, store) = crate::test_support::store(config);
    let providers = store.directories().config.join("providers");
    std::fs::create_dir_all(&providers).unwrap();
    std::fs::write(providers.join("p.json"), provider.to_string()).unwrap();
    let store = code_config::ConfigStore::load(store.directories()).unwrap();
    (dir, store)
}

pub(super) fn model(wire: &str, base: &str) -> Model {
    model_of(provider(wire, base))
}

fn model_of(provider: Value) -> Model {
    let (_dir, store) = configured(provider, json!({}));
    let (provider, config) = store.model("p/m").unwrap();
    Model::new(
        "p".into(),
        "m".into(),
        provider.clone(),
        config.clone(),
        None,
    )
    .unwrap()
}

fn user_turn() -> Vec<HistoryEvent> {
    vec![HistoryEvent::User {
        attachments: vec![],
        text: "hi".into(),
    }]
}

fn script() -> ToolDefinition {
    ToolDefinition {
        name: "script".into(),
        description: "Run a script.".into(),
        schema: json!({"type":"object","properties":{"code":{"type":"string"}},"required":["code"]}),
    }
}

#[test]
fn requests_carry_tools_only_when_they_offer_some() {
    for wire in WIRES {
        let model = model(wire, "http://127.0.0.1:9");
        for tools in [vec![], vec![script()]] {
            let offers = !tools.is_empty();
            let case = format!("{wire}, {} tools", tools.len());
            let mut request = model.prepare("system", &tools, &user_turn(), "s").unwrap();
            let body: Value = serde_json::from_slice(&request.body).unwrap();
            assert_eq!(request.offered_tools.len(), tools.len(), "{case}");
            assert_eq!(body.get("tool_choice").is_some(), offers, "{case}");
            if wire == "command" {
                // `{toolsFile}` is always an array.
                assert_eq!(
                    body["tools"].as_array().unwrap().len(),
                    tools.len(),
                    "{case}"
                );
            } else {
                assert_eq!(body.get("tools").is_some(), offers, "{case}");
                assert_eq!(model.http_body(&request).unwrap(), request.body, "{case}");
            }
            let before = request.body.clone();
            request.disable_tools().unwrap();
            // A command's choice is its `{toolChoice}`: it switches like the others'.
            if !offers {
                assert_eq!(request.body, before, "{case}");
                request.enable_tools().unwrap();
                assert_eq!(request.body, before, "{case}");
                continue;
            }
            let none = if wire == "anthropic" {
                json!({"type":"none"})
            } else {
                json!("none")
            };
            let body: Value = serde_json::from_slice(&request.body).unwrap();
            assert_eq!(body["tool_choice"], none, "{case}");
            assert_eq!(body["tools"].as_array().unwrap().len(), 1, "{case}");
            request.enable_tools().unwrap();
            assert_eq!(request.body, before, "{case}");
        }
    }
}

/// A final turn turns tools off in the request it saves; a hidden fork of it
/// (a goal review, a question, guidance) runs with callable tools all the
/// same, on every wire, and the re-enabled choice is the only difference its
/// prefix check allows.
#[tokio::test]
async fn hidden_forks_of_a_final_turn_offer_callable_tools() {
    for wire in WIRES {
        let server = (wire != "command").then(|| {
            crate::compaction::fork_tests::Provider::start(
                wire,
                crate::compaction::fork_tests::answer,
            )
        });
        let server = match server {
            Some(server) => Some(server.await),
            None => None,
        };
        let base = server
            .as_ref()
            .map_or("http://127.0.0.1:9".into(), |s| s.base.clone());
        // A command records the `{toolChoice}` it is given.
        let choice = tempfile::NamedTempFile::new().unwrap();
        let model = if wire == "command" {
            let models =
                json!({"m":{"capabilities":{"input":["text"],"output":["text"],"tools":true}}});
            let argv = json!([
                "sh",
                "-c",
                "printf %s \"$1\" > \"$0\"",
                choice.path(),
                "{toolChoice}"
            ]);
            model_of(
                json!({"type":"command","command":{"argv":argv,"output":"jsonl"},"models":models}),
            )
        } else {
            model(wire, &base)
        };
        let mut author = model
            .prepare("system", &[script()], &user_turn(), "s")
            .unwrap();
        author.disable_tools().unwrap();
        let fork = crate::hidden_fork::HiddenFork {
            learned: None,
            model: model.clone(),
            author: author.clone(),
            tail: "question".into(),
            copies: 1,
            max_steps: Some(1),
            functions: vec![],
            agent_id: "root".into(),
            purpose: "agent_ask".into(),
        };
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let outcome = fork.run(&tx, &CancellationToken::new()).await.unwrap();
        // The copy passed its prefix check and reached the provider.
        assert_eq!(outcome[0].steps, 1, "{wire}: {:?}", outcome[0].reason);
        if let Some(server) = &server {
            let sent: Value = serde_json::from_slice(&server.sent()[0].body).unwrap();
            assert!(sent["tool_choice"].to_string().contains("auto"), "{wire}");
        } else {
            assert_eq!(std::fs::read_to_string(choice.path()).unwrap(), "auto");
        }
        // Anything else a branch changes is still refused.
        let other = model
            .prepare("other system", &[script()], &user_turn(), "s")
            .unwrap();
        let other = crate::model::history::append_user(&other, "question").unwrap();
        assert!(author.verify_fork_prefix(&other).is_err(), "{wire}");
    }
}

/// A tool schema can hold the bytes of a tool choice; only the request's own
/// choice, the last field before the history, ever changes.
#[test]
fn tool_choice_switches_only_the_requests_own_field() {
    let mut tool = script();
    tool.schema["properties"]["options"] = json!({"type":"object","default":
        {"a":{"tool_choice":"auto"},"b":{"tool_choice":{"type":"auto"}},
         "c":{"tool_choice":"none"},"d":{"tool_choice":{"type":"none"}}}});
    for wire in ["openai-chat", "openai-responses", "anthropic", "command"] {
        let model = model(wire, "http://127.0.0.1:9");
        let mut request = model
            .prepare("system", &[tool.clone()], &user_turn(), "s")
            .unwrap();
        let tools = |r: &PreparedRequest| {
            serde_json::from_slice::<Value>(&r.body).unwrap()["tools"].clone()
        };
        let before = tools(&request);
        request.disable_tools().unwrap();
        assert_eq!(tools(&request), before, "{wire}");
        let body: Value = serde_json::from_slice(&request.body).unwrap();
        assert!(body["tool_choice"].to_string().contains("none"), "{wire}");
        request.refuse_tool_calls().unwrap();
        request.enable_tools().unwrap();
        assert_eq!(tools(&request), before, "{wire}");
        let body: Value = serde_json::from_slice(&request.body).unwrap();
        assert!(body["tool_choice"].to_string().contains("auto"), "{wire}");
        request.refuse_tool_calls().unwrap();
        assert_eq!(tools(&request), before, "{wire}");
    }
}

#[test]
fn saved_empty_tools_leave_only_the_sent_body() {
    for (wire, choice) in [
        ("openai-chat", r#""auto""#),
        ("openai-responses", r#""none""#),
        ("anthropic", r#"{"type":"auto"}"#),
    ] {
        let model = model(wire, "http://127.0.0.1:9");
        let fresh = model.prepare("system", &[], &[], "s").unwrap();
        // What earlier builds saved: the empty field in the prefix, and history
        // after it whose tool input holds the very same bytes.
        let key = fresh.prefix.iter().rposition(|b| *b == b',').unwrap();
        let empty = format!(r#","tools":[],"tool_choice":{choice}"#);
        let mut saved = fresh.clone();
        saved.prefix = [&fresh.prefix[..key], empty.as_bytes(), &fresh.prefix[key..]].concat();
        let history = format!(r#"[{{"input":{{"a":1{}}}}}]}}"#, empty);
        saved.body = [&saved.prefix[..], history.as_bytes()].concat();
        let kept = (saved.prefix.clone(), saved.body.clone());
        let sent = model.http_body(&saved).unwrap();
        assert_eq!(
            sent,
            [&fresh.prefix[..], history.as_bytes()].concat(),
            "{wire}"
        );
        assert_eq!((saved.prefix, saved.body), kept, "{wire}");
    }
}

/// A local server that answers like vLLM: HTTP 400 to `"tools":[]`, else
/// one streamed chat reply from `answer`. It keeps every request body.
struct Vllm {
    base: String,
    bodies: Arc<Mutex<Vec<Value>>>,
}

impl Vllm {
    async fn start(answer: impl Fn(&str) -> (u16, String) + Send + 'static) -> Self {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let bodies = Arc::new(Mutex::new(vec![]));
        let kept = bodies.clone();
        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                let Some((head, body)) = read_request(&mut socket).await else {
                    continue;
                };
                let text = format!("{head}{body}");
                kept.lock().unwrap().push(body.clone());
                let (status, reply) = if body.get("tools").is_some_and(|t| t == &json!([])) {
                    let error = json!({"object":"error","message":EMPTY_TOOLS,"type":"BadRequestError","param":"tools","code":400});
                    (400, error.to_string())
                } else {
                    answer(&text)
                };
                let kind = if status == 200 {
                    "text/event-stream"
                } else {
                    "application/json"
                };
                let head = format!(
                    "HTTP/1.1 {status} X\r\nContent-Type: {kind}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    reply.len()
                );
                let _ = socket.write_all((head + &reply).as_bytes()).await;
            }
        });
        Self { base, bodies }
    }
    fn bodies(&self) -> Vec<Value> {
        self.bodies.lock().unwrap().clone()
    }
}

/// The request head (line and headers) and the JSON body.
async fn read_request(socket: &mut tokio::net::TcpStream) -> Option<(String, Value)> {
    let mut bytes = Vec::new();
    let mut chunk = [0; 8192];
    let head_end = loop {
        if let Some(end) = bytes.windows(4).position(|w| w == b"\r\n\r\n") {
            break end + 4;
        }
        match socket.read(&mut chunk).await {
            Ok(0) | Err(_) => return None,
            Ok(n) => bytes.extend_from_slice(&chunk[..n]),
        }
    };
    let head = String::from_utf8_lossy(&bytes[..head_end]).into_owned();
    let length: usize = head.lines().find_map(|l| {
        l.to_ascii_lowercase()
            .strip_prefix("content-length:")?
            .trim()
            .parse()
            .ok()
    })?;
    while bytes.len() < head_end + length {
        match socket.read(&mut chunk).await {
            Ok(0) | Err(_) => return None,
            Ok(n) => bytes.extend_from_slice(&chunk[..n]),
        }
    }
    let body = serde_json::from_slice(&bytes[head_end..head_end + length]).ok()?;
    Some((head, body))
}

/// One chat completion streaming `text`.
fn streamed(text: &str) -> (u16, String) {
    let delta = json!({"choices":[{"index":0,"delta":{"content":text}}]});
    let stop = json!({"choices":[{"index":0,"delta":{},"finish_reason":"stop"}]});
    (
        200,
        format!("data: {delta}\n\ndata: {stop}\n\ndata: [DONE]\n\n"),
    )
}

/// Compaction gets a handoff, the approvals writer no changes, a turn "done".
fn answer(request: &str) -> (u16, String) {
    if request.contains("TRANSCRIPT DATA") || request.contains("Compaction handoff.") {
        streamed(HANDOFF)
    } else if request.contains("typedMessage") {
        streamed(r#"{"changes":[]}"#)
    } else {
        streamed("done")
    }
}

async fn session(server: &Vllm) -> (tempfile::TempDir, Session) {
    let config =
        json!({"defaultModel":"p/m","permissions":{"mode":"unattended","autoModel":"p/m"}});
    let (dir, store) = configured(provider("openai-chat", &server.base), config);
    let session = Session::create(
        store,
        dir.path().canonicalize().unwrap(),
        Default::default(),
    )
    .unwrap();
    (dir, session)
}

async fn errors(mut events: tokio::sync::mpsc::UnboundedReceiver<EngineEvent>) -> Vec<String> {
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

#[tokio::test]
async fn compaction_succeeds_on_a_server_that_rejects_empty_tools() {
    let server = Vllm::start(answer).await;
    let (_dir, session) = session(&server).await;
    assert_eq!(errors(session.send("start")).await, Vec::<String>::new());
    assert_eq!(errors(session.compact(None)).await, Vec::<String>::new());
    let compacted = session.control.journal.lock().unwrap().histories["root"]
        .iter()
        .any(|e| matches!(e, HistoryEvent::Compaction { .. }));
    assert!(compacted);
    let bodies = server.bodies();
    // The draft is a fork of the conversation: its tools stay, uncallable.
    let forks: Vec<_> = bodies
        .iter()
        .filter(|b| b.to_string().contains("Compaction handoff."))
        .collect();
    assert_eq!(forks.len(), 1);
    assert!(forks[0]["tools"].as_array().is_some_and(|t| !t.is_empty()));
    assert_eq!(forks[0]["tool_choice"], "none");
    let drafts = bodies
        .iter()
        .filter(|b| b.to_string().contains("TRANSCRIPT DATA"));
    assert_eq!(drafts.count(), 0);
    // The model is tool-capable: its turn still offers tools, and no request
    // sent an empty list.
    let tools = |b: &&Value| b["tools"].as_array().map(Vec::len);
    assert!(bodies.iter().any(|b| tools(&b).is_some_and(|n| n > 0)));
    assert!(bodies.iter().all(|b| tools(&b) != Some(0)));
    session.shutdown().await.unwrap();
}

#[tokio::test]
async fn approvals_requests_carry_no_tools() {
    let server = Vllm::start(answer).await;
    let (_dir, session) = session(&server).await;
    let control = &session.control;
    control
        .user_message("root", "Never touch b.txt.".into(), vec![])
        .unwrap();
    control.user_spoke();
    let clock = Arc::new(Clock::new(Duration::from_secs(30), Duration::from_secs(30)));
    tokio::time::timeout(Duration::from_secs(30), control.read_ledger(&clock))
        .await
        .expect("reading hung")
        .unwrap();
    let bodies = server.bodies();
    let reads: Vec<_> = bodies
        .iter()
        .filter(|b| b.to_string().contains("typedMessage"))
        .collect();
    assert!(!reads.is_empty());
    for read in reads {
        assert!(read.get("tools").is_none() && read.get("tool_choice").is_none());
    }
    session.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_rejected_request_names_the_providers_reason() {
    fn reject(_: &str) -> (u16, String) {
        let message = "Unknown parameter: 'foo'.\nSee docs (key static-key-4567, \
            clé-secrète-0042, user pw:ab:cd:ef)";
        let error = json!({"error":{"message":message,"type":"invalid_request_error"}});
        (400, error.to_string())
    }
    for wire in ["openai-chat", "openai-responses", "anthropic"] {
        let server = Vllm::start(reject).await;
        // Credentials in configured headers (one of them UTF-8) and in the
        // URL's user info.
        let base = server
            .base
            .replace("http://", "http://user-name:pw:ab:cd:ef@");
        let mut provider = provider(wire, &base);
        provider["headers"] =
            json!({"x-api-key":"static-key-4567", "x-utf8-key":"clé-secrète-0042"});
        let model = model_of(provider);
        let request = model.prepare("system", &[], &user_turn(), "s").unwrap();
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let cancel = CancellationToken::new();
        let error = model.stream(&request, &tx, &cancel).await.err().unwrap();
        assert_eq!(error.kind, ErrorKind::BadRequest, "{wire}");
        assert_eq!(
            error.message,
            "provider HTTP 400: request rejected: Unknown parameter: 'foo'. See docs \
            (key [redacted], [redacted], user [redacted])",
            "{wire}"
        );
    }
}

#[tokio::test]
async fn a_streamed_error_names_its_reason_in_every_shape() {
    for event in [
        json!({"type":"error","error":null,"code":400,"message":"Bad tools."}),
        json!({"type":"error","error":"Bad tools.","code":400}),
        json!({"type":"error","code":400,"error":{"message":"Bad tools."}}),
        json!({"error":{"code":400,"message":"Bad tools."}}),
    ] {
        let frame = format!("data: {event}\n\n");
        let server = Vllm::start(move |_| (200, frame.clone())).await;
        let model = model("openai-chat", &server.base);
        let mut request = model.prepare("system", &[], &user_turn(), "s").unwrap();
        request.retry_limit = 0;
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let cancel = CancellationToken::new();
        let error = model.stream(&request, &tx, &cancel).await.err().unwrap();
        assert_eq!(error.kind, ErrorKind::BadRequest, "{event}");
        assert_eq!(
            error.message, "provider HTTP 400: request rejected: Bad tools.",
            "{event}"
        );
    }
}

/// A credential-named variable in `baseUrl` never reaches a rejection that
/// quotes the URL the provider received, percent-encoded, on any HTTP wire.
/// The variable is set for a child run of this test only: tests share the
/// process environment.
#[tokio::test]
async fn a_credential_variable_in_the_base_url_never_reaches_a_rejection() {
    const KEY: &str = "COCKPIT_GW_TEST_KEY";
    if std::env::var_os(KEY).is_none() {
        let name = "model::tool_offer_tests::a_credential_variable_in_the_base_url_never_reaches_a_rejection";
        let child = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", name, "--nocapture"])
            .env(KEY, "gw^secret-0042")
            .output()
            .unwrap();
        let output = String::from_utf8_lossy(&child.stdout);
        // The child must really run this test (a stale name runs none).
        assert!(
            child.status.success() && output.contains("1 passed"),
            "{output}"
        );
        return;
    }
    fn quote_path(request: &str) -> (u16, String) {
        let path = request.split_whitespace().nth(1).unwrap_or_default();
        let message = format!("Invalid URL (POST {path})");
        (400, json!({"error":{"message":message}}).to_string())
    }
    for (wire, route) in [
        ("openai-chat", "/chat/completions"),
        ("openai-responses", "/responses"),
        ("anthropic", "/v1/messages"),
    ] {
        let server = Vllm::start(quote_path).await;
        let model = model(wire, &format!("{}/${{{KEY}}}", server.base));
        let request = model.prepare("system", &[], &user_turn(), "s").unwrap();
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let cancel = CancellationToken::new();
        let error = model.stream(&request, &tx, &cancel).await.err().unwrap();
        assert_eq!(
            error.message,
            format!("provider HTTP 400: request rejected: Invalid URL (POST /[redacted]{route})"),
            "{wire}"
        );
    }
}

/// Credentials of an environment proxy, which reqwest adds on its own as
/// `Proxy-Authorization`, never reach a rejection the proxy words. The
/// variable is set for a child run only; this process serves as the proxy.
#[tokio::test]
async fn an_environment_proxys_credentials_never_reach_a_rejection() {
    const CHILD: &str = "COCKPIT_PROXY_TEST_CHILD";
    if std::env::var_os(CHILD).is_some() {
        let model = model("openai-chat", "http://provider.invalid/v1");
        let request = model.prepare("system", &[], &user_turn(), "s").unwrap();
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let cancel = CancellationToken::new();
        let error = model.stream(&request, &tx, &cancel).await.err().unwrap();
        assert_eq!(
            error.message,
            "provider HTTP 400: request rejected: proxy refused [redacted] ([redacted]; [redacted], [redacted])"
        );
        return;
    }
    fn quote_proxy_auth(request: &str) -> (u16, String) {
        use base64::{Engine, engine::general_purpose::STANDARD};
        let header = request.lines().find_map(|line| {
            let (name, value) = line.split_once(':')?;
            name.eq_ignore_ascii_case("proxy-authorization")
                .then(|| value.trim())
        });
        let encoded = header.unwrap_or_default().trim_start_matches("Basic ");
        let decoded = STANDARD.decode(encoded).unwrap_or_default();
        let decoded = String::from_utf8_lossy(&decoded);
        let (user, password) = decoded.split_once(':').unwrap_or_default();
        let message = format!("proxy refused {encoded} ({decoded}; {user}, {password})");
        (400, json!({"error":{"message":message}}).to_string())
    }
    // An ordinary setting, and one another URL parser would end at its last `@`.
    for userinfo in [
        "proxy-user:proxy-pass:0042@",
        "proxy-user:proxy-pass-0042@tag@",
    ] {
        let proxy = Vllm::start(quote_proxy_auth).await;
        let name =
            "model::tool_offer_tests::an_environment_proxys_credentials_never_reach_a_rejection";
        let child = tokio::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", name, "--nocapture"])
            .env(CHILD, "1")
            .env(
                "HTTP_PROXY",
                proxy.base.replace("http://", &format!("http://{userinfo}")),
            )
            .env_remove("NO_PROXY")
            .env_remove("no_proxy")
            .output()
            .await
            .unwrap();
        let output = String::from_utf8_lossy(&child.stdout);
        assert!(
            child.status.success() && output.contains("1 passed"),
            "{userinfo}: {output}"
        );
        // The request went through the proxy, with its credentials.
        assert_eq!(proxy.bodies().len(), 1, "{userinfo}");
    }
}
