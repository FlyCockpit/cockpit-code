use crate::{LoginUi, Notice, Question};
use code_config::{AuthKind, CredentialStoreKind, LoginRef, ProviderAuth};
use serde_json::{Value, json};
use std::{
    collections::{HashMap, VecDeque},
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
    sync::{mpsc, oneshot, watch},
};

/// Bounds a wait for something that must happen; no test passes by reaching it.
const BOUND: Duration = Duration::from_secs(30);

struct Recorded {
    path: String,
    form: HashMap<String, String>,
}
struct State {
    origin: String,
    marker: Option<Value>,
    metadata: Option<Value>,
    device: Option<Value>,
    polls: VecDeque<&'static str>,
    expected: HashMap<String, String>,
    requests: Vec<Recorded>,
    rotation: usize,
    /// The time on the server's own clock, which only `advance` moves.
    now: Duration,
    last_refresh: Option<Duration>,
    invalid_refresh: bool,
    missing_refresh: bool,
    failure_status: Option<u16>,
    models_fail: bool,
    device_error: Option<(u16, &'static str)>,
    models: Option<Value>,
    revoke_failure: bool,
    holds: HashMap<String, mpsc::UnboundedSender<Answer>>,
}
/// A request that arrived and is answered once this is dropped.
pub(crate) struct Answer {
    _held: oneshot::Sender<()>,
}
impl Answer {
    pub(crate) fn release(self) {}
}
/// The requests to one path, answered only as the test lets them. Dropping it
/// answers all of them.
pub(crate) struct Held(mpsc::UnboundedReceiver<Answer>);
impl Held {
    pub(crate) async fn arrival(&mut self) -> Answer {
        tokio::time::timeout(BOUND, self.0.recv())
            .await
            .expect("local request did not arrive")
            .expect("the server stopped")
    }
}
pub(crate) struct Server {
    state: Arc<Mutex<State>>,
    /// Tells of every recorded request.
    recorded: watch::Sender<()>,
    task: tokio::task::JoinHandle<()>,
}
impl Drop for Server {
    fn drop(&mut self) {
        self.task.abort();
    }
}
impl Server {
    pub(crate) async fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let state = Arc::new(Mutex::new(State {
            origin: format!("http://{}", listener.local_addr().unwrap()),
            marker: None,
            metadata: None,
            device: None,
            polls: VecDeque::new(),
            expected: HashMap::new(),
            requests: vec![],
            rotation: 0,
            now: Duration::ZERO,
            last_refresh: None,
            invalid_refresh: false,
            missing_refresh: false,
            failure_status: None,
            models_fail: false,
            device_error: None,
            models: None,
            revoke_failure: false,
            holds: HashMap::new(),
        }));
        let shared = state.clone();
        let recorded = watch::Sender::new(());
        let record = recorded.clone();
        let task = tokio::spawn(async move {
            loop {
                let (mut stream, _) = listener.accept().await.unwrap();
                let state = shared.clone();
                let recorded = record.clone();
                tokio::spawn(async move {
                    let mut request = Vec::new();
                    let mut buffer = [0; 4096];
                    let header_end = loop {
                        let n = stream.read(&mut buffer).await.unwrap();
                        if n == 0 {
                            return;
                        }
                        request.extend_from_slice(&buffer[..n]);
                        if let Some(n) = request.windows(4).position(|v| v == b"\r\n\r\n") {
                            break n + 4;
                        }
                        assert!(request.len() < 16384);
                    };
                    let headers = String::from_utf8_lossy(&request[..header_end]).into_owned();
                    let length: usize = headers
                        .lines()
                        .find_map(|line| {
                            line.to_ascii_lowercase()
                                .strip_prefix("content-length:")
                                .and_then(|v| v.trim().parse().ok())
                        })
                        .unwrap_or(0);
                    while request.len() < header_end + length {
                        let n = stream.read(&mut buffer).await.unwrap();
                        if n == 0 {
                            return;
                        }
                        request.extend_from_slice(&buffer[..n]);
                    }
                    let first = headers.lines().next().unwrap();
                    let path = first.split_whitespace().nth(1).unwrap().to_owned();
                    let form: HashMap<String, String> =
                        url::form_urlencoded::parse(&request[header_end..header_end + length])
                            .into_owned()
                            .collect();
                    if first.starts_with("POST ") {
                        assert!(
                            headers
                                .to_ascii_lowercase()
                                .contains("content-type: application/x-www-form-urlencoded")
                        );
                    }
                    let (status, value, retry_after) =
                        route(&mut state.lock().unwrap(), &path, form, &headers);
                    recorded.send_replace(());
                    let hold = state.lock().unwrap().holds.get(&path).cloned();
                    if let Some(hold) = hold {
                        let (held, released) = oneshot::channel();
                        // Either error means that the test let the answer go.
                        let _ = hold.send(Answer { _held: held });
                        let _ = released.await;
                    }
                    if status == 0 {
                        return;
                    }
                    let body = serde_json::to_vec(&value).unwrap();
                    let response = format!(
                        "HTTP/1.1 {status} Test\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n{}\r\n",
                        body.len(),
                        if retry_after {
                            "Retry-After: 2\r\n"
                        } else {
                            ""
                        }
                    );
                    let _ = stream.write_all(response.as_bytes()).await;
                    let _ = stream.write_all(&body).await;
                });
            }
        });
        Self {
            state,
            recorded,
            task,
        }
    }
    /// Holds the answer to every later request to `path` until the test lets it go.
    pub(crate) fn hold(&self, path: &str) -> Held {
        let (sender, receiver) = mpsc::unbounded_channel();
        self.state.lock().unwrap().holds.insert(path.into(), sender);
        Held(receiver)
    }
    /// Moves the server's own clock, by which a rotated refresh token expires.
    pub(crate) fn advance(&self, by: Duration) {
        self.state.lock().unwrap().now += by;
    }
    pub(crate) async fn wait_for(&self, path: &str, count: usize) {
        let mut recorded = self.recorded.subscribe();
        let arrived = recorded.wait_for(|()| self.count(path) >= count);
        tokio::time::timeout(BOUND, arrived)
            .await
            .expect("local request did not arrive")
            .expect("the server stopped");
    }
    pub(crate) fn origin(&self) -> String {
        self.state.lock().unwrap().origin.clone()
    }
    pub(crate) fn client(&self) -> reqwest::Client {
        reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .no_proxy()
            .build()
            .unwrap()
    }
    pub(crate) fn marker(&self) -> Value {
        marker(&self.origin())
    }
    pub(crate) fn metadata(&self) -> Value {
        metadata(&self.origin())
    }
    pub(crate) fn set_marker(&self, value: Value) {
        self.state.lock().unwrap().marker = Some(value);
    }
    pub(crate) fn set_metadata(&self, value: Value) {
        self.state.lock().unwrap().metadata = Some(value);
    }
    pub(crate) fn set_device(&self, value: Value) {
        self.state.lock().unwrap().device = Some(value);
    }
    pub(crate) fn polls(&self, values: &[&'static str]) {
        self.state.lock().unwrap().polls = values.iter().copied().collect();
    }
    pub(crate) fn expect_authorize(&self, url: &str) {
        self.state.lock().unwrap().expected = url::Url::parse(url)
            .unwrap()
            .query_pairs()
            .into_owned()
            .collect();
    }
    pub(crate) fn count(&self, path: &str) -> usize {
        self.state
            .lock()
            .unwrap()
            .requests
            .iter()
            .filter(|r| r.path == path)
            .count()
    }
    pub(crate) fn refresh_count(&self) -> usize {
        self.state
            .lock()
            .unwrap()
            .requests
            .iter()
            .filter(|r| {
                r.form
                    .get("grant_type")
                    .is_some_and(|v| v == "refresh_token")
            })
            .count()
    }
    pub(crate) fn invalid_refresh(&self) {
        self.state.lock().unwrap().invalid_refresh = true;
    }
    pub(crate) fn missing_refresh(&self) {
        self.state.lock().unwrap().missing_refresh = true;
    }
    pub(crate) fn token_failure(&self, status: u16) {
        self.state.lock().unwrap().failure_status = Some(status);
    }
    pub(crate) fn device_error(&self, status: u16, error: &'static str) {
        self.state.lock().unwrap().device_error = Some((status, error));
    }
    pub(crate) fn revoke_failure(&self) {
        self.state.lock().unwrap().revoke_failure = true;
    }
    /// The `/v1/models` answer the server would give right now.
    pub(crate) fn models_value(&self) -> Value {
        self.state
            .lock()
            .unwrap()
            .models
            .clone()
            .unwrap_or_else(default_models)
    }
    pub(crate) fn set_models(&self, value: Value) {
        self.state.lock().unwrap().models = Some(value);
    }
    pub(crate) fn models_fail(&self) {
        self.state.lock().unwrap().models_fail = true;
    }
    pub(crate) fn saw_revocation(&self, token: &str) -> bool {
        self.state.lock().unwrap().requests.iter().any(|r| {
            r.path == "/api/auth/oauth2/revoke" && r.form.get("token").is_some_and(|v| v == token)
        })
    }
    pub(crate) fn login_ref(&self, data: &std::path::Path) -> LoginRef {
        LoginRef::new(
            "wsmp",
            data,
            ProviderAuth {
                kind: AuthKind::Wsmp,
                origin: self.origin(),
                store: CredentialStoreKind::File,
            },
        )
    }
}
fn default_models() -> Value {
    json!({"data":[
        {"id":"kapic/deepseek-v41-flash-uncensored","object":"model","created":0,"owned_by":"kapic","supports_vision":true,"supports_video_input":false,"supports_audio_input":false,"supports_tools":true,"supports_reasoning":true,"reasoning_levels":["none","low","high","max"],"default_reasoning_level":"high","capabilities":{"embeddings":false,"vision":true,"video_input":false,"audio_input":false,"tools":true,"reasoning":true,"reasoning_levels":["none","low","high","max"],"default_reasoning_level":"high"},"architecture":{"input_modalities":["text","image"],"output_modalities":["text"],"modality":"text+image->text"},"context_window":131072,"max_output_tokens":16384},
        {"id":"minimal"}
    ]})
}
fn marker(origin: &str) -> Value {
    json!({"service":"wsmp-model-api","version":1,"origin":origin,"modelApiBaseUrl":format!("{origin}/v1"),"oauth":{"issuer":format!("{origin}/api/auth"),"authorizationServerMetadataUrl":format!("{origin}/.well-known/oauth-authorization-server/api/auth"),"clientId":"cockpit-code","resource":format!("{origin}/v1"),"scopes":["models:invoke","offline_access"],"loopbackRedirectPath":"/callback","deviceAuthorization":true,"verificationUri":format!("{origin}/device")}})
}
fn metadata(origin: &str) -> Value {
    json!({"issuer":format!("{origin}/api/auth"),"authorization_endpoint":format!("{origin}/api/auth/oauth2/authorize"),"token_endpoint":format!("{origin}/api/auth/oauth2/token"),"revocation_endpoint":format!("{origin}/api/auth/oauth2/revoke"),"device_authorization_endpoint":format!("{origin}/api/auth/device/code"),"code_challenge_methods_supported":["S256"]})
}
fn route(
    state: &mut State,
    path: &str,
    form: HashMap<String, String>,
    headers: &str,
) -> (u16, Value, bool) {
    state.requests.push(Recorded {
        path: path.into(),
        form: form.clone(),
    });
    let origin = &state.origin;
    let response = match path {
        "/.well-known/wsmp-model-api" => state.marker.clone().unwrap_or_else(|| marker(origin)),
        "/.well-known/oauth-authorization-server/api/auth" => {
            state.metadata.clone().unwrap_or_else(|| metadata(origin))
        }
        "/api/auth/device/code" => {
            if let Some((status, error)) = state.device_error {
                return (
                    status,
                    json!({"error":error,"error_description":"NEVER-SHOW"}),
                    true,
                );
            }
            check_common(&form, origin);
            assert!(
                form.get("scope")
                    .is_some_and(|v| v == "models:invoke offline_access")
            );
            assert!(form.contains_key("machine_name"));
            state.device.clone().unwrap_or_else(|| json!({"device_code":"device-secret-012345678901234567890123456789","user_code":"WDJB-MJHT","verification_uri":format!("{origin}/device"),"verification_uri_complete":format!("{origin}/device?code=NEVER-SHOW"),"expires_in":600,"interval":1}))
        }
        "/api/auth/oauth2/token" => {
            check_common(&form, origin);
            if let Some(status) = state.failure_status {
                return (
                    status,
                    json!({"error":"rate_limited","error_description":"NEVER-SHOW"}),
                    true,
                );
            }
            match form.get("grant_type").map(String::as_str) {
                Some("authorization_code") => {
                    use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
                    use sha2::{Digest, Sha256};
                    let expected = &state.expected;
                    assert!(
                        expected
                            .get("client_id")
                            .is_some_and(|s| s == "cockpit-code")
                    );
                    assert!(
                        expected
                            .get("scope")
                            .is_some_and(|s| s == "models:invoke offline_access")
                    );
                    assert!(
                        expected
                            .get("resource")
                            .is_some_and(|s| s == &format!("{origin}/v1"))
                    );
                    assert!(
                        expected
                            .get("code_challenge_method")
                            .is_some_and(|s| s == "S256")
                    );
                    assert!(expected.get("response_type").is_some_and(|s| s == "code"));
                    let redirect = url::Url::parse(form.get("redirect_uri").unwrap()).unwrap();
                    assert!(
                        redirect.scheme() == "http"
                            && redirect.host_str() == Some("127.0.0.1")
                            && redirect.port().is_some()
                            && redirect.path() == "/callback"
                            && redirect.query().is_none()
                            && redirect.fragment().is_none()
                    );
                    assert!(form.get("redirect_uri") == expected.get("redirect_uri"));
                    let verifier = form.get("code_verifier").unwrap();
                    assert!(verifier.len() == 64);
                    let challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()));
                    assert!(expected.get("code_challenge") == Some(&challenge));
                    assert!(
                        form.get("code")
                            .is_some_and(|v| v == "authorization-secret")
                    );
                }
                Some("refresh_token") => {
                    let current = form
                        .get("refresh_token")
                        .is_some_and(|s| s == &format!("refresh-secret-{}", state.rotation));
                    let grace_retry = state.rotation > 0
                        && state
                            .last_refresh
                            .is_some_and(|at| state.now - at < Duration::from_secs(30))
                        && form.get("refresh_token").is_some_and(|s| {
                            s == &format!("refresh-secret-{}", state.rotation - 1)
                        });
                    if state.invalid_refresh || (!current && !grace_retry) {
                        return (
                            400,
                            json!({"error":"invalid_grant","error_description":"NEVER-SHOW"}),
                            false,
                        );
                    }
                    if current {
                        state.rotation += 1;
                        state.last_refresh = Some(state.now);
                    }
                }
                Some(crate::contract::DEVICE_GRANT) => {
                    assert!(
                        form.get("device_code")
                            .is_some_and(|s| s.starts_with("device-secret"))
                    );
                    if let Some(error) = state.polls.pop_front() {
                        return (
                            match error {
                                "network_error" => 0,
                                "server_error" => 503,
                                _ => 400,
                            },
                            json!({"error":error,"error_description":"NEVER-SHOW"}),
                            false,
                        );
                    }
                }
                _ => panic!("unexpected grant"),
            }
            let mut value = json!({"access_token":format!("access-secret-{}",state.rotation),"refresh_token":format!("refresh-secret-{}",state.rotation),"expires_in":600,"token_type":"Bearer","scope":"models:invoke offline_access"});
            if state.missing_refresh {
                value.as_object_mut().unwrap().remove("refresh_token");
            }
            value
        }
        "/api/auth/oauth2/revoke" => {
            if state.revoke_failure {
                return (503, json!({"error":"NEVER-SHOW"}), false);
            }
            assert!(form.get("client_id").is_some_and(|s| s == "cockpit-code"));
            assert!(
                form.get("token_type_hint")
                    .is_some_and(|s| s == "refresh_token")
            );
            json!({})
        }
        "/v1/models" => {
            if state.models_fail {
                return (500, json!({"error":"NEVER-SHOW"}), false);
            }
            assert!(headers.lines().any(|line| {
                line.to_ascii_lowercase()
                    .starts_with("authorization: bearer access-secret-")
            }));
            state.models.clone().unwrap_or_else(default_models)
        }
        _ => return (404, json!({}), false),
    };
    (200, response, false)
}
fn check_common(form: &HashMap<String, String>, origin: &str) {
    assert!(form.get("client_id").is_some_and(|s| s == "cockpit-code"));
    assert!(
        form.get("resource")
            .is_some_and(|s| s == &format!("{origin}/v1"))
    );
}

type BrowserAction = Arc<dyn Fn(&str) + Send + Sync>;

pub(crate) struct Ui {
    notices: Mutex<Vec<Notice>>,
    questions: Mutex<Vec<Question>>,
    confirm: bool,
    replace: bool,
    remove: bool,
    browser: Option<BrowserAction>,
}
impl Ui {
    pub(crate) fn new() -> Self {
        Self {
            notices: Mutex::new(vec![]),
            questions: Mutex::new(vec![]),
            confirm: true,
            replace: true,
            remove: true,
            browser: None,
        }
    }
    pub(crate) fn with_browser(mut self, callback: impl Fn(&str) + Send + Sync + 'static) -> Self {
        self.browser = Some(Arc::new(callback));
        self
    }
    pub(crate) fn decline_replace(mut self) -> Self {
        self.replace = false;
        self
    }
    pub(crate) fn decline_confirm(mut self) -> Self {
        self.confirm = false;
        self
    }
    pub(crate) fn keep_provider(mut self) -> Self {
        self.remove = false;
        self
    }
    pub(crate) fn notices(&self) -> Vec<Notice> {
        self.notices.lock().unwrap().clone()
    }
    pub(crate) fn questions(&self) -> Vec<Question> {
        self.questions.lock().unwrap().clone()
    }
}
#[async_trait::async_trait]
impl LoginUi for Ui {
    async fn ask(&self, question: Question) -> bool {
        let answer = match question {
            Question::ConfirmOrigin { .. } => self.confirm,
            Question::ReplaceProvider { .. } => self.replace,
            Question::RemoveProvider { .. } => self.remove,
        };
        self.questions.lock().unwrap().push(question);
        answer
    }
    fn notice(&self, notice: Notice) {
        self.notices.lock().unwrap().push(notice);
    }
    fn open_browser(&self, url: &str) -> bool {
        if let Some(callback) = &self.browser {
            callback(url);
        }
        false
    }
}
