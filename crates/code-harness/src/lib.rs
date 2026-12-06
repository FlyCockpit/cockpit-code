//! External coding-agent harness drivers, adapter download manager, permission
//! bridge, client fs handler, and loopback Streamable HTTP MCP relay.
//!
//! Supported harnesses out of the box:
//! - `agy` (`agy acp`, native ACP v1; `writeTextFile` disabled)
//! - `claude` (`claude-agent-acp`, pinned SHA-256 standalone binary or `npx`)
//! - `codex` (`codex app-server --stdio`, native JSON-RPC with `approvalPolicy: "untrusted"`)
//! - `grok` (`grok agent --no-leader stdio`, native ACP v1)
//! - `opencode` (`opencode acp` with `OPENCODE_CONFIG_CONTENT={"permission":"ask"}`)

pub mod acp_client;
pub mod adapter;
mod archive;
pub mod cli_client;
pub mod client_fs;
pub mod codex_client;
pub mod host;
pub mod permission;
pub mod process;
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
        HarnessTransport, LaunchPlan, advertise_fs_write, build_claude_launch_plan,
        build_native_launch_plan, default_binary_name, find_executable, transport_for,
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

    pub fn kind(&self) -> HarnessKind {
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
    adapters: AdapterManager,
}

impl HarnessLauncher {
    pub fn new(data_dir: PathBuf) -> Result<Self> {
        Ok(Self {
            adapters: AdapterManager::new(data_dir)?,
        })
    }

    /// Resolve a [`LaunchPlan`] from an already-resolved [`ResolvedHarnessConfig`].
    pub async fn resolve_launch_plan_for(
        &self,
        resolved_cfg: &ResolvedHarnessConfig,
        confirm: &dyn AdapterConfirm,
    ) -> Result<LaunchPlan> {
        let kind = resolved_cfg.kind();
        if !resolved_cfg.is_enabled() {
            return Err(HarnessError::Disabled(kind));
        }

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
            return Ok(build_claude_launch_plan(
                adapter.program().to_path_buf(),
                adapter.args().to_vec(),
                claude_bin.as_deref(),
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
        let relay_info = relay_lease
            .as_ref()
            .map(RelayTokenLease::info)
            .or_else(|| request.relay());
        let revoker = relay_lease.as_ref().map(RelayTokenLease::revoker);
        let timeout = Duration::from_secs(request.startup_timeout_secs());

        let (inner, capabilities) = match plan.transport() {
            HarnessTransport::Acp => {
                let client_fs = Arc::new(
                    ClientFsHandler::new(
                        request.cwd().clone(),
                        advertise_fs_write(plan.kind()),
                        fs_gate,
                    )
                    .with_secret(relay_info.map(|r| r.token().clone())),
                );
                // `agy` does not consume ACP `mcpServers`; provide the loopback
                // relay env vars so it can reach shared MCP tools via `cockpit-code mcp`.
                let extra_env: Vec<(String, String)> = if plan.kind() == HarnessKind::Agy {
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
                    plan,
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
                    plan,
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
        let plan = self.resolve_launch_plan_for(resolved_cfg, confirm).await?;
        debug_assert_eq!(plan.transport(), transport_for(request.kind()));
        let effective_req = if request.startup_timeout_override().is_some() {
            request.clone()
        } else {
            request
                .clone()
                .with_startup_timeout_secs(resolved_cfg.startup_timeout_secs())
        };
        Self::launch_with_plan(&plan, &effective_req, relay_lease, gate, fs_gate, events_tx).await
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
        let resolved_cfg = config.resolve(request.kind());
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
