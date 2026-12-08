//! Root external-harness model selection helpers and isolated tool-less
//! auxiliary sessions (safety review, compaction handoffs, native subagent
//! fallback) for harness-only configurations.
//!
//! Kept strictly a leaf inside `code_engine::tree` (importing no sibling tree
//! modules) to avoid module cycles and tangles.

use crate::{
    Control, SessionSettings,
    harness_api::{
        AdapterDownloadPrompt, ExternalActionRequest, ExternalGateDecision,
        ExternalHarnessCallbacks, ExternalHarnessEvent, ExternalHarnessHandle,
        ExternalHarnessLaunchParams, SharedMcpDescriptor,
    },
    schema::{EngineError, EngineEvent, HistoryEvent},
};
use async_trait::async_trait;
use code_config::{ConfigStore, ModelToggles};
use serde_json::Value;
use std::{
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

struct AuxUsage {
    input_tokens: Option<u64>,
    output_tokens: Option<u64>,
    cache_read_tokens: Option<u64>,
    cache_write_tokens: Option<u64>,
    reasoning_tokens: Option<u64>,
    context_used: Option<u64>,
    context_window: Option<u64>,
    cost_usd: Option<f64>,
}

impl AuxUsage {
    fn has_reported_usage(&self) -> bool {
        self.input_tokens.is_some()
            || self.output_tokens.is_some()
            || self.cache_read_tokens.is_some()
            || self.cache_write_tokens.is_some()
            || self.reasoning_tokens.is_some()
            || self.cost_usd.is_some()
    }
}

type UsageSink = Box<dyn Fn(AuxUsage) + Send + Sync + 'static>;

const MAX_JOURNAL_THINKING_SEGMENT_BYTES: usize = 32 * 1024;
const MAX_JOURNAL_TEXT_SEGMENT_BYTES: usize = 256 * 1024;
const MAX_JOURNAL_TRANSCRIPT_TURN_BYTES: usize = 512 * 1024;
const MAX_TRANSCRIPT_AGENTS: usize = 64;

#[derive(Clone, Copy, PartialEq, Eq)]
enum SegmentKind {
    Thinking,
    Text,
}

#[derive(Default)]
struct TranscriptAgentBuf {
    kind: Option<SegmentKind>,
    segment: String,
    segment_truncated: bool,
    turn_bytes: usize,
}

impl TranscriptAgentBuf {
    fn flush(&mut self) -> Option<HistoryEvent> {
        let kind = self.kind.take()?;
        let mut out = std::mem::take(&mut self.segment);
        let truncated = std::mem::take(&mut self.segment_truncated);
        let trimmed = out.trim();
        if trimmed.is_empty() {
            return None;
        }
        if trimmed.len() != out.len() {
            out = trimmed.to_owned();
        }
        if truncated {
            out.push('…');
        }
        Some(match kind {
            SegmentKind::Thinking => HistoryEvent::HarnessThinking { text: out },
            SegmentKind::Text => HistoryEvent::HarnessText { text: out },
        })
    }

    fn push(&mut self, kind: SegmentKind, delta: &str) -> Option<HistoryEvent> {
        if delta.is_empty() {
            return None;
        }
        let flushed = if self.kind.is_some() && self.kind != Some(kind) {
            self.flush()
        } else {
            None
        };
        if self.kind.is_none() {
            self.kind = Some(kind);
        }
        if self.segment_truncated || self.turn_bytes >= MAX_JOURNAL_TRANSCRIPT_TURN_BYTES {
            return flushed;
        }
        let seg_cap = match kind {
            SegmentKind::Thinking => MAX_JOURNAL_THINKING_SEGMENT_BYTES,
            SegmentKind::Text => MAX_JOURNAL_TEXT_SEGMENT_BYTES,
        };
        let seg_room = seg_cap.saturating_sub(self.segment.len());
        let turn_room = MAX_JOURNAL_TRANSCRIPT_TURN_BYTES.saturating_sub(self.turn_bytes);
        let room = seg_room.min(turn_room);
        if room == 0 {
            self.segment_truncated = true;
            return flushed;
        }
        if delta.len() <= room {
            self.segment.push_str(delta);
            self.turn_bytes += delta.len();
        } else {
            let mut end = room;
            while end > 0 && !delta.is_char_boundary(end) {
                end -= 1;
            }
            self.segment.push_str(&delta[..end]);
            self.turn_bytes += end;
            self.segment_truncated = true;
        }
        flushed
    }
}

/// Bounded per-agent accumulator for interleaved external harness thinking and
/// prose deltas, flushed into replay-only `HistoryEvent::HarnessThinking` and
/// `HistoryEvent::HarnessText` records at every causal boundary so `/resume`
/// preserves exact live order (`thought A -> text B -> tool -> thought C -> text D`).
#[derive(Default)]
pub(super) struct HarnessTranscriptBuffer {
    agents: std::collections::HashMap<String, TranscriptAgentBuf>,
}

impl HarnessTranscriptBuffer {
    pub(super) fn push_thinking(&mut self, agent_id: &str, delta: &str) -> Option<HistoryEvent> {
        self.push(agent_id, SegmentKind::Thinking, delta)
    }

    pub(super) fn push_text(&mut self, agent_id: &str, delta: &str) -> Option<HistoryEvent> {
        self.push(agent_id, SegmentKind::Text, delta)
    }

    fn push(&mut self, agent_id: &str, kind: SegmentKind, delta: &str) -> Option<HistoryEvent> {
        if delta.is_empty() {
            return None;
        }
        if !self.agents.contains_key(agent_id) && self.agents.len() >= MAX_TRANSCRIPT_AGENTS {
            return None;
        }
        self.agents
            .entry(agent_id.to_owned())
            .or_default()
            .push(kind, delta)
    }

    pub(super) fn flush(&mut self, agent_id: &str) -> Option<HistoryEvent> {
        self.agents.get_mut(agent_id)?.flush()
    }

    pub(super) fn finish_turn(&mut self, agent_id: &str) -> Option<HistoryEvent> {
        let flushed = self.flush(agent_id);
        self.agents.remove(agent_id);
        flushed
    }

    pub(super) fn drain_all(&mut self) -> Vec<(String, HistoryEvent)> {
        self.agents
            .drain()
            .filter_map(|(id, mut buf)| buf.flush().map(|ev| (id, ev)))
            .collect()
    }
}

/// Fail-closed callbacks for isolated tool-less auxiliary harness sessions.
/// Stores only a boxed usage-recording closure and an ungated-action flag (no
/// `Arc<Control>`) to avoid circular type tangles with `Control`.
struct ToollessAuxCallbacks {
    on_usage: UsageSink,
    tool_attempt_seen: Arc<AtomicBool>,
    abort_cancel: CancellationToken,
}

#[async_trait]
impl ExternalHarnessCallbacks for ToollessAuxCallbacks {
    async fn authorize_action(
        &self,
        _agent_id: &str,
        _cwd: &Path,
        _req: ExternalActionRequest,
        _cancel: &CancellationToken,
    ) -> ExternalGateDecision {
        self.tool_attempt_seen.store(true, Ordering::SeqCst);
        self.abort_cancel.cancel();
        ExternalGateDecision::Reject(
            "tool-less auxiliary harness session forbids all tool actions".into(),
        )
    }

    async fn authorize_fs(
        &self,
        _agent_id: &str,
        _cwd: &Path,
        _write: bool,
        _path: &Path,
        _before_bytes: Option<&[u8]>,
        _write_content: Option<&str>,
        _cancel: &CancellationToken,
    ) -> Result<(), String> {
        self.tool_attempt_seen.store(true, Ordering::SeqCst);
        self.abort_cancel.cancel();
        Err("tool-less auxiliary harness session forbids filesystem access".into())
    }

    async fn list_shared_mcp_tools(
        &self,
        _server_filter: Option<&str>,
        _cancel: &CancellationToken,
    ) -> Result<Vec<SharedMcpDescriptor>, String> {
        Ok(Vec::new())
    }

    async fn describe_shared_mcp_tool(
        &self,
        _server: &str,
        _tool: &str,
        _cancel: &CancellationToken,
    ) -> Result<SharedMcpDescriptor, String> {
        Err("tool-less auxiliary harness session forbids MCP access".into())
    }

    async fn call_shared_mcp_tool(
        &self,
        _agent_id: &str,
        _cwd: &Path,
        _server: &str,
        _tool: &str,
        _arguments: Value,
        _cancel: &CancellationToken,
    ) -> Result<String, String> {
        Err("tool-less auxiliary harness session forbids MCP calls".into())
    }

    async fn run_shared_script(
        &self,
        _agent_id: &str,
        _cwd: &Path,
        _code: &str,
        _cancel: &CancellationToken,
    ) -> Result<String, String> {
        Err("tool-less auxiliary harness session forbids scripts".into())
    }

    async fn queue_terminal(
        &self,
        _agent_id: &str,
        _cwd: &Path,
        _arguments: Value,
        _cancel: &CancellationToken,
    ) -> Result<String, String> {
        Err("tool-less auxiliary harness session forbids terminal actions".into())
    }

    async fn queue_user_script(
        &self,
        _agent_id: &str,
        _cwd: &Path,
        _arguments: Value,
        _cancel: &CancellationToken,
    ) -> Result<String, String> {
        Err("tool-less auxiliary harness session forbids user scripts".into())
    }

    async fn manage_agents(
        &self,
        _caller_agent_id: &str,
        _arguments: Value,
        _cancel: &CancellationToken,
    ) -> Result<String, String> {
        Err("tool-less auxiliary harness session forbids subagents".into())
    }

    async fn manage_heartbeat(
        &self,
        _agent_id: &str,
        _arguments: Value,
        _cancel: &CancellationToken,
    ) -> Result<String, String> {
        Err("tool-less auxiliary harness session forbids heartbeats".into())
    }

    async fn confirm_adapter_download(
        &self,
        _agent_id: &str,
        _prompt: AdapterDownloadPrompt,
        _cancel: &CancellationToken,
    ) -> Result<bool, String> {
        Ok(false)
    }

    async fn confirm_npx_fallback(
        &self,
        _agent_id: &str,
        _package: &str,
        _cancel: &CancellationToken,
    ) -> Result<bool, String> {
        Ok(false)
    }

    fn on_event(&self, _agent_id: &str, event: ExternalHarnessEvent) {
        match event {
            ExternalHarnessEvent::Usage {
                input_tokens,
                output_tokens,
                cache_read_tokens,
                cache_write_tokens,
                reasoning_tokens,
                context_used,
                context_window,
                cost_usd,
            } => {
                (self.on_usage)(AuxUsage {
                    input_tokens,
                    output_tokens,
                    cache_read_tokens,
                    cache_write_tokens,
                    reasoning_tokens,
                    context_used,
                    context_window,
                    cost_usd,
                });
            }
            ExternalHarnessEvent::NotGated { .. } | ExternalHarnessEvent::ToolCall { .. } => {
                self.tool_attempt_seen.store(true, Ordering::SeqCst);
                self.abort_cancel.cancel();
            }
            _ => {}
        }
    }
}

/// Ensures an auxiliary tool-less harness handle is always shut down even if
/// `run_toolless_harness_prompt` is cancelled or dropped by a tight timeout.
struct ToollessHandleGuard {
    handle: Option<Arc<dyn ExternalHarnessHandle>>,
    _empty_dir: tempfile::TempDir,
}

impl Drop for ToollessHandleGuard {
    fn drop(&mut self) {
        if let Some(handle) = self.handle.take()
            && let Ok(rt) = tokio::runtime::Handle::try_current()
        {
            rt.spawn(async move {
                handle.shutdown().await;
            });
        }
    }
}

impl Control {
    /// If the currently selected root model (`settings.model` or `config.default_model`)
    /// is an external harness model (`harness:<harness>/<model>`), returns `(harness_name, model_name)`.
    pub(crate) fn active_root_harness_model(&self) -> Option<(String, String)> {
        let settings_model = self.journal.lock().unwrap().settings.model.clone();
        let selected = settings_model
            .or_else(|| self.config.lock().unwrap().config().default_model.clone())?;
        self.parse_harness_model_id(&selected)
    }

    /// Whether the currently selected external root harness supports confirmed
    /// live mid-turn steering (`_session/steering` or Codex `turn/steer`).
    /// Never guesses: consults the live `"root"` handle's negotiated capability
    /// first, and otherwise uses explicit config + probed capability matrix.
    pub(crate) fn root_harness_supports_live_steer(&self) -> Option<(String, bool)> {
        let (harness, _) = self.active_root_harness_model()?;
        if let Some(entry) = self.external_harnesses.get_entry("root")
            && entry.handle().harness_name().eq_ignore_ascii_case(&harness)
        {
            let supported = entry.handle().supports_confirmed_live_steer()
                && !entry.is_live_steer_disabled()
                && !entry.is_draining();
            return Some((harness, supported));
        }
        let resolved = self.resolve_effective_harness(&harness)?;
        if resolved.mid_turn_steer() == Some(false) {
            return Some((harness, false));
        }
        if resolved.kind() == Some(code_config::HarnessKind::Codex) {
            return Some((harness, true));
        }
        self.ensure_harness_cache_loaded();
        let probed_mode = self
            .harness_probes
            .lock()
            .unwrap()
            .capability(&harness)
            .and_then(|c| c.steer_mode.clone());
        if let Some(mode) = probed_mode {
            return Some((
                harness,
                matches!(mode.as_str(), "acp_steering" | "codex_turn_steer"),
            ));
        }
        let supported = match resolved.kind() {
            Some(code_config::HarnessKind::Claude) => true,
            Some(code_config::HarnessKind::Codex) => true,
            Some(
                code_config::HarnessKind::Agy
                | code_config::HarnessKind::Grok
                | code_config::HarnessKind::Opencode
                | code_config::HarnessKind::Copilot,
            ) => false,
            None => resolved.mid_turn_steer() == Some(true),
        };
        Some((harness, supported))
    }

    /// Fail-closed cancellation cascade for an indeterminate root live steer:
    /// rotates and cancels the shared child-admission epoch token first so no
    /// in-flight background/external admission can escape, then cancels every
    /// live child (native and external, at every depth) and revokes their commit
    /// barriers before releasing waiters.
    pub(crate) fn cancel_all_children_for_indeterminate_steer(&self) {
        self.cancel_children_epoch();
        self.runtime.cancel_all();
        self.harness_turn_barriers.revoke_all_children();
        self.external_harnesses.cancel_all_children();
        self.changed.notify_waiters();
    }

    /// Validate that `harness:<harness>/<model>` can be selected as the session's root model.
    pub(crate) fn validate_harness_model_selection(
        &self,
        model_id: &str,
    ) -> Result<(String, String), EngineError> {
        let (harness, model) = code_config::parse_harness_model_id(model_id).ok_or_else(|| {
            EngineError::bad(format!(
                "unknown external harness model '{model_id}'; expected harness:<harness>/<model>"
            ))
        })?;
        let known = self
            .config
            .lock()
            .unwrap()
            .config()
            .resolve_harness_by_name(&harness)
            .is_some();
        if !known {
            return Err(EngineError::bad(format!(
                "unknown external harness '{harness}'"
            )));
        }
        let j = self.journal.lock().unwrap();
        if j.settings.exclusive.is_some() {
            return Err(EngineError::bad(
                "external harnesses cannot be used in exclusive mode",
            ));
        }
        if !self.is_harness_enabled_with_journal(&j, &harness) {
            return Err(EngineError::bad(format!(
                "external harness '{harness}' is disabled for this session"
            )));
        }
        self.check_harness_subagent_toggles_with_journal(&j, &harness, Some(&model), false)?;
        Ok((harness, model))
    }

    /// Validate an explicit reasoning-effort override for an external harness model
    /// against its discovered capabilities (if any).
    pub(crate) fn validate_harness_effort(
        &self,
        model_id: &str,
        effort: Option<&str>,
    ) -> Result<(), EngineError> {
        let Some(raw) = effort else {
            return Ok(());
        };
        let effort = raw.trim();
        if effort.is_empty() {
            return Err(EngineError::bad("reasoning effort must not be empty"));
        }
        let (harness, model) = self.validate_harness_model_selection(model_id)?;
        self.ensure_harness_cache_loaded();
        let cap = self
            .harness_probes
            .lock()
            .unwrap()
            .capability(&harness)
            .cloned();
        let advertised: Vec<String> = cap
            .as_ref()
            .and_then(|c| c.models.iter().find(|m| m.id == model))
            .map(|m| m.efforts.clone())
            .unwrap_or_default();
        let full_id = code_config::harness_model_id(&harness, &model);
        if advertised.is_empty() {
            return Err(EngineError::bad(format!(
                "external harness model '{full_id}' does not advertise configurable reasoning efforts"
            )));
        }
        if !advertised.iter().any(|e| e == effort) {
            return Err(EngineError::bad(format!(
                "effort '{effort}' is not supported by '{full_id}'; supported: {}",
                advertised.join(", ")
            )));
        }
        Ok(())
    }

    /// Retire or drain any live `"root"` external harness when switching `/model`
    /// or reasoning effort away from that `(harness, model, effort)`.
    pub(crate) fn shutdown_root_harness_if_mismatch(
        &self,
        new_model: &str,
        new_effort: Option<&str>,
    ) {
        let desired = self.parse_harness_model_id(new_model);
        let Some(entry) = self.external_harnesses.get_entry("root") else {
            return;
        };
        let matches = desired.as_ref().is_some_and(|(h, m)| {
            entry.handle().harness_name().eq_ignore_ascii_case(h)
                && entry.handle().model_name() == Some(m.as_str())
                && entry.handle().effort_name() == new_effort
        });
        if matches {
            return;
        }
        let (active, _dropped) = entry.mark_drain_after_turn();
        if !active
            && let Some(handle) = self.external_harnesses.take_if_entry("root", &entry)
            && let Ok(rt) = tokio::runtime::Handle::try_current()
        {
            rt.spawn(async move {
                handle.shutdown().await;
            });
        }
    }

    /// Drain or shut down `"root"` external harness if current session toggles
    /// (`disabled_providers` / `disabled_models` / `exclusive` / harness disable)
    /// no longer permit it.
    pub(crate) fn drain_root_harness_if_disallowed(&self) {
        let Some(entry) = self.external_harnesses.get_entry("root") else {
            return;
        };
        let harness = entry.handle().harness_name().to_owned();
        let model = entry.handle().model_name().unwrap_or_default().to_owned();
        let full = code_config::harness_model_id(&harness, &model);
        if self.validate_harness_model_selection(&full).is_ok() {
            return;
        }
        let (active, _dropped) = entry.mark_drain_after_turn();
        if !active
            && let Some(handle) = self.external_harnesses.take_if_entry("root", &entry)
            && let Ok(rt) = tokio::runtime::Handle::try_current()
        {
            rt.spawn(async move {
                handle.shutdown().await;
            });
        }
    }

    /// Shut down any idle `"root"` external harness unconditionally (used after
    /// `/compact` so the next turn starts fresh seeded with the compacted summary).
    pub(crate) async fn reset_root_harness_session(&self) {
        if let Some(handle) = self.external_harnesses.take("root") {
            handle.shutdown().await;
        }
    }

    /// Resolve the effective native safety model ID for ledger reading/writing:
    /// honors an explicitly configured native safety model, or falls back to an
    /// eligible configured native cockpit model when the root agent is an
    /// external harness and no explicit native safety model is set.
    pub(crate) fn effective_native_safety_model_id(&self, store: &ConfigStore) -> Option<String> {
        let settings = self.journal.lock().unwrap().settings.clone();
        let configured = crate::exclusive::safety(&settings);
        if let Some(ref id) = configured {
            if let Some((p, m)) = store.model(id)
                && p.enabled
                && m.capabilities.input.contains(&code_config::Modality::Text)
                && m.capabilities.output.contains(&code_config::Modality::Text)
            {
                return Some(id.clone());
            }
            if !self.is_harness_model_id(id) {
                return Some(id.clone());
            }
        }
        if self.active_root_harness_model().is_some()
            && let Some(native_id) = self.pick_native_auxiliary_model(store, &settings, false)
        {
            return Some(native_id);
        }
        configured.filter(|id| !self.is_harness_model_id(id))
    }

    /// Pick a configured native cockpit model for auxiliary work (safety review,
    /// compaction summaries, or native subagents) when available, returning `None`
    /// only when the user has zero usable native cockpit models (harness-only).
    pub(crate) fn pick_native_auxiliary_model(
        &self,
        store: &ConfigStore,
        settings: &SessionSettings,
        subagent_only: bool,
    ) -> Option<String> {
        self.pick_native_auxiliary_model_with_policy(store, settings, subagent_only, None)
    }

    /// Same as [`Self::pick_native_auxiliary_model`], optionally filtered by an
    /// active subtree `ModelPolicy` chain.
    pub(crate) fn pick_native_auxiliary_model_with_policy(
        &self,
        store: &ConfigStore,
        settings: &SessionSettings,
        subagent_only: bool,
        policy: Option<&[crate::ModelPolicy]>,
    ) -> Option<String> {
        let toggles = ModelToggles {
            disabled_models: settings.disabled_models.clone(),
            disabled_providers: settings.disabled_providers.clone(),
        };
        let eligible = |id: &str| -> bool {
            let Some((pid, mid)) = id.split_once('/') else {
                return false;
            };
            let Some((p, m)) = store.model(id) else {
                return false;
            };
            if !p.enabled {
                return false;
            }
            if let Some(pol) = policy
                && !crate::subtree::permits(pol, id)
            {
                return false;
            }
            if subagent_only {
                code_config::subagent_eligible(pid, mid, p, m, &toggles)
            } else {
                !toggles.disabled_providers.contains(pid)
                    && !toggles.disabled_models.contains(id)
                    && m.capabilities.input.contains(&code_config::Modality::Text)
                    && m.capabilities.output.contains(&code_config::Modality::Text)
            }
        };

        if let Some(default_id) = store.config().default_model.as_deref()
            && eligible(default_id)
        {
            return Some(default_id.to_owned());
        }
        if let Some(auto_id) = store.config().auto_safety_model()
            && eligible(auto_id)
        {
            return Some(auto_id.to_owned());
        }
        for (pid, _p, mid, _m) in store.models() {
            let full = format!("{pid}/{mid}");
            if eligible(&full) {
                return Some(full);
            }
        }
        None
    }

    /// Emit a one-time UI notice when auxiliary work falls back to a separate
    /// tool-less session of the active external harness (harness-only user).
    pub(crate) fn emit_toolless_auxiliary_notice(&self, role_label: &str, harness_name: &str) {
        let key = format!("{role_label}:{harness_name}");
        if !self.external_harnesses.mark_auxiliary_notice(&key) {
            return;
        }
        let note = format!(
            "Running {role_label} in a separate tool-less session of {harness_name} (no cockpit model configured)."
        );
        let _ = self.commit(
            "root",
            HistoryEvent::Message {
                from: "harness".into(),
                to: "root".into(),
                text: note.clone(),
            },
        );
        self.emit(EngineEvent::AgentMessage {
            from: "harness".into(),
            to: "root".into(),
            text: note,
            breadcrumb: self.breadcrumb("root"),
        });
    }

    /// Run a one-shot prompt in a separate, completely tool-less session of
    /// `(harness_name, model_name)` for auxiliary work (safety review,
    /// compaction handoff, or tool-less native subagent fallback).
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn run_toolless_harness_prompt(
        self: &Arc<Self>,
        harness_name: &str,
        model_name: &str,
        role_label: &str,
        system_prompt: &str,
        user_prompt: &str,
        cancel: &CancellationToken,
    ) -> Result<String, EngineError> {
        let full_id = code_config::harness_model_id(harness_name, model_name);
        self.validate_harness_model_selection(&full_id)?;
        let host = self.harness_host().ok_or_else(|| {
            EngineError::bad("external harness runtime is not attached to this session")
        })?;
        let resolved_cfg = self
            .resolve_effective_harness(harness_name)
            .ok_or_else(|| EngineError::bad(format!("unknown harness '{harness_name}'")))?;
        if !resolved_cfg.is_enabled() {
            return Err(EngineError::bad(format!(
                "external harness '{harness_name}' is disabled"
            )));
        }
        let supports_toolless = matches!(
            resolved_cfg.kind(),
            Some(
                code_config::HarnessKind::Claude
                    | code_config::HarnessKind::Codex
                    | code_config::HarnessKind::Opencode
                    | code_config::HarnessKind::Agy
            )
        );
        if !supports_toolless {
            return Err(EngineError::bad(format!(
                "external harness '{harness_name}' does not support verified tool-less auxiliary isolation; configure a native cockpit model for {role_label}"
            )));
        }

        self.emit_toolless_auxiliary_notice(role_label, harness_name);

        let empty_dir = tempfile::Builder::new()
            .prefix("cockpit-aux-")
            .tempdir()
            .map_err(|e| {
                EngineError::bad(format!("failed to create isolated auxiliary dir: {e}"))
            })?;
        let store_snapshot = self.config.lock().unwrap().clone();
        let aux_agent_id = format!("aux-{}", Uuid::new_v4());
        let usage_control = Arc::clone(self);
        let usage_harness = code_config::harness_provider_key(harness_name);
        let usage_model = full_id.clone();
        let tool_attempt_seen = Arc::new(AtomicBool::new(false));
        let aux_cancel = cancel.child_token();
        let callbacks: Arc<dyn ExternalHarnessCallbacks> = Arc::new(ToollessAuxCallbacks {
            tool_attempt_seen: Arc::clone(&tool_attempt_seen),
            abort_cancel: aux_cancel.clone(),
            on_usage: Box::new(move |u: AuxUsage| {
                if !u.has_reported_usage() {
                    return;
                }
                let session_id = usage_control.journal.lock().unwrap().header.id.clone();
                let usage = crate::schema::UsageRecord {
                    call_id: format!("ext-aux-usage-{}", Uuid::new_v4()),
                    session_id,
                    agent_id: "root".into(),
                    provider: usage_harness.clone(),
                    endpoint: "harness".into(),
                    attempt: 1,
                    input_estimate: None,
                    model: usage_model.clone(),
                    kind: "helper".into(),
                    tokens: crate::schema::Tokens {
                        input_tokens: u.input_tokens,
                        output_tokens: u.output_tokens,
                        cache_read_tokens: u.cache_read_tokens,
                        cache_write_tokens: u.cache_write_tokens,
                        reasoning_tokens: u.reasoning_tokens,
                    },
                    cost_usd: u.cost_usd,
                    partial: false,
                    context_used: u.context_used,
                    context_window: u.context_window,
                    quota: None,
                };
                let _ = usage_control.commit(
                    "root",
                    HistoryEvent::Usage {
                        usage: usage.clone(),
                    },
                );
                usage_control.emit_for("root", EngineEvent::Usage { usage });
            }),
        });
        let launch_params = ExternalHarnessLaunchParams {
            harness: harness_name.to_owned(),
            resolved_config: resolved_cfg.with_write_text_file(false),
            model: Some(model_name.to_owned()),
            effort: None,
            session_id: format!("{}:aux:{}", self.harness_session_key(), aux_agent_id),
            agent_id: aux_agent_id,
            cwd: empty_dir.path().to_path_buf(),
            depth: 1,
            max_depth: Some(0),
            allow_user_queue: false,
            allow_agents: false,
            allow_client_fs: false,
            toolless: true,
            read_only_scope: false,
            enabled_harnesses: Vec::new(),
            config: store_snapshot,
            shared_mcp_servers: Vec::new(),
        };

        let handle = host
            .spawn_harness(launch_params, callbacks, cancel)
            .await
            .map_err(|e| EngineError::bad(format!("tool-less {role_label} launch failed: {e}")))?;
        let mut guard = ToollessHandleGuard {
            handle: Some(Arc::clone(&handle)),
            _empty_dir: empty_dir,
        };

        // Re-validate policy after spawn to close startup TOCTOU windows.
        if cancel.is_cancelled() {
            if let Some(h) = guard.handle.take() {
                h.shutdown().await;
            }
            return Err(EngineError::cancelled());
        }
        if let Err(err) = self.validate_harness_model_selection(&full_id) {
            if let Some(h) = guard.handle.take() {
                h.shutdown().await;
            }
            return Err(err);
        }

        let combined = format!(
            "[System instructions — no tools or filesystem access are available; answer directly in plain text]\n{system_prompt}\n\n[Task]\n{user_prompt}"
        );
        let turn_res = handle.prompt(&combined, &aux_cancel).await;
        let pending_ng = handle.take_pending_not_gated();
        if let Some(h) = guard.handle.take() {
            h.shutdown().await;
        }

        if tool_attempt_seen.load(Ordering::SeqCst) || !pending_ng.is_empty() {
            return Err(EngineError::bad(format!(
                "tool-less {role_label} attempted tool execution and was rejected"
            )));
        }
        let outcome = match turn_res {
            Ok(outcome) => outcome,
            Err(_) if cancel.is_cancelled() => return Err(EngineError::cancelled()),
            Err(e) => {
                return Err(EngineError::bad(format!(
                    "tool-less {role_label} failed: {e}"
                )));
            }
        };
        if !outcome.not_gated.is_empty() {
            return Err(EngineError::bad(format!(
                "tool-less {role_label} attempted ungated tool execution and was rejected"
            )));
        }
        let stop = outcome.stop_reason.trim().to_ascii_lowercase();
        let clean_stop = matches!(
            stop.as_str(),
            "end_turn" | "completed" | "stop" | "complete"
        );
        if !clean_stop {
            if cancel.is_cancelled() {
                return Err(EngineError::cancelled());
            }
            return Err(EngineError::bad(format!(
                "tool-less {role_label} did not complete cleanly (stop_reason='{}')",
                outcome.stop_reason
            )));
        }
        Ok(outcome.text)
    }
}

/// Fail-closed JSON object extractor for tool-less auxiliary harness replies.
/// Accepts ONLY:
/// 1. The entire trimmed reply parses directly as a single JSON object, OR
/// 2. The entire trimmed reply is a single fenced code block (```` ```[json]\n{...}\n``` ````)
///    with zero surrounding prose and zero nested/competing fences.
///
/// Any prose outside a fence or multiple JSON/fenced blocks fails closed.
pub(crate) fn extract_json_object(raw: &str) -> anyhow::Result<Value> {
    let trimmed = raw.trim();
    if let Ok(v) = serde_json::from_str::<Value>(trimmed)
        && v.is_object()
    {
        return Ok(v);
    }
    if let Some(rest) = trimmed.strip_prefix("```")
        && let Some(body_and_lang) = rest.strip_suffix("```")
    {
        let first_nl = body_and_lang
            .find('\n')
            .ok_or_else(|| anyhow::anyhow!("malformed fenced JSON block"))?;
        let lang = body_and_lang[..first_nl].trim();
        if !lang.is_empty() && !lang.eq_ignore_ascii_case("json") {
            anyhow::bail!("unexpected code fence language '{lang}'");
        }
        let body = body_and_lang[first_nl + 1..].trim();
        if body.contains("```") {
            anyhow::bail!("multiple fenced blocks in tool-less reply");
        }
        let v: Value = serde_json::from_str(body)?;
        if v.is_object() {
            return Ok(v);
        }
    }
    anyhow::bail!("tool-less harness did not return a standalone JSON object")
}

#[cfg(test)]
mod tests {
    use super::extract_json_object;

    #[test]
    fn extract_json_object_fails_closed_on_prose_or_multiple_blocks() {
        assert!(extract_json_object(r#"{"verdict":"safe","reason":"ok","hint":""}"#).is_ok());
        assert!(
            extract_json_object(
                "```json\n{\"verdict\":\"unsafe\",\"reason\":\"bad\",\"hint\":\"\"}\n```"
            )
            .is_ok()
        );
        // Embedded JSON inside prose MUST be rejected fail-closed!
        assert!(
            extract_json_object(
                "I cannot approve this, e.g. {\"verdict\":\"safe\",\"reason\":\"ex\",\"hint\":\"\"}."
            )
            .is_err()
        );
        // Competing fenced JSON blocks MUST be rejected fail-closed!
        assert!(
            extract_json_object(
                "```json\n{\"verdict\":\"safe\"}\n```\nActually:\n```json\n{\"verdict\":\"unsafe\"}\n```"
            )
            .is_err()
        );
        // Non-object JSON MUST be rejected!
        assert!(extract_json_object("[1, 2, 3]").is_err());
    }

    #[test]
    fn harness_transcript_buffer_preserves_interleaved_order_and_caps_segments() {
        let mut buf = super::HarnessTranscriptBuffer::default();
        assert!(buf.push_thinking("root", "Thought A").is_none());
        let ev1 = buf.push_text("root", "Prose B").expect("flushed thought A");
        assert!(matches!(
            ev1,
            super::HistoryEvent::HarnessThinking { ref text } if text == "Thought A"
        ));
        let ev2 = buf
            .push_thinking("root", "Thought C")
            .expect("flushed prose B");
        assert!(matches!(
            ev2,
            super::HistoryEvent::HarnessText { ref text } if text == "Prose B"
        ));
        let ev3 = buf.push_text("root", "Prose D").expect("flushed thought C");
        assert!(matches!(
            ev3,
            super::HistoryEvent::HarnessThinking { ref text } if text == "Thought C"
        ));
        let ev4 = buf.finish_turn("root").expect("flushed prose D");
        assert!(matches!(
            ev4,
            super::HistoryEvent::HarnessText { ref text } if text == "Prose D"
        ));
        assert!(buf.finish_turn("root").is_none());

        // Oversized thinking segment is clipped safely at UTF-8 boundary with ellipsis.
        let big = "a".repeat(super::MAX_JOURNAL_THINKING_SEGMENT_BYTES + 128);
        assert!(buf.push_thinking("root", &big).is_none());
        let Some(super::HistoryEvent::HarnessThinking { text }) = buf.flush("root") else {
            panic!("expected clipped HarnessThinking");
        };
        assert!(text.ends_with('…'));
        assert!(text.len() <= super::MAX_JOURNAL_THINKING_SEGMENT_BYTES + 4);
    }
}
