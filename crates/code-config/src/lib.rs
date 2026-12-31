//! User-owned JSON configuration. Resolved connection values are deliberately not serializable.
mod assets;
mod default_model;
mod directories;
pub use directories::{Directories, user_home};
mod command_templates;
pub mod discovery;
#[path = "discovery/process.rs"]
mod discovery_process;
mod variables;
pub use command_templates::{FORK_FEATURES, conditional_argument};
pub use variables::{expand, is_credential_name};
use variables::{expand_command_with, expand_map, expand_with};

pub mod goal;
pub mod harnesses;
#[cfg(windows)]
#[doc(hidden)]
pub mod windows_acl;
#[cfg(windows)]
#[doc(hidden)]
pub mod windows_path;
pub use harnesses::{
    HARNESS_MODEL_PREFIX, HarnessKind, HarnessOverride, HarnessRegistryMeta, HarnessesConfig,
    McpSharingConfig, ResolvedHarnessConfig, harness_model_id, harness_provider_key,
    is_valid_custom_harness_name, parse_harness_model_id, parse_harness_provider_key,
};
mod helper_models;
mod login;
pub use login::{AuthKind, CredentialStoreKind, LoginRef, ProviderAuth};
mod mcp;
use mcp::load_mcp;
pub use mcp::{Mcp, McpTimeouts, ResolvedMcp, Transport};
mod skills;
pub use skills::{SkillSelectorConfig, SkillsConfig};
pub mod lsp;
pub mod tools;
pub use assets::Assets;
pub use goal::{GoalConfig, GoalLimits, UsageResume};
pub use helper_models::HelperModels;
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    env, fs,
    path::{Path, PathBuf},
    sync::Arc,
    time::SystemTime,
};
use thiserror::Error;

#[derive(Debug, Error)]
pub enum ConfigError {
    #[error("HOME is not set")]
    NoHome,
    #[error("environment variable {0} is not set")]
    MissingVariable(String),
    #[error("{path}: {message}")]
    File { path: PathBuf, message: String },
    #[error("{0}")]
    Invalid(String),
}
type Result<T> = std::result::Result<T, ConfigError>;

fn yes() -> bool {
    true
}
fn four() -> usize {
    4
}
fn three() -> usize {
    3
}
fn one() -> usize {
    1
}
fn first_timeout() -> u64 {
    120
}
fn idle_timeout() -> u64 {
    300
}
fn startup_timeout() -> u64 {
    30
}
fn theme() -> String {
    "auto".into()
}

#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum PermissionMode {
    #[default]
    Manual,
    Auto,
    Unattended,
    Yolo,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Permissions {
    pub reviewer_guidance: Option<String>,
    #[serde(skip)]
    pub resolved_reviewer_guidance: Option<String>,
    pub mode: PermissionMode,
    pub auto_model: Option<String>,
    pub auto_variations: usize,
    /// How long one safety review may take, waits included, except for a model slot.
    pub review_timeout_secs: u64,
    /// How long one safety review may wait for model slots, on top of its own time.
    pub review_slot_wait_secs: u64,
    pub prompts: PermissionPrompts,
}
impl Default for Permissions {
    fn default() -> Self {
        Self {
            reviewer_guidance: None,
            resolved_reviewer_guidance: None,
            mode: PermissionMode::Manual,
            auto_model: None,
            auto_variations: three(),
            review_timeout_secs: 60,
            review_slot_wait_secs: 600,
            prompts: PermissionPrompts::default(),
        }
    }
}
/// Markdown replacements for the built-in safety classifier prompts.
/// Relative paths are resolved against the directory containing config.json.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct PermissionPrompts {
    pub tool_call: Option<PathBuf>,
    pub write_edit: Option<PathBuf>,
    #[serde(skip)]
    pub resolved_tool_call: Option<String>,
    #[serde(skip)]
    pub resolved_write_edit: Option<String>,
}
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SubagentMode {
    #[default]
    Tree,
    Flat,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Subagents {
    pub mode: SubagentMode,
    pub max_depth: Option<usize>,
    pub max_concurrent_children: usize,
    pub max_total_agents: Option<usize>,
}
impl Default for Subagents {
    fn default() -> Self {
        Self {
            mode: SubagentMode::Tree,
            max_depth: None,
            max_concurrent_children: four(),
            max_total_agents: None,
        }
    }
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Benchmark {
    pub label: String,
    pub unit: Option<String>,
    #[serde(default = "yes")]
    pub higher_is_better: bool,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Config {
    pub tools: tools::Profiles,
    pub subscribe: Vec<PathBuf>,
    pub shared_paths: Vec<String>,
    pub guidance: GuidanceConfig,
    pub skills: SkillsConfig,
    pub goal: GoalConfig,
    pub default_model: Option<String>,
    pub permissions: Permissions,
    pub subagents: Subagents,
    pub script: ScriptConfig,
    /// Limits for the `generate` tool's provider output.
    pub generate: GenerateConfig,
    /// Models that read what the active model cannot.
    pub helper_models: HelperModels,
    /// How long images and other files stay in the context.
    pub assets: Assets,
    /// How the `edit` tool matches text.
    pub edit: EditConfig,
    pub lsp: lsp::LspConfig,
    pub benchmarks: BTreeMap<String, Benchmark>,
    pub system_prompt: Option<PathBuf>,
    #[serde(skip)]
    pub resolved_system_prompt: Option<String>,
    pub theme: String,
    /// TUI mouse capture default (F12 and `/mouse` toggle it at runtime).
    pub mouse: bool,
    /// TUI attention signal when a prompt waits or a turn ends: `bell`
    /// (default: BEL, which tmux flags, plus a title marker), `desktop`
    /// (also an OSC 9 / OSC 777 desktop notification) or `off`.
    pub attention: String,
    /// Warn before switching the root model when the last message is younger
    /// than this many minutes (its prompt cache is probably warm). 0 is off.
    pub model_switch_warn_minutes: u64,
    /// TUI composer vim mode (`/vim` toggles it for the session).
    pub vim: bool,
    /// TUI: a paste of at least this many lines (or over 800 characters)
    /// collapses into a paste chip.
    pub paste_collapse_lines: usize,
    /// TUI: the class a message typed while the agent works is queued
    /// with: `next-turn` (default), `steer` or `interrupt`.
    pub queue_default: QueueClass,
    /// TUI tool-call view default.
    pub tool_view: ToolView,
    /// Minimum foreground runtime before a pending steer backgrounds it.
    pub steer_background_secs: u64,
    /// Minimum time a steer waits before backgrounding a foreground call.
    pub steer_min_wait_secs: u64,
    /// Web tool provider. `apiKey` is expanded (`${VAR}`) at call time only.
    pub web: WebConfig,
    /// Per-harness settings for external coding-agent harnesses driven by cockpit-code.
    harnesses: HarnessesConfig,
    /// Global switch for sharing MCP connections with child harnesses.
    mcp_sharing: McpSharingConfig,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct GuidanceConfig {
    pub enabled: bool,
    pub model: Option<String>,
    pub max_items: usize,
}
impl Default for GuidanceConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            model: None,
            max_items: 5,
        }
    }
}
/// `web_search` needs a provider; `web_fetch` falls back to a built-in GET.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct WebConfig {
    pub provider: Option<WebProvider>,
    /// Normally `"${FIRECRAWL_API_KEY}"` or `"${TINYFISH_API_KEY}"`; never a literal key.
    pub api_key: Option<String>,
    /// Optional endpoint override (self-hosted Firecrawl, or a local mock).
    /// For TinyFish it replaces both the search and fetch hosts.
    pub base_url: Option<String>,
}
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum WebProvider {
    Firecrawl,
    Tinyfish,
}
/// TUI: how consecutive tool calls are shown — `condensed` (default) groups
/// them into one collapsible block, `verbose` shows every call on its own row.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ToolView {
    #[default]
    Condensed,
    Verbose,
}
impl ToolView {
    pub fn as_str(&self) -> &'static str {
        match self {
            ToolView::Condensed => "condensed",
            ToolView::Verbose => "verbose",
        }
    }
    pub fn parse(s: &str) -> Option<ToolView> {
        match s {
            "condensed" => Some(ToolView::Condensed),
            "verbose" => Some(ToolView::Verbose),
            _ => None,
        }
    }
}

/// How a queued user message is delivered.
#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum QueueClass {
    /// Held until the agent's turn ends (root) or its next task (child).
    #[default]
    NextTurn,
    /// Delivered at the next model boundary; a blocking call moves to the background.
    Steer,
    /// Stops the in-flight generation, then is delivered at once.
    Interrupt,
}
impl Default for Config {
    fn default() -> Self {
        Self {
            tools: tools::Profiles::default(),
            subscribe: Vec::new(),
            shared_paths: [
                "target/",
                "node_modules/",
                ".git/",
                "Cargo.lock",
                "package-lock.json",
                "yarn.lock",
                "pnpm-lock.yaml",
                "bun.lock",
                "bun.lockb",
                "poetry.lock",
                "uv.lock",
                "Pipfile.lock",
                "Gemfile.lock",
                "composer.lock",
                "go.sum",
            ]
            .into_iter()
            .map(str::to_owned)
            .collect(),
            guidance: GuidanceConfig::default(),
            skills: SkillsConfig::default(),
            goal: GoalConfig::default(),
            default_model: None,
            permissions: Permissions::default(),
            subagents: Subagents::default(),
            script: ScriptConfig::default(),
            generate: GenerateConfig::default(),
            helper_models: HelperModels::default(),
            assets: Assets::default(),
            edit: EditConfig::default(),
            lsp: lsp::LspConfig::default(),
            benchmarks: BTreeMap::new(),
            system_prompt: None,
            resolved_system_prompt: None,
            theme: theme(),
            mouse: true,
            attention: "bell".into(),
            model_switch_warn_minutes: 60,
            vim: false,
            paste_collapse_lines: 8,
            queue_default: QueueClass::NextTurn,
            tool_view: ToolView::Condensed,
            steer_background_secs: 60,
            steer_min_wait_secs: 15,
            web: WebConfig::default(),
            harnesses: HarnessesConfig::default(),
            mcp_sharing: McpSharingConfig::default(),
        }
    }
}
/// How a model selected in config.json is used by a session.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ModelRole {
    Chat,
    /// The reviewer is active in modes that review actions automatically.
    Safety {
        active: bool,
    },
}

impl Config {
    /// The model that reads inputs of `kind` (`None` is a generic file) for models that cannot.
    pub fn helper_model(&self, kind: Option<&Modality>) -> Option<&str> {
        self.helper_models.get(kind)
    }
    /// The configured helper models with the input types they read.
    pub fn helpers(&self) -> Vec<(Option<Modality>, &str)> {
        self.helper_models.entries()
    }
    /// Whether new agents are offered `web_search`.
    pub fn offers_web_search(&self) -> bool {
        self.web.provider.is_some()
    }
    /// Whether agents are offered `web_search`, and how to get it.
    pub fn web_search_status(&self) -> String {
        let provider = match self.web.provider {
            None => return "web_search: not offered (no web.provider); to enable it, set web.provider (\"firecrawl\" or \"tinyfish\") and web.apiKey (\"${ENV_VAR}\") in config.json and start a new session".into(),
            Some(WebProvider::Firecrawl) => "firecrawl",
            Some(WebProvider::Tinyfish) => "tinyfish",
        };
        match self.web.api_key.as_deref().map(expand) {
            None => format!("web_search: {provider} (no web.apiKey)"),
            Some(Err(e)) => format!("web_search: {provider} (web.apiKey: {e})"),
            Some(Ok(_)) => format!("web_search: {provider}"),
        }
    }
    /// Model selections to diagnose, with their config keys and effective roles.
    /// Unset selections are included so callers can explain missing defaults.
    pub fn model_assignments(&self) -> [(&'static str, Option<&str>, ModelRole); 2] {
        [
            (
                "defaultModel",
                self.default_model.as_deref(),
                ModelRole::Chat,
            ),
            (
                "permissions.autoModel",
                self.permissions.auto_model.as_deref(),
                ModelRole::Safety {
                    active: matches!(
                        self.permissions.mode,
                        PermissionMode::Auto | PermissionMode::Unattended
                    ),
                },
            ),
        ]
    }

    pub fn higher_is_better(&self, key: &str) -> bool {
        self.benchmarks.get(key).is_none_or(|b| b.higher_is_better)
    }
    /// The configured prompt for reviewing a write/edit (`writes`) or another
    /// tool call, read from its file at load.
    pub fn review_prompt(&self, writes: bool) -> Option<&str> {
        let prompts = &self.permissions.prompts;
        if writes {
            prompts.resolved_write_edit.as_deref()
        } else {
            prompts.resolved_tool_call.as_deref()
        }
    }
    /// How long one safety review may take, and how long on top of that it may
    /// wait for model slots.
    pub fn review_times(&self) -> (std::time::Duration, std::time::Duration) {
        let secs = std::time::Duration::from_secs;
        (
            secs(self.permissions.review_timeout_secs),
            secs(self.permissions.review_slot_wait_secs),
        )
    }
    /// The global reviewer guidance text, inline or read from its file at load.
    pub fn reviewer_guidance(&self) -> Option<&str> {
        self.permissions.resolved_reviewer_guidance.as_deref()
    }
    /// The configured automatic safety model (`permissions.autoModel`), if set.
    pub fn auto_safety_model(&self) -> Option<&str> {
        self.permissions.auto_model.as_deref()
    }
    /// Resolve effective settings for one built-in external harness.
    pub fn resolve_harness(&self, kind: HarnessKind) -> ResolvedHarnessConfig {
        self.harnesses.resolve(kind)
    }
    /// Resolve effective settings for a built-in or custom external harness by name.
    pub fn resolve_harness_by_name(&self, name: &str) -> Option<ResolvedHarnessConfig> {
        self.harnesses.resolve_name(name)
    }
    /// Whether external harnesses are globally enabled in config (`harnesses.enabled`).
    pub fn are_harnesses_globally_enabled(&self) -> bool {
        self.harnesses.is_globally_enabled()
    }
    /// Whether the given built-in external harness is enabled.
    pub fn is_harness_enabled(&self, kind: HarnessKind) -> bool {
        self.harnesses.is_enabled(kind)
    }
    /// Whether the given built-in or custom external harness is enabled.
    pub fn is_harness_name_enabled(&self, name: &str) -> bool {
        self.harnesses.is_name_enabled(name)
    }
    /// All built-in external harnesses currently enabled in config.
    pub fn enabled_harnesses(&self) -> Vec<HarnessKind> {
        self.harnesses.enabled_kinds()
    }
    /// All known harness names (built-in + configured custom ACP harnesses).
    pub fn all_harness_names(&self) -> Vec<String> {
        self.harnesses.all_names()
    }
    /// All currently enabled harness names (built-in + custom).
    pub fn enabled_harness_names(&self) -> Vec<String> {
        self.harnesses.enabled_names()
    }
    /// Resolved settings for every known harness (built-in + custom).
    pub fn resolved_harnesses(&self) -> Vec<ResolvedHarnessConfig> {
        self.harnesses
            .all_names()
            .into_iter()
            .filter_map(|name| self.harnesses.resolve_name(&name))
            .collect()
    }
    /// Hint `did you mean harness:<name>/<model>?` when `id` is a bare
    /// `<harness>/<model>` referencing a known external harness.
    pub fn bare_harness_model_hint(&self, id: &str) -> Option<String> {
        self.harnesses.bare_model_hint(id)
    }
    /// Read-only access to the harnesses configuration.
    pub fn harnesses_config(&self) -> &HarnessesConfig {
        &self.harnesses
    }
    /// Mutable access to the harnesses configuration.
    pub fn harnesses_config_mut(&mut self) -> &mut HarnessesConfig {
        &mut self.harnesses
    }
    /// Whether sharing cockpit-code MCP servers with child external harnesses is enabled.
    pub fn is_mcp_sharing_enabled(&self) -> bool {
        self.mcp_sharing.is_enabled()
    }
    /// Set or replace an override entry under `harnesses.<name>`.
    pub fn set_harness_override(&mut self, name: impl Into<String>, override_cfg: HarnessOverride) {
        self.harnesses.set_override(name, override_cfg);
    }
    /// The limits `config.json` must respect beyond its schema.
    fn validate(&self) -> Result<()> {
        if self.lsp.after_write_ms == 0 {
            return Err(ConfigError::Invalid(
                "lsp.afterWriteMs must be positive".into(),
            ));
        }
        if !(1..=120).contains(&self.skills.suggest_timeout_secs) {
            return Err(ConfigError::Invalid(
                "skills.suggestTimeoutSecs must be 1–120".into(),
            ));
        }
        if !(1..=5).contains(&self.guidance.max_items) {
            return Err(ConfigError::Invalid("guidance.maxItems must be 1–5".into()));
        }
        if !(1..=3600).contains(&self.permissions.review_timeout_secs) {
            return Err(ConfigError::Invalid(
                "permissions.reviewTimeoutSecs must be 1–3600".into(),
            ));
        }
        if !(1..=3600).contains(&self.permissions.review_slot_wait_secs) {
            return Err(ConfigError::Invalid(
                "permissions.reviewSlotWaitSecs must be 1–3600".into(),
            ));
        }
        validate_web(&self.web)?;
        self.helper_models.validate()?;
        self.assets.validate()?;
        self.harnesses.validate()?;
        if self.generate.max_output_bytes == 0 {
            return Err(ConfigError::Invalid(
                "generate.maxOutputBytes must be positive".into(),
            ));
        }
        Ok(())
    }
    /// The prompt files this configuration reads, resolved against `root`.
    /// Reviewer guidance counts only when it names an existing file.
    fn prompt_files(&self, root: &Path) -> Vec<PathBuf> {
        let mut paths: Vec<PathBuf> = [
            self.system_prompt.as_ref(),
            self.permissions.prompts.tool_call.as_ref(),
            self.permissions.prompts.write_edit.as_ref(),
        ]
        .into_iter()
        .flatten()
        .map(|path| prompt_path(root, path))
        .collect();
        if let Some(raw) = &self.permissions.reviewer_guidance {
            let path = prompt_path(root, Path::new(raw));
            if path.is_file() {
                paths.push(path);
            }
        }
        paths
    }
    /// Read the prompt files into their resolved texts; `system.md` is the
    /// default system prompt.
    fn resolve_prompts(&mut self, root: &Path) -> Result<()> {
        if self.system_prompt.is_none() && root.join("system.md").exists() {
            self.system_prompt = Some(PathBuf::from("system.md"));
        }
        if let Some(path) = &self.system_prompt {
            let (path, text) = read_prompt(root, path)?;
            self.system_prompt = Some(path);
            self.resolved_system_prompt = Some(text);
        }
        if let Some(raw) = &self.permissions.reviewer_guidance {
            let path = prompt_path(root, Path::new(raw));
            self.permissions.resolved_reviewer_guidance = Some(
                if path.is_file()
                    || (!raw.contains('\n')
                        && (raw.ends_with(".md") || raw.starts_with("./") || raw.starts_with('/')))
                {
                    read_prompt(root, Path::new(raw))?.1
                } else {
                    raw.clone()
                },
            );
        }
        let prompts = &mut self.permissions.prompts;
        if let Some(path) = &prompts.tool_call {
            let (path, text) = read_prompt(root, path)?;
            prompts.tool_call = Some(path);
            prompts.resolved_tool_call = Some(text);
        }
        if let Some(path) = &prompts.write_edit {
            let (path, text) = read_prompt(root, path)?;
            prompts.write_edit = Some(path);
            prompts.resolved_write_edit = Some(text);
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum ProviderType {
    Anthropic,
    OpenaiChat,
    OpenaiResponses,
    Command,
}
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum PromptCaching {
    #[default]
    Auto,
    #[serde(rename = "1h")]
    OneHour,
    Off,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Timeouts {
    pub first_token_secs: u64,
    pub idle_secs: u64,
}
impl Default for Timeouts {
    fn default() -> Self {
        Self {
            first_token_secs: first_timeout(),
            idle_secs: idle_timeout(),
        }
    }
}
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct Reasoning {
    pub efforts: Vec<String>,
    pub default: Option<String>,
    #[serde(default)]
    pub normalized: BTreeMap<String, String>,
    /// Optional manual thinking budgets, keyed by vendor effort name.
    #[serde(default)]
    pub budgets: BTreeMap<String, u64>,
}
impl Reasoning {
    pub fn resolve(&self, requested: Option<&str>) -> Result<Option<String>> {
        let Some(effort) = requested.or(self.default.as_deref()) else {
            return Ok(None);
        };
        let vendor = if requested.is_none() {
            // Config defaults are vendor names; normalization applies to requested common names.
            effort
        } else {
            self.normalized
                .get(effort)
                .map(String::as_str)
                .unwrap_or(effort)
        };
        if !self.efforts.iter().any(|e| e == vendor) {
            return Err(ConfigError::Invalid(format!(
                "unsupported effort {effort}; supported: {}",
                self.efforts.join(", ")
            )));
        }
        Ok(Some(vendor.into()))
    }
}
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Modality {
    Text,
    Image,
    Video,
    Audio,
    Pdf,
}
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Capabilities {
    /// The original media modalities. Generic file support is in `file_input`.
    pub input: Vec<Modality>,
    /// Serialized as `"file"` in capabilities.input, never as a separate field.
    pub file_input: bool,
    pub output: Vec<Modality>,
    pub tools: bool,
    /// A request may end with an assistant message for the model to continue.
    pub assistant_prefill: bool,
}
// Keep the existing Modality enum exhaustive for frontend consumers. Generic
// files are an input capability, not a generated-media/output modality.
#[derive(Default, Serialize, Deserialize)]
#[serde(default)]
struct CapabilitiesJson {
    input: Vec<String>,
    output: Vec<Modality>,
    tools: bool,
    #[serde(
        rename = "assistantPrefill",
        skip_serializing_if = "std::ops::Not::not"
    )]
    assistant_prefill: bool,
}
impl Serialize for Capabilities {
    fn serialize<S: serde::Serializer>(
        &self,
        serializer: S,
    ) -> std::result::Result<S::Ok, S::Error> {
        let mut input = self
            .input
            .iter()
            .map(|m| {
                serde_json::to_value(m)
                    .unwrap()
                    .as_str()
                    .unwrap()
                    .to_owned()
            })
            .collect::<Vec<_>>();
        if self.file_input {
            input.push("file".into());
        }
        CapabilitiesJson {
            input,
            output: self.output.clone(),
            tools: self.tools,
            assistant_prefill: self.assistant_prefill,
        }
        .serialize(serializer)
    }
}
impl<'de> Deserialize<'de> for Capabilities {
    fn deserialize<D: serde::Deserializer<'de>>(
        deserializer: D,
    ) -> std::result::Result<Self, D::Error> {
        let raw = CapabilitiesJson::deserialize(deserializer)?;
        let mut input = Vec::new();
        let mut file_input = false;
        for kind in raw.input {
            if kind == "file" {
                file_input = true;
            } else {
                input.push(
                    serde_json::from_value(serde_json::Value::String(kind))
                        .map_err(serde::de::Error::custom)?,
                );
            }
        }
        Ok(Self {
            input,
            file_input,
            output: raw.output,
            tools: raw.tools,
            assistant_prefill: raw.assistant_prefill,
        })
    }
}
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Cost {
    pub input_per_m_tok: Option<f64>,
    pub output_per_m_tok: Option<f64>,
    pub cache_read_per_m_tok: Option<f64>,
    pub cache_write_per_m_tok: Option<f64>,
}
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "lowercase")]
pub enum Billing {
    #[default]
    Usage,
    Subscription,
}
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum ThinkingMode {
    Adaptive,
    Manual,
    None,
}
#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum PriorThinking {
    #[default]
    Keep,
    Drop,
    Summarize,
}
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum CostUnit {
    Usd,
    UsdMicros,
}
impl CostUnit {
    pub fn dollars(self, value: f64) -> Option<f64> {
        let value = match self {
            Self::Usd => value,
            Self::UsdMicros => value / 1_000_000.0,
        };
        (value.is_finite() && value >= 0.0).then_some(value)
    }
}
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(tag = "from", rename_all = "lowercase")]
pub enum ReportedCost {
    Body { pointer: String, unit: CostUnit },
    Header { name: String, unit: CostUnit },
}
impl ReportedCost {
    fn validate(&self) -> Result<()> {
        match self {
            Self::Body { pointer, .. } if !pointer.is_empty() && !pointer.starts_with('/') => Err(
                ConfigError::Invalid("reportedCost pointer must be a JSON pointer".into()),
            ),
            Self::Header { name, .. }
                if name.is_empty()
                    || !name
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&b)) =>
            {
                Err(ConfigError::Invalid(
                    "invalid reportedCost header name".into(),
                ))
            }
            _ => Ok(()),
        }
    }
}
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ModelConfig {
    /// Ordered backup refs, tried for the current turn only.
    #[serde(default)]
    pub fallback: Vec<String>,
    pub lsp: Option<lsp::LspOverrides>,
    #[serde(default)]
    pub assets: Assets,
    #[serde(default)]
    pub tools: tools::Settings,
    pub autocompact_at_idle: Option<u64>,
    pub autocompact_at_idle_min_percent: Option<u64>,
    pub model_prompt: Option<String>,
    pub model_reminder: Option<String>,
    pub model_reminder_turns: Option<u64>,
    pub cache_ttl_secs: Option<u64>,
    pub cold_resume_min_tokens: Option<u64>,
    pub max_concurrent_contexts: Option<usize>,
    #[serde(rename = "type")]
    pub kind: Option<ProviderType>,
    pub thinking: Option<ThinkingMode>,
    #[serde(default)]
    pub prior_thinking: PriorThinking,
    pub thinking_summary_model: Option<String>,
    #[serde(default)]
    pub text_tool_recovery: bool,
    pub reported_cost: Option<ReportedCost>,
    pub strict_tools: Option<bool>,
    pub label: Option<String>,
    #[serde(default)]
    pub description: String,
    pub context_window: Option<u64>,
    pub max_output_tokens: Option<u64>,
    #[serde(default)]
    pub reasoning: Reasoning,
    #[serde(default)]
    pub capabilities: Capabilities,
    pub allow_in_subagents: Option<bool>,
    pub cost: Option<Cost>,
    #[serde(default)]
    pub benchmarks: BTreeMap<String, f64>,
    #[serde(default)]
    pub billing: Billing,
    pub compact_at: Option<f64>,
    /// Root notice only; a fraction of its context window (default .75).
    pub root_compact_suggest_at: Option<f64>,
    #[serde(default = "one")]
    pub self_evaluate_writes: usize,
    #[serde(default)]
    pub variation_focuses: Vec<String>,
    /// Media models only: how `generate` asks for an image.
    #[serde(default)]
    pub image_request: ImageRequest,
    /// Media models only: escape hatch; JSON merged last into the `generate`
    /// request body (its keys override the `imageRequest` defaults).
    pub generate_params: Option<serde_json::Value>,
}
/// `generate` image request style for a media model.
#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum ImageRequest {
    /// `{"modalities": ["image", "text"]}`: models with native image output
    /// (OpenRouter's form).
    #[default]
    Modalities,
    /// `{"tools": [{"type": "image_generation"}]}`: OpenAI's hosted image tool.
    Tool,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Discovery {
    pub argv: Vec<String>,
    pub ttl_secs: Option<u64>,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UsageCommand {
    pub argv: Vec<String>,
    pub ttl_secs: Option<u64>,
}
#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum BudgetPeriod {
    Day,
    Week,
    Month,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Budget {
    pub usd: f64,
    pub period: BudgetPeriod,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CommandConfig {
    pub argv: Vec<String>,
    pub stdin: Option<String>,
    pub cwd: Option<String>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    pub output: Option<String>,
    pub history: Option<String>,
    pub timeout_secs: Option<u64>,
    pub discover: Option<Discovery>,
    /// Protocol features the helper implements; absent = the discovery document's.
    pub features: Option<Vec<String>>,
    /// The discovery document's `features` (never read from the provider file).
    #[serde(skip)]
    pub discovered_features: Vec<String>,
}

/// Expanded credentials have no Serialize or Debug implementation.
#[derive(Clone)]
pub struct ResolvedCommand {
    pub argv: Vec<String>,
    pub stdin: Option<String>,
    pub cwd: Option<String>,
    pub env: BTreeMap<String, String>,
    pub output: Option<String>,
    pub history: Option<String>,
    pub timeout_secs: Option<u64>,
    pub discover_argv: Option<Vec<String>>,
    /// Credential values substituted from environment references, for diagnostic redaction.
    pub redaction_values: Vec<String>,
    pub features: Vec<String>,
}
#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Provider {
    #[serde(default)]
    pub tools: tools::Settings,
    pub root_compact_suggest_at: Option<f64>,
    pub autocompact_at_idle: Option<u64>,
    pub autocompact_at_idle_min_percent: Option<u64>,
    pub model_prompt: Option<String>,
    pub model_reminder: Option<String>,
    pub model_reminder_turns: Option<u64>,
    pub cache_ttl_secs: Option<u64>,
    pub cold_resume_min_tokens: Option<u64>,
    pub max_concurrent_contexts: Option<usize>,
    #[serde(rename = "type")]
    pub kind: ProviderType,
    pub label: Option<String>,
    pub base_url: Option<String>,
    pub auth: Option<ProviderAuth>,
    #[serde(skip)]
    resolved_login: Option<(String, PathBuf)>,
    #[serde(default)]
    pub headers: BTreeMap<String, String>,
    #[serde(default = "yes")]
    pub enabled: bool,
    #[serde(default = "yes")]
    pub allow_in_subagents: bool,
    #[serde(default)]
    pub prompt_caching: PromptCaching,
    #[serde(default)]
    pub timeouts: Timeouts,
    #[serde(default)]
    pub models: BTreeMap<String, ModelConfig>,
    pub command: Option<CommandConfig>,
    pub reported_cost: Option<ReportedCost>,
    pub strict_tools: Option<bool>,
    pub usage: Option<UsageCommand>,
    pub budget: Option<Budget>,
    #[serde(skip)]
    resolved_usage_argv: Option<Vec<String>>,
    #[serde(skip)]
    resolved_url: Option<String>,
    #[serde(skip)]
    resolved_headers: BTreeMap<String, String>,
    /// Values of credential-named variables in `baseUrl` and `headers`.
    #[serde(skip)]
    connection_secrets: Vec<String>,
    #[serde(skip)]
    resolved_command: Option<ResolvedCommand>,
}
fn merge_provider_models(base: &mut serde_json::Value, overrides: &serde_json::Value) {
    if let (Some(base), Some(overrides)) = (base.as_object_mut(), overrides.as_object()) {
        for (key, value) in overrides {
            if let Some(old) = base.get_mut(key) {
                merge_provider_models(old, value);
            } else {
                base.insert(key.clone(), value.clone());
            }
        }
    } else {
        *base = overrides.clone();
    }
}

impl Provider {
    pub fn login(&self) -> Option<LoginRef> {
        let (id, data) = self.resolved_login.as_ref()?;
        Some(LoginRef::new(id.clone(), data.clone(), self.auth.clone()?))
    }
    fn bind_login(&mut self, id: &str, data: &Path) {
        self.resolved_login = self.auth.as_ref().map(|_| (id.to_owned(), data.to_owned()));
    }
    pub fn connection_url(&self) -> Option<&str> {
        self.resolved_url.as_deref()
    }
    pub fn connection_headers(&self) -> &BTreeMap<String, String> {
        &self.resolved_headers
    }
    /// What credential-named variables put into `baseUrl` and `headers`, for
    /// diagnostics to redact wherever it lands (a URL path, say).
    pub fn connection_secrets(&self) -> &[String] {
        &self.connection_secrets
    }
    pub fn connection_command(&self) -> Option<&ResolvedCommand> {
        self.resolved_command.as_ref()
    }
    pub fn usage_argv(&self) -> Option<&[String]> {
        self.resolved_usage_argv.as_deref()
    }
    pub fn strict_tools(&self, model: &ModelConfig) -> bool {
        model
            .strict_tools
            .or(self.strict_tools)
            .unwrap_or(model.kind.unwrap_or(self.kind) == ProviderType::OpenaiResponses)
    }
    /// Overlay the provider's tool overrides, then those of its model `model`, onto `out`.
    fn overlay_tool_overrides(&self, model: &str, out: &mut BTreeMap<String, tools::ToolOverride>) {
        for layer in [
            Some(&self.tools.overrides),
            self.models.get(model).map(|c| &c.tools.overrides),
        ]
        .into_iter()
        .flatten()
        {
            for (name, config) in layer {
                out.entry(name.clone()).or_default().overlay(config);
            }
        }
    }
    /// The tool profile of `model`, else of this provider, else `global`.
    fn tool_profile(&self, model: Option<&ModelConfig>, global: tools::Profile) -> tools::Profile {
        let inherited = self.tools.profile.unwrap_or(global);
        model.map_or(inherited, |m| m.tools.profile.unwrap_or(inherited))
    }
    /// Where `model`'s responses report their cost: its own locator, else the provider's.
    pub fn reported_cost<'a>(&'a self, model: &'a ModelConfig) -> Option<&'a ReportedCost> {
        model.reported_cost.as_ref().or(self.reported_cost.as_ref())
    }
    fn model(&self, id: &str) -> Option<&ModelConfig> {
        self.models.get(id)
    }
    /// The configured and discovered models, by ID.
    fn models(&self) -> impl Iterator<Item = (&String, &ModelConfig)> {
        self.models.iter()
    }
    /// Every model is billed by subscription (and there is at least one).
    pub fn is_subscription(&self) -> bool {
        !self.models.is_empty()
            && self
                .models
                .values()
                .all(|m| matches!(m.billing, Billing::Subscription))
    }
    /// The command that lists this provider's models, if it discovers them.
    pub fn discovery(&self) -> Option<&Discovery> {
        self.command.as_ref().and_then(|c| c.discover.as_ref())
    }
    /// Whether the provider has a command block (it runs or discovers through an adapter).
    pub fn has_command(&self) -> bool {
        self.command.is_some()
    }
    /// Whether `model` runs as a command that is only given the latest turn
    /// (`history: latest`), so the harness cannot know its context use.
    pub fn latest_history_only(&self, model: &ModelConfig) -> bool {
        model.kind.unwrap_or(self.kind) == ProviderType::Command
            && self
                .command
                .as_ref()
                .is_some_and(|c| c.history.as_deref() == Some("latest"))
    }
    /// Whether `model` runs as a command that answers in plain text (the default output).
    pub fn text_command(&self, model: &ModelConfig) -> bool {
        model.kind.unwrap_or(self.kind) == ProviderType::Command
            && self
                .command
                .as_ref()
                .is_some_and(|c| c.output.as_deref().unwrap_or("text") == "text")
    }
    /// The resolved environment of the provider's command, shared by its usage command.
    pub fn command_env(&self) -> Option<&BTreeMap<String, String>> {
        self.resolved_command.as_ref().map(|c| &c.env)
    }
    /// This provider as `model` runs it: the model's dialect wins.
    pub fn for_model(mut self, model: &ModelConfig) -> Self {
        self.kind = model.kind.unwrap_or(self.kind);
        self
    }
    /// A copy that caches prompts as a frozen model did when it was chosen.
    pub fn with_caching(&self, caching: PromptCaching) -> Self {
        let mut provider = self.clone();
        provider.prompt_caching = caching;
        provider
    }
    /// How long a usage reading stays fresh (`usage.ttlSecs`, 300 by
    /// default); `None` when no usage command reports this provider's quota.
    pub fn usage_ttl_secs(&self) -> Option<u64> {
        self.usage.as_ref().map(|u| u.ttl_secs.unwrap_or(300))
    }
    /// The soft spending budget, if one is set.
    pub fn budget(&self) -> Option<Budget> {
        self.budget.clone()
    }
    /// The provider file `source` with the models of the discovery document
    /// `value`; the file's own models override them field by field.
    fn with_discovered_models(source: &Path, value: &serde_json::Value) -> Result<Provider> {
        let mut raw: serde_json::Value = parse(source)?;
        let mut models = value["models"].clone();
        if raw["models"].is_object() {
            merge_provider_models(&mut models, &raw["models"]);
        }
        raw["models"] = models;
        let mut next: Provider = serde_json::from_value(raw)
            .map_err(|_| ConfigError::Invalid("invalid discovered model schema".into()))?;
        // The helper names its features (unknown or malformed ones count as
        // none); a provider file's `command.features` overrides them.
        if let Some(command) = next.command.as_mut() {
            command.discovered_features =
                serde_json::from_value(value["features"].clone()).unwrap_or_default();
        }
        next.resolve()?;
        Ok(next)
    }
    /// Expand `baseUrl` and `headers`, keeping what credential-named
    /// variables put into them (see `connection_secrets`).
    fn resolve_connection(&mut self, mut lookup: impl FnMut(&str) -> Result<String>) -> Result<()> {
        let mut secrets = Vec::new();
        let mut expand = |s: &str| expand_command_with(s, &mut secrets, &mut lookup);
        self.resolved_url = self.base_url.as_deref().map(&mut expand).transpose()?;
        self.resolved_headers = self
            .headers
            .iter()
            .map(|(name, value)| Ok((name.clone(), expand(value)?)))
            .collect::<Result<_>>()?;
        self.connection_secrets = secrets;
        Ok(())
    }
    fn resolve(&mut self) -> Result<()> {
        login::validate_kind(
            self.auth.is_some(),
            self.kind == ProviderType::Command
                || self
                    .models
                    .values()
                    .any(|m| m.kind == Some(ProviderType::Command)),
        )
        .map_err(ConfigError::Invalid)?;
        if self
            .budget
            .as_ref()
            .is_some_and(|b| !b.usd.is_finite() || b.usd <= 0.0)
        {
            return Err(ConfigError::Invalid(
                "budget.usd must be positive and finite".into(),
            ));
        }
        login::validate_headers(
            self.auth.is_some(),
            self.headers
                .keys()
                .any(|key| key.eq_ignore_ascii_case("authorization")),
        )
        .map_err(ConfigError::Invalid)?;
        if self.auth.is_some()
            && self
                .headers
                .keys()
                .any(|key| key.eq_ignore_ascii_case("host"))
        {
            return Err(ConfigError::Invalid(
                "remove the Host header: the wsmp login requires the confirmed origin".into(),
            ));
        }
        self.resolved_usage_argv = self
            .usage
            .as_ref()
            .map(|u| {
                if u.argv.is_empty() || u.argv[0].is_empty() {
                    return Err(ConfigError::Invalid(
                        "usage.argv must name an executable".into(),
                    ));
                }
                u.argv.iter().map(|s| expand(s)).collect::<Result<Vec<_>>>()
            })
            .transpose()?;
        if self.max_concurrent_contexts == Some(0)
            || self
                .models
                .values()
                .any(|m| m.max_concurrent_contexts == Some(0))
        {
            return Err(ConfigError::Invalid(
                "maxConcurrentContexts must be positive".into(),
            ));
        }
        if self.kind == ProviderType::Command
            || self
                .models
                .values()
                .any(|m| m.kind == Some(ProviderType::Command))
        {
            let c = self.command.as_ref().ok_or_else(|| {
                ConfigError::Invalid("command provider requires command block".into())
            })?;
            if c.argv.is_empty()
                || c.argv[0].is_empty()
                || c.timeout_secs == Some(0)
                || c.output
                    .as_deref()
                    .is_some_and(|s| !["text", "jsonl"].contains(&s))
                || c.history
                    .as_deref()
                    .is_some_and(|s| !["full", "latest"].contains(&s))
                || c.discover.as_ref().is_some_and(|d| d.argv.is_empty())
            {
                return Err(ConfigError::Invalid(
                    "invalid command argv, output, history, discovery or timeout".into(),
                ));
            }
        }
        self.resolve_connection(|name| {
            env::var(name).map_err(|_| ConfigError::MissingVariable(name.into()))
        })?;
        login::validate_origin(self.auth.as_ref(), self.resolved_url.as_deref())
            .map_err(ConfigError::Invalid)?;

        self.resolved_command = self
            .command
            .as_ref()
            .map(|c| -> Result<_> {
                let mut redaction_values = Vec::new();
                let mut expand = |s: &str| {
                    expand_command_with(s, &mut redaction_values, |name| {
                        env::var(name).map_err(|_| ConfigError::MissingVariable(name.into()))
                    })
                };
                Ok(ResolvedCommand {
                    argv: c.argv.iter().map(|s| expand(s)).collect::<Result<_>>()?,
                    stdin: c.stdin.as_deref().map(&mut expand).transpose()?,
                    cwd: c.cwd.as_deref().map(&mut expand).transpose()?,
                    env: c
                        .env
                        .iter()
                        .map(|(name, value)| Ok((name.clone(), expand(value)?)))
                        .collect::<Result<_>>()?,
                    output: c.output.clone(),
                    history: c.history.clone(),
                    timeout_secs: c.timeout_secs,
                    discover_argv: c
                        .discover
                        .as_ref()
                        .map(|d| d.argv.iter().map(|s| expand(s)).collect::<Result<Vec<_>>>())
                        .transpose()?,
                    redaction_values,
                    features: (c.features.clone()).unwrap_or_else(|| c.discovered_features.clone()),
                })
            })
            .transpose()?;
        if let Some(locator) = &self.reported_cost {
            locator.validate()?;
        }
        if self.kind != ProviderType::Command && self.resolved_url.is_none() {
            return Err(ConfigError::Invalid(
                "HTTP provider requires baseUrl".into(),
            ));
        }
        if self.timeouts.first_token_secs == 0 || self.timeouts.idle_secs == 0 {
            return Err(ConfigError::Invalid("timeouts must be positive".into()));
        }
        for model in self.models.values_mut() {
            model.assets.validate()?;
            model.model_prompt = model.model_prompt.clone().or(self.model_prompt.clone());
            model.model_reminder = model.model_reminder.clone().or(self.model_reminder.clone());
            model.model_reminder_turns = model
                .model_reminder_turns
                .or(self.model_reminder_turns)
                .or(Some(10));
            if model
                .lsp
                .as_ref()
                .is_some_and(|lsp| lsp.after_write_ms == Some(0))
            {
                return Err(ConfigError::Invalid(
                    "model lsp.afterWriteMs must be positive".into(),
                ));
            }
            if model.fallback.iter().any(|r| {
                r.split_once('/')
                    .is_none_or(|(p, m)| p.is_empty() || m.is_empty())
            }) {
                return Err(ConfigError::Invalid(
                    "model fallback entries must be provider/model refs".into(),
                ));
            }
            if model.model_reminder_turns == Some(0) {
                return Err(ConfigError::Invalid(
                    "modelReminderTurns must be positive".into(),
                ));
            }
            model.root_compact_suggest_at = model
                .root_compact_suggest_at
                .or(self.root_compact_suggest_at)
                .or(Some(0.75));
            model.autocompact_at_idle = model.autocompact_at_idle.or(self.autocompact_at_idle);
            model.autocompact_at_idle_min_percent = model
                .autocompact_at_idle_min_percent
                .or(self.autocompact_at_idle_min_percent)
                .or(Some(30));
            model.cold_resume_min_tokens = model
                .cold_resume_min_tokens
                .or(self.cold_resume_min_tokens)
                .or(Some(20000));
            model.cache_ttl_secs = model.cache_ttl_secs.or(self.cache_ttl_secs).or(Some(300));
            if model.autocompact_at_idle == Some(0)
                || model.cache_ttl_secs == Some(0)
                || model
                    .autocompact_at_idle_min_percent
                    .is_some_and(|p| p > 100)
            {
                return Err(ConfigError::Invalid(
                    "idle compaction/cache TTL must be positive; minimum percent must be 0..100"
                        .into(),
                ));
            }
        }
        for (model_id, model) in &self.models {
            model.reasoning.resolve(None)?;
            let dialect = model.kind.unwrap_or(self.kind);
            if dialect == ProviderType::Command
                && matches!(
                    model.reported_cost.as_ref().or(self.reported_cost.as_ref()),
                    Some(ReportedCost::Header { .. })
                )
            {
                return Err(ConfigError::Invalid(
                    "command reportedCost requires a body locator".into(),
                ));
            }
            let protected_chat = model_id.to_ascii_lowercase().contains("deepseek")
                || self.resolved_url.as_deref().is_some_and(|url| {
                    url.contains("deepseek.com") || url.contains("openrouter.ai")
                });
            if model.prior_thinking != PriorThinking::Keep
                && (matches!(
                    dialect,
                    ProviderType::Anthropic | ProviderType::OpenaiResponses
                ) || (dialect == ProviderType::OpenaiChat && protected_chat))
            {
                return Err(ConfigError::Invalid("priorThinking must be keep for signed/encrypted reasoning and providers requiring complete reasoning replay (Anthropic, Responses, DeepSeek and OpenRouter)".into()));
            }
            if model.thinking_summary_model.as_deref().is_some_and(|id| {
                id.split_once('/')
                    .is_none_or(|(p, m)| p.is_empty() || m.is_empty())
            }) {
                return Err(ConfigError::Invalid(
                    "thinkingSummaryModel must be provider/model".into(),
                ));
            }
            if model.self_evaluate_writes == 0 {
                return Err(ConfigError::Invalid(
                    "selfEvaluateWrites must be positive".into(),
                ));
            }
            if let Some(locator) = &model.reported_cost {
                locator.validate()?;
            }
            if model.compact_at.is_some_and(|n| !(0.0..=1.0).contains(&n)) {
                return Err(ConfigError::Invalid("compactAt must be in 0..1".into()));
            }
            if model
                .root_compact_suggest_at
                .is_some_and(|n| !n.is_finite() || n <= 0.0 || n > 1.0)
            {
                return Err(ConfigError::Invalid(
                    "rootCompactSuggestAt must be in (0,1]".into(),
                ));
            }
            if let Some(c) = &model.cost {
                for rate in [
                    c.input_per_m_tok,
                    c.output_per_m_tok,
                    c.cache_read_per_m_tok,
                    c.cache_write_per_m_tok,
                ]
                .into_iter()
                .flatten()
                {
                    if !rate.is_finite() || rate < 0.0 {
                        return Err(ConfigError::Invalid(
                            "cost rates must be finite and nonnegative".into(),
                        ));
                    }
                }
            }
        }
        Ok(())
    }
}
#[derive(Clone, Debug, Default)]
pub struct ModelToggles {
    pub disabled_providers: BTreeSet<String>,
    pub disabled_models: BTreeSet<String>,
}
pub fn subagent_eligible(
    provider_id: &str,
    model_id: &str,
    provider: &Provider,
    model: &ModelConfig,
    toggles: &ModelToggles,
) -> bool {
    provider.enabled
        && provider.allow_in_subagents
        && model.allow_in_subagents != Some(false)
        && model.capabilities.output == [Modality::Text]
        && !toggles.disabled_providers.contains(provider_id)
        && !toggles
            .disabled_models
            .contains(&format!("{provider_id}/{model_id}"))
}

/// One consistent version of the loaded configuration.
#[derive(Clone, Default)]
struct Snapshot {
    tools: BTreeMap<String, tools::ToolOverride>,
    config: Config,
    providers: BTreeMap<String, Provider>,
    mcps: BTreeMap<String, Mcp>,
    /// Discovery failures keyed by provider ID. Static models remain available.
    discovery_errors: BTreeMap<String, discovery::DiscoveryError>,
    /// Provider and MCP files that failed to parse or resolve; they are skipped
    /// so one bad file does not hide the others. `config.json` errors stay fatal.
    errors: Vec<String>,
}
type Stamp = BTreeMap<PathBuf, (SystemTime, u64)>;
/// The loaded configuration and the directories it comes from. Reloads are
/// transactional: readers always see one consistent version.
#[derive(Clone)]
pub struct ConfigStore {
    directories: Directories,
    snapshot: Arc<Snapshot>,
    stamp: Stamp,
}
impl ConfigStore {
    /// Load static configuration and the last discovered models, however old,
    /// without running commands.
    pub fn load(directories: Directories) -> Result<Self> {
        let (mut snapshot, stamp) = load_with_directories(&directories)?;
        discovery::enrich(&mut snapshot, &directories, &BTreeSet::new(), false);
        Ok(Self {
            directories,
            snapshot: Arc::new(snapshot),
            stamp,
        })
    }
    pub fn refresh_discovery(&mut self, provider: &str) -> Result<()> {
        self.refresh_discovery_many([provider])
    }
    /// Refresh only this provider: when it is due, or always with `force`.
    /// Other command providers never delay a request for this provider.
    /// `cancelled` is polled while the command runs.
    pub fn refresh_discovery_provider(
        &mut self,
        provider: &str,
        force: bool,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<()> {
        let (mut snapshot, stamp) = load_with_directories(&self.directories)?;
        let refresh = force.then(|| provider.to_owned()).into_iter().collect();
        discovery::enrich_selected(
            &mut snapshot,
            &self.directories,
            &refresh,
            true,
            Some(provider),
            cancelled,
        );
        self.snapshot = Arc::new(snapshot);
        self.stamp = stamp;
        Ok(())
    }
    /// Reload once and force each selected provider at most once. Failures are
    /// available through [`Self::discovery_error`]; config.json errors stay fatal.
    pub fn refresh_discovery_many<I, S>(&mut self, providers: I) -> Result<()>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        let providers = providers
            .into_iter()
            .map(|p| p.as_ref().to_owned())
            .collect();
        let (mut snapshot, stamp) = load_with_directories(&self.directories)?;
        discovery::enrich(&mut snapshot, &self.directories, &providers, true);
        self.snapshot = Arc::new(snapshot);
        self.stamp = stamp;
        Ok(())
    }
    /// Take `provider` and its discovery outcome from `newer`, a store that
    /// just refreshed it; everything else stays as it is.
    pub fn adopt_discovery(&mut self, newer: &ConfigStore, provider: &str) {
        let snapshot = Arc::make_mut(&mut self.snapshot);
        if let Some(next) = newer.snapshot.providers.get(provider) {
            snapshot.providers.insert(provider.to_owned(), next.clone());
        }
        snapshot.discovery_errors.remove(provider);
        if let Some(error) = newer.snapshot.discovery_errors.get(provider) {
            snapshot
                .discovery_errors
                .insert(provider.to_owned(), error.clone());
        }
    }
    /// Transactional: a failed reload preserves the last valid snapshot. Call at turn boundaries.
    pub fn reload_if_changed(&mut self) -> Result<bool> {
        let unchanged = stamps(&self.directories.config)? == self.stamp;
        if unchanged
            && !self
                .snapshot
                .providers
                .values()
                .any(|p| p.discovery().is_some())
        {
            return Ok(false);
        }
        let (mut snapshot, stamp) = load_with_directories(&self.directories)?;
        discovery::enrich(&mut snapshot, &self.directories, &BTreeSet::new(), false);
        let old = std::mem::replace(
            self,
            Self {
                directories: self.directories.clone(),
                snapshot: Arc::new(snapshot),
                stamp,
            },
        );
        self.adopt_failures(&old);
        Ok(true)
    }
    /// Both stores hold the same loaded version, unchanged since one was
    /// cloned from the other.
    pub fn same_version(&self, other: &ConfigStore) -> bool {
        Arc::ptr_eq(&self.snapshot, &other.snapshot)
    }
    /// The directories this store loads from (config, data and cache), also
    /// to open another store later.
    pub fn directories(&self) -> Directories {
        self.directories.clone()
    }
    /// The effective `config.json`, with its prompt files resolved.
    pub fn config(&self) -> &Config {
        &self.snapshot.config
    }
    /// The system prompt file: the configured one, else `system.md` in the
    /// config directory (which need not exist).
    pub fn system_prompt_path(&self) -> PathBuf {
        self.snapshot
            .config
            .system_prompt
            .clone()
            .unwrap_or_else(|| self.directories.config.join("system.md"))
    }
    pub fn provider(&self, id: &str) -> Option<&Provider> {
        self.snapshot.providers.get(id)
    }
    /// Every loaded provider, enabled or not, by ID.
    pub fn providers(&self) -> impl Iterator<Item = (&String, &Provider)> {
        self.snapshot.providers.iter()
    }
    /// A model by its `provider/model` reference, with its provider.
    pub fn model(&self, id: &str) -> Option<(&Provider, &ModelConfig)> {
        let (provider, model) = id.split_once('/')?;
        let provider = self.provider(provider)?;
        Some((provider, provider.model(model)?))
    }
    /// Every model of every provider: (provider ID, provider, model ID, model).
    pub fn models(&self) -> impl Iterator<Item = (&String, &Provider, &String, &ModelConfig)> {
        self.providers().flat_map(|(provider_id, provider)| {
            provider
                .models()
                .map(move |(model_id, model)| (provider_id, provider, model_id, model))
        })
    }
    pub fn mcp(&self, name: &str) -> Option<&Mcp> {
        self.snapshot.mcps.get(name)
    }
    pub fn mcps(&self) -> impl Iterator<Item = (&String, &Mcp)> {
        self.snapshot.mcps.iter()
    }
    /// The effective tool profile of every model (`provider/model`), of every
    /// provider's other models (`provider/`) and the global one (empty key).
    pub fn tool_profiles(&self) -> BTreeMap<String, tools::Profile> {
        let global = self.snapshot.config.tools.profile;
        let mut profiles = BTreeMap::from([(String::new(), global)]);
        for (pid, provider) in self.providers() {
            profiles.insert(format!("{pid}/"), provider.tool_profile(None, global));
        }
        for (pid, provider, mid, model) in self.models() {
            profiles.insert(
                format!("{pid}/{mid}"),
                provider.tool_profile(Some(model), global),
            );
        }
        profiles
    }
    /// The effective tool overrides for `model` (`provider/model`, `provider/`
    /// or empty): `tools.json`, overlaid by the provider's, then the model's.
    pub fn tool_overrides(&self, model: &str) -> BTreeMap<String, tools::ToolOverride> {
        let mut out = self.snapshot.tools.clone();
        if let Some((p, m)) = model.split_once('/')
            && let Some(provider) = self.provider(p)
        {
            provider.overlay_tool_overrides(m, &mut out);
        }
        out
    }
    /// Skipped provider/MCP files and discovery warnings, for display.
    pub fn errors(&self) -> &[String] {
        &self.snapshot.errors
    }
    /// Why the last discovery of `provider` failed, if it did.
    pub fn discovery_error(&self, provider: &str) -> Option<&discovery::DiscoveryError> {
        self.snapshot.discovery_errors.get(provider)
    }
}
fn file_error(path: &Path, e: impl std::fmt::Display) -> ConfigError {
    ConfigError::File {
        path: path.into(),
        message: e.to_string(),
    }
}
fn stamps(root: &Path) -> Result<Stamp> {
    let mut paths = vec![root.join("config.json")];
    if root.join("config.json").exists() {
        let config: Config = parse(&root.join("config.json"))?;
        paths.extend(config.prompt_files(root));
    }
    paths.push(root.join("tools.json"));
    paths.push(root.join("system.md"));
    for sub in ["providers", "mcps"] {
        let dir = root.join(sub);
        match fs::read_dir(&dir) {
            Ok(entries) => {
                for entry in entries {
                    let path = entry.map_err(|e| file_error(&dir, e))?.path();
                    if path.extension().is_some_and(|e| e == "json") {
                        paths.push(path);
                    }
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(file_error(&dir, e)),
        }
    }
    let mut stamp = Stamp::new();
    for path in paths {
        match fs::metadata(&path) {
            Ok(m) => {
                stamp.insert(
                    path.clone(),
                    (m.modified().map_err(|e| file_error(&path, e))?, m.len()),
                );
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(file_error(&path, e)),
        }
    }
    Ok(stamp)
}
fn parse<T: serde::de::DeserializeOwned>(path: &Path) -> Result<T> {
    let bytes = fs::read(path).map_err(|e| file_error(path, e))?;
    // Serde errors can include field values. Keep diagnostics to location/category only.
    serde_json::from_slice(&bytes).map_err(|e| {
        file_error(
            path,
            format!(
                "invalid JSON/schema at line {}, column {} ({:?})",
                e.line(),
                e.column(),
                e.classify()
            ),
        )
    })
}
fn load_with_directories(directories: &Directories) -> Result<(Snapshot, Stamp)> {
    let (mut snapshot, stamp) = load(&directories.config)?;
    for (id, provider) in &mut snapshot.providers {
        provider.bind_login(id, &directories.data);
    }
    Ok((snapshot, stamp))
}
fn load(root: &Path) -> Result<(Snapshot, Stamp)> {
    let stamp = stamps(root)?;
    let mut snapshot = Snapshot::default();
    for path in stamp.keys() {
        if path == &root.join("tools.json") {
            snapshot.tools = parse(path)?;
            continue;
        }
        if path == &root.join("config.json") {
            let config: Config = parse(path)?;
            config.validate().map_err(|e| file_error(path, e))?;
            snapshot.config = config;
            continue;
        }
        if path.extension().is_none_or(|ext| ext != "json") {
            continue;
        }
        let id = path
            .file_stem()
            .and_then(|s| s.to_str())
            .ok_or_else(|| file_error(path, "invalid filename"))?
            .to_owned();
        if path.parent() == Some(root.join("providers").as_path()) {
            let provider = parse::<Provider>(path).and_then(|mut p| {
                p.resolve().map_err(|e| file_error(path, e))?;
                Ok(p)
            });
            match provider {
                Ok(p) => {
                    snapshot.providers.insert(id, p);
                }
                Err(e) => snapshot.errors.push(e.to_string()),
            }
        } else if path.parent() == Some(root.join("mcps").as_path()) {
            match load_mcp(path) {
                Ok(m) => {
                    snapshot.mcps.insert(id, m);
                }
                Err(e) => snapshot.errors.push(e.to_string()),
            }
        }
    }
    snapshot.config.resolve_prompts(root)?;
    Ok((snapshot, stamp))
}
fn prompt_path(root: &Path, path: &Path) -> PathBuf {
    if path.is_absolute() {
        path.to_owned()
    } else {
        root.join(path)
    }
}
fn read_prompt(root: &Path, path: &Path) -> Result<(PathBuf, String)> {
    let path = prompt_path(root, path);
    let text = fs::read_to_string(&path).map_err(|e| file_error(&path, e))?;
    if text.trim().is_empty() {
        return Err(file_error(&path, "prompt file is empty"));
    }
    Ok((path, text))
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct ScriptConfig {
    pub cpu_secs: u64,
    pub max_calls: usize,
}
impl Default for ScriptConfig {
    fn default() -> Self {
        Self {
            cpu_secs: 10,
            max_calls: 1000,
        }
    }
}

/// `generate` keeps provider output in memory up to fixed caps and spills the
/// rest to a private temp file; `maxOutputBytes` is the absolute per-output
/// ceiling (raw response, decoded media or command outputFile).
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct GenerateConfig {
    pub max_output_bytes: u64,
}
impl Default for GenerateConfig {
    fn default() -> Self {
        Self {
            max_output_bytes: 4 * 1024 * 1024 * 1024,
        }
    }
}

/// The `edit` tool's matching. Off, `old_string` must match exactly.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct EditConfig {
    pub fuzzy_fallback: bool,
}
impl Default for EditConfig {
    fn default() -> Self {
        Self {
            fuzzy_fallback: true,
        }
    }
}

/// Credentials only come from the environment: `web.apiKey` must be exactly
/// one `${VAR}` reference. The error names the field, never the value.
fn validate_web(web: &WebConfig) -> Result<()> {
    let Some(key) = &web.api_key else {
        return Ok(());
    };
    let reference = key
        .strip_prefix("${")
        .and_then(|rest| rest.strip_suffix('}'))
        .is_some_and(|name| {
            name.chars()
                .next()
                .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
                && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
        });
    if reference {
        Ok(())
    } else {
        Err(ConfigError::Invalid(
            "web.apiKey must be an environment reference such as \"${FIRECRAWL_API_KEY}\", not a literal key".into(),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn web_search_shows_how_to_enable_it() {
        let status = |web: serde_json::Value| {
            serde_json::from_value::<Config>(serde_json::json!({"web":web}))
                .unwrap()
                .web_search_status()
        };
        assert!(status(serde_json::json!({})).contains("set web.provider"));
        assert_eq!(
            status(serde_json::json!({"provider":"firecrawl"})),
            "web_search: firecrawl (no web.apiKey)"
        );
        let key = |key| status(serde_json::json!({"provider":"tinyfish","apiKey":key}));
        assert!(key("${COCKPIT_CODE_TEST_UNSET_KEY}").contains("(web.apiKey: "));
        assert_eq!(key("${PATH}"), "web_search: tinyfish");
    }

    #[test]
    fn the_review_deadline_is_bounded() {
        let config = |secs: u64| -> Config {
            serde_json::from_value(serde_json::json!({"permissions":{"reviewTimeoutSecs":secs}}))
                .unwrap()
        };
        assert_eq!(Config::default().permissions.review_timeout_secs, 60);
        for (secs, ok) in [(0, false), (1, true), (3600, true), (3601, false)] {
            assert_eq!(config(secs).validate().is_ok(), ok, "{secs}");
        }
        let slot = |secs: u64| -> Config {
            serde_json::from_value(serde_json::json!({"permissions":{"reviewSlotWaitSecs":secs}}))
                .unwrap()
        };
        assert_eq!(Config::default().permissions.review_slot_wait_secs, 600);
        for (secs, ok) in [(0, false), (1, true), (3600, true), (3601, false)] {
            assert_eq!(slot(secs).validate().is_ok(), ok, "{secs}");
        }
    }

    #[test]
    fn command_resolution_keeps_noncredential_expansions_visible() {
        // Read an existing variable rather than mutating the process environment
        // while tests and provider processes may run concurrently.
        let value = env::var("PATH").unwrap();
        assert!(value.len() >= 8);
        let mut provider: Provider = serde_json::from_value(serde_json::json!({
            "type":"command",
            "command":{
                "argv":["adapter", "prefix-${PATH}-suffix"],
                "stdin":"input:${PATH}",
                "cwd":"${PATH}",
                "env":{"CUSTOM":"nested:${PATH}"},
                "discover":{"argv":["adapter", "${PATH}"]}
            }
        }))
        .unwrap();
        provider.resolve().unwrap();
        let resolved = provider.connection_command().unwrap();
        assert!(resolved.redaction_values.is_empty());
        assert_eq!(resolved.argv[1], format!("prefix-{value}-suffix"));
        assert_eq!(
            resolved.stdin.as_deref(),
            Some(format!("input:{value}").as_str())
        );
        assert_eq!(resolved.env["CUSTOM"], format!("nested:{value}"));
        // Expanded credentials stay out of serialized provider configuration.
        assert!(!serde_json::to_string(&provider).unwrap().contains(&value));
    }

    #[test]
    fn connection_expansions_record_only_credential_values() {
        // As for commands: the existing PATH, no mutated environment.
        let value = env::var("PATH").unwrap();
        let mut provider: Provider = serde_json::from_value(serde_json::json!({
            "type":"openai-chat",
            "baseUrl":"http://127.0.0.1:9/${PATH}/v1",
            "headers":{"x-route":"${PATH}"},
        }))
        .unwrap();
        provider.resolve().unwrap();
        assert!(provider.connection_secrets().is_empty());
        assert_eq!(provider.connection_headers()["x-route"], value);
        assert!(provider.connection_url().unwrap().contains(&value));
        assert!(!serde_json::to_string(&provider).unwrap().contains(&value));
        // Credential-named variables are kept, in the URL and in headers.
        let mut provider: Provider = serde_json::from_value(serde_json::json!({
            "type":"openai-chat",
            "baseUrl":"http://127.0.0.1:9/${GW_KEY}/v1?route=${ROUTE}",
            "headers":{"x-api-key":"${API_TOKEN}", "x-short":"${SHORT_KEY}"},
        }))
        .unwrap();
        provider
            .resolve_connection(|name| {
                Ok(match name {
                    "GW_KEY" => "gw^secret-0042",
                    "ROUTE" => "visible-route",
                    "API_TOKEN" => "header-token-77",
                    "SHORT_KEY" => "short",
                    _ => panic!("unexpected variable {name}"),
                }
                .into())
            })
            .unwrap();
        assert_eq!(
            provider.connection_secrets(),
            ["gw^secret-0042", "header-token-77"]
        );
        assert!(
            !serde_json::to_string(&provider)
                .unwrap()
                .contains("gw^secret")
        );
    }

    #[test]
    fn subagents_round_trip_as_an_object_with_default_limits() {
        let value = serde_json::to_value(Subagents::default()).unwrap();
        assert_eq!(
            value,
            serde_json::json!({"mode":"tree", "maxDepth":null,
            "maxConcurrentChildren":4, "maxTotalAgents":null})
        );
        let parsed: Subagents = serde_json::from_value(value).unwrap();
        assert_eq!(parsed.mode, SubagentMode::Tree);
        assert_eq!(parsed.max_concurrent_children, 4);
        assert!(serde_json::from_str::<Subagents>(r#""tree""#).is_err());
        assert!(serde_json::from_str::<Subagents>(r#""flat""#).is_err());
    }

    #[test]
    fn subagents_object_preserves_explicit_limits() {
        let parsed: Subagents = serde_json::from_value(serde_json::json!({
            "mode":"flat", "maxDepth":1, "maxConcurrentChildren":2, "maxTotalAgents":5
        }))
        .unwrap();
        assert_eq!(parsed.mode, SubagentMode::Flat);
        assert_eq!(parsed.max_depth, Some(1));
        assert_eq!(parsed.max_concurrent_children, 2);
        assert_eq!(parsed.max_total_agents, Some(5));
    }
}
