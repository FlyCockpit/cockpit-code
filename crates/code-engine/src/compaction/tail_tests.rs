//! What stays word for word: where it starts, that providers accept it, and
//! that less of it stays instead of failing.
use super::{
    fork_tests::{MARKER, Provider, Reply, answer, compacted, configured, contains},
    split_compaction_summary,
    tail::{self, Size, tail_start},
};
use crate::{Session, model::history, schema::*};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

const ANY: u64 = u64::MAX;

fn user(text: impl Into<String>) -> HistoryEvent {
    HistoryEvent::User {
        text: text.into(),
        attachments: vec![],
    }
}
fn notice(text: &str) -> HistoryEvent {
    HistoryEvent::SystemReminder {
        text: crate::injection::notice(text),
    }
}
fn says(text: impl Into<String>, calls: &[&str]) -> HistoryEvent {
    HistoryEvent::Assistant {
        text: text.into(),
        reasoning: vec![],
        tool_calls: calls
            .iter()
            .map(|id| ToolCall {
                id: (*id).into(),
                name: "read".into(),
                arguments: json!({"path":format!("{id}.rs")}),
                complete: true,
            })
            .collect(),
        replay: None,
        status: if calls.is_empty() {
            CompletionStatus::EndTurn
        } else {
            CompletionStatus::ToolUse
        },
        native_reason: "stop".into(),
    }
}
fn result(id: &str, output: impl Into<String>) -> HistoryEvent {
    HistoryEvent::ToolResult {
        id: id.into(),
        name: "read".into(),
        output: output.into(),
        is_error: false,
        details: Default::default(),
    }
}
/// `count` steps of one call each, after one prompt.
pub(super) fn run(prompt: &str, count: usize, output: usize) -> Vec<HistoryEvent> {
    let mut events = vec![user(prompt)];
    for n in 0..count {
        let id = format!("call_{n}");
        events.push(says(format!("STEP-{n}."), &[&id]));
        events.push(result(&id, format!("OUT-{n}. {}", "word ".repeat(output))));
    }
    events
}
/// The least tokens with which `history[from..]` stays.
fn cost(history: &[HistoryEvent]) -> u64 {
    tail::total(history).tokens
}

#[test]
fn one_long_prompt_keeps_its_recent_steps() {
    let history = run("go", 30, 100);
    let budget = cost(&history) / 4;
    let start = tail_start(&history, budget, ANY);
    assert!(matches!(&history[start], HistoryEvent::Assistant { .. }));
    assert!(cost(&history[start..]) <= budget);
    // The earliest that fits: with the step before it, it would not.
    assert!(cost(&history[start - 2..]) > budget);
    assert!((5..9).contains(&tail::steps(&history[start..])));
    // Bytes bound it as well.
    let bytes = tail::total(&history[start + 2..]).bytes;
    assert_eq!(tail_start(&history, budget, bytes), start + 2);
    assert_eq!(tail_start(&history, budget, 10), history.len());
    assert_eq!(tail_start(&history, 0, 0), history.len());
}

#[test]
fn only_the_prompt_that_begins_the_conversation_counts() {
    let context: HistoryEvent = {
        let (_dir, session) = configured("openai-chat", "http://127.0.0.1:9", 0, "m", json!({}));
        let mut state = session.state.try_lock().unwrap();
        state.freeze_context().unwrap();
        let recorded = |e: &HistoryEvent| matches!(e, HistoryEvent::PromptContext { .. });
        state.history().into_iter().find(recorded).unwrap()
    };
    let steps = run("go", 6, 100);
    let budget = cost(&steps);
    let mut history = steps.clone();
    history.insert(1, context.clone());
    // Not the whole conversation, but everything after its beginning.
    assert_eq!(tail_start(&history, budget, ANY), 2);
    // One recorded again later is in nobody's way.
    history.insert(8, context);
    assert_eq!(tail_start(&history, budget, ANY), 2);
}

#[test]
fn a_user_message_that_fits_is_preferred() {
    let mut history = run("first", 10, 100);
    let second = history.len();
    history.extend([user("second"), says("yes", &["b"]), result("b", "B")]);
    history.extend([user("third"), says("done", &[])]);
    // Earlier steps of the first prompt would fit too.
    let budget = cost(&history[second - 6..]);
    assert_eq!(tail_start(&history, budget, ANY), second);
    // One without a reply after it is no exchange.
    let mut history = run("first", 10, 100);
    history.push(user("unanswered"));
    let start = tail_start(&history, cost(&history[15..]), ANY);
    assert_eq!(start, 15);
}

#[test]
fn a_cut_never_separates_a_result_from_its_call() {
    let media = |id: &str| HistoryEvent::ToolMedia {
        id: id.into(),
        inputs: vec![],
    };
    // Parallel calls, media, and IDs that a provider uses again in each reply.
    let history = vec![
        user("go"),
        says("one", &["a", "b"]),
        result("a", "A"),
        // Delivered between the results of one reply.
        user("steer"),
        result("b", "B"),
        media("b"),
        says("two", &["a", "b"]),
        result("b", "B"),
        result("a", "A"),
        media("a"),
        says("three", &[]),
    ];
    let mut starts = std::collections::BTreeSet::new();
    for budget in 0..=cost(&history) {
        let start = tail_start(&history, budget, ANY);
        starts.insert(start);
        let mut called: Vec<&str> = vec![];
        for event in &history[start..] {
            match event {
                HistoryEvent::Assistant { tool_calls, .. } => {
                    called.extend(tool_calls.iter().map(|c| c.id.as_str()));
                }
                HistoryEvent::ToolResult { id, .. } | HistoryEvent::ToolMedia { id, .. } => {
                    assert!(called.contains(&id.as_str()), "{budget}: {start}");
                }
                _ => {}
            }
        }
    }
    assert_eq!(starts.into_iter().collect::<Vec<_>>(), [0, 1, 6, 10, 11]);
}

#[test]
fn state_and_restated_notices_stay_behind() {
    let history = vec![
        says("step", &["a"]),
        HistoryEvent::Goal {
            contract: Default::default(),
        },
        HistoryEvent::LocalCommand {
            command: "ls".into(),
            exit_code: Some(0),
            duration_ms: 1,
            output_bytes: 1,
        },
        notice("Your current contract (authoritative after compaction): {}"),
        notice("Context token budget: approximately 1/2 input tokens used"),
        result("a", "A"),
        notice("Message from child: found it"),
    ];
    let copy = tail::copy(&history, 0);
    assert_eq!(copy.len(), 3, "{copy:?}");
    assert!(matches!(&copy[0], HistoryEvent::Assistant { .. }));
    assert!(matches!(&copy[1], HistoryEvent::ToolResult { .. }));
    // Unwrapped: the new context wraps it once.
    assert!(
        matches!(&copy[2], HistoryEvent::SystemReminder { text } if text == "Message from child: found it")
    );
}

#[test]
fn a_shortened_result_keeps_its_identity_and_says_where_the_rest_is() {
    let output = format!("HEAD {} TAIL", "é\"\n漢".repeat(20_000));
    let history = vec![
        says("step", &["a", "b"]),
        HistoryEvent::ToolResult {
            id: "a".into(),
            name: "read".into(),
            output: output.clone(),
            is_error: true,
            details: ToolResultDetails {
                media: vec![MediaInput::Url {
                    url: "https://example.com/a.png".into(),
                    mime_type: "image/png".into(),
                }],
                ..Default::default()
            },
        },
        result("b", "small"),
    ];
    let limit = Size {
        tokens: 500,
        bytes: 3000,
    };
    let names = crate::tool_names::names(&Default::default());
    let copy = tail::shortened(&history, limit, &names, 7);
    let HistoryEvent::ToolResult {
        id,
        output: short,
        is_error: true,
        details,
        ..
    } = &copy[1]
    else {
        panic!("{:?}", copy[1])
    };
    assert_eq!((id.as_str(), details.media.len()), ("a", 1));
    let size = Size::of(short);
    assert!(size.tokens <= 500 && size.bytes <= 3000, "{size:?}");
    assert!(short.starts_with("HEAD ") && short.ends_with(" TAIL"));
    assert!(short.contains(&format!("of {} bytes left out", output.len())));
    assert!(short.contains("earlier context 7"), "{short}");
    assert!(short.contains(r#""query":"a""#), "{short}");
    for index in [0, 2] {
        assert_eq!(json!(copy[index]), json!(history[index]));
    }
    // The original is not touched.
    assert!(matches!(&history[1], HistoryEvent::ToolResult { output: o, .. } if *o == output));
}

#[test]
fn only_the_engines_line_counts_as_the_number_of_kept_steps() {
    let line = super::notice(3);
    let text = format!("Objective: o\n{}\nmore\n\n{line}", super::notice(99));
    let expected = format!("Objective: o\n{}\nmore", super::notice(99));
    for summary in [text.clone(), crate::injection::notice(&text)] {
        assert_eq!(
            split_compaction_summary(&summary),
            Some((expected.as_str(), 3))
        );
    }
    for legacy in [
        "Objective: o\nfooter",
        "",
        "Context compacted; recent steps kept: x.",
    ] {
        assert_eq!(split_compaction_summary(legacy), None);
    }
}

/// Signed and encrypted payloads are copied, never read: these are stand-ins.
#[test]
fn kept_steps_replay_exactly_on_every_wire() {
    use code_config::ProviderType::{Anthropic, OpenaiResponses};
    let thinking = json!({"type":"thinking","thinking":"T","signature":"SIGNED=="});
    let redacted = json!({"type":"redacted_thinking","data":"REDACTED=="});
    let encrypted =
        json!({"type":"reasoning","id":"rs_1","summary":[],"encrypted_content":"ENCRYPTED=="});
    let detail = json!({"type":"reasoning.encrypted","data":"DETAIL=="});
    let native = |wire, items: &[&Value]| {
        Some(NativeReplay {
            provider: "p".into(),
            model: "m".into(),
            wire,
            items: items.iter().map(|v| (*v).clone()).collect(),
        })
    };
    let call = |kind: &str, id: &str| {
        if kind == "tool_use" {
            json!({"type":kind,"id":id,"name":"read","input":{"path":format!("{id}.rs")}})
        } else {
            json!({"type":kind,"call_id":id,"name":"read","arguments":format!("{{\"path\":\"{id}.rs\"}}")})
        }
    };
    let used = [call("tool_use", "call_x"), call("tool_use", "call_y")];
    let functions = [
        call("function_call", "call_x"),
        call("function_call", "call_y"),
    ];
    for (wire, details, replay, exact) in [
        (
            "anthropic",
            vec![],
            native(Anthropic, &[&thinking, &redacted, &used[0], &used[1]]),
            vec![&thinking, &redacted, &used[0], &used[1]],
        ),
        (
            "openai-responses",
            vec![],
            native(OpenaiResponses, &[&encrypted, &functions[0], &functions[1]]),
            vec![&encrypted, &functions[0], &functions[1]],
        ),
        ("openai-chat", vec![detail.clone()], None, vec![&detail]),
        ("command", vec![detail.clone()], None, vec![]),
    ] {
        let mut step = says("STEP-X", &["call_x", "call_y"]);
        if let HistoryEvent::Assistant {
            reasoning,
            replay: r,
            ..
        } = &mut step
        {
            *reasoning = vec![ReasoningBlock {
                text: "T".into(),
                signature: Some("SIGNED==".into()),
                details,
                ..Default::default()
            }];
            *r = replay;
        }
        let mut history = run("go", 10, 200);
        let at = history.len();
        history.extend([
            step.clone(),
            result("call_x", "RESULT-X"),
            result("call_y", "RESULT-Y"),
        ]);
        let start = tail_start(&history, cost(&history[at..]) + 20, ANY);
        assert_eq!(start, at, "{wire}");
        let copy = tail::copy(&history, start);
        assert_eq!(json!(copy), json!(&history[at..]), "{wire}");

        let model = history::tests::model(wire, false);
        let head = [
            notice("summary"),
            notice("Latest unanswered user request: go"),
        ];
        let events: Vec<_> = head.iter().cloned().chain(copy).collect();
        let request = model.prepare("system", &[], &events, "session").unwrap();
        let body: Value = serde_json::from_slice(&request.body).unwrap();
        let text = body.to_string();
        // Nothing of the steps before the cut.
        assert!(!text.contains("OUT-9"), "{wire}: {text}");
        let mut last = 0;
        for item in exact {
            let at = text[last..].find(&item.to_string());
            last += at.unwrap_or_else(|| panic!("{wire}: {item} not in {text}"));
        }
        for id in ["call_x", "call_y"] {
            assert_eq!(
                text.matches(&format!("\"{id}\"")).count(),
                2,
                "{wire}: {text}"
            );
        }
        // The replayed step is the same as in the whole conversation.
        let whole = model.prepare("system", &[], &history, "session").unwrap();
        let items = |body: &[u8]| -> Vec<Value> {
            let body: Value = serde_json::from_slice(body).unwrap();
            let items = [&body["messages"], &body["input"], &body];
            let items = items.into_iter().find_map(Value::as_array).unwrap();
            items.clone()
        };
        let (new, old) = (items(&request.body), items(&whole.body));
        let step = if wire == "anthropic" { 2 } else { 3 };
        assert_eq!(new[new.len() - step..], old[old.len() - step..], "{wire}");
    }
}

/// A session with `history` on a model with `window` that reserves `output`.
pub(super) async fn session(
    wire: &str,
    base: &str,
    window: Option<u64>,
    output: u64,
    history: Vec<HistoryEvent>,
) -> (tempfile::TempDir, Session) {
    let mut model = json!({"maxOutputTokens":output,"capabilities":{"input":["text"],"output":["text"],"tools":true}});
    if let Some(window) = window {
        model["contextWindow"] = json!(window);
    }
    let (dir, session) = configured(wire, base, 0, "m", json!({"models":{"m":model}}));
    for (index, event) in history.into_iter().enumerate() {
        session.control.commit("root", event).unwrap();
        if index == 0 {
            // A turn records the prompt after the message that starts it.
            session.state.lock().await.freeze_context().unwrap();
        }
    }
    (dir, session)
}
async fn compact(session: &Session, overflow: bool) -> Result<String, EngineError> {
    let mut state = session.state.lock().await;
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    crate::compact(&mut state, None, overflow, &tx, &CancellationToken::new()).await
}
fn events(session: &Session) -> Vec<HistoryEvent> {
    session.control.journal.lock().unwrap().histories["root"].clone()
}
/// The steps that stayed; the summary has to name the same number.
fn steps(session: &Session) -> usize {
    let events = events(session);
    let recorded = events.iter().find_map(|e| match e {
        HistoryEvent::Compaction { summary } => split_compaction_summary(summary),
        _ => None,
    });
    let steps = tail::steps(&events);
    assert_eq!(recorded.expect("no recorded number").1, steps);
    steps
}
/// Tokens of an empty session's request.
pub(super) async fn overhead(session: &Session) -> u64 {
    let mut state = session.state.lock().await;
    state.freeze_context().unwrap();
    let model = state.model().unwrap();
    let request = state.prepare(&model, &state.definitions(), &[]).unwrap();
    request.input_estimate
}
async fn measured() -> u64 {
    let (_dir, session) = session("openai-chat", "http://127.0.0.1:9", None, 1024, vec![]).await;
    let tokens = overhead(&session).await;
    session.shutdown().await.unwrap();
    tokens
}
/// Whether the next request to the model fits its window.
async fn fits(session: &Session) -> bool {
    fits_with(session, 0).await
}
async fn fits_with(session: &Session, more: u64) -> bool {
    let state = session.state.lock().await;
    let model = state.model().unwrap();
    let request = state
        .prepare(&model, &state.definitions(), &state.history())
        .unwrap();
    !model.budget_full(request.input_estimate + more)
}

#[tokio::test]
async fn a_long_run_goes_on_from_its_recent_steps() {
    for wire in ["openai-chat", "openai-responses", "anthropic"] {
        let server = Provider::start(wire, answer).await;
        let history = run("THE-PROMPT", 60, 400);
        let (_dir, session) = session(wire, &server.base, Some(80_000), 1024, history).await;
        compact(&session, false).await.unwrap();
        assert!(compacted(&session), "{wire}");
        let kept = steps(&session);
        assert!((20..60).contains(&kept), "{wire}: {kept}");
        let first = 60 - kept;
        let draft = server.sent()[0].body.clone();
        assert!(contains(&draft, &format!("STEP-{}.", first - 1)), "{wire}");
        assert!(!contains(&draft, &format!("STEP-{first}.")), "{wire}");
        {
            // Copies are no new words of the user.
            let journal = session.control.journal.lock().unwrap();
            let contexts = crate::sessions::read_contexts(&journal.dir).unwrap();
            assert_eq!(contexts["root"].len(), 2);
            assert!(contexts["root"][&2].iter().all(|e| e.words.is_none()));
            // The first context still has everything.
            let all: Vec<_> = contexts["root"][&1].iter().map(|e| &e.event).collect();
            assert!(json!(all).to_string().contains("OUT-0."));
        }
        // The next turn sends the restated prompt before the kept steps.
        let errors = super::fork_tests::errors(session.send("go on")).await;
        assert_eq!(errors, Vec::<String>::new(), "{wire}");
        let sent = String::from_utf8(server.sent().last().unwrap().body.clone()).unwrap();
        let at = |s: &str| sent.find(s).unwrap_or_else(|| panic!("{wire}: no {s}"));
        assert!(at("THE-PROMPT") < at(&format!("STEP-{first}.")), "{wire}");
        assert!(at("STEP-59.") < at("go on"), "{wire}");
        assert!(!sent.contains(&format!("STEP-{}.", first - 1)), "{wire}");
        session.shutdown().await.unwrap();
    }
}

/// The fork is told where the kept steps begin.
#[tokio::test]
async fn a_fork_names_the_assistant_message_where_the_kept_steps_begin() {
    let server = Provider::start("openai-chat", answer).await;
    let (_dir, session) = session("openai-chat", &server.base, Some(80_000), 1024, vec![]).await;
    let errors = super::fork_tests::errors(session.send("THE-PROMPT")).await;
    assert_eq!(errors, Vec::<String>::new());
    for event in run("more", 60, 400) {
        session.control.commit("root", event).unwrap();
    }
    compact(&session, false).await.unwrap();
    let first = 60 - steps(&session);
    let sent = server.sent();
    let fork = sent.iter().find(|s| contains(&s.body, MARKER)).unwrap();
    let named = format!("from the assistant message beginning \\\"STEP-{first}.\\\" onward");
    assert!(contains(&fork.body, &named), "{first}");
    assert!(!sent.iter().any(|s| contains(&s.body, "TRANSCRIPT DATA")));
    session.shutdown().await.unwrap();
}

/// A quarter of the window does not fit beside the prompt and tools: about
/// half of that stays.
#[tokio::test]
async fn kept_steps_leave_room_for_the_notices_that_follow() {
    let server = Provider::start("openai-chat", answer).await;
    // A quarter of the window fits beside the handoff, with a few hundred tokens to spare.
    let window = 48_000;
    let output = window - measured().await - 2000 - window / 4;
    let history = run("THE-PROMPT", 100, 300);
    let (_dir, session) = session("openai-chat", &server.base, Some(window), output, history).await;
    compact(&session, false).await.unwrap();
    assert!(steps(&session) > 0);
    assert!(fits_with(&session, 1000).await);
    session.shutdown().await.unwrap();
}

#[tokio::test]
async fn kept_steps_are_halved_until_they_fit() {
    let server = Provider::start("openai-chat", answer).await;
    // Room for about three sixteenths of the window beside what is always sent.
    let window = 48_000;
    let output = window - measured().await - 3000 - window / 16 * 3;
    let history = run("THE-PROMPT", 100, 300);
    let full = tail_start(&history, window / 4, ANY);
    let half = tail_start(&history, cost(&history[full..]) / 2, ANY);
    let (_dir, session) = session(
        "openai-chat",
        &server.base,
        Some(window),
        output,
        history.clone(),
    )
    .await;
    compact(&session, false).await.unwrap();
    assert_eq!(steps(&session), tail::steps(&history[half..]));
    assert!(fits(&session).await);
    // The handoff covers what the smaller stretch leaves out.
    let drafts = server.sent();
    let start = 100 - steps(&session);
    assert!(contains(
        &drafts.last().unwrap().body,
        &format!("STEP-{}.", start - 1)
    ));
    session.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_giant_tool_result_is_shortened_beside_the_steps() {
    let server = Provider::start("openai-chat", answer).await;
    let mut history = run("THE-PROMPT", 20, 100);
    history.push(says("BIG-STEP", &["call_big"]));
    history.push(result(
        "call_big",
        format!("BIG {} END", "data ".repeat(40_000)),
    ));
    let (_dir, session) = session("openai-chat", &server.base, Some(100_000), 1024, history).await;
    compact(&session, true).await.unwrap();
    assert!(steps(&session) > 1);
    assert!(fits(&session).await);
    let events = events(&session);
    let output = events
        .iter()
        .find_map(|e| match e {
            HistoryEvent::ToolResult { id, output, .. } if id == "call_big" => Some(output),
            _ => None,
        })
        .unwrap();
    assert!(output.starts_with("BIG ") && output.ends_with(" END"));
    assert!(output.len() < 40_000, "{}", output.len());
    // The pointer in it finds the whole output.
    let from = output.find("`history` ").unwrap() + "`history` ".len();
    let arguments: Value = serde_json::Deserializer::from_str(&output[from..])
        .into_iter()
        .next()
        .unwrap()
        .unwrap();
    let found = {
        let journal = session.control.journal.lock().unwrap();
        crate::session_tools::history(&journal, "root", &arguments, None).unwrap()
    };
    assert!(found.contains(&"data ".repeat(40_000)));
    session.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_giant_unanswered_message_does_not_fail_the_compaction() {
    let server = Provider::start("openai-chat", answer).await;
    let text = format!("ASK-HEAD {} ASK-TAIL", "é wörd ".repeat(30_000));
    let mut history = run("before", 5, 50);
    history.push(user(text));
    let (_dir, session) = session("openai-chat", &server.base, Some(60_000), 1024, history).await;
    compact(&session, true).await.unwrap();
    assert!(fits(&session).await);
    let restated = events(&session)
        .into_iter()
        .find_map(|e| match e {
            HistoryEvent::SystemReminder { text } if text.contains("Latest unanswered") => {
                Some(text)
            }
            _ => None,
        })
        .unwrap();
    assert!(restated.contains("ASK-HEAD") && restated.contains("ASK-TAIL"));
    assert!(restated.contains("all of it is in earlier context 1"));
    // The handoff was written from all of it.
    let drafts: Vec<_> = server.sent().into_iter().map(|s| s.body).collect();
    let words: usize = drafts
        .iter()
        .map(|b| String::from_utf8_lossy(b).matches("wörd").count())
        .sum();
    assert!(words >= 30_000 - drafts.len(), "{words}");
    // Compacting again still knows it as the unanswered request.
    compact(&session, false).await.unwrap();
    assert!(json!(events(&session)).to_string().contains("ASK-HEAD"));
    session.shutdown().await.unwrap();
}

/// No window is known, so 65,536 is assumed. The provider allows 16,384: the
/// next draft reserves a quarter of that for its output, not of the guess.
#[tokio::test]
async fn a_refused_draft_is_sent_again_for_the_stated_window() {
    fn small(request: &str) -> Reply {
        let body: Value = serde_json::from_str(request).unwrap();
        let output = ["max_tokens", "max_completion_tokens"]
            .iter()
            .find_map(|key| body[*key].as_u64())
            .unwrap_or(0);
        if output + crate::model::count_tokens(request.as_bytes()) > 16_384 {
            Reply::Window(16_384)
        } else {
            answer(request)
        }
    }
    let server = Provider::start("openai-chat", small).await;
    let history = run("THE-PROMPT", 40, 300);
    let (_dir, session) = session("openai-chat", &server.base, None, 1024, history).await;
    compact(&session, false).await.unwrap();
    assert!(compacted(&session));
    // What stays is measured against the stated window as well.
    assert!(fits(&session).await);
    assert_eq!(session.control.learned_window("p/m"), Some(16_384));
    let output: Vec<_> = server
        .sent()
        .iter()
        .map(|s| {
            let body: Value = serde_json::from_slice(&s.body).unwrap();
            let limit = body.get("max_tokens").or(body.get("max_completion_tokens"));
            limit.unwrap().as_u64().unwrap()
        })
        .collect();
    // One refusal, and every request after it is within the stated window.
    assert_eq!(output[0], 16_384);
    assert!(
        output.len() > 1 && output[1..].iter().all(|o| *o == 4096),
        "{output:?}"
    );
    session.shutdown().await.unwrap();
}

/// What must be sent does not fit: the context stays as it was, and no
/// request is spent on it.
#[tokio::test]
async fn an_impossible_fit_keeps_the_context() {
    let server = Provider::start("openai-chat", answer).await;
    let window = measured().await;
    let history = run("THE-PROMPT", 10, 100);
    let (_dir, session) = session("openai-chat", &server.base, Some(window), 1024, history).await;
    let before = json!(events(&session));
    let error = compact(&session, true).await.unwrap_err();
    assert!(
        error.message.contains("current context retained"),
        "{}",
        error.message
    );
    let after = json!(events(&session));
    // The frozen prompt may have been recorded after it.
    assert!(
        after
            .as_array()
            .unwrap()
            .starts_with(before.as_array().unwrap())
    );
    assert!(!compacted(&session));
    assert_eq!(session.context_numbers("root"), [1]);
    assert!(server.sent().is_empty());
    session.shutdown().await.unwrap();
}
