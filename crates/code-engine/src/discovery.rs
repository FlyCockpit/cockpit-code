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
