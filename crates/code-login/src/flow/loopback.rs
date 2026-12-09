use crate::{Instance, LoginError, LoginUi, Notice, Secret, contract};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use sha2::{Digest, Sha256};
use std::time::Duration;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
};
use tokio_util::sync::CancellationToken;

fn random(bytes: usize) -> Result<Secret, LoginError> {
    let mut data = vec![0; bytes];
    getrandom::fill(&mut data).map_err(|_| {
        LoginError::Protocol("secure randomness unavailable; try again on this machine".into())
    })?;
    Ok(Secret::new(URL_SAFE_NO_PAD.encode(data)))
}
fn constant_eq(a: &str, b: &str) -> bool {
    // Hashing first gives fixed-length values even for malformed state input.
    let a = Sha256::digest(a.as_bytes());
    let b = Sha256::digest(b.as_bytes());
    a.iter()
        .zip(b.iter())
        .fold(0u8, |diff, (x, y)| diff | (x ^ y))
        == 0
}

pub(super) async fn authorize(
    client: &reqwest::Client,
    instance: &Instance,
    machine: &str,
    ui: &dyn LoginUi,
    cancel: &CancellationToken,
) -> Result<super::Grant, LoginError> {
    let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
        .await
        .map_err(|_| {
            LoginError::Network("could not listen on loopback; try login with --device".into())
        })?;
    let port = listener
        .local_addr()
        .map_err(|_| LoginError::Network("could not find the loopback port; try --device".into()))?
        .port();
    let redirect = format!(
        "http://127.0.0.1:{port}{}",
        instance.oauth().redirect_path()
    );
    let verifier = random(48)?; // 64 base64url characters, without padding.
    let state = random(32)?;
    let challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.expose().as_bytes()));
    let mut url = instance
        .origin()
        .check_url(instance.metadata().authorize())?;
    url.query_pairs_mut()
        .extend_pairs(contract::authorization_query(
            instance.oauth().client_id(),
            &redirect,
            &instance.oauth().scope(),
            instance.oauth().resource(),
            state.expose(),
            &challenge,
            machine,
        ));
    let opened = ui.open_browser(url.as_str());
    ui.notice(Notice::Browser {
        url: url.into(),
        opened,
    });
    let code = callback(
        listener,
        &state,
        instance.oauth().issuer(),
        instance.oauth().redirect_path(),
        Duration::from_secs(300),
        cancel,
    )
    .await?;
    let reply = super::redeem(
        client
            .post(instance.metadata().token())
            .form(&contract::code_form(
                instance.oauth().client_id(),
                instance.oauth().resource(),
                code.expose(),
                &redirect,
                verifier.expose(),
            )),
        client,
        instance,
        cancel,
    )
    .await?;
    let super::Redemption::Pending(reply) = reply else {
        let super::Redemption::Granted(grant) = reply else {
            unreachable!()
        };
        return Ok(grant);
    };
    Err(LoginError::Protocol(format!(
        "authorization failed ({}); run login again",
        reply.oauth_error()
    )))
}

async fn callback(
    listener: TcpListener,
    state: &Secret,
    issuer: &str,
    path: &str,
    timeout: Duration,
    cancel: &CancellationToken,
) -> Result<Secret, LoginError> {
    tokio::select! { biased;
        _ = cancel.cancelled() => Err(LoginError::Cancelled),
        result = tokio::time::timeout(timeout, receive(listener, state, issuer, path)) => result.unwrap_or_else(|_| Err(LoginError::TimedOut("browser approval timed out; run login again".into())))
    }
}
async fn receive(
    listener: TcpListener,
    state: &Secret,
    issuer: &str,
    path: &str,
) -> Result<Secret, LoginError> {
    let mut readers = tokio::task::JoinSet::new();
    loop {
        tokio::select! {
            accepted = listener.accept(), if readers.len() < 16 => {
                let (socket, _) = accepted.map_err(|_| LoginError::Network("loopback connection failed; run login again".into()))?;
                let state = state.clone();
                let issuer = issuer.to_owned();
                let path = path.to_owned();
                readers.spawn(async move {
                    tokio::time::timeout(Duration::from_secs(5), read_callback(socket, &state, &issuer, &path)).await.ok().flatten()
                });
            }
            completed = readers.join_next(), if !readers.is_empty() => {
                if let Some(Ok(Some(result))) = completed {
                    // Only an authenticated callback consumes the listener.
                    return result;
                }
            }
        }
    }
}
async fn read_callback(
    mut socket: tokio::net::TcpStream,
    state: &Secret,
    issuer: &str,
    path: &str,
) -> Option<Result<Secret, LoginError>> {
    let mut request = Vec::new();
    let mut chunk = [0u8; 1024];
    while request.len() < 16 * 1024 {
        let n = socket.read(&mut chunk).await.ok()?;
        if n == 0 {
            break;
        }
        request.extend_from_slice(&chunk[..n]);
        if request.windows(4).any(|v| v == b"\r\n\r\n") {
            break;
        }
    }
    let line = std::str::from_utf8(&request).ok()?.lines().next()?;
    let mut words = line.split_whitespace();
    let method = words.next()?;
    let target = words.next()?;
    let url = target
        .starts_with('/')
        .then_some(target)
        .filter(|s| !s.starts_with("//"))
        .and_then(|s| url::Url::parse(&format!("http://127.0.0.1{s}")).ok())?;
    let result =
        if method == "GET" && url.path() == path && request.windows(4).any(|v| v == b"\r\n\r\n") {
            // Only state authenticates a callback. Once it matches, report
            // OAuth and protocol failures immediately instead of timing out.
            url.query_pairs()
                .any(|(key, value)| key == "state" && constant_eq(&value, state.expose()))
                .then(|| validate_callback(&url, state, issuer))
        } else {
            None
        };
    let response = if result.is_some() {
        "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nCache-Control: no-store\r\nContent-Security-Policy: default-src 'none'\r\nContent-Length: 35\r\nConnection: close\r\n\r\nReturn to Cockpit Code to continue."
    } else {
        "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
    };
    let _ = tokio::time::timeout(
        Duration::from_secs(1),
        socket.write_all(response.as_bytes()),
    )
    .await;
    result
}

fn validate_callback(url: &url::Url, state: &Secret, issuer: &str) -> Result<Secret, LoginError> {
    let mut fields = std::collections::HashMap::new();
    for (key, value) in url.query_pairs() {
        if fields
            .insert(key.into_owned(), value.into_owned())
            .is_some()
        {
            return Err(LoginError::Protocol(
                "duplicate callback parameter; run login again".into(),
            ));
        }
    }
    if !fields
        .get("state")
        .is_some_and(|s| constant_eq(s, state.expose()))
    {
        return Err(LoginError::Protocol(
            "browser callback state did not match; run login again".into(),
        ));
    }
    if fields.get("iss").is_none_or(|s| s != issuer) {
        return Err(LoginError::Protocol(
            "browser callback issuer did not match; run login again".into(),
        ));
    }
    if fields.contains_key("error") {
        return Err(LoginError::Denied(
            "the request was denied in the browser".into(),
        ));
    }
    fields
        .remove("code")
        .filter(|s| !s.is_empty())
        .map(Secret::new)
        .ok_or_else(|| {
            LoginError::Protocol(
                "browser callback has no authorization code; run login again".into(),
            )
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn one_callback_loopback_only_ignores_favicon_and_closes() {
        let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let address = listener.local_addr().unwrap();
        assert_eq!(address.ip(), std::net::Ipv4Addr::LOCALHOST);
        let task = tokio::spawn(async move {
            callback(
                listener,
                &Secret::new("state"),
                "https://host/api/auth",
                "/callback",
                Duration::from_secs(5),
                &CancellationToken::new(),
            )
            .await
        });
        let mut stalled = tokio::net::TcpStream::connect(address).await.unwrap();
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        assert_eq!(
            client
                .get(format!("http://{address}/favicon.ico"))
                .send()
                .await
                .unwrap()
                .status(),
            404
        );
        client
            .get(format!("http://{address}/callback?state=state&code=secret&iss=https%3A%2F%2Fhost%2Fapi%2Fauth"))
            .send()
            .await
            .unwrap();
        assert!(task.await.unwrap().unwrap().expose() == "secret");
        // Closing the listener ends the connection still waiting on it. A new
        // connect would not show that: another test can be given the port.
        let mut byte = [0; 1];
        let ended = tokio::time::timeout(Duration::from_secs(2), stalled.read(&mut byte)).await;
        assert!(matches!(ended, Ok(Ok(0) | Err(_))), "{ended:?}");
    }
    #[test]
    fn callback_state_issuer_denial_and_missing_code() {
        for (query, variant) in [
            ("state=wrong&error=access_denied", "protocol"),
            ("state=ok&iss=wrong&code=x", "protocol"),
            ("state=ok&iss=issuer&error=access_denied", "denied"),
            ("state=ok&code=x", "protocol"),
            ("state=ok&iss=issuer&iss=issuer&code=x", "protocol"),
            ("state=ok&iss=issuer", "protocol"),
        ] {
            let result = validate_callback(
                &url::Url::parse(&format!("http://127.0.0.1/callback?{query}")).unwrap(),
                &Secret::new("ok"),
                "issuer",
            );
            assert!(matches!(
                (variant, result),
                ("protocol", Err(LoginError::Protocol(_))) | ("denied", Err(LoginError::Denied(_)))
            ));
        }
    }
    #[tokio::test]
    async fn authenticated_callback_reports_oauth_and_protocol_errors_immediately() {
        for query in [
            "state=ok&iss=issuer&error=access_denied",
            "state=ok&iss=issuer",
            "state=ok&iss=issuer&code=one&code=two",
            "state=ok&state=other&iss=issuer&code=one",
        ] {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let address = listener.local_addr().unwrap();
            let task = tokio::spawn(async move {
                callback(
                    listener,
                    &Secret::new("ok"),
                    "issuer",
                    "/callback",
                    Duration::from_secs(300),
                    &CancellationToken::new(),
                )
                .await
            });
            let client = reqwest::Client::builder().no_proxy().build().unwrap();
            assert_eq!(
                client
                    .get(format!(
                        "http://{address}/callback?state=wrong&iss=issuer&code=x"
                    ))
                    .send()
                    .await
                    .unwrap()
                    .status(),
                404
            );
            client
                .get(format!("http://{address}/callback?{query}"))
                .send()
                .await
                .unwrap();
            let result = tokio::time::timeout(Duration::from_secs(1), task)
                .await
                .unwrap()
                .unwrap();
            assert!(matches!(
                result,
                Err(LoginError::Denied(_) | LoginError::Protocol(_))
            ));
        }
    }
    #[tokio::test]
    async fn callback_timeout_and_cancel() {
        for cancelled in [false, true] {
            let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
                .await
                .unwrap();
            let cancel = CancellationToken::new();
            if cancelled {
                cancel.cancel();
            }
            let result = callback(
                listener,
                &Secret::new("s"),
                "issuer",
                "/callback",
                Duration::from_millis(5),
                &cancel,
            )
            .await;
            assert!(matches!(
                (cancelled, result),
                (true, Err(LoginError::Cancelled)) | (false, Err(LoginError::TimedOut(_)))
            ));
        }
    }
}
