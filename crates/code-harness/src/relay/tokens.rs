//! Per-session cryptographic bearer token registry for the loopback MCP relay.
//!
//! Tokens are stored hashed (SHA-256) and looked up via constant-time digest
//! comparison so raw tokens never sit in logs or debug structures, and every
//! token is bound to a single harness node's [`RelayScope`].

use crate::types::{HarnessError, RelayToken, Result};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use code_config::HarnessKind;
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeSet, HashMap},
    sync::Mutex,
};

/// Capabilities and tree coordinates bound to one issued relay token.
#[derive(Clone, Debug)]
pub struct RelayScope {
    session_id: String,
    agent_id: String,
    depth: usize,
    max_depth: Option<usize>,
    allow_user_queue: bool,
    allow_agents: bool,
    mcp_sharing_enabled: bool,
    shared_mcp_servers: BTreeSet<String>,
    enabled_harnesses: BTreeSet<String>,
}

impl RelayScope {
    pub fn new(session_id: impl Into<String>, agent_id: impl Into<String>, depth: usize) -> Self {
        let raw_session = session_id.into();
        let clean_session: String = raw_session
            .chars()
            .filter(|c| !c.is_control() && *c != '\r' && *c != '\n')
            .collect();
        Self {
            session_id: clean_session,
            agent_id: agent_id.into(),
            depth,
            max_depth: None,
            allow_user_queue: false,
            allow_agents: true,
            mcp_sharing_enabled: true,
            shared_mcp_servers: BTreeSet::new(),
            enabled_harnesses: HarnessKind::ALL
                .into_iter()
                .map(|k| k.as_str().to_owned())
                .collect(),
        }
    }

    pub fn with_max_depth(mut self, max_depth: Option<usize>) -> Self {
        self.max_depth = max_depth;
        self
    }

    pub fn with_allow_user_queue(mut self, allow: bool) -> Self {
        self.allow_user_queue = allow;
        self
    }

    pub fn with_allow_agents(mut self, allow: bool) -> Self {
        self.allow_agents = allow;
        self
    }

    pub fn with_mcp_sharing(
        mut self,
        enabled: bool,
        shared_servers: impl IntoIterator<Item = String>,
    ) -> Self {
        self.mcp_sharing_enabled = enabled;
        self.shared_mcp_servers = shared_servers.into_iter().collect();
        self
    }

    pub fn with_enabled_harnesses(
        mut self,
        harnesses: impl IntoIterator<Item = HarnessKind>,
    ) -> Self {
        self.enabled_harnesses = harnesses
            .into_iter()
            .map(|k| k.as_str().to_owned())
            .collect();
        self
    }

    pub fn with_enabled_harness_names(
        mut self,
        harnesses: impl IntoIterator<Item = String>,
    ) -> Self {
        self.enabled_harnesses = harnesses
            .into_iter()
            .map(|s| s.trim().to_ascii_lowercase())
            .collect();
        self
    }

    pub fn session_id(&self) -> &str {
        &self.session_id
    }

    pub fn agent_id(&self) -> &str {
        &self.agent_id
    }

    pub fn depth(&self) -> usize {
        self.depth
    }

    pub fn max_depth(&self) -> Option<usize> {
        self.max_depth
    }

    pub fn allow_user_queue(&self) -> bool {
        self.allow_user_queue
    }

    pub fn allow_agents(&self) -> bool {
        self.allow_agents
    }

    pub fn mcp_sharing_enabled(&self) -> bool {
        self.mcp_sharing_enabled
    }

    pub fn is_mcp_server_shared(&self, server: &str) -> bool {
        self.mcp_sharing_enabled && self.shared_mcp_servers.contains(server)
    }

    pub fn shared_mcp_servers(&self) -> &BTreeSet<String> {
        &self.shared_mcp_servers
    }

    pub fn is_harness_enabled(&self, kind: HarnessKind) -> bool {
        self.is_harness_name_enabled(kind.as_str())
    }

    pub fn is_harness_name_enabled(&self, name: &str) -> bool {
        self.enabled_harnesses
            .contains(&name.trim().to_ascii_lowercase())
    }

    pub fn can_spawn_child(&self) -> bool {
        self.max_depth.is_none_or(|max| self.depth < max)
    }
}

/// Active per-session token table with constant-time verification.
#[derive(Default)]
pub struct TokenRegistry {
    entries: Mutex<HashMap<[u8; 32], RelayScope>>,
}

impl TokenRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    /// Mint a fresh 256-bit cryptographic bearer token bound to `scope`.
    pub fn issue(&self, scope: RelayScope) -> Result<RelayToken> {
        let mut raw = [0u8; 32];
        getrandom::fill(&mut raw)
            .map_err(|_| HarnessError::Relay("secure randomness unavailable".into()))?;
        let token = RelayToken::new(URL_SAFE_NO_PAD.encode(raw));
        let digest = hash_token(token.expose());
        self.entries
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(digest, scope);
        Ok(token)
    }

    /// Authenticate a presented bearer string in constant time across stored digests.
    pub fn authenticate(&self, presented: &str) -> Option<RelayScope> {
        if presented.is_empty() {
            return None;
        }
        let presented_digest = hash_token(presented);
        let guard = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        let mut matched: Option<RelayScope> = None;
        for (stored, scope) in guard.iter() {
            if constant_time_eq_32(stored, &presented_digest) {
                matched = Some(scope.clone());
            }
        }
        matched
    }

    /// Revoke one token immediately (called when a harness child ends).
    pub fn revoke(&self, token: &RelayToken) -> bool {
        let digest = hash_token(token.expose());
        self.entries
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&digest)
            .is_some()
    }

    /// Revoke every token belonging to `session_id`.
    pub fn revoke_session(&self, session_id: &str) -> usize {
        let mut guard = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        let before = guard.len();
        guard.retain(|_, scope| scope.session_id() != session_id);
        before - guard.len()
    }

    /// Revoke every token belonging to one specific `(session_id, agent_id)` node.
    pub fn revoke_agent(&self, session_id: &str, agent_id: &str) -> usize {
        let mut guard = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        let before = guard.len();
        guard
            .retain(|_, scope| !(scope.session_id() == session_id && scope.agent_id() == agent_id));
        before - guard.len()
    }

    /// Revoke every active token across all sessions (called on relay shutdown).
    pub fn revoke_all(&self) -> usize {
        let mut guard = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        let count = guard.len();
        guard.clear();
        count
    }

    pub fn active_count(&self) -> usize {
        self.entries.lock().unwrap_or_else(|e| e.into_inner()).len()
    }
}

fn hash_token(raw: &str) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(raw.as_bytes());
    hasher.finalize().into()
}

fn constant_time_eq_32(a: &[u8; 32], b: &[u8; 32]) -> bool {
    let mut diff = 0u8;
    for i in 0..32 {
        diff |= a[i] ^ b[i];
    }
    diff == 0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn issue_authenticate_and_revoke_lifecycle() {
        let reg = TokenRegistry::new();
        let scope = RelayScope::new("sess-1", "child-1", 1)
            .with_max_depth(Some(2))
            .with_allow_user_queue(true)
            .with_mcp_sharing(true, ["docs".into()]);
        let tok = reg.issue(scope).unwrap();
        assert_eq!(format!("{tok:?}"), "RelayToken([redacted])");
        assert_eq!(format!("{tok}"), "[redacted]");

        let authed = reg.authenticate(tok.expose()).expect("valid token");
        assert_eq!(authed.agent_id(), "child-1");
        assert!(authed.is_mcp_server_shared("docs"));
        assert!(!authed.is_mcp_server_shared("private"));
        assert!(authed.can_spawn_child());

        assert!(reg.authenticate("wrong-token").is_none());
        assert!(reg.revoke(&tok));
        assert!(reg.authenticate(tok.expose()).is_none());
    }
}
