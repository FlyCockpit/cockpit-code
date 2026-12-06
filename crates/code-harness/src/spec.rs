//! Per-harness transport selection, launch specs, strict ask settings, and env hygiene.

use code_config::{HarnessKind, ResolvedHarnessConfig};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    env,
    path::{Path, PathBuf},
};

/// Wire protocol spoken by a harness.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HarnessTransport {
    /// Standard ACP v1 over stdio LF-delimited JSON-RPC.
    Acp,
    /// Native Codex `app-server --stdio` JSON-RPC 2.0.
    CodexAppServer,
}

/// Environment variables stripped from spawned child harnesses to prevent
/// enclosing-session hijacking or sibling token leakage.
pub const SCRUBBED_CLAUDE_ENV_VARS: &[&str] = &[
    "CLAUDECODE",
    "CLAUDE_CODE_SESSION_ID",
    "CLAUDE_CODE_HOST_SESSION_ID",
    "CLAUDE_CODE_CHILD_SESSION",
    "CLAUDE_CODE_SESSION_ATTENDED",
    "CLAUDE_CODE_MESSAGING_SOCKET",
    "CLAUDE_CODE_MESSAGING_TOKEN",
    "CLAUDE_CODE_EXECPATH",
    "CLAUDE_CODE_DESKTOP_APP_VERSION",
    "CLAUDE_EFFORT",
    "CLAUDE_PID",
    "CLAUDE_AGENT_SDK_VERSION",
    "ELECTRON_RUN_AS_NODE",
];

/// Environment variable prefixes scrubbed from Claude child harnesses before
/// explicitly setting `CLAUDE_CODE_EXECUTABLE` / `CLAUDE_AGENT_ACP_PROTOCOL`.
pub const SCRUBBED_CLAUDE_PREFIXES: &[&str] = &["CLAUDE_CODE_"];

/// Environment variable prefixes scrubbed from every child harness before
/// injecting its own session-specific values.
pub const SCRUBBED_PREFIXES: &[&str] = &["COCKPIT_CODE_MCP_"];

/// OpenCode strict ask-everything config override injected via env.
pub const OPENCODE_ASK_ALL_CONFIG: &str = r#"{"permission":"ask"}"#;

/// Resolved command, arguments, and environment to spawn one harness process.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LaunchPlan {
    kind: HarnessKind,
    transport: HarnessTransport,
    program: PathBuf,
    args: Vec<String>,
    env_set: BTreeMap<String, String>,
    env_remove: Vec<String>,
    env_remove_prefixes: Vec<String>,
}

impl LaunchPlan {
    pub fn new(
        kind: HarnessKind,
        transport: HarnessTransport,
        program: PathBuf,
        args: Vec<String>,
    ) -> Self {
        Self {
            kind,
            transport,
            program,
            args,
            env_set: BTreeMap::new(),
            env_remove: Vec::new(),
            env_remove_prefixes: SCRUBBED_PREFIXES.iter().map(|s| (*s).to_owned()).collect(),
        }
    }

    pub fn with_env(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        self.env_set.insert(key.into(), value.into());
        self
    }

    pub fn with_removed_env(mut self, keys: impl IntoIterator<Item = &'static str>) -> Self {
        self.env_remove
            .extend(keys.into_iter().map(ToOwned::to_owned));
        self
    }

    pub fn with_removed_env_prefixes(
        mut self,
        prefixes: impl IntoIterator<Item = &'static str>,
    ) -> Self {
        self.env_remove_prefixes
            .extend(prefixes.into_iter().map(ToOwned::to_owned));
        self
    }

    pub fn kind(&self) -> HarnessKind {
        self.kind
    }

    pub fn transport(&self) -> HarnessTransport {
        self.transport
    }

    pub fn program(&self) -> &Path {
        &self.program
    }

    pub fn args(&self) -> &[String] {
        &self.args
    }

    pub fn env_set(&self) -> &BTreeMap<String, String> {
        &self.env_set
    }

    pub fn env_remove(&self) -> &[String] {
        &self.env_remove
    }

    pub fn env_remove_prefixes(&self) -> &[String] {
        &self.env_remove_prefixes
    }
}

/// Transport protocol used for each built-in harness.
pub const fn transport_for(kind: HarnessKind) -> HarnessTransport {
    match kind {
        HarnessKind::Codex => HarnessTransport::CodexAppServer,
        HarnessKind::Agy | HarnessKind::Claude | HarnessKind::Grok | HarnessKind::Opencode => {
            HarnessTransport::Acp
        }
    }
}

/// Default executable name searched on `PATH` when no override is configured.
pub const fn default_binary_name(kind: HarnessKind) -> &'static str {
    match kind {
        HarnessKind::Agy => "agy",
        HarnessKind::Claude => "claude",
        HarnessKind::Codex => "codex",
        HarnessKind::Grok => "grok",
        HarnessKind::Opencode => "opencode",
    }
}

/// Whether ACP `fs.writeTextFile` should be advertised to this harness.
///
/// Advertising `writeTextFile: true` to `agy` degrades diff edits into whole-file
/// `client_edit_file` rewrites, so it is explicitly disabled for `agy`.
pub const fn advertise_fs_write(kind: HarnessKind) -> bool {
    !matches!(kind, HarnessKind::Agy)
}

/// Whether HTTP `mcpServers` should be sent in ACP `session/new` even when the
/// harness omits `agentCapabilities.mcpCapabilities`.
pub const fn send_http_mcp_without_capability(kind: HarnessKind) -> bool {
    matches!(kind, HarnessKind::Agy)
}

/// ACP `clientCapabilities` JSON sent in `initialize` for a given harness.
pub fn client_capabilities_for(kind: HarnessKind) -> Value {
    json!({
        "fs": {
            "readTextFile": true,
            "writeTextFile": advertise_fs_write(kind),
        },
        "terminal": false,
    })
}

/// Optional `_meta` object attached to ACP `session/new` to enforce strictest ask
/// settings where the harness supports it.
pub fn session_new_meta_for(kind: HarnessKind) -> Option<Value> {
    match kind {
        HarnessKind::Claude => Some(json!({
            "claudeCode": {
                "options": {
                    "settingSources": [],
                    "allowDangerouslySkipPermissions": false
                }
            }
        })),
        _ => None,
    }
}

/// Preferred ACP `session/set_mode` target to keep the harness in ask-everything mode.
pub const fn preferred_ask_mode(kind: HarnessKind) -> Option<&'static str> {
    match kind {
        HarnessKind::Agy | HarnessKind::Claude => Some("default"),
        HarnessKind::Grok => Some("ask"),
        // OpenCode has no ACP ask mode; enforced via OPENCODE_CONFIG_CONTENT instead.
        HarnessKind::Opencode | HarnessKind::Codex => None,
    }
}

/// Build the launch plan for a native (non-adapter) harness.
///
/// For `HarnessKind::Claude`, callers pass the resolved adapter binary (or `npx`
/// fallback command) via [`build_claude_launch_plan`].
pub fn build_native_launch_plan(
    config: &ResolvedHarnessConfig,
    resolved_binary: PathBuf,
) -> LaunchPlan {
    match config.kind() {
        HarnessKind::Agy => LaunchPlan::new(
            HarnessKind::Agy,
            HarnessTransport::Acp,
            resolved_binary,
            vec!["acp".into()],
        ),
        HarnessKind::Codex => LaunchPlan::new(
            HarnessKind::Codex,
            HarnessTransport::CodexAppServer,
            resolved_binary,
            vec![
                "app-server".into(),
                "--stdio".into(),
                "-c".into(),
                "thread_unload_delay_secs=0".into(),
            ],
        ),
        HarnessKind::Grok => LaunchPlan::new(
            HarnessKind::Grok,
            HarnessTransport::Acp,
            resolved_binary,
            // Always --no-leader for strict per-session lifecycle isolation.
            vec!["agent".into(), "--no-leader".into(), "stdio".into()],
        ),
        HarnessKind::Opencode => LaunchPlan::new(
            HarnessKind::Opencode,
            HarnessTransport::Acp,
            resolved_binary,
            vec!["--standalone".into(), "acp".into()],
        )
        .with_env("OPENCODE_CONFIG_CONTENT", OPENCODE_ASK_ALL_CONFIG),
        HarnessKind::Claude => LaunchPlan::new(
            HarnessKind::Claude,
            HarnessTransport::Acp,
            resolved_binary,
            Vec::new(),
        )
        .with_env("CLAUDE_AGENT_ACP_PROTOCOL", "v1")
        .with_removed_env(SCRUBBED_CLAUDE_ENV_VARS.iter().copied())
        .with_removed_env_prefixes(SCRUBBED_CLAUDE_PREFIXES.iter().copied()),
    }
}

/// Build the launch plan for Claude via `claude-agent-acp` (standalone binary or `npx`).
pub fn build_claude_launch_plan(
    adapter_program: PathBuf,
    adapter_args: Vec<String>,
    claude_executable: Option<&Path>,
) -> LaunchPlan {
    let mut plan = LaunchPlan::new(
        HarnessKind::Claude,
        HarnessTransport::Acp,
        adapter_program,
        adapter_args,
    )
    .with_env("CLAUDE_AGENT_ACP_PROTOCOL", "v1")
    .with_removed_env(SCRUBBED_CLAUDE_ENV_VARS.iter().copied())
    .with_removed_env_prefixes(SCRUBBED_CLAUDE_PREFIXES.iter().copied());
    if let Some(claude) = claude_executable {
        plan = plan.with_env(
            "CLAUDE_CODE_EXECUTABLE",
            claude.to_string_lossy().into_owned(),
        );
    }
    plan
}

/// Search `PATH` (or an explicit path override) for an executable file and
/// return its absolute path so changing directories before exec cannot select
/// a different workspace file.
pub fn find_executable(override_path: Option<&Path>, binary_name: &str) -> Option<PathBuf> {
    if let Some(path) = override_path {
        let abs = absolutize_against_current_dir(path)?;
        return is_executable_file(&abs).then_some(abs);
    }
    let path_var = env::var_os("PATH")?;
    for dir in env::split_paths(&path_var) {
        let candidate = dir.join(binary_name);
        let Some(abs) = absolutize_against_current_dir(&candidate) else {
            continue;
        };
        if is_executable_file(&abs) {
            return Some(abs);
        }
    }
    None
}

fn absolutize_against_current_dir(path: &Path) -> Option<PathBuf> {
    let full = if path.is_absolute() {
        path.to_path_buf()
    } else {
        env::current_dir().ok()?.join(path)
    };
    // Canonicalize the parent directory only so symlink-dispatched multi-call
    // shims (e.g. Volta) preserve their leaf filename / argv[0].
    let file_name = full.file_name()?;
    let parent = full.parent()?;
    let real_parent = std::fs::canonicalize(parent).unwrap_or_else(|_| parent.to_path_buf());
    Some(real_parent.join(file_name))
}

fn is_executable_file(path: &Path) -> bool {
    let Ok(meta) = std::fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use code_config::HarnessesConfig;

    #[test]
    fn agy_never_advertises_write_text_file_and_forces_http_mcp() {
        let caps = client_capabilities_for(HarnessKind::Agy);
        assert_eq!(caps["fs"]["readTextFile"], true);
        assert_eq!(caps["fs"]["writeTextFile"], false);
        assert!(send_http_mcp_without_capability(HarnessKind::Agy));
        assert!(!send_http_mcp_without_capability(HarnessKind::Grok));
        assert!(advertise_fs_write(HarnessKind::Claude));
    }

    #[test]
    fn claude_launch_scrubs_parent_env_and_disables_bypass() {
        let plan = build_claude_launch_plan(
            PathBuf::from("/opt/claude-agent-acp"),
            vec![],
            Some(Path::new("/usr/local/bin/claude")),
        );
        assert_eq!(
            plan.env_set()
                .get("CLAUDE_CODE_EXECUTABLE")
                .map(String::as_str),
            Some("/usr/local/bin/claude")
        );
        assert_eq!(
            plan.env_set()
                .get("CLAUDE_AGENT_ACP_PROTOCOL")
                .map(String::as_str),
            Some("v1")
        );
        assert!(plan.env_remove().iter().any(|k| k == "CLAUDECODE"));
        assert!(
            plan.env_remove()
                .iter()
                .any(|k| k == "CLAUDE_CODE_SESSION_ID")
        );
        let meta = session_new_meta_for(HarnessKind::Claude).unwrap();
        assert_eq!(
            meta["claudeCode"]["options"]["allowDangerouslySkipPermissions"],
            false
        );
        assert_eq!(meta["claudeCode"]["options"]["settingSources"], json!([]));
    }

    #[test]
    fn grok_uses_no_leader_and_opencode_forces_ask_config() {
        let cfg = HarnessesConfig::default();
        let grok = build_native_launch_plan(&cfg.resolve(HarnessKind::Grok), PathBuf::from("grok"));
        assert_eq!(grok.args(), &["agent", "--no-leader", "stdio"]);
        assert_eq!(preferred_ask_mode(HarnessKind::Grok), Some("ask"));

        let opencode = build_native_launch_plan(
            &cfg.resolve(HarnessKind::Opencode),
            PathBuf::from("opencode"),
        );
        assert_eq!(opencode.args(), &["--standalone", "acp"]);
        assert_eq!(
            opencode
                .env_set()
                .get("OPENCODE_CONFIG_CONTENT")
                .map(String::as_str),
            Some(r#"{"permission":"ask"}"#)
        );

        let codex =
            build_native_launch_plan(&cfg.resolve(HarnessKind::Codex), PathBuf::from("codex"));
        assert_eq!(codex.transport(), HarnessTransport::CodexAppServer);
        assert_eq!(
            codex.args(),
            &["app-server", "--stdio", "-c", "thread_unload_delay_secs=0"]
        );
    }
}
