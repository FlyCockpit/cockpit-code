use crate::{LoginError, contract::OAuthError};
use serde::de::DeserializeOwned;
#[cfg(test)]
use std::time::Duration;

const MAX_BODY: usize = 1024 * 1024;
// Match the engine: platform trust first, bundled roots on hosts without it.
fn build_client(make: impl Fn() -> reqwest::ClientBuilder) -> reqwest::Result<reqwest::Client> {
    match make().build() {
        Ok(client) => Ok(client),
        Err(_) => {
            let roots = webpki_root_certs::TLS_SERVER_ROOT_CERTS
                .iter()
                .map(|cert| reqwest::Certificate::from_der(cert.as_ref()))
                .collect::<reqwest::Result<Vec<_>>>()?;
            make().tls_certs_only(roots).build()
        }
    }
}
// HTTP is permitted only for loopback origins. It must never inherit an
// environment or caller proxy, nor follow a redirect carrying credentials.
pub(crate) fn client_for(
    client: &reqwest::Client,
    url: &str,
) -> Result<reqwest::Client, LoginError> {
    let origin = crate::parse_instance(url)?;
    if origin.as_str().starts_with("http://") {
        build_client(|| {
            reqwest::Client::builder()
                .no_proxy()
                .redirect(reqwest::redirect::Policy::none())
                .connect_timeout(crate::owned::HTTP_TIMEOUT)
        })
        .map_err(|_| LoginError::Network("could not create a direct instance connection".into()))
    } else {
        Ok(client.clone())
    }
}

pub(crate) struct Reply {
    status: reqwest::StatusCode,
    retry_after: Option<u64>,
    body: Vec<u8>,
}
impl Reply {
    pub(crate) fn success(&self) -> bool {
        self.status.is_success()
    }
    pub(crate) fn status(&self) -> reqwest::StatusCode {
        self.status
    }
    pub(crate) fn retry_after(&self) -> Option<u64> {
        self.retry_after
    }
    pub(crate) fn oauth_error(&self) -> &'static str {
        serde_json::from_slice::<OAuthError>(&self.body)
            .map(|e| e.code())
            .unwrap_or("unknown_oauth_error")
    }
    pub(crate) fn json<T: DeserializeOwned>(&self) -> Result<T, LoginError> {
        let value: serde_json::Value = serde_json::from_slice(&self.body).map_err(|_| {
            LoginError::Protocol("invalid JSON response; contact the instance admin".into())
        })?;
        if !value.is_object() {
            return Err(LoginError::Protocol(
                "expected a JSON object; contact the instance admin".into(),
            ));
        }
        serde_json::from_value(value).map_err(|_| {
            LoginError::Protocol("incomplete JSON response; contact the instance admin".into())
        })
    }
}
pub(crate) async fn send(request: reqwest::RequestBuilder) -> Result<Reply, LoginError> {
    request_deadline(async {
        let mut response = request
            .timeout(crate::owned::HTTP_TIMEOUT)
            .send()
            .await
            .map_err(|_| {
                LoginError::Network(
                    "could not reach the instance; check the connection and try again".into(),
                )
            })?;
        if response.status().is_redirection() {
            return Err(LoginError::Discovery(
                "redirect refused: not a wsmp instance at this URL; use its canonical origin"
                    .into(),
            ));
        }
        let status = response.status();
        let retry_after = response
            .headers()
            .get("retry-after")
            .and_then(|h| h.to_str().ok())
            .and_then(|s| s.parse::<u64>().ok())
            .map(|s| s.clamp(1, 600));
        let mut body = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(|_| {
            LoginError::Network("could not read the instance response; try again".into())
        })? {
            if body.len().saturating_add(chunk.len()) > MAX_BODY {
                return Err(LoginError::Protocol(
                    "instance response is too large; contact the instance admin".into(),
                ));
            }
            body.extend_from_slice(&chunk);
        }
        Ok(Reply {
            status,
            retry_after,
            body,
        })
    })
    .await
}
async fn request_deadline<T>(
    work: impl std::future::Future<Output = Result<T, LoginError>>,
) -> Result<T, LoginError> {
    tokio::time::timeout(crate::owned::HTTP_TIMEOUT, work)
        .await
        .map_err(|_| LoginError::Network("instance request timed out; try again".into()))?
}
pub(crate) async fn get_json<T: DeserializeOwned>(
    client: &reqwest::Client,
    url: &str,
) -> Result<T, LoginError> {
    let reply = send(client_for(client, url)?.get(url)).await?;
    if !reply.success() {
        return Err(LoginError::Discovery(
            "instance discovery failed; check the origin or contact its admin".into(),
        ));
    }
    reply.json()
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::TcpListener,
    };
    #[test]
    fn direct_client_falls_back_to_bundled_roots_without_system_trust() {
        let calls = std::cell::Cell::new(0);
        let client = build_client(|| {
            calls.set(calls.get() + 1);
            let builder = reqwest::Client::builder()
                .no_proxy()
                .redirect(reqwest::redirect::Policy::none());
            if calls.get() == 1 {
                builder.user_agent("\n")
            } else {
                builder
            }
        });
        assert!(client.is_ok());
        assert_eq!(calls.get(), 2);
    }
    async fn response(status: &str, body: &[u8], extra: &str) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let headers = format!(
            "HTTP/1.1 {status}\r\nContent-Length: {}\r\n{extra}Connection: close\r\n\r\n",
            body.len()
        );
        let body = body.to_vec();
        tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = [0; 4096];
            let _ = socket.read(&mut request).await;
            let _ = socket.write_all(headers.as_bytes()).await;
            let _ = socket.write_all(&body).await;
        });
        url
    }
    #[tokio::test]
    async fn redirects_objects_and_body_cap() {
        let client = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap();
        let redirect_target = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let location = format!(
            "Location: http://{}\r\n",
            redirect_target.local_addr().unwrap()
        );
        let url = response("302 Found", b"NEVER-SHOW", &location).await;
        assert!(matches!(
            get_json::<serde_json::Value>(&client, &url).await,
            Err(LoginError::Discovery(_))
        ));
        assert!(
            tokio::time::timeout(Duration::from_millis(5), redirect_target.accept())
                .await
                .is_err()
        );
        for body in [b"[]".to_vec(), vec![b'x'; MAX_BODY + 1]] {
            let url = response("200 OK", &body, "").await;
            let error = get_json::<serde_json::Value>(&client, &url)
                .await
                .err()
                .unwrap();
            assert!(matches!(error, LoginError::Protocol(_)));
            assert!(!error.to_string().contains("NEVER-SHOW"));
        }
    }
    #[tokio::test(start_paused = true)]
    async fn request_deadline_bounds_a_pending_operation() {
        let start = tokio::time::Instant::now();
        let result = request_deadline(std::future::pending::<Result<(), LoginError>>()).await;
        assert!(
            matches!(result, Err(LoginError::Network(message)) if message == "instance request timed out; try again")
        );
        assert_eq!(start.elapsed(), crate::owned::HTTP_TIMEOUT);
        assert!(request_deadline(std::future::ready(Ok(()))).await.is_ok());
    }
}
