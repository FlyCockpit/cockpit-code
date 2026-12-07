//! Configuration for external coding-agent harnesses (built-ins and custom ACP
//! harnesses) and the shared MCP relay.

use crate::ConfigError;
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    fmt,
    path::{Path, PathBuf},
    str::FromStr,
};

/// Default handshake + session startup deadline in seconds.
pub const DEFAULT_STARTUP_TIMEOUT_SECS: u64 = 60;
const MIN_STARTUP_TIMEOUT_SECS: u64 = 5;
const MAX_STARTUP_TIMEOUT_SECS: u64 = 300;
const MAX_HARNESS_NAME_LEN: usize = 64;

const RESERVED_CUSTOM_NAMES: &[&str] = &["enabled", "build", "plan", "explore", "root", "all"];

/// Built-in external harnesses supported out of the box.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum HarnessKind {
    Agy,
    Claude,
    Codex,
    Copilot,
    Grok,
    Opencode,
}

impl HarnessKind {
    pub const ALL: [Self; 6] = [
        Self::Agy,
        Self::Claude,
        Self::Codex,
        Self::Copilot,
        Self::Grok,
        Self::Opencode,
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Agy => "agy",
            Self::Claude => "claude",
            Self::Codex => "codex",
            Self::Copilot => "copilot",
            Self::Grok => "grok",
            Self::Opencode => "opencode",
        }
    }

    pub fn parse(name: &str) -> Option<Self> {
        match name.trim().to_ascii_lowercase().as_str() {
            "agy" => Some(Self::Agy),
            "claude" => Some(Self::Claude),
            "codex" => Some(Self::Codex),
            "copilot" => Some(Self::Copilot),
            "grok" => Some(Self::Grok),
            "opencode" => Some(Self::Opencode),
            _ => None,
        }
    }
}

impl fmt::Display for HarnessKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for HarnessKind {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s).ok_or_else(|| {
            format!(
                "unknown built-in harness '{s}'; expected one of: agy, claude, codex, copilot, grok, opencode"
            )
        })
    }
}

/// Canonical prefix for external-harness provider keys (`harness:<name>`)
/// and model IDs (`harness:<name>/<model>`).
pub const HARNESS_MODEL_PREFIX: &str = "harness:";

/// Canonical provider/section/toggle key for an external harness (`harness:<name>`).
pub fn harness_provider_key(harness: &str) -> String {
    format!(
        "{HARNESS_MODEL_PREFIX}{}",
        harness.trim().to_ascii_lowercase()
    )
}

/// Canonical model ID for an external harness model (`harness:<name>/<model>`).
pub fn harness_model_id(harness: &str, model: &str) -> String {
    format!("{}/{}", harness_provider_key(harness), model.trim())
}

/// Parse a canonical external-harness provider key (`harness:<name>`),
/// returning the normalized lowercase harness name.
pub fn parse_harness_provider_key(key: &str) -> Option<String> {
    let (prefix, rest) = key.trim().split_once(':')?;
    if !prefix.eq_ignore_ascii_case("harness") {
        return None;
    }
    let harness = rest.trim().to_ascii_lowercase();
    if harness.is_empty() || harness.contains('/') {
        return None;
    }
    Some(harness)
}

/// Parse a canonical external-harness model ID (`harness:<name>/<model>`),
/// returning `(normalized_harness_name, model)`.
pub fn parse_harness_model_id(id: &str) -> Option<(String, String)> {
    let (provider_key, model) = id.split_once('/')?;
    let harness = parse_harness_provider_key(provider_key)?;
    let model = model.trim();
    if model.is_empty() {
        return None;
    }
    Some((harness, model.to_owned()))
}

/// Validate a custom ACP harness identifier (`harnesses.<name>`).
pub fn is_valid_custom_harness_name(name: &str) -> bool {
    if name.is_empty() || name.len() > MAX_HARNESS_NAME_LEN {
        return false;
    }
    if RESERVED_CUSTOM_NAMES.contains(&name) || HarnessKind::parse(name).is_some() {
        return false;
    }
    let bytes = name.as_bytes();
    if !(bytes[0].is_ascii_lowercase() || bytes[0].is_ascii_digit()) {
        return false;
    }
    bytes
        .iter()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'-' || *b == b'_')
}

/// Provenance metadata recorded when a custom harness is installed from the
/// public ACP registry (`https://cdn.agentclientprotocol.com/registry/v1/latest/registry.json`).
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default, rename_all = "camelCase")]
pub struct HarnessRegistryMeta {
    pub id: String,
    pub version: String,
    /// Distribution kind: `"binary"`, `"npx"`, or `"uvx"`.
    pub distribution: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub package: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
}

/// Partial user override for one built-in harness, or full definition of a
/// custom ACP harness under `harnesses.<name>`.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default, rename_all = "camelCase")]
pub struct HarnessOverride {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub adapter_path: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auto_download_adapter: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub npx_fallback: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub startup_timeout_secs: Option<u64>,
    /// Wire protocol (`"acp"` required for custom harnesses).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub protocol: Option<String>,
    /// Executable command for custom ACP harnesses.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
    /// Argument list for custom ACP harnesses.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub args: Option<Vec<String>>,
    /// Extra environment variables (supports `${VAR}` expansion at launch).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub env: BTreeMap<String, String>,
    /// Whether ACP client `fs.writeTextFile` is advertised (defaults to `false`
    /// for custom harnesses and `agy`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub write_text_file: Option<bool>,
    /// Optional static model IDs advertised in addition to startup probe results.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub models: Vec<String>,
    /// Optional hint overriding mid-turn steering capability detection.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mid_turn_steer: Option<bool>,
    /// Optional ACP mode or permission option ID meaning "ask every time".
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ask_permission_option: Option<String>,
    /// Optional ACP registry installation metadata.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub registry: Option<HarnessRegistryMeta>,
}

/// Effective settings for one harness (built-in or custom ACP) after merging
/// global switches, per-harness overrides, and safe defaults.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResolvedHarnessConfig {
    name: String,
    kind: Option<HarnessKind>,
    enabled: bool,
    per_harness_enabled: bool,
    path: Option<PathBuf>,
    adapter_path: Option<PathBuf>,
    auto_download_adapter: Option<bool>,
    npx_fallback: bool,
    startup_timeout_secs: u64,
    command: Option<String>,
    args: Vec<String>,
    env: BTreeMap<String, String>,
    write_text_file: bool,
    models: Vec<String>,
    mid_turn_steer: Option<bool>,
    ask_permission_option: Option<String>,
    registry: Option<HarnessRegistryMeta>,
}

impl ResolvedHarnessConfig {
    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn kind(&self) -> Option<HarnessKind> {
        self.kind
    }

    pub fn is_custom(&self) -> bool {
        self.kind.is_none()
    }

    pub fn is_enabled(&self) -> bool {
        self.enabled
    }

    pub fn per_harness_enabled(&self) -> bool {
        self.per_harness_enabled
    }

    pub fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }

    pub fn adapter_path(&self) -> Option<&Path> {
        self.adapter_path.as_deref()
    }

    pub fn auto_download_adapter(&self) -> Option<bool> {
        self.auto_download_adapter
    }

    pub fn npx_fallback(&self) -> bool {
        self.npx_fallback
    }

    pub fn startup_timeout_secs(&self) -> u64 {
        self.startup_timeout_secs
    }

    pub fn command(&self) -> Option<&str> {
        self.command.as_deref()
    }

    pub fn args(&self) -> &[String] {
        &self.args
    }

    pub fn env(&self) -> &BTreeMap<String, String> {
        &self.env
    }

    pub fn write_text_file(&self) -> bool {
        self.write_text_file
    }

    pub fn models(&self) -> &[String] {
        &self.models
    }

    pub fn mid_turn_steer(&self) -> Option<bool> {
        self.mid_turn_steer
    }

    pub fn ask_permission_option(&self) -> Option<&str> {
        self.ask_permission_option.as_deref()
    }

    pub fn registry(&self) -> Option<&HarnessRegistryMeta> {
        self.registry.as_ref()
    }

    /// Return a copy with an explicit effective `enabled` state (for session overrides).
    pub fn with_enabled(&self, enabled: bool) -> Self {
        let mut copy = self.clone();
        copy.enabled = enabled;
        copy
    }

    /// Return a copy with an explicit `write_text_file` client-fs toggle.
    pub fn with_write_text_file(&self, write_text_file: bool) -> Self {
        let mut copy = self.clone();
        copy.write_text_file = write_text_file;
        copy
    }
}

/// Global switch and per-harness entries in `config.json` under `harnesses`.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default, rename_all = "camelCase")]
pub struct HarnessesConfig {
    /// Global enable/disable switch for all external harnesses (defaults to `true`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    enabled: Option<bool>,
    #[serde(flatten)]
    overrides: BTreeMap<String, HarnessOverride>,
}

impl HarnessesConfig {
    pub fn is_globally_enabled(&self) -> bool {
        self.enabled.unwrap_or(true)
    }

    pub fn set_globally_enabled(&mut self, enabled: bool) {
        self.enabled = Some(enabled);
    }

    pub fn resolve(&self, kind: HarnessKind) -> ResolvedHarnessConfig {
        self.resolve_name(kind.as_str())
            .expect("built-in harness kind always resolves")
    }

    pub fn resolve_name(&self, name: &str) -> Option<ResolvedHarnessConfig> {
        let normalized = name.trim().to_ascii_lowercase();
        let kind = HarnessKind::parse(&normalized);
        let entry = self.overrides.get(&normalized);
        if kind.is_none() && entry.is_none() {
            return None;
        }
        let global_enabled = self.is_globally_enabled();
        let per_harness_enabled = entry.and_then(|e| e.enabled).unwrap_or(true);
        let default_write_fs = match kind {
            Some(HarnessKind::Agy) | None => false,
            Some(_) => true,
        };
        Some(ResolvedHarnessConfig {
            name: normalized,
            kind,
            enabled: global_enabled && per_harness_enabled,
            per_harness_enabled,
            path: entry.and_then(|e| e.path.clone()),
            adapter_path: entry.and_then(|e| e.adapter_path.clone()),
            auto_download_adapter: entry.and_then(|e| e.auto_download_adapter),
            npx_fallback: entry.and_then(|e| e.npx_fallback).unwrap_or(true),
            startup_timeout_secs: entry
                .and_then(|e| e.startup_timeout_secs)
                .unwrap_or(DEFAULT_STARTUP_TIMEOUT_SECS),
            command: entry.and_then(|e| e.command.clone()),
            args: entry.and_then(|e| e.args.clone()).unwrap_or_default(),
            env: entry.map(|e| e.env.clone()).unwrap_or_default(),
            write_text_file: entry
                .and_then(|e| e.write_text_file)
                .unwrap_or(default_write_fs),
            models: entry.map(|e| e.models.clone()).unwrap_or_default(),
            mid_turn_steer: entry.and_then(|e| e.mid_turn_steer),
            ask_permission_option: entry.and_then(|e| e.ask_permission_option.clone()),
            registry: entry.and_then(|e| e.registry.clone()),
        })
    }

    pub fn is_known_name(&self, name: &str) -> bool {
        let normalized = name.trim().to_ascii_lowercase();
        HarnessKind::parse(&normalized).is_some() || self.overrides.contains_key(&normalized)
    }

    pub fn is_enabled(&self, kind: HarnessKind) -> bool {
        self.resolve(kind).is_enabled()
    }

    pub fn is_name_enabled(&self, name: &str) -> bool {
        self.resolve_name(name).is_some_and(|r| r.is_enabled())
    }

    pub fn enabled_kinds(&self) -> Vec<HarnessKind> {
        HarnessKind::ALL
            .into_iter()
            .filter(|kind| self.is_enabled(*kind))
            .collect()
    }

    pub fn custom_names(&self) -> Vec<String> {
        self.overrides
            .keys()
            .filter(|name| HarnessKind::parse(name).is_none())
            .cloned()
            .collect()
    }

    pub fn all_names(&self) -> Vec<String> {
        let mut names: Vec<String> = HarnessKind::ALL
            .into_iter()
            .map(|k| k.as_str().to_owned())
            .collect();
        for name in self.custom_names() {
            if !names.contains(&name) {
                names.push(name);
            }
        }
        names
    }

    pub fn enabled_names(&self) -> Vec<String> {
        self.all_names()
            .into_iter()
            .filter(|name| self.is_name_enabled(name))
            .collect()
    }

    pub fn override_entry(&self, name: &str) -> Option<&HarnessOverride> {
        self.overrides.get(name)
    }

    pub fn set_override(&mut self, name: impl Into<String>, entry: HarnessOverride) {
        self.overrides.insert(name.into(), entry);
    }

    pub fn remove_override(&mut self, name: &str) -> Option<HarnessOverride> {
        self.overrides.remove(name)
    }

    /// If `id` is a bare `<harness>/<model>` string naming a built-in or
    /// configured custom harness (missing the canonical `harness:` prefix),
    /// return a hint pointing to `harness:<harness>/<model>`.
    pub fn bare_model_hint(&self, id: &str) -> Option<String> {
        if parse_harness_model_id(id).is_some() {
            return None;
        }
        let (prefix, model) = id.split_once('/')?;
        let harness = prefix.trim().to_ascii_lowercase();
        let model = model.trim();
        if harness.is_empty() || model.is_empty() {
            return None;
        }
        self.resolve_name(&harness)?;
        Some(format!(
            "did you mean {}?",
            harness_model_id(&harness, model)
        ))
    }

    pub fn validate(&self) -> Result<(), ConfigError> {
        for (name, entry) in &self.overrides {
            let builtin = HarnessKind::parse(name).filter(|k| k.as_str() == name);
            if builtin.is_none() {
                if !is_valid_custom_harness_name(name) {
                    return Err(ConfigError::Invalid(format!(
                        "harnesses.{name}: invalid custom harness name (use lowercase letters, digits, '-' or '_'; cannot use reserved names)"
                    )));
                }
                if entry.protocol.as_deref() != Some("acp") {
                    return Err(ConfigError::Invalid(format!(
                        "harnesses.{name}.protocol must be \"acp\" for custom harnesses"
                    )));
                }
                let cmd = entry.command.as_deref().unwrap_or("").trim();
                if cmd.is_empty() || cmd.contains('\0') || cmd.contains('\n') || cmd.contains('\r')
                {
                    return Err(ConfigError::Invalid(format!(
                        "harnesses.{name}.command must be a non-empty executable name or path"
                    )));
                }
            } else if let Some(proto) = entry.protocol.as_deref() {
                let expected = if builtin == Some(HarnessKind::Codex) {
                    "codex-app-server"
                } else {
                    "acp"
                };
                if proto != expected {
                    return Err(ConfigError::Invalid(format!(
                        "harnesses.{name}.protocol must be \"{expected}\" for built-in harness '{name}'"
                    )));
                }
            }
            if let Some(secs) = entry.startup_timeout_secs
                && !(MIN_STARTUP_TIMEOUT_SECS..=MAX_STARTUP_TIMEOUT_SECS).contains(&secs)
            {
                return Err(ConfigError::Invalid(format!(
                    "harnesses.{name}.startupTimeoutSecs must be {MIN_STARTUP_TIMEOUT_SECS}–{MAX_STARTUP_TIMEOUT_SECS}"
                )));
            }
            if let Some(args) = &entry.args
                && args.iter().any(|a| a.contains('\0'))
            {
                return Err(ConfigError::Invalid(format!(
                    "harnesses.{name}.args must not contain NUL bytes"
                )));
            }
            for (k, v) in &entry.env {
                if k.is_empty()
                    || k.contains('=')
                    || k.contains('\0')
                    || !k.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
                    || v.contains('\0')
                {
                    return Err(ConfigError::Invalid(format!(
                        "harnesses.{name}.env.{k}: invalid environment variable key or value"
                    )));
                }
            }
            for m in &entry.models {
                let trimmed = m.trim();
                if trimmed.is_empty() || trimmed.contains('/') || trimmed.contains('\0') {
                    return Err(ConfigError::Invalid(format!(
                        "harnesses.{name}.models: invalid model id '{m}'"
                    )));
                }
            }
            if let Some(opt) = &entry.ask_permission_option
                && (opt.trim().is_empty() || opt.contains('\0'))
            {
                return Err(ConfigError::Invalid(format!(
                    "harnesses.{name}.askPermissionOption must be non-empty"
                )));
            }
            if let Some(reg) = &entry.registry {
                if reg.id.trim().is_empty() || reg.version.trim().is_empty() {
                    return Err(ConfigError::Invalid(format!(
                        "harnesses.{name}.registry requires non-empty id and version"
                    )));
                }
                if let Some(sha) = &reg.sha256
                    && (sha.len() != 64 || !sha.bytes().all(|b| b.is_ascii_hexdigit()))
                {
                    return Err(ConfigError::Invalid(format!(
                        "harnesses.{name}.registry.sha256 must be 64 hex characters"
                    )));
                }
            }
        }
        Ok(())
    }
}

/// Global switch for sharing cockpit-code's MCP connections with child harnesses.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default, rename_all = "camelCase")]
pub struct McpSharingConfig {
    enabled: bool,
}

impl Default for McpSharingConfig {
    fn default() -> Self {
        Self { enabled: true }
    }
}

impl McpSharingConfig {
    pub fn is_enabled(&self) -> bool {
        self.enabled
    }

    pub fn set_enabled(&mut self, enabled: bool) {
        self.enabled = enabled;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Config;

    #[test]
    fn defaults_enable_all_six_harnesses_and_mcp_sharing() {
        let cfg = Config::default();
        assert!(cfg.is_mcp_sharing_enabled());
        assert!(cfg.are_harnesses_globally_enabled());
        assert_eq!(cfg.enabled_harnesses(), HarnessKind::ALL.to_vec());
        assert_eq!(HarnessKind::ALL.len(), 6);
        assert!(HarnessKind::ALL.contains(&HarnessKind::Copilot));
        for kind in HarnessKind::ALL {
            let resolved = cfg.resolve_harness(kind);
            assert!(resolved.is_enabled());
            assert!(resolved.npx_fallback());
            assert_eq!(resolved.startup_timeout_secs(), 60);
            assert_eq!(resolved.auto_download_adapter(), None);
            assert_eq!(resolved.write_text_file(), kind != HarnessKind::Agy);
        }
    }

    #[test]
    fn global_disable_turns_off_all_builtins_and_custom_harnesses() {
        let cfg: Config = serde_json::from_value(serde_json::json!({
            "harnesses": {
                "enabled": false,
                "agy": { "enabled": true },
                "my-agent": {
                    "enabled": true,
                    "protocol": "acp",
                    "command": "/usr/local/bin/my-agent",
                    "args": ["--acp"]
                }
            }
        }))
        .unwrap();
        assert!(cfg.validate().is_ok());
        assert!(!cfg.are_harnesses_globally_enabled());
        assert!(!cfg.is_harness_enabled(HarnessKind::Agy));
        assert!(!cfg.is_harness_name_enabled("my-agent"));
        assert!(cfg.enabled_harness_names().is_empty());
        assert!(cfg.all_harness_names().contains(&"my-agent".to_owned()));
        let custom = cfg.resolve_harness_by_name("my-agent").unwrap();
        assert!(custom.is_custom());
        assert!(!custom.write_text_file());
        assert!(custom.per_harness_enabled());
        assert!(!custom.is_enabled());
    }

    #[test]
    fn parses_overrides_custom_acp_and_validates_names_and_timeouts() {
        let cfg: Config = serde_json::from_value(serde_json::json!({
            "harnesses": {
                "enabled": true,
                "claude": {
                    "enabled": false,
                    "path": "/opt/bin/claude",
                    "adapterPath": "/opt/bin/claude-agent-acp",
                    "autoDownloadAdapter": true,
                    "npxFallback": false,
                    "startupTimeoutSecs": 90
                },
                "copilot": {
                    "path": "/opt/bin/copilot"
                },
                "custom-acp": {
                    "protocol": "acp",
                    "command": "/opt/bin/custom-acp",
                    "args": ["serve", "--stdio"],
                    "env": { "CUSTOM_TOKEN": "${CUSTOM_TOKEN}" },
                    "models": ["fast-1", "deep-2"],
                    "midTurnSteer": true,
                    "askPermissionOption": "ask_every_time",
                    "registry": {
                        "id": "custom-acp",
                        "version": "1.2.3",
                        "distribution": "binary",
                        "sha256": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
                    }
                }
            },
            "mcpSharing": { "enabled": false }
        }))
        .unwrap();
        assert!(cfg.validate().is_ok());
        assert!(!cfg.is_mcp_sharing_enabled());
        let claude = cfg.resolve_harness(HarnessKind::Claude);
        assert!(!claude.is_enabled());
        assert_eq!(claude.path(), Some(Path::new("/opt/bin/claude")));
        assert_eq!(
            claude.adapter_path(),
            Some(Path::new("/opt/bin/claude-agent-acp"))
        );
        assert_eq!(claude.auto_download_adapter(), Some(true));
        assert!(!claude.npx_fallback());
        assert_eq!(claude.startup_timeout_secs(), 90);
        assert!(cfg.is_harness_enabled(HarnessKind::Grok));
        assert_eq!(
            cfg.resolve_harness(HarnessKind::Copilot).path(),
            Some(Path::new("/opt/bin/copilot"))
        );

        let custom = cfg.resolve_harness_by_name("custom-acp").unwrap();
        assert!(custom.is_custom());
        assert!(custom.is_enabled());
        assert!(!custom.write_text_file());
        assert_eq!(custom.command(), Some("/opt/bin/custom-acp"));
        assert_eq!(custom.args(), &["serve", "--stdio"]);
        assert_eq!(custom.models(), &["fast-1", "deep-2"]);
        assert_eq!(custom.mid_turn_steer(), Some(true));
        assert_eq!(custom.ask_permission_option(), Some("ask_every_time"));

        // Missing protocol: "acp" fails validation.
        let bad_proto: Config = serde_json::from_value(serde_json::json!({
            "harnesses": { "unknown": { "enabled": true } }
        }))
        .unwrap();
        assert!(bad_proto.validate().is_err());

        // Missing command fails validation.
        let bad_cmd: Config = serde_json::from_value(serde_json::json!({
            "harnesses": { "custom-x": { "protocol": "acp" } }
        }))
        .unwrap();
        assert!(bad_cmd.validate().is_err());

        // Reserved name fails validation.
        let bad_name: Config = serde_json::from_value(serde_json::json!({
            "harnesses": { "root": { "protocol": "acp", "command": "x" } }
        }))
        .unwrap();
        assert!(bad_name.validate().is_err());

        let bad_timeout: Config = serde_json::from_value(serde_json::json!({
            "harnesses": { "agy": { "startupTimeoutSecs": 1 } }
        }))
        .unwrap();
        assert!(bad_timeout.validate().is_err());
    }

    #[test]
    fn canonical_harness_model_ids_and_bare_hints() {
        assert_eq!(harness_provider_key("Copilot"), "harness:copilot");
        assert_eq!(
            harness_model_id("Copilot", "claude-sonnet-4.5"),
            "harness:copilot/claude-sonnet-4.5"
        );
        assert_eq!(
            parse_harness_provider_key("harness:copilot"),
            Some("copilot".into())
        );
        assert_eq!(
            parse_harness_provider_key("HARNESS:Claude"),
            Some("claude".into())
        );
        assert_eq!(parse_harness_provider_key("copilot"), None);
        assert_eq!(parse_harness_provider_key("harness:"), None);
        assert_eq!(
            parse_harness_model_id("harness:copilot/openrouter/gpt-5"),
            Some(("copilot".into(), "openrouter/gpt-5".into()))
        );
        assert_eq!(parse_harness_model_id("copilot/gpt-5"), None);
        assert_eq!(parse_harness_model_id("harness:copilot/"), None);

        let cfg: Config = serde_json::from_value(serde_json::json!({
            "harnesses": {
                "my-acp": { "protocol": "acp", "command": "/opt/bin/my-acp" }
            }
        }))
        .unwrap();
        assert_eq!(
            cfg.bare_harness_model_hint("copilot/claude-sonnet-4.5")
                .as_deref(),
            Some("did you mean harness:copilot/claude-sonnet-4.5?")
        );
        assert_eq!(
            cfg.bare_harness_model_hint("my-acp/fast-1").as_deref(),
            Some("did you mean harness:my-acp/fast-1?")
        );
        assert_eq!(
            cfg.bare_harness_model_hint("harness:copilot/claude-sonnet-4.5"),
            None
        );
        assert_eq!(cfg.bare_harness_model_hint("openai/gpt-5"), None);
    }
}
