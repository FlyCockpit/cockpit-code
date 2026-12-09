use super::*;
use crate::{EngineEvent, Session, tools::YoloGate};
use std::time::Duration;
use tokio::sync::{Notify, mpsc};

fn shell(cwd: &Path, id: &str) -> PreparedOperation {
    let mut op = PreparedOperation::metadata(
        ToolCall {
            id: id.into(),
            name: "shell".into(),
            arguments: json!({"command":"echo hello"}),
            complete: true,
        },
        cwd.to_owned(),
        None,
    );
    op.command = Some("echo hello".into());
    op
}

async fn approval(events: &mut mpsc::UnboundedReceiver<EngineEvent>) -> ApprovalRequest {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let EngineEvent::ApprovalRequest { request } = events.recv().await.unwrap() {
                assert_eq!(request.tool, "shell");
                assert!(request.grant_key.is_none());
                return request;
            }
        }
    })
    .await
    .expect("shell approval event")
}

#[tokio::test]
async fn neither_gate_can_admit_an_unattended_windows_shell() {
    let (temp, store) = crate::test_support::store(json!({"permissions":{"mode":"unattended"}}));
    let session = Session::create(store, temp.path().to_owned(), Default::default()).unwrap();
    let mut events = session.subscribe();
    let op = shell(temp.path(), "unattended");
    for custom in [None, Some(Arc::new(YoloGate) as Arc<dyn PermissionGate>)] {
        let gate = session_gate(session.control.clone(), session.config.clone(), custom);
        let error = tokio::time::timeout(
            Duration::from_secs(5),
            gate.authorize(&op, &CancellationToken::new()),
        )
        .await
        .expect("unattended authorization")
        .unwrap_err();
        assert!(error.to_string().contains("in an attended session"));
    }
    assert!(session.control.approvals.lock().unwrap().is_empty());
    assert!(
        !std::iter::from_fn(|| events.try_recv().ok())
            .any(|event| matches!(event, EngineEvent::ApprovalRequest { .. }))
    );
    session.shutdown().await.unwrap();
}

#[tokio::test]
async fn switching_to_unattended_retires_pending_shell_approval() {
    let (temp, store) = crate::test_support::store(json!({"permissions":{"mode":"yolo"}}));
    let session = Session::create(store, temp.path().to_owned(), Default::default()).unwrap();
    let mut events = session.subscribe();
    let op = shell(temp.path(), "pending");
    let gate = session.gate.clone();
    let pending = tokio::spawn(async move { gate.authorize(&op, &CancellationToken::new()).await });
    let request = approval(&mut events).await;
    let queued_op = shell(temp.path(), "queued");
    let cancel = CancellationToken::new();
    let queued = session.gate.authorize(&queued_op, &cancel);
    tokio::pin!(queued);
    tokio::select! {
        biased;
        result = &mut queued => panic!("approval should be waiting for the queue: {result:?}"),
        () = std::future::ready(()) => {}
    }
    session.set_mode(PermissionMode::Unattended).unwrap();
    let error = tokio::time::timeout(Duration::from_secs(5), pending)
        .await
        .expect("transition retires the shell approval")
        .unwrap()
        .unwrap_err();
    assert!(error.to_string().contains(crate::UNATTENDED_DENIED));
    let queued_error = tokio::time::timeout(Duration::from_secs(5), queued)
        .await
        .expect("queued approval rechecks mode before enqueue")
        .unwrap_err();
    assert!(queued_error.to_string().contains(crate::UNATTENDED_DENIED));
    session.set_mode(PermissionMode::Manual).unwrap();
    assert!(
        session
            .respond_approval(&request.id, ApprovalDecision::Once)
            .is_err()
    );
    session.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_shell_approval_is_one_shot_and_confirmation_rechecks_mode() {
    let (temp, store) = crate::test_support::store(json!({"permissions":{"mode":"yolo"}}));
    let session = Session::create(store, temp.path().to_owned(), Default::default()).unwrap();
    let mut events = session.subscribe();
    for custom in [None, Some(Arc::new(YoloGate) as Arc<dyn PermissionGate>)] {
        let gate = session_gate(session.control.clone(), session.config.clone(), custom);
        let cancel = CancellationToken::new();
        for id in ["first", "next"] {
            let op = shell(temp.path(), id);
            let (authorized, ()) = tokio::join!(gate.authorize(&op, &cancel), async {
                let request = approval(&mut events).await;
                assert_eq!(request.call_id, id);
                session
                    .respond_approval(&request.id, ApprovalDecision::Session)
                    .unwrap();
            });
            authorized.unwrap();
            gate.confirm(&op).unwrap();
            session.set_mode(PermissionMode::Unattended).unwrap();
            assert!(
                gate.confirm(&op)
                    .unwrap_err()
                    .to_string()
                    .contains("in an attended session")
            );
            assert!(
                session
                    .control
                    .with_attended_shell::<()>(|| panic!("unattended launch"))
                    .is_err()
            );
            session.set_mode(PermissionMode::Yolo).unwrap();
        }
    }
    session.shutdown().await.unwrap();
}

struct WaitingGate {
    started: Notify,
    release: Notify,
}

#[async_trait]
impl PermissionGate for WaitingGate {
    async fn authorize(&self, _: &PreparedOperation, _: &CancellationToken) -> Result<()> {
        self.started.notify_one();
        self.release.notified().await;
        Ok(())
    }
}

#[tokio::test]
async fn custom_authorization_rechecks_mode_after_the_custom_gate() {
    let (temp, store) = crate::test_support::store(json!({}));
    let session = Session::create(store, temp.path().to_owned(), Default::default()).unwrap();
    let custom = Arc::new(WaitingGate {
        started: Notify::new(),
        release: Notify::new(),
    });
    let gate = session_gate(
        session.control.clone(),
        session.config.clone(),
        Some(custom.clone()),
    );
    let mut events = session.subscribe();
    let op = shell(temp.path(), "custom-delay");
    let cancel = CancellationToken::new();
    let (authorized, ()) = tokio::join!(gate.authorize(&op, &cancel), async {
        let request = approval(&mut events).await;
        session
            .respond_approval(&request.id, ApprovalDecision::Once)
            .unwrap();
        tokio::time::timeout(Duration::from_secs(5), custom.started.notified())
            .await
            .expect("custom authorization");
        session.set_mode(PermissionMode::Unattended).unwrap();
        custom.release.notify_one();
    });
    assert!(
        authorized
            .unwrap_err()
            .to_string()
            .contains("in an attended session")
    );
    session.shutdown().await.unwrap();
}
