//! Prefer platform trust, while supporting hosts without an installed CA store.
//! TLS key exchange prefers hybrid post-quantum X25519MLKEM768 (see the
//! `rustls` entry in this crate's Cargo.toml); the tests below pin it.
use std::{
    collections::HashMap,
    sync::{Mutex, OnceLock},
    time::Duration,
};

pub(crate) fn http_client(
    make: impl Fn() -> reqwest::ClientBuilder,
) -> reqwest::Result<reqwest::Client> {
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

/// Login endpoints must never redirect credentials to another origin.
pub fn login_client() -> reqwest::Result<reqwest::Client> {
    shared(Duration::from_secs(30))
}

/// The model requests' client for one connect timeout. It is shared, per
/// runtime (its connections belong to one), because building one loads the
/// trust store (about 16 ms) and models are rebuilt many times per turn.
pub(crate) fn shared(connect_timeout: Duration) -> reqwest::Result<reqwest::Client> {
    shared_with_routing(connect_timeout, false)
}

/// Plain HTTP login origins are loopback-only and must never use an environment proxy.
pub(crate) fn for_login_origin(
    client: &reqwest::Client,
    origin: &str,
    connect_timeout: Duration,
) -> reqwest::Result<reqwest::Client> {
    if url::Url::parse(origin).is_ok_and(|url| url.scheme() == "http") {
        shared_with_routing(connect_timeout, true)
    } else {
        Ok(client.clone())
    }
}

fn shared_with_routing(
    connect_timeout: Duration,
    direct: bool,
) -> reqwest::Result<reqwest::Client> {
    type Key = (Option<tokio::runtime::Id>, Duration, bool);
    static CLIENTS: OnceLock<Mutex<HashMap<Key, reqwest::Client>>> = OnceLock::new();
    let runtime = tokio::runtime::Handle::try_current().ok();
    let key = (runtime.map(|handle| handle.id()), connect_timeout, direct);
    let mut clients = CLIENTS.get_or_init(Mutex::default).lock().unwrap();
    if let Some(client) = clients.get(&key) {
        return Ok(client.clone());
    }
    if !direct {
        // Read as the client reads them while it is built.
        proxies();
    }
    let client = http_client(|| {
        let builder = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(connect_timeout);
        if direct { builder.no_proxy() } else { builder }
    })?;
    clients.insert(key, client.clone());
    Ok(client)
}

/// The proxy rules reqwest builds a proxying client with, the same way
/// (`Matcher::from_system`), taken once: nothing here changes them.
fn proxies() -> &'static hyper_util::client::proxy::matcher::Matcher {
    static PROXIES: OnceLock<hyper_util::client::proxy::matcher::Matcher> = OnceLock::new();
    PROXIES.get_or_init(hyper_util::client::proxy::matcher::Matcher::from_system)
}

/// What a request to `url` authenticates to its proxy with, which reqwest
/// adds itself: the `Proxy-Authorization` value, or a raw user and password.
pub(crate) fn proxy_credentials(url: &reqwest::Url) -> Vec<String> {
    let Ok(uri) = url.as_str().parse::<http::Uri>() else {
        return vec![];
    };
    let Some(proxy) = proxies().intercept(&uri) else {
        return vec![];
    };
    let header = proxy
        .basic_auth()
        .map(|v| String::from_utf8_lossy(v.as_bytes()).into_owned());
    let raw = proxy.raw_auth().map(|(user, password)| {
        [
            user.to_owned(),
            password.to_owned(),
            format!("{user}:{password}"),
        ]
    });
    header
        .into_iter()
        .chain(raw.into_iter().flatten())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::http_client;
    use std::{
        cell::Cell,
        io::{ErrorKind, Read},
        net::TcpListener,
        time::{Duration, Instant},
    };

    const X25519MLKEM768: u16 = 0x11ec;
    const SECP256R1: u16 = 0x0017;
    const SECP384R1: u16 = 0x0018;
    const X25519: u16 = 0x001d;

    /// The groups a client offers: (supported_groups, key_share groups),
    /// read from the first ClientHello it sends to a local listener.
    fn offered_groups(client: reqwest::Client) -> (Vec<u16>, Vec<u16>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("https://{}/", listener.local_addr().unwrap());
        listener.set_nonblocking(true).unwrap();
        let server = std::thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(10);
            let mut stream = loop {
                match listener.accept() {
                    Ok((stream, _)) => break stream,
                    Err(error) if error.kind() == ErrorKind::WouldBlock => {
                        assert!(Instant::now() < deadline, "the client never connected");
                        std::thread::sleep(Duration::from_millis(10));
                    }
                    Err(error) => panic!("{error}"),
                }
            };
            stream.set_nonblocking(false).unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(10)))
                .unwrap();
            let mut header = [0; 5];
            stream.read_exact(&mut header).unwrap();
            assert_eq!(header[0], 0x16, "not a TLS handshake record");
            let mut record = vec![0; usize::from(u16::from_be_bytes([header[3], header[4]]))];
            stream.read_exact(&mut record).unwrap();
            record
        });
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        // The listener hangs up after the ClientHello, so the request fails.
        let request = client.get(url).timeout(Duration::from_secs(10));
        assert!(runtime.block_on(async { request.send().await }).is_err());
        client_hello_groups(&server.join().unwrap())
    }

    fn client_hello_groups(record: &[u8]) -> (Vec<u16>, Vec<u16>) {
        let u16_at = |at: usize| u16::from_be_bytes([record[at], record[at + 1]]);
        assert_eq!(record[0], 1, "not a ClientHello");
        // type, length, version, random; then session id, suites, compression.
        let mut at = 4 + 2 + 32;
        at += 1 + usize::from(record[at]);
        at += 2 + usize::from(u16_at(at));
        at += 1 + usize::from(record[at]);
        let end = at + 2 + usize::from(u16_at(at));
        at += 2;
        let (mut supported, mut shares) = (Vec::new(), Vec::new());
        while at < end {
            let (kind, len) = (u16_at(at), usize::from(u16_at(at + 2)));
            let body = at + 4;
            match kind {
                0x000a => {
                    let list = body + 2;
                    supported = (list..list + usize::from(u16_at(body)))
                        .step_by(2)
                        .map(u16_at)
                        .collect();
                }
                0x0033 => {
                    let (mut share, list_end) = (body + 2, body + 2 + usize::from(u16_at(body)));
                    while share < list_end {
                        shares.push(u16_at(share));
                        share += 4 + usize::from(u16_at(share + 2));
                    }
                }
                _ => {}
            }
            at = body + len;
        }
        (supported, shares)
    }

    #[test]
    fn clients_offer_hybrid_post_quantum_key_exchange_first() {
        let platform = http_client(|| reqwest::Client::builder().no_proxy()).unwrap();
        let attempts = Cell::new(0);
        // A first build that fails takes the bundled-roots path.
        let bundled = http_client(|| {
            attempts.set(attempts.get() + 1);
            let builder = reqwest::Client::builder().no_proxy();
            if attempts.get() == 1 {
                builder.user_agent("\n")
            } else {
                builder
            }
        })
        .unwrap();
        assert_eq!(attempts.get(), 2);
        for client in [platform, bundled] {
            let (supported, shares) = offered_groups(client);
            assert_eq!(
                supported,
                [X25519MLKEM768, SECP384R1, X25519, SECP256R1],
                "{supported:04x?}"
            );
            // A classical-only server still picks P-384 without a retry.
            assert_eq!(shares, [X25519MLKEM768, SECP384R1], "{shares:04x?}");
        }
    }

    /// Manual: `cargo test -p code-engine live_handshake -- --ignored --nocapture`.
    #[tokio::test]
    #[ignore = "connects to www.cloudflare.com"]
    async fn live_handshake_negotiates_hybrid_post_quantum() {
        // No proxy, so the trace describes this client's own handshake.
        let client = http_client(|| reqwest::Client::builder().no_proxy()).unwrap();
        let trace = client
            .get("https://www.cloudflare.com/cdn-cgi/trace")
            .timeout(Duration::from_secs(30))
            .send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap();
        println!("{trace}");
        assert!(
            trace.lines().any(|line| line == "kex=X25519MLKEM768"),
            "{trace}"
        );
    }

    #[test]
    fn retries_with_bundled_roots_after_a_build_failure() {
        let attempts = Cell::new(0);
        let client = http_client(|| {
            attempts.set(attempts.get() + 1);
            let builder = reqwest::Client::builder().no_proxy();
            if attempts.get() == 1 {
                // An invalid header poisons this builder, independently of OS trust.
                builder.user_agent("\n")
            } else {
                builder
            }
        });
        assert!(client.is_ok());
        assert_eq!(attempts.get(), 2);
    }

    #[test]
    fn successful_build_does_not_retry_and_failed_retry_is_returned() {
        let attempts = Cell::new(0);
        assert!(
            http_client(|| {
                attempts.set(attempts.get() + 1);
                reqwest::Client::builder().no_proxy().tls_certs_only([])
            })
            .is_ok()
        );
        assert_eq!(attempts.get(), 1);
        attempts.set(0);
        assert!(
            http_client(|| {
                attempts.set(attempts.get() + 1);
                reqwest::Client::builder().no_proxy().user_agent("\n")
            })
            .is_err()
        );
        assert_eq!(attempts.get(), 2);
    }

    #[tokio::test]
    async fn direct_login_client_honors_configured_connect_timeout() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let supplied = reqwest::Client::builder().no_proxy().build().unwrap();
        let selected =
            super::for_login_origin(&supplied, "http://localhost", Duration::from_millis(25))
                .unwrap();
        // TLS handshake time belongs to connect_timeout. A localhost peer
        // that never replies makes the client's chosen bound observable.
        let request =
            tokio::spawn(async move { selected.get(format!("https://{address}/")).send().await });
        let (_stalled, _) = listener.accept().await.unwrap();
        let error = tokio::time::timeout(Duration::from_secs(2), request)
            .await
            .expect("direct client discarded the configured connect timeout")
            .unwrap()
            .unwrap_err();
        assert!(error.is_timeout());
    }
    #[tokio::test]
    async fn https_login_preserves_the_configured_proxy() {
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        };
        let calls = Arc::new(AtomicUsize::new(0));
        let recording = calls.clone();
        let client = reqwest::Client::builder()
            .proxy(reqwest::Proxy::custom(move |_| {
                recording.fetch_add(1, Ordering::SeqCst);
                Some("http://127.0.0.1:9")
            }))
            .build()
            .unwrap();
        let selected = super::for_login_origin(
            &client,
            "https://instance.invalid",
            Duration::from_millis(750),
        )
        .unwrap();
        assert!(
            selected
                .get("https://instance.invalid/v1/models")
                .timeout(Duration::from_secs(2))
                .send()
                .await
                .is_err()
        );
        assert!(
            calls.load(Ordering::SeqCst) > 0,
            "HTTPS proxy setting was discarded"
        );
    }
}
