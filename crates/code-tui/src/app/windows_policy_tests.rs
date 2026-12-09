use super::*;
use crate::engine::test_support::{self, TestDir};
use code_engine::schema::{EngineEvent, EventEnvelope, HistoryEvent};
use code_engine::{LedgerChange, LedgerRequest, ReviewerGuidanceRequest};
use serde_json::json;
use std::{fs, io::Write, path::PathBuf};

const CONTEXT: &str = "agents/root/contexts/0001.jsonl";
const PENDING_GUIDANCE: &str = "reviewer-guidance-pending.json";

struct RestoredRequests {
    dir: TestDir,
    app: App,
    events: EventRx,
    session_dir: PathBuf,
    requests: [EngineEvent; 3],
}

async fn restore_requests() -> RestoredRequests {
    let (dir, mut engine, _) = test_support::engine();
    engine.rename("pending console decisions").unwrap();
    let session_id = engine.session_id();
    engine.close().await;
    let session_dir = dir.0.join("data/sessions").join(&session_id);
    let source = json!({
        "session": session_id, "message": "user-message", "sequence": 2,
        "agent": "root", "time": "2026-01-01T00:00:00Z"
    });
    let elevate: LedgerRequest = serde_json::from_value(json!({
        "id": "keep", "action": "elevate", "level": "project", "kind": "permission",
        "summary": "Run tests", "entry": "keep-entry", "typed": "Keep this permission",
        "source": source
    }))
    .unwrap();
    let lift: LedgerRequest = serde_json::from_value(json!({
        "id": "lift", "action": "lift", "level": "session", "kind": "permission",
        "summary": "Run a restricted test", "entry": "lift-entry", "typed": "Lift the restriction",
        "source": source, "lifts": [{"id": "restriction", "level": "global", "summary": "Do not run the restricted test"}]
    })).unwrap();
    let change = serde_json::from_value(json!({
        "type": "written", "message": "user-message", "steps": [
            {"op": "add", "entry": {"id": "keep-entry", "level": "session",
                "kind": "permission", "summary": elevate.summary, "source": source, "created": source["time"]}},
            {"op": "add", "entry": {"id": "lift-entry", "level": "session",
                "kind": "permission", "summary": lift.summary, "source": source, "created": source["time"], "awaiting": "lift"}},
            {"op": "request", "request": elevate},
            {"op": "request", "request": lift}
        ]
    })).unwrap();
    let envelope = EventEnvelope {
        version: 1,
        id: "ledger-requests".into(),
        session_id: session_id.clone(),
        agent_id: "root".into(),
        turn_id: None,
        attempt_id: None,
        sequence: 3,
        ts: "2026-01-01T00:00:00Z".into(),
        words: None,
        root_steer_transition: None,
        event: HistoryEvent::ApprovalLedger { change },
    };
    let mut context = fs::OpenOptions::new()
        .append(true)
        .open(session_dir.join(CONTEXT))
        .unwrap();
    writeln!(context, "{}", serde_json::to_string(&envelope).unwrap()).unwrap();
    drop(context);

    let path = dir.0.join(".cockpit-code/reviewer-guidance.md");
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(&path, "abc").unwrap();
    let guidance = ReviewerGuidanceRequest {
        library: false,
        id: "trust".into(),
        path,
        sha256: "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad".into(),
        content: "abc".into(),
        tampered: false,
        deleted: false,
    };
    fs::write(
        session_dir.join(PENDING_GUIDANCE),
        serde_json::to_vec(&json!({"trust": guidance})).unwrap(),
    )
    .unwrap();

    let dirs = code_config::Directories {
        config: dir.0.join("config"),
        data: dir.0.join("data"),
        cache: dir.0.join("cache"),
    };
    let (engine, events) = test_support::at(dirs, dir.0.clone());
    let mut app = App::new(engine, events, None);
    let events = match app.engine.switch(EngineTarget::Resume(session_id)) {
        Ok(events) => events,
        Err(OpenError::Other(error)) => panic!("resume fixture: {error}"),
        Err(OpenError::Locked(_)) => panic!("fixture session is still locked"),
    };
    assert_eq!(app.engine.pending_ledger_requests().len(), 2);
    assert_eq!(app.engine.pending_guidance().len(), 1);
    RestoredRequests {
        dir,
        app,
        events,
        session_dir,
        requests: [
            EngineEvent::LedgerRequest { request: elevate },
            EngineEvent::LedgerRequest { request: lift },
            EngineEvent::ReviewerGuidanceTrustRequest { request: guidance },
        ],
    }
}

fn dispatch_nested(app: &mut App, event: EngineEvent) {
    let event = ["grandchild", "child"]
        .into_iter()
        .fold(event, |event, agent| EngineEvent::AgentEvent {
            agent_id: agent.into(),
            breadcrumb: agent.into(),
            event: Box::new(event),
        });
    app.on_engine(test_support::engine_event(event));
}

#[tokio::test]
async fn windows_declines_restored_and_nested_safety_requests() {
    for restored in [false, true] {
        let RestoredRequests {
            dir,
            mut app,
            events,
            session_dir,
            requests,
        } = restore_requests().await;
        app.dialog_chosen(DialogPurpose::Ledger("keep".into()), "approve", None);
        app.dialog_chosen(DialogPurpose::Ledger("lift".into()), "approve", None);
        app.dialog_chosen(DialogPurpose::Guidance("trust".into()), "trust", None);
        assert_eq!(app.engine.pending_ledger_requests().len(), 2);
        assert_eq!(app.engine.pending_guidance().len(), 1);

        if restored {
            app.load_session(events, "resumed");
            assert!(app.engine.pending_ledger_requests().is_empty());
            assert!(app.engine.pending_guidance().is_empty());
        }
        for request in requests {
            // Also simulate a duplicate live event after the restored snapshot.
            dispatch_nested(&mut app, request);
        }
        assert!(app.engine.pending_ledger_requests().is_empty());
        assert!(app.engine.pending_guidance().is_empty());
        assert!(app.prompts.is_empty());
        assert!(app.console_decision_error.is_none());
        let journal = fs::read_to_string(session_dir.join(CONTEXT)).unwrap();
        let declined: Vec<_> = journal
            .lines()
            .map(|line| serde_json::from_str::<EventEnvelope>(line).unwrap().event)
            .filter_map(|event| match event {
                HistoryEvent::ApprovalLedger {
                    change:
                        LedgerChange::Resolved {
                            request,
                            approved: false,
                            ..
                        },
                } => Some(request),
                _ => None,
            })
            .collect();
        assert_eq!(declined, ["keep", "lift"]);
        assert_eq!(
            fs::read_to_string(session_dir.join(PENDING_GUIDANCE))
                .unwrap()
                .trim(),
            "{}"
        );
        assert!(!dir.0.join("data/reviewer-guidance-trust.json").exists());
        app.shutdown().await;
    }
}

#[tokio::test]
async fn windows_response_persistence_errors_leave_no_prompt_and_require_shutdown() {
    for (file, index, failure) in [
        (CONTEXT, 0, "Could not decline approval ledger request"),
        (
            PENDING_GUIDANCE,
            2,
            "Could not decline project guidance trust request",
        ),
    ] {
        let RestoredRequests {
            dir: _dir,
            mut app,
            session_dir,
            requests,
            ..
        } = restore_requests().await;
        let path = session_dir.join(file);
        let saved = path.with_extension("saved");
        fs::rename(&path, &saved).unwrap();
        fs::create_dir(&path).unwrap();
        dispatch_nested(&mut app, requests[index].clone());
        assert!(app.prompts.is_empty());
        assert!(
            app.console_decision_error
                .as_deref()
                .is_some_and(|error| error.contains(failure))
        );
        fs::remove_dir(&path).unwrap();
        fs::rename(saved, path).unwrap();
        app.shutdown().await;
    }
}
