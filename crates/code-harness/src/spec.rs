//! Per-harness transport selection, launch specs, strict ask settings, and env hygiene.

use crate::types::{HarnessError, Result};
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

/// Environment variables stripped from Copilot child harnesses so enclosing
/// permissive flags cannot disable per-action ACP permission prompts.
pub const SCRUBBED_COPILOT_ENV_VARS: &[&str] = &[
    "COPILOT_ALLOW_ALL",
    "GH_COPILOT_ALLOW_ALL",
    "COPILOT_AUTO_APPROVE",
];

/// Pinned GitHub Copilot CLI ACP registry entry (`github-copilot-cli`).
pub const COPILOT_REGISTRY_ID: &str = "github-copilot-cli";
pub const COPILOT_VERSION: &str = "1.0.121";
pub const COPILOT_NPX_PACKAGE: &str = "@github/copilot@1.0.121";
pub const COPILOT_TARBALL_URL: &str =
    "https://registry.npmjs.org/@github/copilot/-/copilot-1.0.121.tgz";
pub const COPILOT_TARBALL_SHA256: &str =
    "8430da28bec4d0a839d329f0412f290182d54f44c905806128099e3832c02bda";

/// Environment variable prefixes scrubbed from every child harness before
/// injecting its own session-specific values.
pub const SCRUBBED_PREFIXES: &[&str] = &["COCKPIT_CODE_MCP_"];

/// OpenCode strict ask-everything config override injected via env.
pub const OPENCODE_ASK_ALL_CONFIG: &str = r#"{"permission":"ask"}"#;

/// OpenCode read-only child config override: blocks file edits and shell execution
/// while keeping other actions on ask.
pub const OPENCODE_READ_ONLY_CONFIG: &str = concat!(
    r#"{"permission":{"*":"ask","edit":"deny","ba"#,
    r#"sh":"deny"}}"#
);

/// OpenCode deny-all config override injected for isolated tool-less auxiliary sessions.
pub const OPENCODE_DENY_ALL_CONFIG: &str = r#"{"permission":"deny"}"#;

/// CLI flags appended when launching a read-only (`scope: []`) GitHub Copilot CLI
/// child session. Verified against pinned `@github/copilot@1.0.121 --help` and
/// `copilot help permissions`: `--deny-tool` rules win over every allow rule,
/// and `--excluded-tools` removes write/shell tools from the model's tool list.
pub const COPILOT_READ_ONLY_ARGS: &[&str] = &[
    "--deny-tool=write",
    "--deny-tool=shell",
    "--excluded-tools=edit",
    "--excluded-tools=create",
    "--excluded-tools=bash",
    "--excluded-tools=shell",
    "--excluded-tools=powershell",
    "--excluded-tools=write_bash",
    "--excluded-tools=apply_patch",
];

/// Resolved command, arguments, and environment to spawn one harness process.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LaunchPlan {
    name: String,
    kind: Option<HarnessKind>,
    transport: HarnessTransport,
    program: PathBuf,
    args: Vec<String>,
    env_set: BTreeMap<String, String>,
    env_remove: Vec<String>,
    env_remove_prefixes: Vec<String>,
    write_text_file: bool,
    read_text_file: bool,
    mid_turn_steer_override: Option<bool>,
    ask_permission_option: Option<String>,
    model: Option<String>,
    effort: Option<String>,
    toolless: bool,
    read_only_scope: bool,
}

impl LaunchPlan {
    pub fn new(
        kind: HarnessKind,
        transport: HarnessTransport,
        program: PathBuf,
        args: Vec<String>,
    ) -> Self {
        Self {
            name: kind.as_str().to_owned(),
            kind: Some(kind),
            transport,
            program,
            args,
            env_set: BTreeMap::new(),
            env_remove: Vec::new(),
            env_remove_prefixes: SCRUBBED_PREFIXES.iter().map(|s| (*s).to_owned()).collect(),
            write_text_file: advertise_fs_write(kind),
            read_text_file: true,
            mid_turn_steer_override: None,
            ask_permission_option: None,
            model: None,
            effort: None,
            toolless: false,
            read_only_scope: false,
        }
    }

    /// Create a launch plan for a custom ACP harness with safe defaults
    /// (`write_text_file: false`, standard env scrubbing).
    pub fn new_custom(name: impl Into<String>, program: PathBuf, args: Vec<String>) -> Self {
        let mut removed: Vec<String> = SCRUBBED_CLAUDE_ENV_VARS
            .iter()
            .chain(SCRUBBED_COPILOT_ENV_VARS.iter())
            .map(|s| (*s).to_owned())
            .collect();
        removed.push("OPENCODE_CONFIG_CONTENT".to_owned());
        Self {
            name: name.into(),
            kind: None,
            transport: HarnessTransport::Acp,
            program,
            args,
            env_set: BTreeMap::new(),
            env_remove: removed,
            env_remove_prefixes: SCRUBBED_PREFIXES.iter().map(|s| (*s).to_owned()).collect(),
            write_text_file: false,
            read_text_file: true,
            mid_turn_steer_override: None,
            ask_permission_option: None,
            model: None,
            effort: None,
            toolless: false,
            read_only_scope: false,
        }
    }

    pub fn with_extra_args(mut self, extra: impl IntoIterator<Item = String>) -> Self {
        self.args.extend(extra);
        self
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

    pub fn with_write_text_file(mut self, allow: bool) -> Self {
        self.write_text_file = allow;
        self
    }

    pub fn with_read_text_file(mut self, allow: bool) -> Self {
        self.read_text_file = allow;
        self
    }

    pub fn with_effort(mut self, effort: Option<String>) -> Self {
        self.effort = effort;
        self
    }

    pub fn with_toolless(mut self, toolless: bool) -> Self {
        self.toolless = toolless;
        self
    }

    pub fn with_read_only_scope(mut self, read_only_scope: bool) -> Self {
        self.read_only_scope = read_only_scope;
        self
    }

    pub fn effort(&self) -> Option<&str> {
        self.effort.as_deref()
    }

    pub fn is_toolless(&self) -> bool {
        self.toolless
    }

    pub fn is_read_only_scope(&self) -> bool {
        self.read_only_scope
    }

    pub fn with_mid_turn_steer_override(mut self, steer: Option<bool>) -> Self {
        self.mid_turn_steer_override = steer;
        self
    }

    pub fn with_ask_permission_option(mut self, opt: Option<String>) -> Self {
        self.ask_permission_option = opt;
        self
    }

    pub fn with_model(mut self, model: Option<String>) -> Self {
        self.model = model;
        self
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn kind(&self) -> Option<HarnessKind> {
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

    pub fn write_text_file(&self) -> bool {
        self.write_text_file
    }

    pub fn read_text_file(&self) -> bool {
        self.read_text_file
    }

    pub fn mid_turn_steer_override(&self) -> Option<bool> {
        self.mid_turn_steer_override
    }

    pub fn ask_permission_option(&self) -> Option<&str> {
        self.ask_permission_option.as_deref()
    }

    pub fn model(&self) -> Option<&str> {
        self.model.as_deref()
    }
}

/// Transport protocol used for each built-in harness.
pub const fn transport_for(kind: HarnessKind) -> HarnessTransport {
    match kind {
        HarnessKind::Codex => HarnessTransport::CodexAppServer,
        HarnessKind::Agy
        | HarnessKind::Claude
        | HarnessKind::Copilot
        | HarnessKind::Grok
        | HarnessKind::Opencode => HarnessTransport::Acp,
    }
}

/// Default executable name searched on `PATH` when no override is configured.
pub const fn default_binary_name(kind: HarnessKind) -> &'static str {
    match kind {
        HarnessKind::Agy => "agy",
        HarnessKind::Claude => "claude",
        HarnessKind::Codex => "codex",
        HarnessKind::Copilot => "copilot",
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
pub const fn send_http_mcp_without_capability(kind: Option<HarnessKind>) -> bool {
    matches!(kind, Some(HarnessKind::Agy))
}

/// ACP `clientCapabilities` JSON with explicit `readTextFile` and `writeTextFile` flags.
pub fn client_capabilities_with_fs(read_text_file: bool, write_text_file: bool) -> Value {
    json!({
        "fs": {
            "readTextFile": read_text_file,
            "writeTextFile": write_text_file,
        },
        "terminal": false,
    })
}

/// Optional `_meta` object attached to ACP `session/new` for tool-less auxiliary
/// sessions or read-only (`scope: []`) children.
pub fn session_new_meta_with_options(
    kind: Option<HarnessKind>,
    toolless: bool,
    read_only_scope: bool,
) -> Option<Value> {
    match kind {
        Some(HarnessKind::Claude) if toolless => Some(json!({
            "claudeCode": {
                "options": {
                    "settingSources": [],
                    "allowDangerouslySkipPermissions": false,
                    "tools": [],
                    "disallowedTools": [
                        "Bash", "Edit", "Write", "Read", "Glob", "Grep",
                        "WebFetch", "WebSearch", "NotebookEdit", "Agent", "Task"
                    ]
                }
            }
        })),
        Some(HarnessKind::Claude) if read_only_scope => Some(json!({
            "claudeCode": {
                "options": {
                    "settingSources": [],
                    "allowDangerouslySkipPermissions": false,
                    "disallowedTools": ["Bash", "Edit", "Write", "NotebookEdit"]
                }
            }
        })),
        Some(HarnessKind::Claude) => Some(json!({
            "claudeCode": {
                "options": {
                    "allowDangerouslySkipPermissions": false
                }
            }
        })),
        _ => None,
    }
}

/// Whether a harness supports verified launch-time write/shell blocking for
/// read-only (`scope: []`) child launches.
pub const fn supports_read_only_launch_isolation(kind: Option<HarnessKind>) -> bool {
    matches!(
        kind,
        Some(
            HarnessKind::Copilot | HarnessKind::Codex | HarnessKind::Claude | HarnessKind::Opencode
        )
    )
}

/// Whether a harness supports verified native-tool isolation for tool-less
/// auxiliary sessions (safety review, compaction handoffs, native subagent
/// fallback). Unsupported harnesses fail closed for tool-less launches.
pub const fn supports_toolless_isolation(kind: Option<HarnessKind>) -> bool {
    matches!(
        kind,
        Some(HarnessKind::Claude | HarnessKind::Codex | HarnessKind::Opencode | HarnessKind::Agy)
    )
}

/// Preferred ACP `session/set_mode` target to keep the harness in ask-everything mode.
pub const fn preferred_ask_mode(kind: HarnessKind) -> Option<&'static str> {
    match kind {
        HarnessKind::Agy | HarnessKind::Claude => Some("default"),
        HarnessKind::Grok => Some("ask"),
        // OpenCode enforces ask via OPENCODE_CONFIG_CONTENT; Copilot defaults to
        // per-action ACP permission prompts with `--acp`; Codex uses app-server.
        HarnessKind::Opencode | HarnessKind::Codex | HarnessKind::Copilot => None,
    }
}

/// Preferred ACP `session/set_mode` target for a launch plan (built-in or custom).
pub fn preferred_ask_mode_for_plan(plan: &LaunchPlan) -> Option<&str> {
    if let Some(opt) = plan.ask_permission_option() {
        return Some(opt);
    }
    plan.kind().and_then(preferred_ask_mode)
}

/// Build the launch plan for a native (non-adapter) built-in harness.
///
/// For `HarnessKind::Claude`, callers pass the resolved adapter binary (or `npx`
/// fallback command) via [`build_claude_launch_plan`].
pub fn build_native_launch_plan(
    config: &ResolvedHarnessConfig,
    resolved_binary: PathBuf,
) -> LaunchPlan {
    let kind = config
        .kind()
        .expect("build_native_launch_plan requires a built-in harness");
    let mut plan = match kind {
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
        HarnessKind::Copilot => LaunchPlan::new(
            HarnessKind::Copilot,
            HarnessTransport::Acp,
            resolved_binary,
            vec!["--acp".into()],
        )
        .with_removed_env(SCRUBBED_COPILOT_ENV_VARS.iter().copied()),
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
            vec!["acp".into()],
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
    };
    plan = plan
        .with_write_text_file(config.write_text_file())
        .with_mid_turn_steer_override(config.mid_turn_steer())
        .with_ask_permission_option(config.ask_permission_option().map(ToOwned::to_owned));
    apply_configured_env(plan, config.env())
}

/// Build the launch plan for GitHub Copilot CLI via verified local npm tarball.
pub fn build_copilot_npx_launch_plan(npx_program: PathBuf, verified_tarball: &Path) -> LaunchPlan {
    LaunchPlan::new(
        HarnessKind::Copilot,
        HarnessTransport::Acp,
        npx_program,
        vec![
            "-y".into(),
            "--package".into(),
            verified_tarball.to_string_lossy().into_owned(),
            "--".into(),
            "copilot".into(),
            "--acp".into(),
        ],
    )
    .with_removed_env(SCRUBBED_COPILOT_ENV_VARS.iter().copied())
}

/// Build the launch plan for a custom ACP harness (`harnesses.<name>`).
pub fn build_custom_acp_launch_plan(config: &ResolvedHarnessConfig) -> Result<LaunchPlan> {
    let raw_cmd = config
        .command()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            HarnessError::Startup(format!(
                "custom harness '{}' is missing a configured command",
                config.name()
            ))
        })?;
    let cmd_path = Path::new(raw_cmd);
    let lookup = if cmd_path.components().count() > 1 || cmd_path.is_absolute() {
        resolve_executable(Some(cmd_path), raw_cmd)
    } else {
        resolve_executable(None, raw_cmd)
    };
    let resolved_bin = match lookup {
        Ok(bin) => bin,
        Err(ExecutableLookupError::NotFound) => {
            return Err(HarnessError::BinaryNotFound(format!(
                "custom harness '{}' executable '{raw_cmd}' not found",
                config.name()
            )));
        }
        Err(ExecutableLookupError::NotExecutable(detail)) => {
            return Err(HarnessError::Startup(format!(
                "custom harness '{}' executable {detail}",
                config.name()
            )));
        }
    };
    let plan = LaunchPlan::new_custom(config.name(), resolved_bin, config.args().to_vec())
        .with_write_text_file(config.write_text_file())
        .with_mid_turn_steer_override(config.mid_turn_steer())
        .with_ask_permission_option(config.ask_permission_option().map(ToOwned::to_owned));
    Ok(apply_configured_env(plan, config.env()))
}

/// Apply user-configured `env` entries onto `plan` while refusing to re-inject
/// scrubbed cockpit/Claude/Copilot/OpenCode bypass variables.
pub fn apply_configured_env(
    mut plan: LaunchPlan,
    entries: &BTreeMap<String, String>,
) -> LaunchPlan {
    for (k, v) in entries {
        if SCRUBBED_PREFIXES
            .iter()
            .any(|prefix| env_key_starts_with(k, prefix))
            || plan
                .env_remove_prefixes()
                .iter()
                .any(|p| env_key_starts_with(k, p))
            || plan.env_remove().iter().any(|r| env_key_eq(k, r))
            || SCRUBBED_CLAUDE_ENV_VARS.iter().any(|r| env_key_eq(k, r))
            || SCRUBBED_COPILOT_ENV_VARS.iter().any(|r| env_key_eq(k, r))
            || env_key_eq(k, "OPENCODE_CONFIG_CONTENT")
        {
            continue;
        }
        plan = plan.with_env(k.clone(), expand_env_vars(v));
    }
    plan
}

fn env_key_eq(key: &str, expected: &str) -> bool {
    #[cfg(windows)]
    return key.eq_ignore_ascii_case(expected);
    #[cfg(not(windows))]
    (key == expected)
}

pub(crate) fn env_key_starts_with(key: &str, prefix: &str) -> bool {
    #[cfg(windows)]
    return key
        .get(..prefix.len())
        .is_some_and(|part| env_key_eq(part, prefix));
    #[cfg(not(windows))]
    key.starts_with(prefix)
}

/// Expand `${VAR}` references against the host process environment without
/// executing a shell. Unknown variables expand to empty string.
pub fn expand_env_vars(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut rest = raw;
    while let Some(start) = rest.find("${") {
        out.push_str(&rest[..start]);
        let after = &rest[start + 2..];
        if let Some(end) = after.find('}') {
            let var = &after[..end];
            if !var.is_empty() && var.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') {
                if let Ok(val) = env::var(var) {
                    out.push_str(&val);
                }
            } else {
                out.push_str("${");
                out.push_str(var);
                out.push('}');
            }
            rest = &after[end + 1..];
        } else {
            out.push_str(&rest[start..]);
            return out;
        }
    }
    out.push_str(rest);
    out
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

/// Failure reason from [`resolve_executable`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ExecutableLookupError {
    /// No file exists at the explicit path (or no matching executable on `PATH`).
    NotFound,
    /// An explicit path exists on disk but cannot be executed (for example,
    /// missing execute permission on Unix, a directory, a broken symlink, or a
    /// non-executable Windows file) or could not be inspected due to an OS error.
    NotExecutable(String),
}

/// Resolve `PATH` (or an explicit path override) to an executable file,
/// distinguishing a genuinely missing binary from an explicit path that exists
/// on disk but is not executable.
pub fn resolve_executable(
    override_path: Option<&Path>,
    binary_name: &str,
) -> std::result::Result<PathBuf, ExecutableLookupError> {
    if let Some(path) = override_path {
        return resolve_explicit_candidate(path);
    }
    let Some(path_var) = env::var_os("PATH") else {
        return Err(ExecutableLookupError::NotFound);
    };
    for dir in env::split_paths(&path_var) {
        if let Some(path) = executable_candidate(&dir.join(binary_name)) {
            return Ok(path);
        }
    }
    Err(ExecutableLookupError::NotFound)
}

/// Resolve an explicit configured binary path (`harnesses.<kind>.path`,
/// `adapterPath`, etc.) into [`HarnessError::BinaryNotFound`] when missing or
/// [`HarnessError::Startup`] when the path exists but is not executable.
pub(crate) fn resolve_explicit_binary(
    explicit: &Path,
    binary_name: &str,
    config_key: &str,
) -> Result<PathBuf> {
    match resolve_executable(Some(explicit), binary_name) {
        Ok(bin) => Ok(bin),
        Err(ExecutableLookupError::NotFound) => Err(HarnessError::BinaryNotFound(format!(
            "configured {config_key} '{}' not found",
            explicit.display()
        ))),
        Err(ExecutableLookupError::NotExecutable(detail)) => Err(HarnessError::Startup(format!(
            "configured {config_key} {detail}"
        ))),
    }
}

/// Search `PATH` (or an explicit path override) for an executable file and
/// return its absolute path so changing directories before exec cannot select
/// a different workspace file.
pub fn find_executable(override_path: Option<&Path>, binary_name: &str) -> Option<PathBuf> {
    resolve_executable(override_path, binary_name).ok()
}

fn resolve_explicit_candidate(path: &Path) -> std::result::Result<PathBuf, ExecutableLookupError> {
    if path.as_os_str().is_empty() {
        return Err(ExecutableLookupError::NotExecutable("path is empty".into()));
    }
    let Some(abs) = absolutize_against_current_dir(path) else {
        return Err(ExecutableLookupError::NotExecutable(format!(
            "'{}' is not an executable file",
            path.display()
        )));
    };
    #[cfg(windows)]
    {
        if abs.extension().is_none() {
            // Native executables and command shims, including npm's npx.cmd.
            if let Some(found) = ["com", "exe", "bat", "cmd"]
                .into_iter()
                .map(|ext| abs.with_extension(ext))
                .find(|candidate| is_executable_file(candidate))
            {
                return Ok(found);
            }
            return match std::fs::metadata(&abs) {
                Ok(meta) => Err(non_executable_meta_error(path, &meta)),
                Err(err) => Err(missing_or_unreadable_error(path, &abs, err)),
            };
        }
    }
    match std::fs::metadata(&abs) {
        Ok(meta) if is_executable_file_meta(&abs, &meta) => Ok(abs),
        Ok(meta) => Err(non_executable_meta_error(path, &meta)),
        Err(err) => Err(missing_or_unreadable_error(path, &abs, err)),
    }
}

fn non_executable_meta_error(path: &Path, meta: &std::fs::Metadata) -> ExecutableLookupError {
    if meta.is_dir() {
        ExecutableLookupError::NotExecutable(format!(
            "'{}' is a directory, not an executable",
            path.display()
        ))
    } else if !meta.is_file() {
        ExecutableLookupError::NotExecutable(format!(
            "'{}' is not a regular executable file",
            path.display()
        ))
    } else {
        ExecutableLookupError::NotExecutable(format!(
            "'{}' exists but is not executable",
            path.display()
        ))
    }
}

fn missing_or_unreadable_error(
    display_path: &Path,
    abs: &Path,
    err: std::io::Error,
) -> ExecutableLookupError {
    if err.kind() != std::io::ErrorKind::NotFound {
        return ExecutableLookupError::NotExecutable(format!(
            "cannot inspect '{}': {err}",
            display_path.display()
        ));
    }
    match std::fs::symlink_metadata(abs) {
        Ok(_) => ExecutableLookupError::NotExecutable(format!(
            "'{}' is a broken symlink",
            display_path.display()
        )),
        Err(sym_err) if sym_err.kind() == std::io::ErrorKind::NotFound => {
            ExecutableLookupError::NotFound
        }
        Err(sym_err) => ExecutableLookupError::NotExecutable(format!(
            "cannot inspect '{}': {sym_err}",
            display_path.display()
        )),
    }
}

fn executable_candidate(path: &Path) -> Option<PathBuf> {
    let abs = absolutize_against_current_dir(path)?;
    #[cfg(windows)]
    {
        if abs.extension().is_none() {
            // Native executables and command shims, including npm's npx.cmd.
            return ["com", "exe", "bat", "cmd"]
                .into_iter()
                .map(|ext| abs.with_extension(ext))
                .find(|path| is_executable_file(path));
        }
    }
    is_executable_file(&abs).then_some(abs)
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
    is_executable_file_meta(path, &meta)
}

fn is_executable_file_meta(path: &Path, meta: &std::fs::Metadata) -> bool {
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        let _ = path;
        use std::os::unix::fs::PermissionsExt;
        meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(windows)]
    {
        path.extension()
            .and_then(|ext| ext.to_str())
            .is_some_and(|ext| {
                ["com", "exe", "bat", "cmd"]
                    .iter()
                    .any(|supported| ext.eq_ignore_ascii_case(supported))
            })
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = path;
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use code_config::HarnessesConfig;

    #[cfg(windows)]
    #[test]
    fn finds_windows_command_shims_without_accepting_text_files() {
        let dir = tempfile::tempdir().unwrap();
        let stem = dir.path().join("npx");
        std::fs::write(&stem, "plain file").unwrap();
        assert!(find_executable(Some(&stem), "npx").is_none());
        let shim = stem.with_extension("cmd");
        std::fs::write(&shim, "@echo off").unwrap();
        assert_eq!(
            find_executable(Some(&stem), "npx").unwrap().file_name(),
            shim.file_name()
        );
        let text = stem.with_extension("txt");
        std::fs::write(&text, "plain file").unwrap();
        assert!(find_executable(Some(&text), "npx").is_none());
    }

    #[cfg(windows)]
    #[test]
    fn configured_env_cannot_restore_scrubbed_windows_keys_using_a_different_case() {
        let plan = LaunchPlan::new_custom("demo", PathBuf::from("demo.exe"), vec![]);
        let env = BTreeMap::from([
            ("copilot_allow_all".to_owned(), "1".to_owned()),
            ("openCode_config_content".to_owned(), "{}".to_owned()),
            ("safe_key".to_owned(), "kept".to_owned()),
        ]);
        let plan = apply_configured_env(plan, &env);
        assert!(!plan.env_set().contains_key("copilot_allow_all"));
        assert!(!plan.env_set().contains_key("openCode_config_content"));
        assert_eq!(plan.env_set().get("safe_key").unwrap(), "kept");
        assert!(env_key_starts_with("claude_code_example", "CLAUDE_CODE_"));
    }

    #[test]
    fn agy_never_advertises_write_text_file_and_forces_http_mcp() {
        let caps = client_capabilities_with_fs(true, advertise_fs_write(HarnessKind::Agy));
        assert_eq!(caps["fs"]["readTextFile"], true);
        assert_eq!(caps["fs"]["writeTextFile"], false);
        assert!(send_http_mcp_without_capability(Some(HarnessKind::Agy)));
        assert!(!send_http_mcp_without_capability(Some(HarnessKind::Grok)));
        assert!(advertise_fs_write(HarnessKind::Claude));
        assert!(advertise_fs_write(HarnessKind::Copilot));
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
        let meta = session_new_meta_with_options(Some(HarnessKind::Claude), false, false).unwrap();
        assert_eq!(
            meta["claudeCode"]["options"]["allowDangerouslySkipPermissions"],
            false
        );
        assert!(
            meta["claudeCode"]["options"]
                .get("settingSources")
                .is_none(),
            "root/writable Claude sessions must preserve owner settings/pre-approvals"
        );
        let ro_meta =
            session_new_meta_with_options(Some(HarnessKind::Claude), false, true).unwrap();
        assert_eq!(
            ro_meta["claudeCode"]["options"]["settingSources"],
            json!([])
        );
        assert!(supports_read_only_launch_isolation(Some(
            HarnessKind::Copilot
        )));
        assert!(supports_read_only_launch_isolation(Some(
            HarnessKind::Codex
        )));
        assert!(supports_read_only_launch_isolation(Some(
            HarnessKind::Claude
        )));
        assert!(supports_read_only_launch_isolation(Some(
            HarnessKind::Opencode
        )));
        assert!(!supports_read_only_launch_isolation(Some(HarnessKind::Agy)));
        assert!(!supports_read_only_launch_isolation(Some(
            HarnessKind::Grok
        )));
        assert!(!supports_read_only_launch_isolation(None));
    }

    #[test]
    fn copilot_uses_acp_and_scrubs_allow_all_env() {
        let cfg = HarnessesConfig::default();
        let cop = build_native_launch_plan(
            &cfg.resolve(HarnessKind::Copilot),
            PathBuf::from("/usr/local/bin/copilot"),
        );
        assert_eq!(cop.transport(), HarnessTransport::Acp);
        assert_eq!(cop.args(), &["--acp"]);
        assert!(cop.env_remove().iter().any(|k| k == "COPILOT_ALLOW_ALL"));
        assert!(cop.env_remove().iter().any(|k| k == "GH_COPILOT_ALLOW_ALL"));

        let tgz = PathBuf::from("/data/adapters/copilot/1.0.121/copilot.tgz");
        let npx = build_copilot_npx_launch_plan(PathBuf::from("/usr/bin/npx"), &tgz);
        assert_eq!(
            npx.args(),
            &[
                "-y",
                "--package",
                "/data/adapters/copilot/1.0.121/copilot.tgz",
                "--",
                "copilot",
                "--acp"
            ]
        );
        assert!(npx.env_remove().iter().any(|k| k == "COPILOT_ALLOW_ALL"));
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
        assert_eq!(opencode.args(), &["acp"]);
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

    #[test]
    fn read_only_scope_blocks_write_and_shell_at_launch_for_children_only() {
        let claude_ro = session_new_meta_with_options(Some(HarnessKind::Claude), false, true)
            .expect("claude read-only meta");
        assert_eq!(
            claude_ro.pointer("/claudeCode/options/disallowedTools"),
            Some(&json!(["Bash", "Edit", "Write", "NotebookEdit"]))
        );
        let claude_rw = session_new_meta_with_options(Some(HarnessKind::Claude), false, false)
            .expect("claude writable meta");
        assert!(
            claude_rw
                .pointer("/claudeCode/options/disallowedTools")
                .is_none()
        );

        let oc_ro: Value = serde_json::from_str(OPENCODE_READ_ONLY_CONFIG).unwrap();
        assert_eq!(oc_ro.pointer("/permission/*"), Some(&json!("ask")));
        assert_eq!(oc_ro.pointer("/permission/edit"), Some(&json!("deny")));
        assert_eq!(oc_ro.pointer("/permission/bash"), Some(&json!("deny")));

        assert!(COPILOT_READ_ONLY_ARGS.contains(&"--deny-tool=write"));
        assert!(COPILOT_READ_ONLY_ARGS.contains(&"--deny-tool=shell"));
        assert!(COPILOT_READ_ONLY_ARGS.contains(&"--excluded-tools=edit"));
        assert!(COPILOT_READ_ONLY_ARGS.contains(&"--excluded-tools=bash"));

        let codex_ro_thread = crate::codex_client::protocol::thread_start_params(
            Path::new("/repo"),
            None,
            None,
            false,
            true,
        );
        assert_eq!(codex_ro_thread["sandbox"], json!("read-only"));
        assert_eq!(
            codex_ro_thread.pointer("/config/features/shell_tool"),
            Some(&json!(false))
        );
        let codex_ro_turn =
            crate::codex_client::protocol::turn_start_params("thr-1", "inspect", false, true, None);
        assert_eq!(
            codex_ro_turn["sandboxPolicy"],
            json!({ "type": "readOnly", "networkAccess": false })
        );

        let codex_rw_turn =
            crate::codex_client::protocol::turn_start_params("thr-1", "edit", false, false, None);
        assert_eq!(
            codex_rw_turn["sandboxPolicy"],
            json!({ "type": "workspaceWrite" })
        );
    }

    #[test]
    fn resolve_executable_distinguishes_missing_from_non_executable_directory_and_broken_symlink() {
        let dir = tempfile::tempdir().unwrap();

        let missing = dir.path().join("does-not-exist");
        assert_eq!(
            resolve_executable(Some(&missing), "codex"),
            Err(ExecutableLookupError::NotFound)
        );

        let subdir = dir.path().join("a-dir");
        std::fs::create_dir(&subdir).unwrap();
        assert!(matches!(
            resolve_executable(Some(&subdir), "codex"),
            Err(ExecutableLookupError::NotExecutable(msg)) if msg.contains("directory")
        ));

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;

            let non_exec = dir.path().join("codex-noexec");
            std::fs::write(&non_exec, "#!/bin/sh\n").unwrap();
            std::fs::set_permissions(&non_exec, std::fs::Permissions::from_mode(0o644)).unwrap();
            assert!(matches!(
                resolve_executable(Some(&non_exec), "codex"),
                Err(ExecutableLookupError::NotExecutable(msg)) if msg.contains("not executable")
            ));

            std::fs::set_permissions(&non_exec, std::fs::Permissions::from_mode(0o755)).unwrap();
            assert!(resolve_executable(Some(&non_exec), "codex").is_ok());

            let broken = dir.path().join("broken-link");
            std::os::unix::fs::symlink(dir.path().join("missing-target"), &broken).unwrap();
            assert!(matches!(
                resolve_executable(Some(&broken), "codex"),
                Err(ExecutableLookupError::NotExecutable(msg)) if msg.contains("broken symlink")
            ));
        }
    }
}
