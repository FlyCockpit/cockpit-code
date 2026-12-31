//! Frontends start from static/cached models; only the requested provider is awaited.
use crate::{
    Control, Session, State,
    schema::{ApprovalDecision, EngineError, EngineEvent},
};
use code_config::{ConfigStore, discovery::DEADLINE};
use std::{collections::BTreeSet, sync::Arc, time::Duration};
use tokio_util::sync::CancellationToken;

pub(crate) fn pending_model(snapshot: &ConfigStore, id: &str) -> bool {
    let Some((provider, _)) = id.split_once('/') else {
        return false;
    };
    snapshot.model(id).is_none()
        && snapshot
            .provider(provider)
            .is_some_and(|p| p.enabled && p.discovery().is_some())
}

impl Session {
    /// The most recently applied configuration, without I/O.
    pub fn configuration(&self) -> ConfigStore {
        self.config.lock().unwrap().clone()
    }
    /// Record the model in use as this session's own, keeping its effort, so
    /// that a new `defaultModel` does not switch it.
    pub fn keep_model(&self, id: &str) -> Result<(), EngineError> {
        self.control.setting("model", serde_json::json!(id))
    }
    /// Re-read the configuration files now instead of at the next turn.
    pub fn reload_configuration(&self) -> Result<(), EngineError> {
        self.control
            .replace_config(|shared| {
                let mut next = shared.clone();
                next.reload_if_changed()?;
                Ok(next)
            })
            .map_err(|e| EngineError::bad(e.to_string()))
    }
    /// The providers being discovered now.
    pub fn discovering(&self) -> BTreeSet<String> {
        self.control.discovery_pending.lock().unwrap().clone()
    }
    /// Wsmp-login providers whose model lists are refreshing now.
    pub fn refreshing_login(&self) -> BTreeSet<String> {
        self.control.login_pending.lock().unwrap().clone()
    }
    /// Refresh every wsmp-login provider's model list in the background with
    /// its stored login; overlapping triggers collapse per provider. Silent:
    /// failures never surface (see [`Control::refresh_login_provider`]).
    pub fn refresh_login_models(&self) {
        let providers: Vec<String> = self
            .configuration()
            .providers()
            .filter(|(_, p)| p.enabled && p.login().is_some())
            .map(|(id, _)| id.clone())
            .collect();
        for id in &providers {
            self.control.refresh_login_provider(id);
        }
    }
    /// Refresh every provider whose cached list is missing or out of date;
    /// fresh ones run nothing.
    pub fn refresh_discovery(&self) {
        self.discover(&self.configuration().discovery_due(), false);
    }
    /// Coalesced, nonblocking refresh of `providers`, each on its own; with
    /// `force` even a fresh list or a recent failure runs again.
    pub fn discover(&self, providers: &BTreeSet<String>, force: bool) {
        for id in providers {
            self.control.discover_provider(id, force);
        }
    }
    /// Wait a little longer than a discover command may run for this model's provider; does not hold state/UI locks.
    pub async fn await_model(&self, id: &str) -> Result<(), EngineError> {
        self.control
            .await_model(id, &CancellationToken::new())
            .await
    }
    /// Validate discovery before committing an explicit model selection.
    pub async fn set_model_ready(&self, id: impl Into<String>) -> Result<(), EngineError> {
        let id = id.into();
        self.await_model(&id).await?;
        self.set_model(id)
    }
}
impl Control {
    fn discover_provider(self: &Arc<Self>, id: &str, force: bool) {
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            return;
        };
        if !force && self.config.lock().unwrap().discovery_waiting(id) {
            return;
        }
        let mut work = self.title_work.lock().unwrap();
        if work.closing || !self.discovery_pending.lock().unwrap().insert(id.into()) {
            return;
        }
        let id = id.to_owned();
        let control = self.clone();
        let dirs = self.directories.clone();
        let cancel = work.cancel.clone();
        work.tasks.retain(|t| !t.is_finished());
        work.tasks.push(runtime.spawn(async move {
            let provider_id = id.clone();
            let result = tokio::task::spawn_blocking(move || {
                let mut store = ConfigStore::load(dirs)?;
                // Closing the session must not wait for a slow command.
                let cancelled = || cancel.is_cancelled();
                store.refresh_discovery_provider(&provider_id, force, &cancelled)?;
                // The file changed under the command: ask the new one.
                if store
                    .discovery_error(&provider_id)
                    .is_some_and(|e| e.kind == code_config::discovery::DiscoveryErrorKind::Changed)
                {
                    store.refresh_discovery_provider(&provider_id, force, &cancelled)?;
                }
                Ok::<_, code_config::ConfigError>(store)
            })
            .await;
            let errors = match result {
                Ok(Ok(store)) => {
                    let mut config = control.config.lock().unwrap();
                    config.adopt_discovery(&store, &id);
                    control.usage.update_config(&config);
                    store.errors().to_vec()
                }
                Ok(Err(error)) => vec![error.to_string()],
                Err(_) => vec![format!("{id}: discovery background worker failed")],
            };
            control.discovery_pending.lock().unwrap().remove(&id);
            control.emit(EngineEvent::DiscoveryUpdated { errors });
            control.changed.notify_waiters();
            control.retry_reviews();
        }));
    }
    /// Refresh one wsmp-login provider's model list in the background with
    /// its stored login, coalesced per provider. Silent: every failure is
    /// swallowed (the server may simply be offline), and the only event ever
    /// emitted is a `DiscoveryUpdated` with no errors, so the TUI re-reads
    /// the catalog (and an open model picker picks up corrected values).
    fn refresh_login_provider(self: &Arc<Self>, id: &str) {
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let Some(login) = self
            .config
            .lock()
            .unwrap()
            .provider(id)
            .and_then(|p| p.login())
        else {
            return;
        };
        let mut work = self.title_work.lock().unwrap();
        if work.closing || !self.login_pending.lock().unwrap().insert(id.to_owned()) {
            return;
        }
        let id = id.to_owned();
        let control = self.clone();
        let config_dir = self.directories.config.clone();
        let dirs = self.directories.clone();
        work.tasks.retain(|t| !t.is_finished());
        work.tasks.push(runtime.spawn(async move {
            // `code_login::refresh` already swallows every failure; a client
            // that cannot even be built ends the run the same way.
            if let Ok(client) = crate::http_client::login_client() {
                let _ = code_login::refresh(&client, &config_dir, &login).await;
                if let Ok(store) = ConfigStore::load(dirs) {
                    let mut config = control.config.lock().unwrap();
                    config.adopt_discovery(&store, &id);
                    control.usage.update_config(&config);
                }
            }
            control.login_pending.lock().unwrap().remove(&id);
            control.emit(EngineEvent::DiscoveryUpdated { errors: vec![] });
            control.changed.notify_waiters();
        }));
    }
    pub(crate) async fn await_model(
        self: &Arc<Self>,
        id: &str,
        cancel: &CancellationToken,
    ) -> Result<(), EngineError> {
        let snapshot = self.config.lock().unwrap().clone();
        if !pending_model(&snapshot, id) {
            return Ok(());
        }
        let provider = id.split_once('/').unwrap().0;
        self.discover_provider(provider, false);
        let wait = async {
            loop {
                let changed = self.changed.notified();
                tokio::pin!(changed);
                changed.as_mut().enable();
                if !self.discovery_pending.lock().unwrap().contains(provider) {
                    break;
                }
                changed.await;
            }
        };
        let limit = DEADLINE + Duration::from_secs(2);
        tokio::select! {
            _ = cancel.cancelled() => return Err(EngineError::cancelled()),
            result = tokio::time::timeout(limit, wait) => {
                if result.is_err() {
                    return Err(EngineError::bad(format!("model discovery for provider {provider} timed out after {} seconds while waiting for {id}; retry discovery or configure the model explicitly", limit.as_secs())));
                }
            }
        }
        let snapshot = self.config.lock().unwrap();
        if pending_model(&snapshot, id) {
            let reason = snapshot
                .discovery_error(provider)
                .map(|e| e.message.as_str())
                .unwrap_or("provider did not advertise the requested model");
            let hint = snapshot
                .config()
                .bare_harness_model_hint(id)
                .map(|h| format!("; {h}"))
                .unwrap_or_default();
            return Err(EngineError::bad(format!(
                "model {id} unavailable after discovery for provider {provider}: {reason}{hint}"
            )));
        }
        Ok(())
    }
}
impl Control {
    /// Look for a safety model its provider does not list, without waiting. A
    /// list that is not out of date is asked for it only once.
    pub(crate) fn discover_safety(self: &Arc<Self>, id: &str) {
        let snapshot = self.config.lock().unwrap().clone();
        if !pending_model(&snapshot, id) {
            return;
        }
        let provider = id.split_once('/').unwrap().0;
        // A failed discovery keeps its retry delay.
        let force = snapshot.discovery_error(provider).is_none()
            && self.safety_discovered.lock().unwrap().insert(id.into());
        self.discover_provider(provider, force);
    }
    /// Discover a missing or unusable safety model again, whatever happened
    /// before.
    pub(crate) fn rediscover_safety(self: &Arc<Self>) {
        let id = crate::exclusive::safety(&self.journal.lock().unwrap().settings);
        if let Some(id) = id
            && let Some((provider, _)) = id.split_once('/')
        {
            let config = self.config.lock().unwrap().clone();
            if crate::permissions::validate_model(&config, &id).is_err()
                && config
                    .provider(provider)
                    .is_some_and(|p| p.enabled && p.discovery().is_some())
            {
                self.discover_provider(provider, true);
            }
        }
    }
    /// Whether the user chose another safety model than `id`, or to approve
    /// calls.
    pub(crate) fn safety_replaced(&self, id: &str) -> bool {
        let safety = crate::exclusive::safety(&self.journal.lock().unwrap().settings);
        self.mode() == code_config::PermissionMode::Manual || safety.as_deref() != Some(id)
    }
    /// Whether a review by the missing safety model `id` may end differently now.
    pub(crate) fn review_again(&self, id: &str) -> bool {
        let config = self.config.lock().unwrap().clone();
        self.safety_replaced(id)
            || crate::permissions::validate_model(&config, id).is_ok()
            || (pending_model(&config, id)
                && id.split_once('/').is_some_and(|(provider, _)| {
                    self.discovery_pending.lock().unwrap().contains(provider)
                }))
    }
    /// Decide the calls again that wait for the user only because their
    /// safety model was missing, where that changed.
    pub(crate) fn retry_reviews(&self) {
        self.changed.notify_waiters();
        let mut approvals = self.approvals.lock().unwrap();
        let retry = |approval: &crate::PendingApproval| {
            approval
                .safety
                .as_ref()
                .is_some_and(|id| self.review_again(id))
        };
        for (_, approval) in approvals.extract_if(|_, approval| retry(approval)) {
            let _ = approval.decision.send(ApprovalDecision::Retry);
        }
    }
}
impl State {
    pub(crate) async fn await_model(
        &mut self,
        cancel: &CancellationToken,
    ) -> Result<(), EngineError> {
        let settings = self.model_settings();
        let id = settings
            .exclusive
            .as_ref()
            .map(|e| &e.model)
            .or(settings.model.as_ref())
            .or(self.store.config().default_model.as_ref())
            .cloned();
        if let Some(id) = id {
            self.control.await_model(&id, cancel).await?;
            self.reload()?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod login_refresh_tests {
    use super::*;
    use crate::SessionOptions;
    use tokio::sync::mpsc;

    /// The credential file a real login stores (file store, not yet expired).
    fn credential_json(origin: &str) -> String {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        serde_json::json!({
            "version": 1,
            "origin": origin,
            "clientId": "cockpit-code",
            "tokenEndpoint": format!("{origin}/api/auth/oauth2/token"),
            "refreshToken": "refresh-secret-0",
            "accessToken": "access-secret-0",
            "accessExpiresAt": now + 3600,
            "scope": "models:invoke offline_access",
        })
        .to_string()
    }

    /// A minimal wsmp instance: `POST /api/auth/oauth2/token` (never reached
    /// while the stored token is fresh) and `GET /v1/models`, whose answer
    /// the test may swap between refreshes.
    struct Server {
        addr: std::net::SocketAddr,
        next: Arc<std::sync::Mutex<serde_json::Value>>,
        requests: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    }
    impl Server {
        /// Answers `GET /v1/models` with `models` (wsmp shape) forever.
        async fn start(models: serde_json::Value) -> Self {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let requests = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let served = requests.clone();
            let next = Arc::new(std::sync::Mutex::new(models));
            let shared = next.clone();
            tokio::spawn(async move {
                loop {
                    let Ok((mut socket, _)) = listener.accept().await else {
                        break;
                    };
                    let served = served.clone();
                    let next = shared.clone();
                    tokio::spawn(async move {
                        let mut buf = [0u8; 4096];
                        let Ok(read) = socket.read(&mut buf).await else {
                            return;
                        };
                        let Ok(request) = std::str::from_utf8(&buf[..read]) else {
                            return;
                        };
                        let target = request
                            .lines()
                            .next()
                            .and_then(|line| line.split_whitespace().nth(1))
                            .unwrap_or("")
                            .to_owned();
                        served.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        let (status, body) = if target == "/v1/models" {
                            (
                                "200 OK",
                                serde_json::to_vec(&*next.lock().unwrap()).unwrap(),
                            )
                        } else if target == "/api/auth/oauth2/token" {
                            let now = std::time::SystemTime::now()
                                .duration_since(std::time::UNIX_EPOCH)
                                .unwrap()
                                .as_secs();
                            (
                                "200 OK",
                                serde_json::to_vec(&serde_json::json!({
                                    "access_token": "access-secret-1",
                                    "refresh_token": "refresh-secret-1",
                                    "token_type": "Bearer",
                                    "expires_in": 3600,
                                    "scope": "models:invoke offline_access",
                                    "issued_at": now,
                                }))
                                .unwrap(),
                            )
                        } else {
                            ("404 Not Found", b"{}".to_vec())
                        };
                        let head = format!(
                            "HTTP/1.1 {status}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                            body.len()
                        );
                        let _ = socket.write_all(head.as_bytes()).await;
                        let _ = socket.write_all(&body).await;
                    });
                }
            });
            Self {
                addr,
                next: next.clone(),
                requests,
            }
        }
        /// Point `/v1/models` at another body for later refreshes.
        fn set_models(&self, models: serde_json::Value) {
            *self.next.lock().unwrap() = models;
        }
        fn count(&self) -> usize {
            self.requests.load(std::sync::atomic::Ordering::SeqCst)
        }
    }

    /// A store with one enabled wsmp provider holding the invented all-text
    /// capabilities today's login writes, and the login's stored credential.
    fn store_with_login(
        dirs: code_config::Directories,
        origin: &str,
    ) -> (code_config::ConfigStore, code_config::LoginRef) {
        let providers = dirs.config.join("providers");
        std::fs::create_dir_all(&providers).unwrap();
        let models = serde_json::json!({
            "m": {"capabilities": {"input": ["text"], "output": ["text"], "tools": true}}
        });
        std::fs::write(
            providers.join("wsmp.json"),
            serde_json::json!({
                "type": "openai-chat",
                "baseUrl": format!("{origin}/v1"),
                "auth": {"type": "wsmp", "origin": origin, "store": "file"},
                "models": models,
            })
            .to_string(),
        )
        .unwrap();
        std::fs::create_dir_all(dirs.data.join("credentials")).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(
                dirs.data.join("credentials"),
                std::fs::Permissions::from_mode(0o700),
            )
            .unwrap();
        }
        std::fs::write(
            dirs.data.join("credentials/wsmp.json"),
            credential_json(origin),
        )
        .unwrap();
        let dirs = code_config::Directories {
            config: dirs.config,
            data: dirs.data,
            cache: dirs.cache,
        };
        let store = code_config::ConfigStore::load(dirs.clone()).unwrap();
        let login = store.provider("wsmp").unwrap().login().unwrap();
        (store, login)
    }

    async fn wait_for<T>(
        receiver: &mut mpsc::UnboundedReceiver<EngineEvent>,
        server: &Server,
        check: impl Fn(&EngineEvent) -> Option<T>,
    ) -> T {
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            assert!(
                tokio::time::Instant::now() < deadline,
                "the background refresh never announced itself"
            );
            let event =
                tokio::time::timeout(std::time::Duration::from_millis(500), receiver.recv())
                    .await
                    .expect("the session stayed quiet for 10s");
            let Some(event) = event else {
                panic!("the event stream ended");
            };
            if let Some(found) = check(&event) {
                return found;
            }
            // An announcement whose request never went out came from
            // something else (lsp detection, usage): ignore it, but only
            // while the model list is still to be fetched.
            if server.count() == 0 {
                continue;
            }
        }
    }

    /// The first announcement that also brought the model list: earlier
    /// unrelated events (usage, detection) are skipped, not awaited through.
    async fn wait_for_first<T>(
        receiver: &mut mpsc::UnboundedReceiver<EngineEvent>,
        server: &Server,
        check: impl Fn(&EngineEvent) -> Option<T>,
    ) -> T {
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
        let mut seen: Vec<EngineEvent> = Vec::new();
        loop {
            assert!(
                tokio::time::Instant::now() < deadline,
                "the background refresh never announced itself"
            );
            if server.count() == 0 {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                continue;
            }
            let event = tokio::time::timeout(std::time::Duration::from_secs(5), receiver.recv())
                .await
                .expect("the session stayed quiet")
                .expect("the event stream ended");
            if let Some(found) = check(&event) {
                return found;
            }
            seen.push(event);
        }
    }

    async fn drained(mut receiver: mpsc::UnboundedReceiver<EngineEvent>) {
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        while let Ok(event) = receiver.try_recv() {
            assert!(
                !matches!(&event, EngineEvent::Error { .. }),
                "an offline refresh surfaced {event:?}"
            );
        }
    }

    #[tokio::test]
    async fn background_refresh_updates_catalog_capabilities_and_announces_quietly() {
        let server = Server::start(serde_json::json!({"data":[
            {"id":"m","context_window":131072,
             "architecture":{"input_modalities":["text","image"],"output_modalities":["text"]},
             "capabilities":{"tools":true},
             "reasoning_levels":["none","low","high","max"],"default_reasoning_level":"high"}
        ]}))
        .await;
        let origin = format!("http://{}", server.addr);
        let dirs = code_config::Directories {
            config: tempfile::tempdir().unwrap().keep(),
            data: tempfile::tempdir().unwrap().keep(),
            cache: tempfile::tempdir().unwrap().keep(),
        };
        store_with_login(dirs.clone(), &origin);
        let session = Session::create(
            code_config::ConfigStore::load(dirs.clone()).unwrap(),
            dirs.cache.clone(),
            SessionOptions::default(),
        )
        .unwrap();
        let mut events = session.subscribe();
        session.refresh_login_models();

        let discovered = wait_for_first(&mut events, &server, |event| match event {
            EngineEvent::DiscoveryUpdated { errors } => Some(errors.clone()),
            _ => None,
        })
        .await;
        assert!(
            discovered.is_empty(),
            "a background model refresh must stay quiet"
        );
        // The adopt refreshed the provider: capabilities, window, levels.
        let configuration = session.configuration();
        let (_, model) = configuration
            .model("wsmp/m")
            .expect("the refreshed provider vanished");
        assert_eq!(
            model.capabilities.input,
            vec![code_config::Modality::Text, code_config::Modality::Image]
        );
        assert_eq!(model.context_window, Some(131072));
        assert_eq!(model.reasoning.efforts, vec!["none", "low", "high", "max"]);
        assert_eq!(model.reasoning.default.as_deref(), Some("high"));
        assert_eq!(server.count(), 1);
        // A second trigger after the first landed refreshes again and adopts
        // the server's newest values.
        server.set_models(serde_json::json!({"data":[
            {"id":"m","context_window":262144,
             "architecture":{"input_modalities":["text","image"],"output_modalities":["text"]},
             "capabilities":{"tools":true},
             "reasoning_levels":["none","low","high","max"],"default_reasoning_level":"high"}
        ]}));
        session.refresh_login_models();
        // Poll the outcome: announcements from unrelated background work may
        // interleave, the refreshed value itself is the fact under test.
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            assert!(
                tokio::time::Instant::now() < deadline,
                "the second refresh never adopted the server's value"
            );
            let configuration = session.configuration();
            if configuration.model("wsmp/m").unwrap().1.context_window == Some(262144) {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    }

    #[tokio::test]
    async fn offline_refresh_is_silent_and_leaves_the_catalog() {
        let dirs = code_config::Directories {
            config: tempfile::tempdir().unwrap().keep(),
            data: tempfile::tempdir().unwrap().keep(),
            cache: tempfile::tempdir().unwrap().keep(),
        };
        let (store, _login) = store_with_login(dirs.clone(), "http://127.0.0.1:1");
        let before = store.model("wsmp/m").unwrap().1.clone();
        let session =
            Session::create(store, dirs.cache.clone(), SessionOptions::default()).unwrap();
        let events = session.subscribe();
        session.refresh_login_models();
        // The provider stays pending only for the request's duration; the
        // failure is swallowed. Nothing at all may arrive: no error event.
        drained(events).await;
        let configuration = session.configuration();
        let (_, model) = configuration.model("wsmp/m").unwrap();
        assert_eq!(model.capabilities, before.capabilities);
    }

    #[tokio::test]
    async fn a_refresh_landing_between_runs_adopts_the_new_list() {
        let server = Server::start(serde_json::json!({"data":[{"id":"m"}]})).await;
        let origin = format!("http://{}", server.addr);
        let dirs = code_config::Directories {
            config: tempfile::tempdir().unwrap().keep(),
            data: tempfile::tempdir().unwrap().keep(),
            cache: tempfile::tempdir().unwrap().keep(),
        };
        store_with_login(dirs.clone(), &origin);
        let session = Session::create(
            code_config::ConfigStore::load(dirs.clone()).unwrap(),
            dirs.cache.clone(),
            SessionOptions::default(),
        )
        .unwrap();
        let mut events = session.subscribe();
        wait_for(&mut events, &server, |event| match event {
            EngineEvent::DiscoveryUpdated { errors } => Some(errors.clone()),
            _ => None,
        })
        .await;
        // The server gains capabilities; the next start refreshes them in.
        server.set_models(serde_json::json!({"data":[
            {"id":"m","architecture":{"input_modalities":["text","image"],"output_modalities":["text"]}}
        ]}));
        session.refresh_login_models();
        wait_for(&mut events, &server, |event| match event {
            EngineEvent::DiscoveryUpdated { errors } => Some(errors.clone()),
            _ => None,
        })
        .await;
        assert_eq!(
            session
                .configuration()
                .model("wsmp/m")
                .unwrap()
                .1
                .capabilities
                .input,
            vec![code_config::Modality::Text, code_config::Modality::Image]
        );
    }
}
