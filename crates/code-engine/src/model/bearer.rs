//! Apply a login token and retry once when the server rejects it.
use crate::schema::{EngineError, ErrorKind};
use code_config::LoginRef;
use code_login::{Secret, TokenError};
use reqwest::{
    Client, RequestBuilder, Response, StatusCode,
    header::{AUTHORIZATION, HeaderValue},
};

type Result<T> = std::result::Result<T, EngineError>;
/// The response, and what authenticated the request it answers.
type Sent = (Response, super::provider_error::Credentials);

pub(crate) async fn send(
    client: &Client,
    login: Option<LoginRef>,
    request: RequestBuilder,
    connect_timeout: std::time::Duration,
) -> Result<Sent> {
    let selected = match &login {
        Some(login) => {
            crate::http_client::for_login_origin(client, login.origin(), connect_timeout)
                .map_err(|_| EngineError::unavailable("could not build login HTTP client"))?
        }
        None => client.clone(),
    };
    let client = &selected;
    send_with(
        client,
        request,
        login.is_some(),
        async |rejected| {
            code_login::access_token(
                client,
                login
                    .as_ref()
                    .expect("login checked before requesting a token"),
                rejected.as_ref(),
            )
            .await
        },
        async |token| {
            let login = login
                .as_ref()
                .expect("login checked before rejecting a token");
            code_login::reject(client, login, &token).await?;
            Err(TokenError::LoggedOut {
                provider_id: login.provider_id().into(),
            })
        },
    )
    .await
}

pub(crate) async fn send_with<F, Fut, R, Rejected>(
    client: &Client,
    request: RequestBuilder,
    authenticated: bool,
    mut token: F,
    reject: R,
) -> Result<Sent>
where
    F: FnMut(Option<Secret>) -> Fut,
    Fut: std::future::Future<Output = std::result::Result<Secret, TokenError>>,
    R: FnOnce(Secret) -> Rejected,
    Rejected: std::future::Future<Output = std::result::Result<Sent, TokenError>>,
{
    let mut request = request
        .build()
        .map_err(|_| EngineError::bad("invalid provider request"))?;
    let mut used = if authenticated {
        Some(token(None).await.map_err(token_error)?)
    } else {
        None
    };
    // A token the server refused is still not for its errors to repeat.
    let mut rejected: Option<Secret> = None;
    for attempt in 0..=1 {
        if let Some(used) = &used {
            request.headers_mut().insert(AUTHORIZATION, bearer(used)?);
        }
        let next = request
            .try_clone()
            .ok_or_else(|| EngineError::bad("provider request body cannot be retried"))?;
        let response = client.execute(next).await.map_err(|e| {
            if e.is_connect() {
                EngineError::network("provider unreachable")
            } else {
                EngineError::unavailable("provider network error")
            }
        })?;
        if response.status() != StatusCode::UNAUTHORIZED || !authenticated {
            let rejected = rejected.as_ref().map(Secret::expose);
            let credentials = super::provider_error::Credentials::sent(&request, rejected);
            return Ok((response, credentials));
        }
        drop(response);
        if attempt == 1 {
            return reject(used.expect("authenticated requests have a token"))
                .await
                .map_err(token_error);
        }
        rejected = used.clone();
        used = Some(token(used).await.map_err(token_error)?);
    }
    unreachable!("two request attempts return a response")
}

fn bearer(token: &Secret) -> Result<HeaderValue> {
    let mut header = HeaderValue::from_str(&format!("Bearer {}", token.expose()))
        .map_err(|_| EngineError::bad("invalid login credential; run /login wsmp again"))?;
    header.set_sensitive(true);
    Ok(header)
}

fn token_error(error: TokenError) -> EngineError {
    match error {
        TokenError::Unavailable(message) => EngineError::unavailable(message),
        error => EngineError {
            kind: ErrorKind::Auth,
            message: error.to_string(),
            retryable: false,
            retry_after_secs: None,
            context_limit: None,
        },
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::{
        io::{Read, Write},
        net::TcpListener,
    };

    fn server(statuses: Vec<u16>) -> (String, std::thread::JoinHandle<Vec<String>>) {
        server_with_body(statuses, "")
    }
    pub(crate) fn server_with_body(
        statuses: Vec<u16>,
        response_body: &str,
    ) -> (String, std::thread::JoinHandle<Vec<String>>) {
        let response_body = response_body.to_owned();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let url = format!("http://{}/", listener.local_addr().unwrap());
        let task = std::thread::spawn(move || {
            statuses
                .into_iter()
                .map(|status| {
                    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
                    let mut stream = loop {
                        match listener.accept() {
                            // BSD sockets inherit the listener's non-blocking mode.
                            Ok((stream, _)) => {
                                stream.set_nonblocking(false).unwrap();
                                break stream;
                            }
                            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                                assert!(
                                    std::time::Instant::now() < deadline,
                                    "request did not arrive"
                                );
                                std::thread::sleep(std::time::Duration::from_millis(1));
                            }
                            Err(_) => panic!("local listener failed"),
                        }
                    };
                    stream
                        .set_read_timeout(Some(std::time::Duration::from_secs(5)))
                        .unwrap();
                    let mut request = Vec::new();
                    while !request.ends_with(b"\r\n\r\n") {
                        let mut byte = [0];
                        stream.read_exact(&mut byte).unwrap();
                        request.push(byte[0]);
                    }
                    let length = String::from_utf8_lossy(&request)
                        .lines()
                        .find_map(|line| {
                            let (name, value) = line.split_once(':')?;
                            name.eq_ignore_ascii_case("content-length")
                                .then(|| value.trim().parse::<usize>().unwrap())
                        })
                        .unwrap_or(0);
                    let mut body = vec![0; length];
                    stream.read_exact(&mut body).unwrap();
                    request.extend(body);
                    write!(
                        stream,
                        "HTTP/1.1 {status} OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{response_body}", response_body.len()
                    )
                    .unwrap();
                    String::from_utf8(request).unwrap()
                })
                .collect()
        });
        (url, task)
    }

    #[test]
    fn bearer_header_is_sensitive_and_errors_are_auth() {
        assert!(
            bearer(&Secret::new("test-credential"))
                .unwrap()
                .is_sensitive()
        );
        let error = token_error(TokenError::LoggedOut {
            provider_id: "p".into(),
        });
        assert_eq!(error.kind, ErrorKind::Auth);
        assert!(!error.retryable);
        assert!(error.message.contains("/login wsmp"));
        assert!(!token_error(TokenError::Store("unlock the store".into())).retryable);
        assert!(token_error(TokenError::Unavailable("try again".into())).retryable);
    }

    #[tokio::test]
    async fn bearer_retries_once_and_second_401_logs_out() {
        for last in [200, 401] {
            let (url, server) = server(vec![401, last]);
            let client = Client::builder().no_proxy().build().unwrap();
            let mut calls = Vec::new();
            let response = send_with(
                &client,
                client
                    .post(url)
                    .header("x-request-test", "kept")
                    .body("same request body"),
                true,
                |rejected| {
                    calls.push(rejected.clone());
                    std::future::ready(Ok(Secret::new(if rejected.is_some() {
                        "second"
                    } else {
                        "first"
                    })))
                },
                |token| async move {
                    assert!(token == Secret::new("second"));
                    Err(TokenError::LoggedOut {
                        provider_id: "p".into(),
                    })
                },
            )
            .await;
            if last == 401 {
                let error = response.unwrap_err();
                assert_eq!(error.kind, ErrorKind::Auth);
                assert!(!error.retryable);
                assert!(error.message.contains("/login wsmp"));
            } else {
                assert_eq!(response.unwrap().0.status().as_u16(), last);
            }
            assert_eq!(calls, vec![None, Some(Secret::new("first"))]);
            let requests = server.join().unwrap();
            assert!(requests[0].contains("authorization: Bearer first"));
            assert!(requests[1].contains("authorization: Bearer second"));
            for request in requests {
                assert!(request.contains("x-request-test: kept"));
                assert!(request.ends_with("same request body"));
            }
        }
    }

    #[tokio::test]
    async fn a_rejection_never_quotes_the_login_token_it_was_sent_with() {
        let reason = r#"{"message":"token first-login-token refreshed-login-token"}"#;
        let (url, server) = server_with_body(vec![401, 400], reason);
        let client = Client::builder().no_proxy().build().unwrap();
        let (response, credentials) = send_with(
            &client,
            client.post(url).body("{}"),
            true,
            |rejected| {
                let token = if rejected.is_some() {
                    "refreshed-login-token"
                } else {
                    "first-login-token"
                };
                std::future::ready(Ok(Secret::new(token)))
            },
            |_| async { unreachable!("the refreshed token was accepted") },
        )
        .await
        .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        server.join().unwrap();
        let error = super::super::provider_error::classify(400, reason, &credentials);
        assert_eq!(
            error.message,
            "provider HTTP 400: request rejected: token [redacted] [redacted]"
        );
    }

    #[tokio::test]
    async fn bearer_logged_out_stops_before_sending() {
        let client = Client::builder().no_proxy().build().unwrap();
        let error = send_with(
            &client,
            client.get("http://127.0.0.1:9/"),
            true,
            |_| async {
                Err(TokenError::LoggedOut {
                    provider_id: "p".into(),
                })
            },
            |_| async { panic!("unexpected rejection") },
        )
        .await
        .unwrap_err();
        assert_eq!(error.kind, ErrorKind::Auth);
        assert!(!error.retryable);
        assert!(error.message.contains("/login wsmp"));
    }

    #[tokio::test]
    async fn bearer_without_login_never_requests_a_token() {
        let (url, server) = server(vec![401]);
        let client = Client::builder().no_proxy().build().unwrap();
        send_with(
            &client,
            client.get(url),
            false,
            |_| async { panic!("unexpected token request") },
            |_| async { panic!("unexpected rejection") },
        )
        .await
        .unwrap();
        assert!(
            !server.join().unwrap()[0]
                .to_lowercase()
                .contains("authorization")
        );
    }
    #[tokio::test]
    async fn second_401_reports_cleanup_failure_as_nonretryable_auth() {
        let (url, server) = server(vec![401, 401]);
        let client = Client::builder().no_proxy().build().unwrap();
        let error = send_with(
            &client,
            client.get(url),
            true,
            |_| async { Ok(Secret::new("test")) },
            |_| async {
                Err(TokenError::Store(
                    "unlock the keychain and retry logout".into(),
                ))
            },
        )
        .await
        .unwrap_err();
        assert_eq!(error.kind, ErrorKind::Auth);
        assert!(!error.retryable);
        assert_eq!(error.message, "unlock the keychain and retry logout");
        server.join().unwrap();
    }

    /// Exercises production send -> login token layer -> private file store,
    /// including the persistence boundary before the second model request.
    #[cfg(unix)]
    #[tokio::test]
    async fn login_store_retry_persists_rotation_and_second_401_cleans_up() {
        use code_config::{AuthKind, CredentialStoreKind, ProviderAuth};
        use std::{
            fs,
            os::unix::fs::PermissionsExt,
            sync::{
                Arc,
                atomic::{AtomicUsize, Ordering},
            },
            time::{Duration, SystemTime, UNIX_EPOCH},
        };
        for final_status in [200, 401] {
            let dir = tempfile::tempdir().unwrap();
            let credentials = dir.path().join("credentials");
            fs::create_dir(&credentials).unwrap();
            fs::set_permissions(&credentials, fs::Permissions::from_mode(0o700)).unwrap();
            let path = credentials.join("engine.json");
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            listener.set_nonblocking(true).unwrap();
            let origin = format!("http://{}", listener.local_addr().unwrap());
            let now = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_secs();
            let fixture = serde_json::json!({"version":1,"origin":origin,"clientId":"cockpit-code",
                "tokenEndpoint":format!("{origin}/token"),"revocationEndpoint":format!("{origin}/revoke"),
                "accessToken":"fixture-first","refreshToken":"fixture-refresh-first","accessExpiresAt":now+600,
                "scope":"models:invoke models:list"});
            fs::write(&path, fixture.to_string()).unwrap();
            fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
            let saved = path.clone();
            let server = std::thread::spawn(move || {
                for index in 0..if final_status == 401 { 4 } else { 3 } {
                    let deadline = std::time::Instant::now() + Duration::from_secs(10);
                    let mut stream = loop {
                        match listener.accept() {
                            Ok((stream, _)) => {
                                stream.set_nonblocking(false).unwrap();
                                break stream;
                            }
                            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                                assert!(
                                    std::time::Instant::now() < deadline,
                                    "login request missing"
                                );
                                std::thread::sleep(Duration::from_millis(1));
                            }
                            Err(_) => panic!("listener failed"),
                        }
                    };
                    stream
                        .set_read_timeout(Some(Duration::from_secs(5)))
                        .unwrap();
                    let mut request = Vec::new();
                    while !request.ends_with(b"\r\n\r\n") {
                        let mut byte = [0];
                        stream.read_exact(&mut byte).unwrap();
                        request.push(byte[0]);
                    }
                    let length = String::from_utf8_lossy(&request)
                        .lines()
                        .find_map(|line| {
                            let (name, value) = line.split_once(':')?;
                            name.eq_ignore_ascii_case("content-length")
                                .then(|| value.trim().parse::<usize>().unwrap())
                        })
                        .unwrap_or(0);
                    let mut body = vec![0; length];
                    stream.read_exact(&mut body).unwrap();
                    request.extend(body);
                    let request = String::from_utf8(request).unwrap();
                    let (status, body) = match index {
                        0 => {
                            assert!(request.contains("authorization: Bearer fixture-first"));
                            (401, String::new())
                        }
                        1 => {
                            assert!(request.starts_with("POST /token "));
                            assert!(request.contains("refresh_token=fixture-refresh-first"));
                            (200, serde_json::json!({"access_token":"fixture-second","refresh_token":"fixture-refresh-second", "token_type":"Bearer","expires_in":600,"scope":"models:invoke models:list"}).to_string())
                        }
                        2 => {
                            let saved: serde_json::Value =
                                serde_json::from_slice(&fs::read(&saved).unwrap()).unwrap();
                            assert!(
                                saved["refreshToken"] == "fixture-refresh-second",
                                "rotation not saved before use"
                            );
                            assert!(request.contains("authorization: Bearer fixture-second"));
                            (final_status, String::new())
                        }
                        _ => {
                            assert!(request.starts_with("POST /revoke "));
                            assert!(request.contains("token=fixture-refresh-second"));
                            (200, String::new())
                        }
                    };
                    write!(stream, "HTTP/1.1 {status} OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).unwrap();
                }
            });
            // An injected recording proxy proves the actual bearer request selects
            // the direct client; selecting the supplied client increments this count.
            let proxy_calls = Arc::new(AtomicUsize::new(0));
            let calls = proxy_calls.clone();
            let client = Client::builder()
                .proxy(reqwest::Proxy::custom(move |_| {
                    calls.fetch_add(1, Ordering::SeqCst);
                    Some("http://127.0.0.1:9")
                }))
                .build()
                .unwrap();
            let login = LoginRef::new(
                "engine",
                dir.path(),
                ProviderAuth {
                    kind: AuthKind::Wsmp,
                    origin: origin.clone(),
                    store: CredentialStoreKind::File,
                },
            );
            let result = send(
                &client,
                Some(login.clone()),
                client.get(format!("{origin}/v1/models")),
                Duration::from_millis(750),
            )
            .await;
            if final_status == 200 {
                assert_eq!(result.unwrap().0.status(), StatusCode::OK);
            } else {
                let error = result.unwrap_err();
                assert_eq!(error.kind, ErrorKind::Auth);
                assert!(!error.retryable);
                assert!(!path.exists(), "rejected credential remains in store");
                assert!(
                    code_login::access_token(&client, &login, None)
                        .await
                        .is_err()
                );
            }
            server.join().unwrap();
            assert_eq!(
                proxy_calls.load(Ordering::SeqCst),
                0,
                "loopback credential reached proxy selection"
            );
        }
    }
}
