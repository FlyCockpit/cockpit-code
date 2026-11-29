//! Retry policy for one model request.
//! - `Network` means the connection never opened (DNS, refused, connect
//!   timeout), so nothing was sent or billed. Without a fallback model it
//!   waits for the network with no cap; with one it retries once, then the
//!   turn moves to the fallback.
//! - Every other retryable failure (first-token or idle timeout, an
//!   interrupted or truncated stream, 5xx, rate limits) happened after the
//!   prompt may have reached the provider. At most `MAX_RETRIES` of these
//!   are retried, with full backoff and no reconnect shortcut, so an
//!   unattended or `/goal` run cannot resend a full prompt forever. With a
//!   fallback model, a timeout, cut-off stream or 5xx is retried once and
//!   then the turn switches; rate limits keep their capped retries.
//! - The HTTP client's connect timeout stays below the first-token deadline
//!   ([`connect_timeout`]), so a connection that never opens fails as a
//!   transport connect error (`Network`) before the deadline; a deadline
//!   that fires means the connection opened and the prompt may have been
//!   sent.
use crate::schema::{EngineError, ErrorKind};
use std::time::Duration;

/// Whether `error` may be retried after `attempt` failed attempts, of which
/// `sent_failures` reached the provider, under the module's policy.
pub(super) fn retry_allowed(
    error: &EngineError,
    attempt: usize,
    sent_failures: usize,
    retry_limit: usize,
    fallback_ready: bool,
) -> bool {
    if !error.retryable || retry_limit == 0 {
        return false;
    }
    match error.kind {
        ErrorKind::Network | ErrorKind::Unavailable if fallback_ready => attempt < 1,
        ErrorKind::Network => true,
        _ => sent_failures < retry_limit,
    }
}
/// Connection setup gets at most 30 s and always ends before the
/// first-token deadline, so a connection that never opens surfaces as a
/// connect error (`Network`, nothing sent) rather than a deadline.
pub(super) fn connect_timeout(first_token_secs: u64) -> Duration {
    Duration::from_millis(first_token_secs.saturating_mul(750)).min(Duration::from_secs(30))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::retry::MAX_RETRIES;

    fn error(kind: ErrorKind) -> EngineError {
        EngineError {
            kind,
            ..EngineError::unavailable("x")
        }
    }

    #[test]
    fn sent_failures_are_capped_and_offline_waits_are_not() {
        let timeout = error(ErrorKind::Unavailable);
        let rate = error(ErrorKind::RateLimit);
        let offline = error(ErrorKind::Network);
        for sent in 0..MAX_RETRIES {
            assert!(retry_allowed(&timeout, 100, sent, MAX_RETRIES, false));
            assert!(retry_allowed(&rate, sent, sent, MAX_RETRIES, false));
        }
        assert!(!retry_allowed(
            &timeout,
            MAX_RETRIES,
            MAX_RETRIES,
            MAX_RETRIES,
            false
        ));
        assert!(!retry_allowed(
            &rate,
            MAX_RETRIES,
            MAX_RETRIES,
            MAX_RETRIES,
            false
        ));
        // Nothing was sent while offline, so it waits for the network.
        assert!(retry_allowed(
            &offline,
            10_000,
            MAX_RETRIES,
            MAX_RETRIES,
            false
        ));
        // With a fallback, one retry and then the fallback takes the turn.
        for kind in [ErrorKind::Network, ErrorKind::Unavailable] {
            assert!(retry_allowed(&error(kind), 0, 0, MAX_RETRIES, true));
            assert!(!retry_allowed(&error(kind), 1, 0, MAX_RETRIES, true));
        }
        // Disabled retries and non-retryable errors never retry.
        assert!(!retry_allowed(&offline, 0, 0, 0, false));
        assert!(!retry_allowed(
            &EngineError::bad("x"),
            0,
            0,
            MAX_RETRIES,
            false
        ));
    }

    #[test]
    fn connections_time_out_before_the_first_token_deadline() {
        use std::time::Duration;
        assert_eq!(connect_timeout(1), Duration::from_millis(750));
        assert_eq!(connect_timeout(20), Duration::from_secs(15));
        assert_eq!(connect_timeout(120), Duration::from_secs(30));
        for secs in 1..200 {
            assert!(connect_timeout(secs) < Duration::from_secs(secs));
        }
    }

    /// A local provider that reads each request, then either answers 503
    /// with `Retry-After: 0` or drops the connection mid-request. Returns the
    /// model and a counter of requests that reached it.
    async fn failing_provider(
        drop_connection: bool,
    ) -> (
        crate::model::Model,
        std::sync::Arc<std::sync::atomic::AtomicUsize>,
    ) {
        use std::sync::atomic::Ordering;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let hits = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counter = hits.clone();
        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                let mut request = Vec::new();
                let mut bytes = [0; 4096];
                while !request.windows(4).any(|w| w == b"\r\n\r\n") {
                    match socket.read(&mut bytes).await {
                        Ok(0) | Err(_) => break,
                        Ok(n) => request.extend_from_slice(&bytes[..n]),
                    }
                }
                counter.fetch_add(1, Ordering::SeqCst);
                if !drop_connection {
                    let _ = socket
                        .write_all(
                            b"HTTP/1.1 503 Service Unavailable\r\nRetry-After: 0\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                        )
                        .await;
                }
            }
        });
        let (_dir, store) = crate::test_support::store(serde_json::json!({}));
        let providers = store.directories().config.join("providers");
        std::fs::create_dir_all(&providers).unwrap();
        let provider = serde_json::json!({
            "type":"openai-chat", "baseUrl":format!("http://{address}"),
            "models":{"m":{"capabilities":{"input":["text"],"output":["text"]}}},
        });
        std::fs::write(providers.join("p.json"), provider.to_string()).unwrap();
        let store = code_config::ConfigStore::load(store.directories()).unwrap();
        let (provider, config) = store.model("p/m").unwrap();
        let (provider, config) = (provider.clone(), config.clone());
        let model =
            crate::model::Model::new("p".into(), "m".into(), provider, config, None).unwrap();
        (model, hits)
    }

    fn user_turn() -> Vec<crate::schema::HistoryEvent> {
        vec![crate::schema::HistoryEvent::User {
            attachments: vec![],
            text: "hi".into(),
        }]
    }

    #[tokio::test]
    async fn provider_failures_stop_after_the_retry_cap() {
        use std::sync::atomic::Ordering;
        let (model, hits) = failing_provider(false).await;
        let request = model
            .prepare("system", &[], &user_turn(), "session")
            .unwrap();
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let cancel = tokio_util::sync::CancellationToken::new();
        let error = model.stream(&request, &tx, &cancel).await.err().unwrap();
        assert_eq!(error.kind, crate::schema::ErrorKind::Unavailable);
        assert_eq!(hits.load(Ordering::SeqCst), crate::retry::MAX_RETRIES + 1);
    }

    #[tokio::test]
    async fn interrupted_requests_are_capped_and_never_wait_for_reconnect() {
        use std::sync::atomic::Ordering;
        let (model, hits) = failing_provider(true).await;
        let mut request = model
            .prepare("system", &[], &user_turn(), "session")
            .unwrap();
        request.retry_limit = 2;
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let cancel = tokio_util::sync::CancellationToken::new();
        let error = tokio::time::timeout(
            std::time::Duration::from_secs(30),
            model.stream(&request, &tx, &cancel),
        )
        .await
        .expect("interrupted requests must not retry forever")
        .err()
        .unwrap();
        // The request reached the provider, so it is a capped failure, not an
        // offline wait (`Network` would retry without limit).
        assert_eq!(error.kind, crate::schema::ErrorKind::Unavailable);
        assert_eq!(hits.load(Ordering::SeqCst), 3);
        drop(tx);
        while let Some(event) = rx.recv().await {
            assert!(
                !matches!(event, crate::schema::EngineEvent::Reconnecting { .. }),
                "post-connect failures must not take the reconnect shortcut"
            );
        }
    }
}
