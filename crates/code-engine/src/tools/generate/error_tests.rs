//! A generation provider's error reaches the model only as one bounded,
//! redacted field (`provider_error::quote`).
use super::tests::{CommitGate, generate_for_test, generation_session};
use super::*;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

/// Answers one request with `status` and `body`.
async fn answering(status: u16, body: String) -> (String, tokio::task::JoinHandle<()>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let task = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let mut request = Vec::new();
        while !request.ends_with(b"\r\n\r\n") {
            request.push(socket.read_u8().await.unwrap());
        }
        let length = String::from_utf8_lossy(&request)
            .lines()
            .find_map(|line| {
                let (name, value) = line.split_once(':')?;
                name.eq_ignore_ascii_case("content-length")
                    .then(|| value.trim().parse::<usize>().unwrap())
            })
            .unwrap();
        socket.read_exact(&mut vec![0; length]).await.unwrap();
        let head = format!(
            "HTTP/1.1 {status} X\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        );
        socket.write_all(head.as_bytes()).await.unwrap();
        socket.write_all(body.as_bytes()).await.unwrap();
    });
    (url, task)
}

async fn error_for(status: u16, body: Value) -> String {
    let (url, server) = answering(status, body.to_string()).await;
    let (temp, session) = generation_session(json!({
        "type":"openai-responses", "baseUrl":url,
        "headers":{"x-api-key":"gen-secret-0123456789"},
        "models":{"m":{"capabilities":{"output":["image"]}}}
    }));
    let path = temp.path().join("out.png");
    let (gate, barrier, cancel) = (
        CommitGate::open(),
        CommitBarrier::default(),
        CancellationToken::new(),
    );
    let result = generate_for_test(&session, &gate, &barrier, &cancel, &path).await;
    server.await.unwrap();
    session.shutdown().await.unwrap();
    format!("{:#}", result.err().unwrap())
}

#[tokio::test]
async fn a_generation_error_quotes_one_redacted_bounded_line() {
    let long = format!(
        "bad\u{202e} key gen-secret-0123456789\r\nfor {}",
        "x".repeat(600)
    );
    for (status, body) in [
        (
            400,
            json!({"error":{"message":long},"echo":"SECRET PROMPT"}),
        ),
        // A 2xx reply can carry an error too.
        (200, json!({"error":long,"echo":"SECRET PROMPT"})),
    ] {
        let message = error_for(status, body).await;
        let prefix = format!("generation failed (HTTP {status}): ");
        let reason = message.strip_prefix(&prefix).expect(&message);
        assert!(reason.starts_with("bad key [redacted] for xxx"), "{reason}");
        assert_eq!(reason.chars().count(), 200, "{reason}");
        assert!(reason.ends_with('…'));
        assert!(!message.contains("gen-secret") && !message.contains("SECRET PROMPT"));
    }
}

#[tokio::test]
async fn a_generation_error_without_a_message_field_is_generic() {
    let body = json!({"error":{"code":7},"detail":["SECRET PROMPT"]});
    assert_eq!(
        error_for(500, body).await,
        "generation failed (HTTP 500): request failed"
    );
}

/// A message in a reply large enough to spill to disk is read from there,
/// never quoted as its placeholder, and quoted the same bounded way only
/// when read whole: a credential anywhere in it is redacted, and a message
/// too long to read whole is not quoted at all.
#[tokio::test]
async fn a_spilled_generation_error_is_read_whole_and_quoted_the_same_way() {
    let key = "gen-secret-0123456789";
    for (message, expected) in [
        (
            format!("bad key {key} for {}", "x".repeat(4096)),
            Some("bad key [redacted] for xxx"),
        ),
        // Past any shorter read: collapsed whitespace brings it into view.
        (
            format!("bad{}{key} tail", " ".repeat(40_000)),
            Some("bad [redacted] tail"),
        ),
        (
            format!("bad{}{key} tail", " ".repeat(provider_error::QUOTE_BYTES)),
            None,
        ),
    ] {
        for spill in [true, false] {
            let reason = spilled_error(json!({"error":{"message":&message}}), spill).await;
            match expected {
                Some(start) => assert!(reason.starts_with(start), "{reason}"),
                None => assert_eq!(reason, "request failed"),
            }
            assert!(reason.chars().count() <= 200 && !reason.contains("gen-secret"));
        }
    }
}

/// The reason a 200 reply carrying `body`'s error is refused with; `spill`
/// sends it through a disk spill, keeping long strings in the file.
async fn spilled_error(body: Value, spill: bool) -> String {
    let (url, server) = answering(200, body.to_string()).await;
    let (temp, session) = generation_session(json!({
        "type":"openai-responses", "baseUrl":url,
        "headers":{"x-api-key":"gen-secret-0123456789"},
        "models":{"m":{"capabilities":{"output":["image"]}}}
    }));
    let snapshot = session.control.config.lock().unwrap().clone();
    let (provider, model) = snapshot.model("p/m").unwrap();
    let limits = match spill {
        true => Limits {
            text_cap: 2048,
            inline_string: 64,
            ..Limits::new(1 << 20)
        },
        false => Limits::new(1 << 20),
    };
    let error = send(
        ProviderType::OpenaiResponses,
        provider,
        model,
        json!({"model":"m","input":"image"}),
        temp.path(),
        limits,
        &CancellationToken::new(),
        async |client, request| {
            let request = request.build().unwrap();
            let credentials = provider_error::Credentials::sent(&request, None);
            Ok((client.execute(request).await.unwrap(), credentials))
        },
    )
    .await
    .err()
    .unwrap()
    .to_string();
    server.await.unwrap();
    session.shutdown().await.unwrap();
    error
        .strip_prefix("generation failed (HTTP 200): ")
        .expect(&error)
        .to_owned()
}
