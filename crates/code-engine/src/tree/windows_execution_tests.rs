use super::*;
use crate::harness_api::{ExternalActionKind, ExternalActionRequest, ExternalGateDecision};

#[tokio::test]
async fn harness_execute_is_rejected_with_or_without_command_details() {
    let (temp, store) = crate::test_support::store(json!({}));
    let session = Session::create(store, temp.path().to_owned(), Default::default()).unwrap();
    let cancel = CancellationToken::new();
    for mode in [PermissionMode::Yolo, PermissionMode::Unattended] {
        session.set_mode(mode).unwrap();
        for command in [None, Some("  "), Some("echo hello")] {
            let request = ExternalActionRequest {
                harness: "test-harness".into(),
                tool_call_id: "execute".into(),
                action_kind: ExternalActionKind::Execute,
                title: "Run a command".into(),
                command: command.map(str::to_owned),
                paths: vec![],
                raw_input: None,
            };
            let decision = tokio::time::timeout(
                Duration::from_secs(5),
                harness_gate::authorize_action(
                    &session.control,
                    &session.gate,
                    "root",
                    temp.path(),
                    request,
                    &cancel,
                ),
            )
            .await
            .expect("harness execution refusal");
            assert!(
                matches!(decision, ExternalGateDecision::Reject(reason) if reason.contains("external harness execution is unavailable on Windows"))
            );
            assert!(session.control.approvals.lock().unwrap().is_empty());
        }
    }
    session.shutdown().await.unwrap();
}

#[tokio::test]
async fn windows_agent_job_input_is_refused_before_waiting_for_stdin() {
    let (temp, store) = crate::test_support::store(json!({"permissions":{"mode":"yolo"}}));
    let session = Session::create(store, temp.path().to_owned(), Default::default()).unwrap();
    let cancel = CancellationToken::new();
    let barrier = Arc::new(CommitBarrier::default());
    let job = session
        .control
        .start_job(
            "root",
            "shell",
            "echo hello".into(),
            None,
            cancel.clone(),
            barrier.clone(),
        )
        .unwrap();
    let call = ToolCall {
        id: "job-input".into(),
        name: "jobs".into(),
        arguments: json!({"action":"input","jobId":job.id,"chars":"hello"}),
        complete: true,
    };
    let error = {
        let state = session.state.lock().await;
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        tokio::time::timeout(
            Duration::from_secs(5),
            execute(&state, &call, &cancel, barrier, &tx, None),
        )
        .await
        .expect("job input refusal")
        .unwrap_err()
    };
    assert!(
        error
            .message
            .contains("agent job input is unavailable on Windows")
    );
    assert!(session.control.approvals.lock().unwrap().is_empty());
    session
        .control
        .finish_job(&job.id, "done", String::new(), None)
        .unwrap();
    session.shutdown().await.unwrap();
}
