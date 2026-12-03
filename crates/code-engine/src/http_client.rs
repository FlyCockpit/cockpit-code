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

/// The model requests' client for one connect timeout. It is shared, per
/// runtime (its connections belong to one), because building one loads the
/// trust store (about 16 ms) and models are rebuilt many times per turn.
pub(crate) fn shared(connect_timeout: Duration) -> reqwest::Result<reqwest::Client> {
    type Key = (Option<tokio::runtime::Id>, Duration);
    static CLIENTS: OnceLock<Mutex<HashMap<Key, reqwest::Client>>> = OnceLock::new();
    let runtime = tokio::runtime::Handle::try_current().ok();
    let key = (runtime.map(|handle| handle.id()), connect_timeout);
    let mut clients = CLIENTS.get_or_init(Mutex::default).lock().unwrap();
    if let Some(client) = clients.get(&key) {
        return Ok(client.clone());
    }
    let client = http_client(|| {
        reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(connect_timeout)
    })?;
    clients.insert(key, client.clone());
    Ok(client)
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
            assert_eq!(supported[..2], [X25519MLKEM768, X25519], "{supported:04x?}");
            // A classical-only server still picks X25519 without a retry.
            assert_eq!(shares, [X25519MLKEM768, X25519], "{shares:04x?}");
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
}
