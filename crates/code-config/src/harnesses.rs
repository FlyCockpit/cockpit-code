//! Configuration for external coding-agent harnesses and shared MCP relay.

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

/// Built-in external harnesses supported out of the box.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum HarnessKind {
    Agy,
    Claude,
    Codex,
    Grok,
    Opencode,
}

impl HarnessKind {
    pub const ALL: [Self; 5] = [
        Self::Agy,
        Self::Claude,
        Self::Codex,
        Self::Grok,
        Self::Opencode,
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Agy => "agy",
            Self::Claude => "claude",
            Self::Codex => "codex",
            Self::Grok => "grok",
            Self::Opencode => "opencode",
        }
    }

    pub fn parse(name: &str) -> Option<Self> {
        match name.trim().to_ascii_lowercase().as_str() {
            "agy" => Some(Self::Agy),
            "claude" => Some(Self::Claude),
            "codex" => Some(Self::Codex),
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
            format!("unknown harness '{s}'; expected one of: agy, claude, codex, grok, opencode")
        })
    }
}

/// Partial user override for one external harness; omitted fields inherit defaults.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default, rename_all = "camelCase")]
pub struct HarnessOverride {
    pub enabled: Option<bool>,
    pub path: Option<PathBuf>,
    pub adapter_path: Option<PathBuf>,
    pub auto_download_adapter: Option<bool>,
    pub npx_fallback: Option<bool>,
    pub startup_timeout_secs: Option<u64>,
}

/// Effective settings for one harness after merging overrides with shipped defaults.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResolvedHarnessConfig {
    kind: HarnessKind,
    enabled: bool,
    path: Option<PathBuf>,
    adapter_path: Option<PathBuf>,
    auto_download_adapter: Option<bool>,
    npx_fallback: bool,
    startup_timeout_secs: u64,
}

impl ResolvedHarnessConfig {
    pub fn kind(&self) -> HarnessKind {
        self.kind
    }

    pub fn is_enabled(&self) -> bool {
        self.enabled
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
}

/// Per-harness overrides in `config.json` under `harnesses`.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default, rename_all = "camelCase")]
pub struct HarnessesConfig {
    #[serde(flatten)]
    overrides: BTreeMap<String, HarnessOverride>,
}

impl HarnessesConfig {
    pub fn resolve(&self, kind: HarnessKind) -> ResolvedHarnessConfig {
        let entry = self.overrides.get(kind.as_str());
        ResolvedHarnessConfig {
            kind,
            enabled: entry.and_then(|e| e.enabled).unwrap_or(true),
            path: entry.and_then(|e| e.path.clone()),
            adapter_path: entry.and_then(|e| e.adapter_path.clone()),
            auto_download_adapter: entry.and_then(|e| e.auto_download_adapter),
            npx_fallback: entry.and_then(|e| e.npx_fallback).unwrap_or(true),
            startup_timeout_secs: entry
                .and_then(|e| e.startup_timeout_secs)
                .unwrap_or(DEFAULT_STARTUP_TIMEOUT_SECS),
        }
    }

    pub fn is_enabled(&self, kind: HarnessKind) -> bool {
        self.resolve(kind).is_enabled()
    }

    pub fn enabled_kinds(&self) -> Vec<HarnessKind> {
        HarnessKind::ALL
            .into_iter()
            .filter(|kind| self.is_enabled(*kind))
            .collect()
    }

    pub fn set_override(&mut self, name: impl Into<String>, entry: HarnessOverride) {
        self.overrides.insert(name.into(), entry);
    }

    pub fn validate(&self) -> Result<(), ConfigError> {
        for (name, entry) in &self.overrides {
            if HarnessKind::parse(name).is_none_or(|kind| kind.as_str() != name) {
                return Err(ConfigError::Invalid(format!(
                    "harnesses.{name}: unknown harness; expected one of agy, claude, codex, grok, opencode"
                )));
            }
            if let Some(secs) = entry.startup_timeout_secs
                && !(MIN_STARTUP_TIMEOUT_SECS..=MAX_STARTUP_TIMEOUT_SECS).contains(&secs)
            {
                return Err(ConfigError::Invalid(format!(
                    "harnesses.{name}.startupTimeoutSecs must be {MIN_STARTUP_TIMEOUT_SECS}–{MAX_STARTUP_TIMEOUT_SECS}"
                )));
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
    fn defaults_enable_all_five_harnesses_and_mcp_sharing() {
        let cfg = Config::default();
        assert!(cfg.mcp_sharing().is_enabled());
        assert_eq!(cfg.harnesses().enabled_kinds(), HarnessKind::ALL.to_vec());
        for kind in HarnessKind::ALL {
            let resolved = cfg.harnesses().resolve(kind);
            assert!(resolved.is_enabled());
            assert!(resolved.npx_fallback());
            assert_eq!(resolved.startup_timeout_secs(), 60);
            assert_eq!(resolved.auto_download_adapter(), None);
        }
    }

    #[test]
    fn parses_overrides_and_validates_names_and_timeouts() {
        let cfg: Config = serde_json::from_value(serde_json::json!({
            "harnesses": {
                "claude": {
                    "enabled": false,
                    "path": "/opt/bin/claude",
                    "adapterPath": "/opt/bin/claude-agent-acp",
                    "autoDownloadAdapter": true,
                    "npxFallback": false,
                    "startupTimeoutSecs": 90
                }
            },
            "mcpSharing": { "enabled": false }
        }))
        .unwrap();
        assert!(cfg.validate().is_ok());
        assert!(!cfg.mcp_sharing().is_enabled());
        let claude = cfg.harnesses().resolve(HarnessKind::Claude);
        assert!(!claude.is_enabled());
        assert_eq!(claude.path(), Some(Path::new("/opt/bin/claude")));
        assert_eq!(
            claude.adapter_path(),
            Some(Path::new("/opt/bin/claude-agent-acp"))
        );
        assert_eq!(claude.auto_download_adapter(), Some(true));
        assert!(!claude.npx_fallback());
        assert_eq!(claude.startup_timeout_secs(), 90);
        assert!(cfg.harnesses().is_enabled(HarnessKind::Grok));

        let bad_name: Config = serde_json::from_value(serde_json::json!({
            "harnesses": { "unknown": { "enabled": true } }
        }))
        .unwrap();
        assert!(bad_name.validate().is_err());

        let bad_timeout: Config = serde_json::from_value(serde_json::json!({
            "harnesses": { "agy": { "startupTimeoutSecs": 1 } }
        }))
        .unwrap();
        assert!(bad_timeout.validate().is_err());
    }
}
