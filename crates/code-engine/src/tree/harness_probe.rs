//! Background startup capability probe, persistent cache management, session
//! enable/disable + mid-session draining, and ACP registry install helpers for
//! external harnesses.

use crate::{
    Control, Session,
    harness_api::{ExternalHarnessCapability, ExternalHarnessModelInfo, ExternalRegistryPreview},
    schema::{EngineError, EngineEvent},
};
use code_config::ResolvedHarnessConfig;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tokio_util::sync::CancellationToken;

/// Maximum time the first user message may wait for startup harness probing
/// when this session needs a harness (main model is a harness or subagents enabled).
pub const DEFAULT_FIRST_MESSAGE_PROBE_WAIT: Duration = Duration::from_secs(5);

/// Per-harness probe deadline during background startup check.
const DEFAULT_SINGLE_HARNESS_PROBE_TIMEOUT: Duration = Duration::from_secs(10);

/// Default fresh TTL (seconds) for cached probe records before background refresh.
const PROBE_CACHE_TTL_SECS: u64 = 300;

/// UI-friendly snapshot of one harness's configuration, session toggle, live
/// children, and capability-probe status.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HarnessStatusView {
    pub name: String,
    pub is_custom: bool,
    pub enabled: bool,
    pub per_harness_enabled: bool,
    pub probing: bool,
    pub installed: Option<bool>,
    pub logged_in: Option<bool>,
    pub models: Vec<ExternalHarnessModelInfo>,
    pub default_model: Option<String>,
    pub agent_version: Option<String>,
    pub error: Option<String>,
    pub active_children: usize,
    pub draining_children: usize,
    pub checked_at_unix: Option<u64>,
}

/// How long startup probing may hold up a session.
struct ProbeTiming {
    first_message_wait: Duration,
    probe_timeout: Duration,
}

impl Default for ProbeTiming {
    fn default() -> Self {
        Self {
            first_message_wait: DEFAULT_FIRST_MESSAGE_PROBE_WAIT,
            probe_timeout: DEFAULT_SINGLE_HARNESS_PROBE_TIMEOUT,
        }
    }
}

/// Encapsulated per-session state for startup capability probing.
#[derive(Default)]
pub(crate) struct HarnessProbeState {
    cache_loaded: bool,
    initial_wait_done: bool,
    capabilities: BTreeMap<String, ExternalHarnessCapability>,
    probing: BTreeSet<String>,
    timing: ProbeTiming,
    save_lock: Arc<std::sync::Mutex<()>>,
}

impl HarnessProbeState {
    pub(crate) fn save_lock(&self) -> Arc<std::sync::Mutex<()>> {
        Arc::clone(&self.save_lock)
    }

    pub(crate) fn is_cache_loaded(&self) -> bool {
        self.cache_loaded
    }

    pub(crate) fn set_cache_loaded(
        &mut self,
        entries: BTreeMap<String, ExternalHarnessCapability>,
    ) {
        self.cache_loaded = true;
        for (k, v) in entries {
            self.capabilities.entry(k).or_insert(v);
        }
    }

    pub(crate) fn probing_names(&self) -> BTreeSet<String> {
        self.probing.clone()
    }

    pub(crate) fn default_model(&self, name: &str) -> Option<String> {
        self.capabilities
            .get(name)
            .and_then(|c| c.default_model.clone())
    }

    pub(crate) fn mark_probing(&mut self, name: &str) -> bool {
        self.probing.insert(name.to_owned())
    }

    pub(crate) fn finish_probe(&mut self, rec: ExternalHarnessCapability) {
        self.probing.remove(&rec.harness);
        self.capabilities.insert(rec.harness.clone(), rec);
    }

    pub(crate) fn clear_probing(&mut self, name: &str) {
        self.probing.remove(name);
    }

    pub(crate) fn capability(&self, name: &str) -> Option<&ExternalHarnessCapability> {
        self.capabilities.get(name)
    }

    pub(crate) fn all_capabilities(&self) -> BTreeMap<String, ExternalHarnessCapability> {
        self.capabilities.clone()
    }

    pub(crate) fn take_initial_wait_needed(&mut self) -> bool {
        if self.initial_wait_done {
            false
        } else {
            self.initial_wait_done = true;
            true
        }
    }

    pub(crate) fn first_message_wait(&self) -> Duration {
        self.timing.first_message_wait
    }

    pub(crate) fn probe_timeout(&self) -> Duration {
        self.timing.probe_timeout
    }

    /// Replace the default waits, for probes and first messages from now on.
    pub(crate) fn limit_waits(&mut self, first_message: Duration, probe: Duration) {
        self.timing = ProbeTiming {
            first_message_wait: first_message,
            probe_timeout: probe,
        };
    }
}

fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

impl Control {
    /// Whether external harnesses are globally enabled in this session (session
    /// override taking precedence over `config.json`'s `harnesses.enabled`).
    pub(crate) fn harnesses_globally_enabled(&self) -> bool {
        let session_override = self.journal.lock().unwrap().settings.harnesses_enabled;
        match session_override {
            Some(v) => v,
            None => self
                .config
                .lock()
                .unwrap()
                .config()
                .are_harnesses_globally_enabled(),
        }
    }

    /// Resolve effective settings for harness `name` using an already-locked
    /// journal (avoids re-locking `self.journal`).
    pub(crate) fn resolve_effective_harness_with_journal(
        &self,
        j: &crate::sessions::Journal,
        name: &str,
    ) -> Option<ResolvedHarnessConfig> {
        let normalized = name.trim().to_ascii_lowercase();
        let store = self.config.lock().unwrap().clone();
        let base = store.config().resolve_harness_by_name(&normalized)?;
        let global_on = j
            .settings
            .harnesses_enabled
            .unwrap_or_else(|| store.config().are_harnesses_globally_enabled());
        let per_on = j
            .settings
            .harness_toggles
            .get(&normalized)
            .copied()
            .unwrap_or_else(|| base.per_harness_enabled());
        Some(base.with_enabled(global_on && per_on))
    }

    /// Whether harness `name` is currently enabled, given an already-locked journal.
    pub(crate) fn is_harness_enabled_with_journal(
        &self,
        j: &crate::sessions::Journal,
        name: &str,
    ) -> bool {
        self.resolve_effective_harness_with_journal(j, name)
            .is_some_and(|r| r.is_enabled())
    }

    /// Resolve effective settings for harness `name` (built-in or custom ACP),
    /// applying both config and session-level enable/disable overrides.
    pub(crate) fn resolve_effective_harness(&self, name: &str) -> Option<ResolvedHarnessConfig> {
        let j = self.journal.lock().unwrap();
        self.resolve_effective_harness_with_journal(&j, name)
    }

    /// Whether harness `name` is currently enabled in this session.
    pub(crate) fn is_harness_enabled(&self, name: &str) -> bool {
        self.resolve_effective_harness(name)
            .is_some_and(|r| r.is_enabled())
    }

    /// All currently enabled harness names (built-ins + custom ACP) in this session.
    pub(crate) fn enabled_harness_names(&self) -> Vec<String> {
        let names = self.config.lock().unwrap().config().all_harness_names();
        names
            .into_iter()
            .filter(|name| self.is_harness_enabled(name))
            .collect()
    }

    /// Whether ANY external harness is currently enabled in this session.
    pub(crate) fn any_harness_enabled(&self) -> bool {
        !self.enabled_harness_names().is_empty()
    }

    /// Split `harness:<harness>/<model>` when `id` targets a configured external harness.
    pub(crate) fn parse_harness_model_id(&self, id: &str) -> Option<(String, String)> {
        let (harness, model) = code_config::parse_harness_model_id(id)?;
        let store = self.config.lock().unwrap();
        store.config().resolve_harness_by_name(&harness)?;
        Some((harness, model))
    }

    /// Whether a model ID (`harness:<harness>/<model>`) refers to a known external harness.
    pub(crate) fn is_harness_model_id(&self, model_id: &str) -> bool {
        self.parse_harness_model_id(model_id).is_some()
    }

    /// Validate that `harness` (and optional `model`) is allowed by the session's
    /// `disabled_providers` and `disabled_models` toggles. Harness names compare
    /// case-insensitively while model names preserve exact case.
    ///
    /// When `model` is `None` and any model for `harness` is disabled:
    /// - if `allow_probe_default` is `true` (initial launch before pinning),
    ///   validate against the current probed default (caller must pin it);
    /// - if `allow_probe_default` is `false` (already-running or continuing child
    ///   whose model was not pinned), fail closed instead of guessing from a later probe.
    pub(crate) fn check_harness_subagent_toggles_with_journal(
        &self,
        j: &crate::sessions::Journal,
        harness: &str,
        model: Option<&str>,
        allow_probe_default: bool,
    ) -> Result<(), EngineError> {
        let norm_harness = harness.trim().to_ascii_lowercase();
        if j.settings.disabled_providers.iter().any(|p| {
            code_config::parse_harness_provider_key(p).as_deref() == Some(norm_harness.as_str())
        }) {
            return Err(EngineError::bad(format!(
                "external harness '{norm_harness}' is disabled in session model toggles"
            )));
        }
        if let Some(m) = model.map(str::trim).filter(|m| !m.is_empty()) {
            let full_id = code_config::harness_model_id(&norm_harness, m);
            if j.settings.disabled_models.iter().any(|d| {
                code_config::parse_harness_model_id(d)
                    .is_some_and(|(h, dm)| h == norm_harness && dm == m)
            }) {
                return Err(EngineError::bad(format!(
                    "model '{full_id}' is disabled in session model toggles"
                )));
            }
        } else {
            let has_disabled_harness_model = j.settings.disabled_models.iter().any(|d| {
                code_config::parse_harness_model_id(d).is_some_and(|(h, _)| h == norm_harness)
            });
            if has_disabled_harness_model {
                if !allow_probe_default {
                    return Err(EngineError::bad(format!(
                        "session model toggles disable models for harness '{norm_harness}'; start a new task with an explicit enabled model"
                    )));
                }
                let default_raw = self
                    .harness_probes
                    .lock()
                    .unwrap()
                    .default_model(&norm_harness);
                match default_raw {
                    Some(m) => {
                        let full_id = code_config::harness_model_id(&norm_harness, &m);
                        if j.settings.disabled_models.iter().any(|d| {
                            code_config::parse_harness_model_id(d)
                                .is_some_and(|(h, dm)| h == norm_harness && dm == m)
                        }) {
                            return Err(EngineError::bad(format!(
                                "default model '{full_id}' is disabled in session model toggles; pass an explicit enabled model"
                            )));
                        }
                    }
                    None => {
                        return Err(EngineError::bad(format!(
                            "session model toggles disable models for harness '{norm_harness}'; pass an explicit enabled model"
                        )));
                    }
                }
            }
        }
        Ok(())
    }

    /// Whether `harness` (and optional `model`) is currently enabled AND permitted
    /// by session subagent model/provider toggles (used to re-check after async startup).
    pub(crate) fn is_harness_subagent_allowed(&self, harness: &str, model: Option<&str>) -> bool {
        let j = self.journal.lock().unwrap();
        if j.settings.exclusive.is_some() {
            return false;
        }
        self.is_harness_enabled_with_journal(&j, harness)
            && self
                .check_harness_subagent_toggles_with_journal(&j, harness, model, false)
                .is_ok()
    }

    /// Load persistent capability cache into memory once (synchronously, zero network/spawn).
    pub(crate) fn ensure_harness_cache_loaded(&self) {
        {
            let st = self.harness_probes.lock().unwrap();
            if st.is_cache_loaded() {
                return;
            }
        }
        let host = self.harness_host();
        let loaded = match host {
            Some(h) => h.load_cached_capabilities(&self.directories.cache),
            None => BTreeMap::new(),
        };
        self.harness_probes.lock().unwrap().set_cache_loaded(loaded);
    }

    /// Spawn non-blocking background probes for all enabled harnesses that are
    /// missing or stale in cache (or all enabled harnesses when `force == true`).
    pub(crate) fn start_harness_probe(self: &Arc<Self>, force: bool) {
        self.ensure_harness_cache_loaded();
        let Some(host) = self.harness_host() else {
            return;
        };
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let now = now_unix_secs();
        let cwd = self.journal.lock().unwrap().header.cwd.clone();
        let data_dir = self.directories.data.clone();
        let cache_dir = self.directories.cache.clone();
        let names = self.config.lock().unwrap().config().all_harness_names();
        let timeout = self.harness_probes.lock().unwrap().probe_timeout();

        let mut to_probe = Vec::new();
        for name in names {
            let Some(resolved) = self.resolve_effective_harness(&name) else {
                continue;
            };
            if !resolved.is_enabled() {
                continue;
            }
            let fp = host.config_fingerprint(&resolved);
            let mut st = self.harness_probes.lock().unwrap();
            if !force
                && st.capability(&name).is_some_and(|c| {
                    c.config_fingerprint == fp
                        && now.saturating_sub(c.checked_at_unix) < PROBE_CACHE_TTL_SECS
                })
            {
                continue;
            }
            if st.mark_probing(&name) {
                to_probe.push(resolved);
            }
        }

        if to_probe.is_empty() {
            return;
        }

        let mut work = self.title_work.lock().unwrap();
        if work.closing {
            let mut st = self.harness_probes.lock().unwrap();
            for r in &to_probe {
                st.clear_probing(r.name());
            }
            return;
        }
        let cancel = work.cancel.clone();
        work.tasks.retain(|t| !t.is_finished());

        for resolved in to_probe {
            let control = Arc::clone(self);
            let host = Arc::clone(&host);
            let data_dir = data_dir.clone();
            let cache_dir = cache_dir.clone();
            let cwd = cwd.clone();
            let cancel = cancel.clone();
            let save_lock = control.harness_probes.lock().unwrap().save_lock();
            work.tasks.push(runtime.spawn(async move {
                let rec = host
                    .probe_harness(resolved, data_dir, cwd, timeout, &cancel)
                    .await;
                let still_probing = {
                    let mut st = control.harness_probes.lock().unwrap();
                    st.finish_probe(rec);
                    st.probing_names().into_iter().collect::<Vec<_>>()
                };
                if !cancel.is_cancelled() {
                    let host_save = Arc::clone(&host);
                    let control_save = Arc::clone(&control);
                    let _ = tokio::task::spawn_blocking(move || {
                        let _guard = save_lock.lock().unwrap_or_else(|e| e.into_inner());
                        let latest_caps = control_save
                            .harness_probes
                            .lock()
                            .unwrap()
                            .all_capabilities();
                        host_save.save_cached_capabilities(&cache_dir, &latest_caps);
                    })
                    .await;
                }
                control.emit(EngineEvent::HarnessCapabilitiesUpdated {
                    probing: still_probing,
                });
                control.changed.notify_waiters();
            }));
        }
    }

    /// Block the first user message up to ~5s ONLY when this session needs a
    /// harness (main model is a harness, or harness subagents are enabled).
    pub(crate) async fn await_initial_harness_probe_if_needed(
        self: &Arc<Self>,
        cancel: &CancellationToken,
    ) {
        if self.harness_host().is_none() {
            return;
        }
        let (main_model_is_harness, can_spawn_subagents) = {
            let j = self.journal.lock().unwrap();
            let exclusive_on = j.settings.exclusive.is_some();
            let settings_model = j.settings.model.clone();
            drop(j);
            let cfg_snap = self.config.lock().unwrap();
            let default_model = cfg_snap.config().default_model.clone();
            let max_depth = cfg_snap.config().subagents.max_depth;
            drop(cfg_snap);
            let main_is_harness = settings_model
                .or(default_model)
                .is_some_and(|m| self.is_harness_model_id(&m));
            (main_is_harness, !exclusive_on && max_depth != Some(0))
        };
        let needs_harness =
            main_model_is_harness || (can_spawn_subagents && self.any_harness_enabled());
        if !needs_harness {
            return;
        }
        let should_wait = self
            .harness_probes
            .lock()
            .unwrap()
            .take_initial_wait_needed();
        if !should_wait {
            return;
        }
        self.start_harness_probe(false);
        let max_wait = self.harness_probes.lock().unwrap().first_message_wait();
        let wait = async {
            loop {
                let changed = self.changed.notified();
                tokio::pin!(changed);
                changed.as_mut().enable();
                if self
                    .harness_probes
                    .lock()
                    .unwrap()
                    .probing_names()
                    .is_empty()
                {
                    break;
                }
                changed.await;
            }
        };
        tokio::select! {
            biased;
            _ = cancel.cancelled() => {}
            _ = tokio::time::timeout(max_wait, wait) => {}
        }
    }

    /// Apply mid-session disable drain semantics:
    /// - New starts are already refused via `is_harness_enabled`.
    /// - Idle children shut down immediately.
    /// - Active children finish their current turn, then shut down cleanly.
    /// - Any dropped queued user-queue deliveries fall back immediately.
    pub(crate) fn drain_disabled_harnesses(self: &Arc<Self>, harness_filter: Option<&str>) {
        let (idle_entries, draining_ids, fallback_ids) =
            self.external_harnesses.mark_draining(harness_filter);
        for agent_id in fallback_ids {
            self.fallback_pending_user_queue_deliveries(&agent_id);
        }
        for (agent_id, _) in &idle_entries {
            if agent_id != "root" {
                self.end_agent_heartbeats(
                    agent_id,
                    crate::schema::HeartbeatStatus::Ended,
                    "agent not resumable",
                );
            }
        }
        if !idle_entries.is_empty()
            && let Ok(rt) = tokio::runtime::Handle::try_current()
        {
            rt.spawn(async move {
                for (_, handle) in idle_entries {
                    handle.shutdown().await;
                }
            });
        }
        for agent_id in draining_ids {
            let breadcrumb =
                crate::session_tools::breadcrumb(&self.journal.lock().unwrap().agents, &agent_id);
            self.emit(EngineEvent::AgentStatus {
                agent_id: agent_id.clone(),
                status: "draining".into(),
                question_id: None,
                breadcrumb,
            });
        }
        self.emit(EngineEvent::HarnessesChanged);
        self.changed.notify_waiters();
    }

    /// Collect merged UI status snapshots for every built-in and custom harness.
    pub(crate) fn harness_statuses(&self) -> Vec<HarnessStatusView> {
        self.ensure_harness_cache_loaded();
        let store = self.config.lock().unwrap().clone();
        let (global_ov, toggles) = {
            let j = self.journal.lock().unwrap();
            (
                j.settings.harnesses_enabled,
                j.settings.harness_toggles.clone(),
            )
        };
        let global_on =
            global_ov.unwrap_or_else(|| store.config().are_harnesses_globally_enabled());
        let (live_counts, draining_agents) = self.external_harnesses.live_summary();
        let mut draining_by_harness: BTreeMap<String, usize> = BTreeMap::new();
        for agent_id in &draining_agents {
            if let Some(handle) = self.external_harnesses.get(agent_id) {
                *draining_by_harness
                    .entry(handle.harness_name().to_owned())
                    .or_insert(0) += 1;
            }
        }
        let probes = self.harness_probes.lock().unwrap();
        let mut out = Vec::new();
        for name in store.config().all_harness_names() {
            let Some(resolved) = store.config().resolve_harness_by_name(&name) else {
                continue;
            };
            let per_on = toggles
                .get(&name)
                .copied()
                .unwrap_or_else(|| resolved.per_harness_enabled());
            let enabled = global_on && per_on;
            let cap = probes.capability(&name);
            let mut models = cap.map(|c| c.models.clone()).unwrap_or_default();
            for static_id in resolved.models() {
                if !models.iter().any(|m| m.id == *static_id) {
                    models.push(ExternalHarnessModelInfo {
                        id: static_id.clone(),
                        name: static_id.clone(),
                        description: String::new(),
                        efforts: Vec::new(),
                        default_effort: None,
                        is_default: models.is_empty(),
                    });
                }
            }
            out.push(HarnessStatusView {
                name: name.clone(),
                is_custom: resolved.is_custom(),
                enabled,
                per_harness_enabled: per_on,
                probing: probes.probing_names().contains(&name),
                installed: cap.map(|c| c.installed),
                logged_in: cap.map(|c| c.logged_in),
                models,
                default_model: cap.and_then(|c| c.default_model.clone()),
                agent_version: cap.and_then(|c| c.agent_version.clone()),
                error: cap.and_then(|c| c.error.clone()),
                active_children: live_counts.get(&name).copied().unwrap_or(0),
                draining_children: draining_by_harness.get(&name).copied().unwrap_or(0),
                checked_at_unix: cap.map(|c| c.checked_at_unix),
            });
        }
        out
    }

    /// Return all known `harness:<harness>/<model>` entries for enabled harnesses.
    pub(crate) fn enabled_harness_models(&self) -> Vec<(String, String, ExternalHarnessModelInfo)> {
        let mut out = Vec::new();
        for status in self.harness_statuses() {
            if !status.enabled {
                continue;
            }
            for m in status.models {
                let full_id = code_config::harness_model_id(&status.name, &m.id);
                out.push((full_id, status.name.clone(), m));
            }
        }
        out
    }

    /// Dynamic prompt summary of currently enabled harnesses & probed status.
    pub(crate) fn enabled_harnesses_summary_line(&self) -> Option<String> {
        let statuses = self.harness_statuses();
        let enabled: Vec<String> = statuses
            .into_iter()
            .filter(|s| s.enabled)
            .map(|s| match (s.installed, s.logged_in) {
                (Some(true), Some(true)) => format!("{} ({} models)", s.name, s.models.len()),
                (Some(true), Some(false)) => format!("{} (login required)", s.name),
                (Some(false), _) => format!("{} (not installed)", s.name),
                _ => s.name,
            })
            .collect();
        if enabled.is_empty() {
            None
        } else {
            Some(format!(
                "Enabled external harnesses: {}",
                enabled.join(", ")
            ))
        }
    }

    /// Dynamically update the `task` tool definition (including renamed `task`
    /// tools and frozen tool surfaces) with currently enabled harnesses and
    /// probed availability when a harness host is attached. Idempotent.
    pub(crate) fn describe_harnesses_in_tools(
        &self,
        definitions: &mut [crate::tools::ToolDefinition],
        names: &crate::tool_names::Names,
    ) {
        if self.harness_host().is_none() {
            return;
        }
        const HARNESS_NOTE_MARKER: &str = "\n[External harnesses] ";
        let enabled = self.enabled_harness_names();
        let summary = self.enabled_harnesses_summary_line();
        for def in definitions.iter_mut() {
            if names.canonical(&def.name) != "task" {
                continue;
            }
            if let Some(agent_prop) = def.schema.pointer_mut("/properties/agent") {
                let mut agents = vec![json!("build"), json!("plan"), json!("explore")];
                for name in &enabled {
                    agents.push(json!(name));
                }
                agent_prop["enum"] = json!(agents);
            }
            if let Some(pos) = def.description.find(HARNESS_NOTE_MARKER) {
                def.description.truncate(pos);
            }
            def.description.push_str(HARNESS_NOTE_MARKER);
            if let Some(ref line) = summary {
                def.description.push_str(line);
                def.description.push('.');
            } else {
                def.description
                    .push_str("External harnesses are currently disabled for this session.");
            }
        }
    }
}

impl Session {
    /// Whether external harnesses are globally enabled in this session.
    pub fn harnesses_enabled(&self) -> bool {
        self.control.harnesses_globally_enabled()
    }

    /// Whether a specific harness (`agy`, `copilot`, or custom name) is enabled in this session.
    pub fn is_harness_enabled(&self, name: &str) -> bool {
        self.control.is_harness_enabled(name)
    }

    /// Full UI status list for all built-in and configured custom ACP harnesses.
    pub fn harness_statuses(&self) -> Vec<HarnessStatusView> {
        self.control.harness_statuses()
    }

    /// Harnesses whose startup capability check is currently in flight.
    pub fn harnesses_probing(&self) -> BTreeSet<String> {
        self.control.harness_probes.lock().unwrap().probing_names()
    }

    /// All `harness:<harness>/<model>` entries offered by currently enabled harnesses.
    pub fn harness_models(&self) -> Vec<(String, String, ExternalHarnessModelInfo)> {
        self.control.enabled_harness_models()
    }

    /// Kick off non-blocking background capability checks for enabled harnesses.
    pub fn refresh_harness_probes(&self, force: bool) {
        self.control.start_harness_probe(force);
    }

    /// Configure shorter first-message wait and per-harness probe deadlines for tests.
    pub fn set_harness_probe_timings_for_test(
        &self,
        first_msg_wait: Duration,
        probe_timeout: Duration,
    ) {
        self.control
            .harness_probes
            .lock()
            .unwrap()
            .limit_waits(first_msg_wait, probe_timeout);
    }

    /// Enable or disable ALL external harnesses for the current session.
    pub fn set_harnesses_enabled(&self, enabled: bool) -> Result<(), EngineError> {
        if self.coordinator.lock().unwrap().closing {
            return Err(EngineError::bad("session is shutting down"));
        }
        self.control.setting("harnessesEnabled", json!(enabled))?;
        if !enabled {
            self.control.drain_disabled_harnesses(None);
        } else {
            self.control.emit(EngineEvent::HarnessesChanged);
            self.control.changed.notify_waiters();
            self.control.start_harness_probe(false);
        }
        Ok(())
    }

    /// Enable or disable one external harness for the current session.
    pub fn set_harness_enabled(&self, name: &str, enabled: bool) -> Result<(), EngineError> {
        if self.coordinator.lock().unwrap().closing {
            return Err(EngineError::bad("session is shutting down"));
        }
        let normalized = name.trim().to_ascii_lowercase();
        let known = self
            .config
            .lock()
            .unwrap()
            .config()
            .resolve_harness_by_name(&normalized)
            .is_some();
        if !known {
            return Err(EngineError::bad(format!("unknown harness '{normalized}'")));
        }
        // Compute and commit the updated toggle map atomically under the journal
        // lock so concurrent per-harness toggles never clobber each other.
        self.control.update_setting("harnessToggles", |settings| {
            let mut toggles = settings.harness_toggles.clone();
            toggles.insert(normalized.clone(), enabled);
            json!(toggles)
        })?;
        if !enabled {
            self.control.drain_disabled_harnesses(Some(&normalized));
        } else {
            self.control.emit(EngineEvent::HarnessesChanged);
            self.control.changed.notify_waiters();
            self.control.start_harness_probe(false);
        }
        Ok(())
    }

    /// Fetch and resolve an ACP Registry agent preview for explicit user confirmation.
    pub async fn resolve_registry_harness(
        &self,
        agent_id: &str,
    ) -> Result<ExternalRegistryPreview, EngineError> {
        let host = self.control.harness_host().ok_or_else(|| {
            EngineError::unavailable("external harness runtime is not attached to this session")
        })?;
        host.resolve_registry_agent(agent_id)
            .await
            .map_err(EngineError::bad)
    }

    /// Install a previously confirmed ACP Registry preview, persist it to
    /// `config.json` under `harnesses.<name>`, reload config, and trigger probe.
    pub async fn install_registry_harness(
        &self,
        custom_name: Option<&str>,
        preview: &ExternalRegistryPreview,
    ) -> Result<String, EngineError> {
        let host = self.control.harness_host().ok_or_else(|| {
            EngineError::unavailable("external harness runtime is not attached to this session")
        })?;
        let target_name = custom_name
            .map(|s| s.trim().to_ascii_lowercase())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| preview.agent_id.trim().to_ascii_lowercase());
        if !code_config::is_valid_custom_harness_name(&target_name) {
            return Err(EngineError::bad(format!(
                "invalid custom harness name '{target_name}' (built-in harness names cannot be overwritten by registry installs)"
            )));
        }
        let data_dir = self.control.directories.data.clone();
        let entry = host
            .install_registry_agent(&data_dir, preview)
            .await
            .map_err(EngineError::bad)?;

        self.control
            .directories
            .set_harness_override(&target_name, &entry)
            .map_err(|e| EngineError::bad(e.to_string()))?;
        self.reload_configuration()?;
        self.control.emit(EngineEvent::HarnessesChanged);
        self.control.start_harness_probe(true);
        Ok(target_name)
    }
}

/// Atomically write or update `harnesses.<name>` inside `<config_dir>/config.json`,
/// preserving existing symlinks, owner, and file permissions, and validating the
/// complete candidate configuration before replacing the file.
pub fn persist_harness_to_config_json(
    config_dir: &std::path::Path,
    name: &str,
    entry: &code_config::HarnessOverride,
) -> Result<(), EngineError> {
    let dirs = code_config::Directories {
        config: config_dir.to_path_buf(),
        data: config_dir.to_path_buf(),
        cache: config_dir.to_path_buf(),
    };
    dirs.set_harness_override(name, entry)
        .map_err(|e| EngineError::bad(e.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn probe_waits_keep_their_defaults_until_limited() {
        let mut state = HarnessProbeState::default();
        assert_eq!(state.first_message_wait(), Duration::from_secs(5));
        assert_eq!(state.probe_timeout(), Duration::from_secs(10));
        state.limit_waits(Duration::from_millis(50), Duration::from_secs(2));
        assert_eq!(state.first_message_wait(), Duration::from_millis(50));
        assert_eq!(state.probe_timeout(), Duration::from_secs(2));
    }
}
