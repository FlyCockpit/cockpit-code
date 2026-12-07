//! External coding-agent harness drivers, adapter download manager, permission
//! bridge, client fs handler, and loopback Streamable HTTP MCP relay.
//!
//! Supported harnesses out of the box:
//! - `agy` (`agy acp`, native ACP v1; `writeTextFile` disabled)
//! - `claude` (`claude-agent-acp`, pinned SHA-256 standalone binary or `npx`)
//! - `codex` (`codex app-server --stdio`, native JSON-RPC with `approvalPolicy: "untrusted"`)
//! - `copilot` (`copilot --acp`, native binary or pinned `@github/copilot@1.0.121` via `npx`)
//! - `grok` (`grok agent --no-leader stdio`, native ACP v1)
//! - `opencode` (`opencode acp` with `OPENCODE_CONFIG_CONTENT={"permission":"ask"}`)
//! - Custom ACP harnesses configured under `harnesses.<name>` or installed from the ACP registry

pub mod acp_client;
pub mod adapter;
mod archive;
pub mod cli_client;
pub mod client_fs;
pub mod codex_client;
pub mod host;
pub mod permission;
pub mod probe;
pub mod process;
pub mod registry;
pub mod relay;
pub mod spec;
pub mod types;

pub use host::HarnessHost;

use crate::{
    acp_client::AcpSession,
    adapter::{AdapterConfirm, AdapterManager, claude_adapter_for_host},
    client_fs::{ClientFsHandler, FsGate},
    codex_client::CodexSession,
    permission::{HarnessGate, PermissionBridge},
    relay::RelayTokenLease,
    spec::{
        COPILOT_NPX_PACKAGE, HarnessTransport, LaunchPlan, apply_configured_env,
        build_claude_launch_plan, build_copilot_npx_launch_plan, build_custom_acp_launch_plan,
        build_native_launch_plan, default_binary_name, find_executable,
    },
    types::{
        HarnessCapabilities, HarnessError, HarnessEvent, HarnessLaunchRequest, Result,
        SteerOutcome, TurnOutcome,
    },
};
use code_config::{HarnessKind, HarnessesConfig, ResolvedHarnessConfig};
use std::{path::PathBuf, sync::Arc, time::Duration};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

/// Unified live external harness session (ACP or native Codex `app-server`),
/// holding its optional RAII relay token lease so the token expires immediately
/// when the session ends or is dropped.
pub struct HarnessSession {
    inner: SessionDriver,
    capabilities: HarnessCapabilities,
    _relay_lease: Option<RelayTokenLease>,
}

enum SessionDriver {
    Acp(AcpSession),
    Codex(CodexSession),
}

impl HarnessSession {
    pub fn capabilities(&self) -> &HarnessCapabilities {
        &self.capabilities
    }

    pub fn harness_name(&self) -> &str {
        self.capabilities().harness_name()
    }

    pub fn kind(&self) -> Option<HarnessKind> {
        self.capabilities().kind()
    }

    pub async fn prompt(&self, text: &str, cancel: &CancellationToken) -> Result<TurnOutcome> {
        match &self.inner {
            SessionDriver::Acp(s) => s.prompt(text, cancel).await,
            SessionDriver::Codex(s) => s.prompt(text, cancel).await,
        }
    }

    pub async fn steer(&self, text: &str) -> Result<SteerOutcome> {
        match &self.inner {
            SessionDriver::Acp(s) => s.steer(text).await,
            SessionDriver::Codex(s) => s.steer(text).await,
        }
    }

    pub fn supports_confirmed_live_steer(&self) -> bool {
        match &self.inner {
            SessionDriver::Acp(s) => s.supports_confirmed_live_steer(),
            SessionDriver::Codex(s) => s.supports_confirmed_live_steer(),
        }
    }

    pub fn supports_concurrent_prompt_steer(&self) -> bool {
        match &self.inner {
            SessionDriver::Acp(s) => s.supports_concurrent_prompt_steer(),
            SessionDriver::Codex(_) => false,
        }
    }

    pub fn live_steer_readiness(&self) -> code_engine::harness_api::LiveSteerReadiness {
        match &self.inner {
            SessionDriver::Acp(s) => s.live_steer_readiness(),
            SessionDriver::Codex(s) => s.live_steer_readiness(),
        }
    }

    pub async fn wait_live_steer_ready(&self) {
        match &self.inner {
            SessionDriver::Acp(s) => s.wait_live_steer_ready().await,
            SessionDriver::Codex(s) => s.wait_live_steer_ready().await,
        }
    }

    pub async fn steer_live(
        &self,
        text: &str,
        steer_id: &str,
    ) -> code_engine::harness_api::LiveSteerOutcome {
        match &self.inner {
            SessionDriver::Acp(s) => s.steer_live(text, steer_id).await,
            SessionDriver::Codex(s) => s.steer_live(text, steer_id).await,
        }
    }

    pub fn clear_queued_steers(&self) {
        match &self.inner {
            SessionDriver::Acp(s) => s.clear_queued_steers(),
            SessionDriver::Codex(s) => s.clear_queued_steers(),
        }
    }

    pub async fn cancel_turn(&self) {
        match &self.inner {
            SessionDriver::Acp(s) => s.cancel_turn(),
            SessionDriver::Codex(s) => s.cancel_turn().await,
        }
    }

    pub async fn interrupt_and_send(
        &self,
        text: &str,
        cancel: &CancellationToken,
    ) -> Result<TurnOutcome> {
        match &self.inner {
            SessionDriver::Acp(s) => s.interrupt_and_send(text, cancel).await,
            SessionDriver::Codex(s) => s.interrupt_and_send(text, cancel).await,
        }
    }

    pub fn take_pending_not_gated(&self) -> Vec<crate::types::NotGatedAction> {
        match &self.inner {
            SessionDriver::Acp(s) => s.take_pending_not_gated(),
            SessionDriver::Codex(s) => s.take_pending_not_gated(),
        }
    }

    pub async fn terminate(&self) {
        match &self.inner {
            SessionDriver::Acp(s) => s.terminate().await,
            SessionDriver::Codex(s) => s.terminate().await,
        }
    }

    pub async fn shutdown(mut self) {
        if let Some(lease) = self._relay_lease.as_mut() {
            lease.revoke_now();
        }
        match self.inner {
            SessionDriver::Acp(s) => s.shutdown().await,
            SessionDriver::Codex(s) => s.shutdown().await,
        }
    }
}

/// Top-level unwired entry point that validates harness enablement, resolves
/// binaries/adapters, connects ACP or Codex app-server, and binds the relay lease.
pub struct HarnessLauncher {
    data_dir: PathBuf,
    adapters: AdapterManager,
}

impl HarnessLauncher {
    pub fn new(data_dir: PathBuf) -> Result<Self> {
        Ok(Self {
            adapters: AdapterManager::new(data_dir.clone())?,
            data_dir,
        })
    }

    /// Resolve a [`LaunchPlan`] from an already-resolved [`ResolvedHarnessConfig`].
    pub async fn resolve_launch_plan_for(
        &self,
        resolved_cfg: &ResolvedHarnessConfig,
        confirm: &dyn AdapterConfirm,
    ) -> Result<LaunchPlan> {
        if !resolved_cfg.is_enabled() {
            return Err(HarnessError::Disabled(resolved_cfg.name().to_owned()));
        }

        let Some(kind) = resolved_cfg.kind() else {
            verify_managed_custom_artifact(&self.data_dir, resolved_cfg)?;
            return build_custom_acp_launch_plan(resolved_cfg);
        };

        if kind == HarnessKind::Claude {
            let claude_bin = find_executable(resolved_cfg.path(), default_binary_name(kind));
            if let Some(explicit) = resolved_cfg.path()
                && claude_bin.is_none()
            {
                return Err(HarnessError::BinaryNotFound(format!(
                    "configured harnesses.claude.path '{}' does not exist or is not executable",
                    explicit.display()
                )));
            }
            let artifact = claude_adapter_for_host();
            let adapter = self
                .adapters
                .resolve(resolved_cfg, artifact.as_ref(), confirm, None)
                .await?;
            return Ok(apply_configured_env(
                build_claude_launch_plan(
                    adapter.program().to_path_buf(),
                    adapter.args().to_vec(),
                    claude_bin.as_deref(),
                )
                .with_write_text_file(resolved_cfg.write_text_file())
                .with_mid_turn_steer_override(resolved_cfg.mid_turn_steer())
                .with_ask_permission_option(
                    resolved_cfg.ask_permission_option().map(ToOwned::to_owned),
                ),
                resolved_cfg.env(),
            ));
        }

        if kind == HarnessKind::Copilot {
            if let Some(bin) = find_executable(resolved_cfg.path(), default_binary_name(kind)) {
                return Ok(build_native_launch_plan(resolved_cfg, bin));
            }
            if let Some(explicit) = resolved_cfg.path() {
                return Err(HarnessError::BinaryNotFound(format!(
                    "configured harnesses.copilot.path '{}' does not exist or is not executable",
                    explicit.display()
                )));
            }
            if let Some(adapter_path) = resolved_cfg.adapter_path() {
                let bin = find_executable(Some(adapter_path), default_binary_name(kind))
                    .ok_or_else(|| {
                        HarnessError::BinaryNotFound(format!(
                            "configured harnesses.copilot.adapterPath '{}' does not exist or is not executable",
                            adapter_path.display()
                        ))
                    })?;
                return Ok(build_native_launch_plan(resolved_cfg, bin));
            }
            if resolved_cfg.npx_fallback()
                && let Some(npx) = find_executable(None, "npx")
            {
                let prompt_pkg = format!(
                    "{COPILOT_NPX_PACKAGE} (sha256: {})",
                    crate::spec::COPILOT_TARBALL_SHA256
                );
                if confirm.confirm_npx_fallback(&prompt_pkg).await? {
                    let verified_tgz =
                        crate::registry::verify_and_cache_pinned_copilot_tarball(&self.data_dir)
                            .await?;
                    return Ok(apply_configured_env(
                        build_copilot_npx_launch_plan(npx, &verified_tgz)
                            .with_write_text_file(resolved_cfg.write_text_file())
                            .with_mid_turn_steer_override(resolved_cfg.mid_turn_steer())
                            .with_ask_permission_option(
                                resolved_cfg.ask_permission_option().map(ToOwned::to_owned),
                            ),
                        resolved_cfg.env(),
                    ));
                }
                return Err(HarnessError::AdapterUnavailable(
                    "GitHub Copilot CLI (`copilot`) not installed and npx fallback was declined"
                        .into(),
                ));
            }
            return Err(HarnessError::BinaryNotFound(
                "'copilot' not found on PATH (install GitHub Copilot CLI or enable npxFallback)"
                    .into(),
            ));
        }

        let bin =
            find_executable(resolved_cfg.path(), default_binary_name(kind)).ok_or_else(|| {
                HarnessError::BinaryNotFound(format!(
                    "'{}' not found on PATH (or configured harnesses.{}.path)",
                    default_binary_name(kind),
                    kind
                ))
            })?;
        Ok(build_native_launch_plan(resolved_cfg, bin))
    }

    /// Resolve a [`LaunchPlan`] by harness name (built-in or custom ACP).
    pub async fn resolve_launch_plan_by_name(
        &self,
        name: &str,
        config: &HarnessesConfig,
        confirm: &dyn AdapterConfirm,
    ) -> Result<LaunchPlan> {
        let resolved_cfg = config.resolve_name(name).ok_or_else(|| {
            HarnessError::BinaryNotFound(format!("unknown harness '{name}' in configuration"))
        })?;
        self.resolve_launch_plan_for(&resolved_cfg, confirm).await
    }

    /// Resolve a [`LaunchPlan`] for `kind` under `config`, failing closed if the
    /// harness is disabled or its binary/adapter is unavailable.
    pub async fn resolve_launch_plan(
        &self,
        kind: HarnessKind,
        config: &HarnessesConfig,
        confirm: &dyn AdapterConfirm,
    ) -> Result<LaunchPlan> {
        let resolved_cfg = config.resolve(kind);
        self.resolve_launch_plan_for(&resolved_cfg, confirm).await
    }

    /// Launch a harness child session using a pre-resolved [`LaunchPlan`]
    /// (also used directly by deterministic fake-agent tests).
    #[allow(clippy::too_many_arguments)]
    pub async fn launch_with_plan(
        plan: &LaunchPlan,
        request: &HarnessLaunchRequest,
        relay_lease: Option<RelayTokenLease>,
        gate: Arc<dyn HarnessGate>,
        fs_gate: Arc<dyn FsGate>,
        events_tx: mpsc::Sender<HarnessEvent>,
    ) -> Result<HarnessSession> {
        let bridge = Arc::new(PermissionBridge::new(gate));
        Self::launch_with_plan_and_bridge(plan, request, relay_lease, bridge, fs_gate, events_tx)
            .await
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn launch_with_plan_and_bridge(
        plan: &LaunchPlan,
        request: &HarnessLaunchRequest,
        relay_lease: Option<RelayTokenLease>,
        bridge: Arc<PermissionBridge>,
        fs_gate: Arc<dyn FsGate>,
        events_tx: mpsc::Sender<HarnessEvent>,
    ) -> Result<HarnessSession> {
        let mut effective_plan = plan.clone();
        if let Some(m) = request.model() {
            effective_plan = effective_plan.with_model(Some(m.to_owned()));
        }
        if let Some(e) = request.effort() {
            effective_plan = effective_plan.with_effort(Some(e.to_owned()));
        }
        if request.is_toolless() {
            if !crate::spec::supports_toolless_isolation(effective_plan.kind()) {
                return Err(HarnessError::PermissionDenied(format!(
                    "harness '{}' does not support verified tool-less auxiliary isolation; configure a native cockpit auxiliary model",
                    effective_plan.name()
                )));
            }
            effective_plan = effective_plan
                .with_toolless(true)
                .with_read_text_file(false)
                .with_write_text_file(false);
            if effective_plan.kind() == Some(HarnessKind::Opencode) {
                effective_plan = effective_plan.with_env(
                    "OPENCODE_CONFIG_CONTENT",
                    crate::spec::OPENCODE_DENY_ALL_CONFIG,
                );
            } else if effective_plan.kind() == Some(HarnessKind::Agy) {
                effective_plan = effective_plan.with_extra_args([
                    "--sandbox".into(),
                    "--include-default-customizations=false".into(),
                ]);
            }
        } else if request.is_read_only_scope() {
            if !crate::spec::supports_read_only_launch_isolation(effective_plan.kind()) {
                return Err(HarnessError::PermissionDenied(format!(
                    "harness '{}' does not support verified launch-time read-only isolation for scope: [] children",
                    effective_plan.name()
                )));
            }
            effective_plan = effective_plan
                .with_read_only_scope(true)
                .with_write_text_file(false);
            if effective_plan.kind() == Some(HarnessKind::Copilot) {
                effective_plan = effective_plan.with_extra_args(
                    crate::spec::COPILOT_READ_ONLY_ARGS
                        .iter()
                        .map(|s| (*s).to_owned()),
                );
            } else if effective_plan.kind() == Some(HarnessKind::Opencode) {
                effective_plan = effective_plan.with_env(
                    "OPENCODE_CONFIG_CONTENT",
                    crate::spec::OPENCODE_READ_ONLY_CONFIG,
                );
            }
        }
        let relay_info = relay_lease
            .as_ref()
            .map(RelayTokenLease::info)
            .or_else(|| request.relay());
        let revoker = relay_lease.as_ref().map(RelayTokenLease::revoker);
        let timeout = Duration::from_secs(request.startup_timeout_secs());

        let (inner, capabilities) = match effective_plan.transport() {
            HarnessTransport::Acp => {
                let client_fs = Arc::new(
                    ClientFsHandler::new(
                        request.cwd().clone(),
                        effective_plan.write_text_file(),
                        fs_gate,
                    )
                    .with_read_text_file(effective_plan.read_text_file())
                    .with_toolless(effective_plan.is_toolless())
                    .with_secret(relay_info.map(|r| r.token().clone())),
                );
                // `agy` does not consume ACP `mcpServers`; provide the loopback
                // relay env vars so it can reach shared MCP tools via `cockpit-code mcp`.
                let extra_env: Vec<(String, String)> =
                    if effective_plan.kind() == Some(HarnessKind::Agy) {
                        relay_info
                            .map(cli_client::non_acp_env_pairs)
                            .map(|pairs| pairs.into_iter().collect())
                            .unwrap_or_default()
                    } else {
                        Vec::new()
                    };
                let extra_env_refs: Vec<(&str, &str)> = extra_env
                    .iter()
                    .map(|(k, v)| (k.as_str(), v.as_str()))
                    .collect();
                let (acp, caps) = AcpSession::connect(
                    &effective_plan,
                    request.cwd(),
                    relay_info,
                    revoker,
                    &extra_env_refs,
                    timeout,
                    bridge,
                    client_fs,
                    events_tx,
                )
                .await?;
                (SessionDriver::Acp(acp), caps)
            }
            HarnessTransport::CodexAppServer => {
                let (codex, caps) = CodexSession::connect(
                    &effective_plan,
                    request.cwd(),
                    relay_info,
                    revoker,
                    &[],
                    timeout,
                    bridge,
                    events_tx,
                )
                .await?;
                (SessionDriver::Codex(codex), caps)
            }
        };

        Ok(HarnessSession {
            inner,
            capabilities,
            _relay_lease: relay_lease,
        })
    }

    /// Launch a harness child session using a [`ResolvedHarnessConfig`].
    #[allow(clippy::too_many_arguments)]
    pub async fn launch_resolved(
        &self,
        resolved_cfg: &ResolvedHarnessConfig,
        request: &HarnessLaunchRequest,
        relay_lease: Option<RelayTokenLease>,
        confirm: &dyn AdapterConfirm,
        gate: Arc<dyn HarnessGate>,
        fs_gate: Arc<dyn FsGate>,
        events_tx: mpsc::Sender<HarnessEvent>,
    ) -> Result<HarnessSession> {
        let bridge = Arc::new(PermissionBridge::new(gate));
        self.launch_resolved_with_bridge(
            resolved_cfg,
            request,
            relay_lease,
            confirm,
            bridge,
            fs_gate,
            events_tx,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn launch_resolved_with_bridge(
        &self,
        resolved_cfg: &ResolvedHarnessConfig,
        request: &HarnessLaunchRequest,
        relay_lease: Option<RelayTokenLease>,
        confirm: &dyn AdapterConfirm,
        bridge: Arc<PermissionBridge>,
        fs_gate: Arc<dyn FsGate>,
        events_tx: mpsc::Sender<HarnessEvent>,
    ) -> Result<HarnessSession> {
        let plan = self.resolve_launch_plan_for(resolved_cfg, confirm).await?;
        let effective_req = if request.startup_timeout_override().is_some() {
            request.clone()
        } else {
            request
                .clone()
                .with_startup_timeout_secs(resolved_cfg.startup_timeout_secs())
        };
        Self::launch_with_plan_and_bridge(
            &plan,
            &effective_req,
            relay_lease,
            bridge,
            fs_gate,
            events_tx,
        )
        .await
    }

    /// Full production launch path: enforces `HarnessesConfig`, propagates the
    /// configured startup timeout unless explicitly overridden on `request`,
    /// resolves adapter, and connects using the harness's configured transport.
    #[allow(clippy::too_many_arguments)]
    pub async fn launch(
        &self,
        config: &HarnessesConfig,
        request: &HarnessLaunchRequest,
        relay_lease: Option<RelayTokenLease>,
        confirm: &dyn AdapterConfirm,
        gate: Arc<dyn HarnessGate>,
        fs_gate: Arc<dyn FsGate>,
        events_tx: mpsc::Sender<HarnessEvent>,
    ) -> Result<HarnessSession> {
        let resolved_cfg = config.resolve_name(request.harness_name()).ok_or_else(|| {
            HarnessError::BinaryNotFound(format!(
                "unknown harness '{}' in configuration",
                request.harness_name()
            ))
        })?;
        self.launch_resolved(
            &resolved_cfg,
            request,
            relay_lease,
            confirm,
            gate,
            fs_gate,
            events_tx,
        )
        .await
    }
}

/// For registry-installed `npx`/`uvx` custom harnesses whose verified artifact
/// lives under `<data_dir>/harnesses/`, re-verify the on-disk SHA-256 against
/// `registry.sha256` before spawning.
pub(crate) fn verify_managed_custom_artifact(
    data_dir: &std::path::Path,
    resolved_cfg: &ResolvedHarnessConfig,
) -> Result<()> {
    let Some(reg) = resolved_cfg.registry() else {
        return Ok(());
    };
    let Some(expected_sha) = reg.sha256.as_deref() else {
        return Ok(());
    };
    let harnesses_root = data_dir.join("harnesses");
    let args = resolved_cfg.args();
    let artifact_arg = match reg.distribution.as_str() {
        "npx" => args
            .windows(2)
            .find(|w| w[0] == "--package")
            .map(|w| w[1].as_str()),
        "uvx" => args
            .windows(2)
            .find(|w| w[0] == "--from")
            .map(|w| w[1].as_str()),
        _ => None,
    };
    if let Some(raw_path) = artifact_arg {
        let path = std::path::Path::new(raw_path);
        if path.starts_with(&harnesses_root) {
            crate::registry::verify_file_sha256(path, expected_sha)?;
        }
    }
    Ok(())
}
