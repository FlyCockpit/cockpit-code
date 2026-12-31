//! The turn that compacts by itself at `compactAt`, through whole turns.
use super::{
    fork_tests::{MARKER, Provider, Reply, answer, compacted, contains},
    split_compaction_summary,
    tail_tests::{overhead, run, session},
};
use crate::{Session, schema::*};
use code_config::PermissionMode::{self, Auto, Manual, Unattended, Yolo};

const WINDOW: u64 = 80_000;

fn is_draft(body: &[u8]) -> bool {
    contains(body, MARKER) || contains(body, "TRANSCRIPT DATA")
}
/// How many handoffs were asked for, and how many author requests sent.
fn sent(server: &Provider) -> (usize, usize) {
    let sent = server.sent();
    let drafts = sent.iter().filter(|s| is_draft(&s.body)).count();
    (drafts, sent.len() - drafts)
}
/// A turn's errors, how often it suggested compacting, and the text it showed.
async fn turn(session: &Session, prompt: &str) -> (Vec<String>, usize, String) {
    // The suggestion is sent to subscribers.
    let mut all = session.subscribe();
    let mut events = session.send(prompt);
    let (mut errors, mut text) = (vec![], String::new());
    while let Some(event) = events.recv().await {
        match event {
            EngineEvent::Error { error } => errors.push(error.message),
            EngineEvent::Text { delta } => text.push_str(&delta),
            EngineEvent::TurnEnd { .. } => break,
            _ => {}
        }
    }
    let mut suggested = 0;
    while let Ok(event) = all.try_recv() {
        suggested += usize::from(matches!(event, EngineEvent::RootCompactionSuggested { .. }));
    }
    (errors, suggested, text)
}
/// Steps of which the provider, counting four bytes to a token, and the
/// tokenizer think alike.
fn long_run(count: usize) -> Vec<HistoryEvent> {
    let mut events = run("THE-PROMPT", count, 400);
    for event in &mut events {
        if let HistoryEvent::ToolResult { output, .. } = event {
            *output = output.replace("word word ", "word it ");
        }
    }
    events
}
/// A session whose next request takes about 85% of its window.
async fn high(server: &Provider, mode: PermissionMode) -> (tempfile::TempDir, Session) {
    let (_dir, empty) = session("openai-chat", &server.base, None, 1024, vec![]).await;
    let room = WINDOW * 85 / 100 - overhead(&empty).await;
    empty.shutdown().await.unwrap();
    let step = super::tail::total(&long_run(10)[1..]).tokens / 10;
    let history = long_run((room / step) as usize);
    let found = session("openai-chat", &server.base, Some(WINDOW), 1024, history).await;
    found.1.set_mode(mode).unwrap();
    found
}

#[tokio::test]
async fn root_compacts_at_the_threshold_unless_a_person_attends_every_step() {
    for mode in [Auto, Unattended, Yolo, Manual] {
        let server = Provider::start("openai-chat", answer).await;
        let (_dir, session) = high(&server, mode).await;
        let (errors, suggested, text) = turn(&session, "GO-ON").await;
        assert_eq!(errors, Vec::<String>::new(), "{mode:?}");
        // The handoff is not shown as a reply.
        assert_eq!(text, "done", "{mode:?}");
        if mode == Manual {
            assert_eq!((sent(&server), suggested), ((0, 1), 1));
            assert_eq!(session.context_numbers("root"), [1]);
        } else {
            assert_eq!((sent(&server), suggested), ((1, 1), 0), "{mode:?}");
            assert_eq!(session.context_numbers("root"), [1, 2], "{mode:?}");
            assert!(compacted(&session), "{mode:?}");
            let kept = session.control.journal.lock().unwrap().histories["root"]
                .iter()
                .find_map(|e| match e {
                    HistoryEvent::Compaction { summary } => split_compaction_summary(summary),
                    _ => None,
                })
                .map(|(_, steps)| steps);
            assert!(kept.is_some_and(|steps| steps > 0), "{mode:?}");
            let author = server.sent().pop().unwrap().body;
            assert!(contains(&author, "GO-ON") && !contains(&author, "STEP-0."));
        }
        // Nothing much was added since.
        assert_eq!(turn(&session, "AGAIN").await.0, Vec::<String>::new());
        let drafts = usize::from(mode != Manual);
        assert_eq!(sent(&server), (drafts, 2), "{mode:?}");
        session.shutdown().await.unwrap();
    }
}

/// Exactly at the threshold and one token below, with the output reservation
/// far from the limit, by the session's setting, the model's and the default.
#[tokio::test]
async fn the_threshold_is_exact_and_needs_a_known_window() {
    let (_dir, session) = session("openai-chat", "http://127.0.0.1:9", None, 1024, vec![]).await;
    let mut state = session.state.lock().await;
    state.freeze_context().unwrap();
    let mut model = state.model().unwrap();
    let mut request = state.prepare(&model, &state.definitions(), &[]).unwrap();
    let mut eligible = |state: &crate::State, model: &crate::model::Model, tokens| {
        request.input_estimate = tokens;
        state.pressure(model, &request).is_some()
    };
    assert!(!eligible(&state, &model, u64::MAX / 2), "no window");
    model.config.context_window = Some(WINDOW);
    let mut at = |state: &crate::State, model: &crate::model::Model, limit: u64| {
        let mut eligible = |tokens| eligible(state, model, tokens);
        (eligible(limit - 1), eligible(limit))
    };
    for mode in [Auto, Unattended, Yolo] {
        session.set_mode(mode).unwrap();
        assert_eq!(at(&state, &model, 64_000), (false, true), "{mode:?}");
    }
    model.config.compact_at = Some(0.5);
    assert_eq!(at(&state, &model, 40_000), (false, true));
    let set = |value| {
        let mut journal = session.control.journal.lock().unwrap();
        journal.settings.compact_at.insert("p/m".into(), value);
    };
    set(0.6);
    assert_eq!(at(&state, &model, 48_000), (false, true));
    // Without room for the output, whatever the threshold.
    set(1.0);
    assert_eq!(at(&state, &model, WINDOW - 1024), (false, true));
    set(0.8);
    // It waits for real growth: a twentieth of the window.
    state.compacted_estimate = Some(70_000);
    assert_eq!(at(&state, &model, 74_001), (false, true));
    state.compacted_estimate = None;
    // What the provider stated beats the configured window.
    session.control.learn_window("p/m", Some(40_000));
    assert_eq!(at(&state, &model, 32_000), (false, true));
    session.set_mode(Manual).unwrap();
    assert_eq!(at(&state, &model, WINDOW), (false, false));
    drop(state);
    session.shutdown().await.unwrap();
}

/// The provider refuses the first request after the compaction: another
/// compaction could not help it.
#[tokio::test]
async fn an_overflow_right_after_a_compaction_starts_no_other() {
    let server = Provider::start("openai-chat", |request| {
        if is_draft(request.as_bytes()) {
            answer(request)
        } else {
            Reply::Window(20_000)
        }
    })
    .await;
    let (_dir, session) = high(&server, Yolo).await;
    let (errors, ..) = turn(&session, "GO-ON").await;
    assert_eq!(errors.len(), 1, "{errors:?}");
    assert!(errors[0].contains("after automatic compaction"));
    assert_eq!(sent(&server), (1, 1));
    assert_eq!(session.context_numbers("root"), [1, 2]);
    session.shutdown().await.unwrap();
}

/// Most of the request is what every request has. Compacting frees next to
/// nothing, so the context stays, until it has grown.
#[tokio::test]
async fn a_compaction_that_frees_little_waits_for_growth() {
    let server = Provider::start("openai-chat", answer).await;
    let (_dir, session) = session(
        "openai-chat",
        &server.base,
        Some(WINDOW),
        1024,
        run("THE-PROMPT", 2, 50),
    )
    .await;
    {
        let mut journal = session.control.journal.lock().unwrap();
        journal.settings.compact_at.insert("p/m".into(), 0.01);
    }
    for (n, prompt) in ["one", "two"].into_iter().enumerate() {
        let (errors, _, text) = turn(&session, prompt).await;
        assert_eq!((errors, &*text), (vec![], "done"));
        assert_eq!(sent(&server), (1, n + 1));
        assert_eq!(session.context_numbers("root"), [1]);
    }
    let author = server.sent().pop().unwrap().body;
    assert!(contains(&author, "OUT-0.") && contains(&author, "one"));
    for event in run("more", 60, 400) {
        session.control.commit("root", event).unwrap();
    }
    assert_eq!(turn(&session, "three").await.0, Vec::<String>::new());
    assert_eq!(sent(&server).1, 3);
    assert_eq!(session.context_numbers("root"), [1, 2]);
    session.shutdown().await.unwrap();
}

/// The request still fits, so a compaction that fails does not end the turn.
#[tokio::test]
async fn a_failed_handoff_does_not_stop_a_turn_that_fits() {
    let server = Provider::start("openai-chat", |request| {
        if is_draft(request.as_bytes()) {
            Reply::Text("no handoff")
        } else {
            answer(request)
        }
    })
    .await;
    let (_dir, session) = high(&server, Unattended).await;
    let (errors, _, text) = turn(&session, "GO-ON").await;
    assert_eq!((errors, &*text), (vec![], "done"));
    assert_eq!(session.context_numbers("root"), [1]);
    let drafts = sent(&server).0;
    assert!(drafts > 0);
    turn(&session, "AGAIN").await;
    assert_eq!(sent(&server), (drafts, 2));
    session.shutdown().await.unwrap();
}
