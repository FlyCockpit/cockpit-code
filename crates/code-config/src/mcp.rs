//! MCP server configuration and environment-expanded connection details.

use crate::{Result, expand, expand_map, first_timeout, parse, startup_timeout, yes};
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, path::Path};

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Transport {
    Stdio,
    Http,
    Sse,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct McpTimeouts {
    pub startup_secs: u64,
    pub call_secs: u64,
}

impl Default for McpTimeouts {
    fn default() -> Self {
        Self {
            startup_secs: startup_timeout(),
            call_secs: first_timeout(),
        }
    }
}

#[derive(Clone)]
pub struct ResolvedMcp {
    pub transport: Transport,
    pub command: Option<String>,
    pub args: Vec<String>,
    pub env: BTreeMap<String, String>,
    pub url: Option<String>,
    pub headers: BTreeMap<String, String>,
    pub timeouts: McpTimeouts,
}
// No Debug implementation: expanded URLs, env and headers must never enter debug logs.

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Mcp {
    pub transport: Transport,
    pub command: Option<String>,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    pub url: Option<String>,
    #[serde(default)]
    pub headers: BTreeMap<String, String>,
    #[serde(default)]
    pub enabled_by_default: bool,
    /// Whether this MCP server is shared with child harnesses (default true).
    #[serde(default = "yes")]
    share: bool,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub timeouts: McpTimeouts,
    #[serde(skip)]
    resolved: Option<ResolvedMcp>,
}

impl Mcp {
    pub fn connection(&self) -> Option<&ResolvedMcp> {
        self.resolved.as_ref()
    }

    pub fn is_shared(&self) -> bool {
        self.share
    }
}

pub(crate) fn load_mcp(path: &Path) -> Result<Mcp> {
    let mut m: Mcp = parse(path)?;
    m.resolved = Some(ResolvedMcp {
        transport: m.transport.clone(),
        command: m.command.as_deref().map(expand).transpose()?,
        args: m.args.clone(),
        url: m.url.as_deref().map(expand).transpose()?,
        headers: expand_map(&m.headers)?,
        env: expand_map(&m.env)?,
        timeouts: m.timeouts.clone(),
    });
    Ok(m)
}
