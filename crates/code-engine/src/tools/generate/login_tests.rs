//! Image generation through a provider with a wsmp login.
use super::tests::{
    CommitGate, generate_for_test, generation_session, recording_generation_server,
};
use super::*;

#[tokio::test]
async fn generation_bearer_retries_with_rejected_token_and_second_401_logs_out() {
    use crate::model::bearer;
    use crate::schema::{EngineError, ErrorKind};
    use code_login::{Secret, TokenError};
    use std::cell::RefCell;
    for last in [200, 401] {
        let (url, _stop, server) = recording_generation_server(vec![401, last]).await;
        let (temp, session) = generation_session(json!({
            "type":"openai-responses", "baseUrl":url,
            "auth":{"type":"wsmp", "origin":url, "store":"file"},
            "models":{"m":{"capabilities":{"output":["image"]}}}
        }));
        let snapshot = session.control.config.lock().unwrap().clone();
        let (provider, model) = snapshot.model("p/m").unwrap();
        let calls = RefCell::new(Vec::new());
        let token = async |previous: Option<Secret>| {
            calls.borrow_mut().push(previous.clone());
            Ok(Secret::new(previous.map_or("first", |_| "second")))
        };
        let reject = async |token| {
            assert!(token == Secret::new("second"));
            Err(TokenError::LoggedOut {
                provider_id: "p".into(),
            })
        };
        let direct = reqwest::Client::builder().no_proxy().build().unwrap();
        let result = send(
            ProviderType::OpenaiResponses,
            provider,
            model,
            json!({"model":"m","input":"image"}),
            temp.path(),
            Limits::new(4096),
            &CancellationToken::new(),
            async |_, request| {
                bearer::send_with(&direct, request, provider.login().is_some(), token, reject)
                    .await
                    .map(|(response, _)| response)
            },
        )
        .await;
        if last == 401 {
            let error = result.err().unwrap();
            let auth = error.downcast_ref::<EngineError>().unwrap();
            assert_eq!(auth.kind, ErrorKind::Auth);
            assert!(!auth.retryable);
        } else {
            assert!(result.is_ok());
        }
        assert_eq!(*calls.borrow(), vec![None, Some(Secret::new("first"))]);
        let requests = server.await.unwrap();
        assert!(requests[0].starts_with("POST /responses "));
        assert!(requests[0].contains("authorization: Bearer first"));
        assert!(requests[1].contains("authorization: Bearer second"));
        // Compare as JSON: key order depends on serde_json features.
        for request in requests {
            let body = request.split_once("\r\n\r\n").unwrap().1;
            assert_eq!(
                serde_json::from_str::<Value>(body).unwrap(),
                json!({"input":"image","model":"m"})
            );
        }
    }
}

#[tokio::test]
async fn generation_missing_credential_uses_production_auth_without_sending_request() {
    use crate::schema::{EngineError, ErrorKind};
    let (url, stop, server) = recording_generation_server(vec![200]).await;
    let (temp, session) = generation_session(json!({
        "type":"openai-responses", "baseUrl":url,
        "auth":{"type":"wsmp", "origin":url, "store":"file"},
        "models":{"m":{"capabilities":{"output":["image"]}}}
    }));
    let gate = CommitGate::open();
    let barrier = CommitBarrier::default();
    let cancel = CancellationToken::new();
    let path = temp.path().join("missing.png");
    let result = generate_for_test(&session, &gate, &barrier, &cancel, &path).await;
    let error = result.err().unwrap();
    stop.cancel();
    let requests = server.await.unwrap();
    let auth = error.downcast_ref::<EngineError>().unwrap();
    assert_eq!(auth.kind, ErrorKind::Auth);
    assert!(!auth.retryable);
    assert!(auth.message.contains("login") && auth.message.contains("ended"));
    assert!(requests.is_empty(), "logged-out generation sent a request");
    assert!(!temp.path().join("missing.png").exists());
    session.shutdown().await.unwrap();
}
