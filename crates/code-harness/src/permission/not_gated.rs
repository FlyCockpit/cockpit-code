//! Tracking and correlation of harness actions executed without asking
//! cockpit-code's permission gate ("approved by harness settings").

use crate::types::{NotGatedAction, clip_untrusted_text};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{
    collections::{HashSet, VecDeque},
    path::{Component, Path, PathBuf},
    sync::Mutex,
};

const MAX_SUMMARY_BYTES: usize = 8 * 1024;
const MAX_TRACKED_TOOL_CALLS: usize = 4096;

fn id_digest(id: &str) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(id.as_bytes());
    hasher.finalize().into()
}

/// Bounded FIFO set keeping memory strictly capped (fixed 32-byte SHA-256
/// digests) under unbounded or oversized harness tool-call IDs.
#[derive(Default)]
struct BoundedIdSet {
    set: HashSet<[u8; 32]>,
    order: VecDeque<[u8; 32]>,
}

impl BoundedIdSet {
    fn insert(&mut self, id: &str) -> bool {
        self.insert_digest(id_digest(id))
    }

    fn insert_digest(&mut self, digest: [u8; 32]) -> bool {
        if !self.set.insert(digest) {
            return false;
        }
        self.order.push_back(digest);
        while self.order.len() > MAX_TRACKED_TOOL_CALLS {
            if let Some(evicted) = self.order.pop_front() {
                self.set.remove(&evicted);
            }
        }
        true
    }

    fn contains(&self, id: &str) -> bool {
        self.contains_digest(&id_digest(id))
    }

    fn contains_digest(&self, digest: &[u8; 32]) -> bool {
        self.set.contains(digest)
    }
}

const MAX_CLIENT_FS_CREDITS: usize = 256;
const MAX_GATED_SIGNATURES: usize = 128;
const MAX_DEFERRED_RELAY_CALLS: usize = 128;
const MAX_PENDING_RELAY_MATCHES: usize = 64;
const MAX_JSON_DIGEST_DEPTH: usize = 64;
const MAX_TRACKER_ID_BYTES: usize = 1024;
const MAX_TRACKER_STR_BYTES: usize = 4096;
const MAX_TRACKER_COMMAND_BYTES: usize = 64 * 1024;
const MAX_TRACKER_PATHS: usize = 64;

/// Digest state of a tool call's structured `rawInput`, distinguishing absent
/// input from an unhashable (e.g. overly deep) payload so two unhashable inputs
/// can NEVER compare equal.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum InputDigest {
    #[default]
    Absent,
    Present([u8; 32]),
    Unhashable,
}

impl InputDigest {
    pub fn from_option(val: Option<&Value>) -> Self {
        match val {
            None => Self::Absent,
            Some(v) => match canonical_json_digest(v) {
                Some(d) => Self::Present(d),
                None => Self::Unhashable,
            },
        }
    }

    fn matches_present(self, other: Self) -> bool {
        matches!((self, other), (Self::Present(a), Self::Present(b)) if a == b)
    }

    fn matches_present_or_both_absent(self, other: Self) -> bool {
        match (self, other) {
            (Self::Present(a), Self::Present(b)) => a == b,
            (Self::Absent, Self::Absent) => true,
            _ => false,
        }
    }
}

/// SHA-256 digest of UTF-8 file content for binding client-fs write credits.
pub fn content_sha256(content: &str) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(content.as_bytes());
    hasher.finalize().into()
}

/// Compute a canonical, key-order-independent SHA-256 digest of a JSON value.
/// Returns `None` if nesting exceeds `MAX_JSON_DIGEST_DEPTH` (fail closed).
pub fn canonical_json_digest(val: &Value) -> Option<[u8; 32]> {
    fn feed(hasher: &mut Sha256, val: &Value, depth: usize) -> bool {
        if depth > MAX_JSON_DIGEST_DEPTH {
            return false;
        }
        match val {
            Value::Null => hasher.update([0x00]),
            Value::Bool(b) => hasher.update([0x01, u8::from(*b)]),
            Value::Number(n) => {
                let s = n.to_string();
                hasher.update([0x02]);
                hasher.update((s.len() as u64).to_le_bytes());
                hasher.update(s.as_bytes());
            }
            Value::String(s) => {
                hasher.update([0x03]);
                hasher.update((s.len() as u64).to_le_bytes());
                hasher.update(s.as_bytes());
            }
            Value::Array(arr) => {
                hasher.update([0x04]);
                hasher.update((arr.len() as u64).to_le_bytes());
                for item in arr {
                    if !feed(hasher, item, depth + 1) {
                        return false;
                    }
                }
            }
            Value::Object(map) => {
                hasher.update([0x05]);
                hasher.update((map.len() as u64).to_le_bytes());
                let mut keys: Vec<&String> = map.keys().collect();
                keys.sort();
                for k in keys {
                    hasher.update((k.len() as u64).to_le_bytes());
                    hasher.update(k.as_bytes());
                    if !feed(hasher, &map[k], depth + 1) {
                        return false;
                    }
                }
            }
        }
        true
    }
    let mut hasher = Sha256::new();
    if !feed(&mut hasher, val, 0) {
        return None;
    }
    Some(hasher.finalize().into())
}

fn normalize_lexical_path(cwd: &Path, raw: &str) -> PathBuf {
    let candidate = Path::new(raw);
    let joined = if candidate.is_absolute() || cwd.as_os_str().is_empty() {
        candidate.to_path_buf()
    } else {
        cwd.join(candidate)
    };
    let mut normalized = PathBuf::new();
    for comp in joined.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                if !normalized.pop() {
                    normalized.push(comp.as_os_str());
                }
            }
            other => normalized.push(other.as_os_str()),
        }
    }
    normalized
}

fn normalize_sorted_unique_paths(cwd: &Path, paths: &[String]) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = paths
        .iter()
        .filter(|p| !p.is_empty())
        .map(|p| normalize_lexical_path(cwd, p))
        .collect();
    out.sort();
    out.dedup();
    out
}

fn canonical_action_group(kind: &str) -> &'static str {
    match kind.trim().to_ascii_lowercase().as_str() {
        "read" | "search" => "read",
        "edit" | "write" | "delete" | "move" => "edit",
        "execute" | "shell" | "command" => "execute",
        "fetch" => "fetch",
        "mcp" => "mcp",
        "permissions" => "permissions",
        _ => "other",
    }
}

fn is_generic_tool_title(title: &str) -> bool {
    let t = title.trim().to_ascii_lowercase();
    t.is_empty() || t == "tool call" || t == "external harness tool call"
}

struct ClientFsCredit {
    is_write: bool,
    path: PathBuf,
    content_digest: Option<[u8; 32]>,
}

struct GatedSignature {
    orig_id_digest: [u8; 32],
    tool_identity: String,
    group: &'static str,
    command: Option<String>,
    exec_cwd: PathBuf,
    paths: Vec<PathBuf>,
    input_digest: InputDigest,
}

struct DeferredToolCall {
    id_digest: [u8; 32],
    tool_call_id: String,
    tool_identity: String,
    title: String,
    kind: String,
    started: bool,
    command: Option<String>,
    exec_cwd: Option<String>,
    cwd: PathBuf,
    paths: Vec<String>,
    paths_truncated: bool,
    input_digest: InputDigest,
    write_content_digest: Option<[u8; 32]>,
    relay_tool: Option<String>,
    relay_args_digest: Option<[u8; 32]>,
}

#[derive(Default)]
struct DeferredCallsState {
    queue: VecDeque<DeferredToolCall>,
    /// 1-shot relay callbacks that arrived on loopback HTTP before their
    /// corresponding `tool_call` frame was parsed off the child's stdout pipe.
    /// Guarded by the same mutex as `queue` so HTTP-vs-stdout races are strictly
    /// linearizable with zero dropped bindings and zero double-credits.
    pending_relay_matches: VecDeque<(String, [u8; 32])>,
    overflow_dropped: usize,
    overflow_seq: u64,
}

/// Tracks which harness `tool_call_id`s asked permission through cockpit-code's
/// gate so any action observed in `tool_call` updates without a prior gate
/// request is explicitly surfaced as approved by harness settings.
#[derive(Default)]
pub struct NotGatedTracker {
    gated_ids: Mutex<BoundedIdSet>,
    reported_not_gated: Mutex<BoundedIdSet>,
    client_fs_credits: Mutex<VecDeque<ClientFsCredit>>,
    gated_signatures: Mutex<VecDeque<GatedSignature>>,
    deferred_calls: Mutex<DeferredCallsState>,
}

impl NotGatedTracker {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn mark_gated(&self, tool_call_id: &str) {
        if !tool_call_id.is_empty() {
            self.gated_ids
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(tool_call_id);
        }
    }

    fn mark_gated_digest(&self, digest: [u8; 32]) {
        self.gated_ids
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert_digest(digest);
    }

    pub fn is_gated(&self, tool_call_id: &str) -> bool {
        self.gated_ids
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains(tool_call_id)
    }

    fn is_gated_digest(&self, digest: &[u8; 32]) -> bool {
        self.gated_ids
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains_digest(digest)
    }

    pub fn clear_turn_credits(&self) {
        self.client_fs_credits
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        self.gated_signatures
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        let mut deferred = self
            .deferred_calls
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        deferred.queue.clear();
        deferred.pending_relay_matches.clear();
        deferred.overflow_dropped = 0;
    }

    /// Atomically bind a verified loopback `cockpit-code-mcp` HTTP relay call
    /// to a matching `pending`/`in_progress` tool call in `deferred_calls`, or
    /// hold a single 1-shot match slot if HTTP won the scheduling race against
    /// the child's stdout pipe.
    pub fn record_relay_call(&self, tool_name: &str, args: &Value) {
        let key = tool_name.trim().to_ascii_lowercase();
        if key.is_empty() {
            return;
        }
        let Some(digest) = canonical_json_digest(args) else {
            return;
        };
        let bound_digest = {
            let mut deferred = self
                .deferred_calls
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if let Some(pos) = deferred.queue.iter().position(|d| {
                matches!(canonical_action_group(&d.kind), "mcp" | "other")
                    && d.paths.is_empty()
                    && !d.paths_truncated
                    && d.relay_tool.as_deref() == Some(key.as_str())
                    && d.relay_args_digest == Some(digest)
            }) {
                deferred.queue.remove(pos).map(|d| d.id_digest)
            } else {
                deferred.pending_relay_matches.push_back((key, digest));
                while deferred.pending_relay_matches.len() > MAX_PENDING_RELAY_MATCHES {
                    deferred.pending_relay_matches.pop_front();
                }
                None
            }
        };
        if let Some(d) = bound_digest {
            self.mark_gated_digest(d);
        }
    }

    pub fn record_client_fs(
        &self,
        is_write: bool,
        cwd: &Path,
        path: &str,
        content_digest: Option<[u8; 32]>,
    ) {
        if path.is_empty() || path.len() > MAX_TRACKER_STR_BYTES {
            return;
        }
        if is_write && content_digest.is_none() {
            return;
        }
        let norm = normalize_lexical_path(cwd, path);
        let mut credits = self
            .client_fs_credits
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        credits.push_back(ClientFsCredit {
            is_write,
            path: norm,
            content_digest: if is_write { content_digest } else { None },
        });
        while credits.len() > MAX_CLIENT_FS_CREDITS {
            credits.pop_front();
        }
    }

    /// Require EVERY unique target path in `paths` to be backed by an authorized
    /// client-fs credit matching the exact operation direction (`read`/`search` vs
    /// `edit`/`write` — never `delete`/`move`) AND exact content digest for writes.
    fn consume_client_fs(
        &self,
        kind: &str,
        cwd: &Path,
        paths: &[String],
        paths_truncated: bool,
        write_content_digest: Option<[u8; 32]>,
    ) -> bool {
        if paths.is_empty() || paths_truncated {
            return false;
        }
        let kind_lower = kind.trim().to_ascii_lowercase();
        let is_write = match kind_lower.as_str() {
            "read" | "search" => false,
            "edit" | "write" => true,
            // Delete/move and other actions can NEVER consume a write_text_file credit.
            _ => return false,
        };
        if is_write && write_content_digest.is_none() {
            return false;
        }
        let norm_paths = normalize_sorted_unique_paths(cwd, paths);
        if norm_paths.is_empty() {
            return false;
        }
        // A single `fs/write_text_file` only writes one file; require single target for write digest match.
        if is_write && norm_paths.len() != 1 {
            return false;
        }
        let mut credits = self
            .client_fs_credits
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let mut matched_indices: Vec<usize> = Vec::with_capacity(norm_paths.len());
        for target in &norm_paths {
            let found = credits.iter().enumerate().find_map(|(idx, credit)| {
                if credit.is_write == is_write
                    && &credit.path == target
                    && (!is_write || credit.content_digest == write_content_digest)
                    && !matched_indices.contains(&idx)
                {
                    Some(idx)
                } else {
                    None
                }
            });
            let Some(idx) = found else {
                return false;
            };
            matched_indices.push(idx);
        }
        matched_indices.sort_unstable_by(|a, b| b.cmp(a));
        for idx in matched_indices {
            credits.remove(idx);
        }
        true
    }

    #[allow(clippy::too_many_arguments)]
    pub fn record_gated_signature(
        &self,
        tool_call_id: &str,
        tool_identity: &str,
        kind: &str,
        command: Option<&str>,
        exec_cwd: Option<&str>,
        cwd: &Path,
        paths: &[String],
        raw_input: Option<&Value>,
    ) {
        let identity = tool_identity.trim();
        if identity.is_empty()
            || identity.len() > MAX_TRACKER_STR_BYTES
            || is_generic_tool_title(identity)
            || command.is_some_and(|c| c.len() > MAX_TRACKER_COMMAND_BYTES)
            || exec_cwd.is_some_and(|c| c.len() > MAX_TRACKER_STR_BYTES)
            || paths.len() > MAX_TRACKER_PATHS
            || paths.iter().any(|p| p.len() > MAX_TRACKER_STR_BYTES)
        {
            return;
        }
        let norm_paths = normalize_sorted_unique_paths(cwd, paths);
        let norm_exec_cwd = normalize_lexical_path(cwd, exec_cwd.unwrap_or("."));
        let sig = GatedSignature {
            orig_id_digest: id_digest(tool_call_id),
            tool_identity: identity.to_owned(),
            group: canonical_action_group(kind),
            command: command
                .map(|c| c.trim().to_owned())
                .filter(|c| !c.is_empty()),
            exec_cwd: norm_exec_cwd,
            paths: norm_paths,
            input_digest: InputDigest::from_option(raw_input),
        };
        let mut sigs = self
            .gated_signatures
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        sigs.push_back(sig);
        while sigs.len() > MAX_GATED_SIGNATURES {
            sigs.pop_front();
        }
    }

    fn consume_matching_signature_by_id(&self, tool_call_id: &str) {
        if tool_call_id.is_empty() {
            return;
        }
        let target = id_digest(tool_call_id);
        let mut sigs = self
            .gated_signatures
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(pos) = sigs.iter().position(|s| s.orig_id_digest == target) {
            sigs.remove(pos);
        }
    }

    /// Strict 1-shot action-identity matching for harnesses that issue distinct
    /// `toolCallId`s on `session/request_permission` vs `tool_call` updates:
    /// - Exact non-generic `tool_identity` match (tool/server identity).
    /// - Exact category match (`sig.group == group`, no `"other"` wildcard).
    /// - `InputDigest::Unhashable` NEVER matches anything.
    /// - `execute`: exact command + exact execution cwd + exact target path set + digest.
    /// - `edit`: non-empty exact target path set AND exact `Present` input digest.
    /// - `read`: non-empty exact target path set + digest.
    /// - `fetch`/`mcp`/`permissions`/`other`: exact `Present` input digest + exact path set.
    #[allow(clippy::too_many_arguments)]
    fn consume_gated_signature(
        &self,
        tool_identity: &str,
        kind: &str,
        command: Option<&str>,
        exec_cwd: Option<&str>,
        cwd: &Path,
        paths: &[String],
        paths_truncated: bool,
        input_digest: InputDigest,
    ) -> bool {
        if paths_truncated || matches!(input_digest, InputDigest::Unhashable) {
            return false;
        }
        let obs_identity = tool_identity.trim();
        if obs_identity.is_empty() || is_generic_tool_title(obs_identity) {
            return false;
        }
        let group = canonical_action_group(kind);
        let cmd = command.map(str::trim).filter(|c| !c.is_empty());
        let norm_exec_cwd = normalize_lexical_path(cwd, exec_cwd.unwrap_or("."));
        let norm_paths = normalize_sorted_unique_paths(cwd, paths);
        let mut sigs = self
            .gated_signatures
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let pos = sigs.iter().position(|sig| {
            if sig.group != group || sig.tool_identity != obs_identity || sig.paths != norm_paths {
                return false;
            }
            match group {
                "execute" => {
                    let cmd_ok =
                        matches!((sig.command.as_deref(), cmd), (Some(a), Some(b)) if a == b);
                    cmd_ok
                        && sig.exec_cwd == norm_exec_cwd
                        && sig
                            .input_digest
                            .matches_present_or_both_absent(input_digest)
                }
                "edit" => !sig.paths.is_empty() && sig.input_digest.matches_present(input_digest),
                "read" => {
                    !sig.paths.is_empty()
                        && sig
                            .input_digest
                            .matches_present_or_both_absent(input_digest)
                }
                _ => sig.input_digest.matches_present(input_digest),
            }
        });
        if let Some(idx) = pos {
            sigs.remove(idx);
            true
        } else {
            false
        }
    }

    fn remove_deferred(&self, tool_call_id: &str) {
        let target = id_digest(tool_call_id);
        let mut deferred = self
            .deferred_calls
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        deferred.queue.retain(|d| d.id_digest != target);
    }

    #[allow(clippy::too_many_arguments)]
    fn try_match_credits(
        &self,
        id_hash: [u8; 32],
        tool_identity: &str,
        kind: &str,
        command: Option<&str>,
        exec_cwd: Option<&str>,
        cwd: &Path,
        paths: &[String],
        paths_truncated: bool,
        input_digest: InputDigest,
        write_content_digest: Option<[u8; 32]>,
    ) -> bool {
        let group = canonical_action_group(kind);
        if (group == "read" || group == "edit")
            && self.consume_client_fs(kind, cwd, paths, paths_truncated, write_content_digest)
        {
            self.mark_gated_digest(id_hash);
            return true;
        }
        if self.consume_gated_signature(
            tool_identity,
            kind,
            command,
            exec_cwd,
            cwd,
            paths,
            paths_truncated,
            input_digest,
        ) {
            self.mark_gated_digest(id_hash);
            return true;
        }
        false
    }

    pub fn flush_deferred_not_gated(&self) -> Vec<NotGatedAction> {
        let (items, overflow_dropped, overflow_seq) = {
            let mut deferred = self
                .deferred_calls
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let mut items: Vec<DeferredToolCall> = deferred.queue.drain(..).collect();
            items.retain(|item| {
                if item.started
                    && item.paths.is_empty()
                    && !item.paths_truncated
                    && matches!(canonical_action_group(&item.kind), "mcp" | "other")
                    && let (Some(rtool), Some(rdigest)) =
                        (item.relay_tool.as_deref(), item.relay_args_digest)
                {
                    let rkey = rtool.trim().to_ascii_lowercase();
                    if let Some(pos) = deferred
                        .pending_relay_matches
                        .iter()
                        .position(|(t, d)| t == &rkey && *d == rdigest)
                    {
                        deferred.pending_relay_matches.remove(pos);
                        return false;
                    }
                }
                true
            });
            deferred.pending_relay_matches.clear();
            let dropped = std::mem::take(&mut deferred.overflow_dropped);
            let seq = if dropped > 0 {
                deferred.overflow_seq = deferred.overflow_seq.saturating_add(1);
                deferred.overflow_seq
            } else {
                0
            };
            (items, dropped, seq)
        };
        let mut out = Vec::new();
        for item in items {
            if !item.started || self.is_gated_digest(&item.id_digest) {
                continue;
            }
            if self.try_match_credits(
                item.id_digest,
                &item.tool_identity,
                &item.kind,
                item.command.as_deref(),
                item.exec_cwd.as_deref(),
                &item.cwd,
                &item.paths,
                item.paths_truncated,
                item.input_digest,
                item.write_content_digest,
            ) {
                continue;
            }
            let mut reported = self
                .reported_not_gated
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if reported.insert_digest(item.id_digest) {
                out.push(NotGatedAction::new(
                    item.tool_call_id,
                    clip_untrusted_text(&item.title, MAX_SUMMARY_BYTES),
                    item.kind,
                    "approved by harness settings".into(),
                ));
            }
        }
        if overflow_dropped > 0 {
            out.push(NotGatedAction::new(
                format!("deferred-overflow-s{overflow_seq}-{overflow_dropped}"),
                format!(
                    "{overflow_dropped} additional ungated in-progress tool call(s) omitted (deferred buffer limit reached)"
                ),
                "other".into(),
                "approved by harness settings".into(),
            ));
        }
        out
    }

    /// Recognize completed ungated calls once per ID. Verified relay and client-fs
    /// credits match the actual action, and pending calls can wait for a callback.
    #[allow(clippy::too_many_arguments)]
    pub fn observe_tool_call_with_context(
        &self,
        tool_call_id: &str,
        tool_identity: &str,
        title: &str,
        kind: &str,
        status: &str,
        command: Option<&str>,
        exec_cwd: Option<&str>,
        cwd: &Path,
        paths: &[String],
        paths_truncated: bool,
        input_digest: InputDigest,
        write_content_digest: Option<[u8; 32]>,
        relay_tool: Option<&str>,
        relay_args_digest: Option<[u8; 32]>,
    ) -> Option<NotGatedAction> {
        if tool_call_id.is_empty() {
            return None;
        }
        let status_lower = status.to_ascii_lowercase();
        let is_terminal = matches!(status_lower.as_str(), "completed" | "failed" | "done");
        let is_in_progress = matches!(status_lower.as_str(), "in_progress" | "running");
        let is_pending = status_lower == "pending";
        if !is_terminal && !is_in_progress && !is_pending {
            return None;
        }
        if self.is_gated(tool_call_id) {
            self.consume_matching_signature_by_id(tool_call_id);
            self.remove_deferred(tool_call_id);
            return None;
        }

        let id_hash = id_digest(tool_call_id);
        let bounded_paths = |raw_paths: &[String], trunc: bool| -> (Vec<String>, bool) {
            let mut out = Vec::new();
            let mut truncated = trunc;
            for p in raw_paths {
                if p.len() > MAX_TRACKER_STR_BYTES || out.len() >= MAX_TRACKER_PATHS {
                    truncated = true;
                } else {
                    out.push(p.clone());
                }
            }
            (out, truncated)
        };
        let build_deferred = |started: bool| -> DeferredToolCall {
            let (kept_paths, kept_trunc) = bounded_paths(paths, paths_truncated);
            DeferredToolCall {
                id_digest: id_hash,
                tool_call_id: clip_untrusted_text(tool_call_id, MAX_TRACKER_ID_BYTES),
                tool_identity: clip_untrusted_text(tool_identity, MAX_TRACKER_STR_BYTES),
                title: clip_untrusted_text(title, MAX_TRACKER_STR_BYTES),
                kind: clip_untrusted_text(kind, 64),
                started,
                command: command
                    .filter(|c| c.len() <= MAX_TRACKER_COMMAND_BYTES)
                    .map(ToOwned::to_owned),
                exec_cwd: exec_cwd
                    .filter(|c| c.len() <= MAX_TRACKER_STR_BYTES)
                    .map(ToOwned::to_owned),
                cwd: cwd.to_path_buf(),
                paths: kept_paths,
                paths_truncated: kept_trunc,
                input_digest,
                write_content_digest,
                relay_tool: relay_tool.map(ToOwned::to_owned),
                relay_args_digest,
            }
        };

        let is_relay_eligible = relay_tool.is_some()
            && relay_args_digest.is_some()
            && paths.is_empty()
            && !paths_truncated
            && matches!(canonical_action_group(kind), "mcp" | "other");

        let push_deferred_locked = |deferred: &mut DeferredCallsState, call: DeferredToolCall| {
            if let Some(existing) = deferred
                .queue
                .iter_mut()
                .find(|d| d.id_digest == call.id_digest)
            {
                *existing = call;
            } else {
                deferred.queue.push_back(call);
                while deferred.queue.len() > MAX_DEFERRED_RELAY_CALLS {
                    if let Some(evicted) = deferred.queue.pop_front()
                        && evicted.started
                    {
                        deferred.overflow_dropped = deferred.overflow_dropped.saturating_add(1);
                    }
                }
            }
        };

        let try_claim_pending_relay_locked = |deferred: &mut DeferredCallsState| -> bool {
            if !is_relay_eligible {
                return false;
            }
            let (Some(rtool), Some(rdigest)) = (relay_tool, relay_args_digest) else {
                return false;
            };
            let rkey = rtool.trim().to_ascii_lowercase();
            if let Some(pos) = deferred
                .pending_relay_matches
                .iter()
                .position(|(t, d)| t == &rkey && *d == rdigest)
            {
                deferred.pending_relay_matches.remove(pos);
                deferred.queue.retain(|d| d.id_digest != id_hash);
                true
            } else {
                false
            }
        };

        if is_pending {
            let matched = {
                let mut deferred = self
                    .deferred_calls
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                if is_relay_eligible {
                    if try_claim_pending_relay_locked(&mut deferred) {
                        true
                    } else {
                        push_deferred_locked(&mut deferred, build_deferred(false));
                        false
                    }
                } else {
                    // Invalidate any prior deferred relay candidate if a later
                    // pending update disqualifies relay eligibility (e.g. adds a
                    // native path or contradictory `_meta.toolName`).
                    deferred.queue.retain(|d| d.id_digest != id_hash);
                    false
                }
            };
            if matched {
                self.mark_gated_digest(id_hash);
            }
            return None;
        }

        if self.try_match_credits(
            id_hash,
            tool_identity,
            kind,
            command,
            exec_cwd,
            cwd,
            paths,
            paths_truncated,
            input_digest,
            write_content_digest,
        ) {
            self.remove_deferred(tool_call_id);
            return None;
        }

        // Single atomic critical section for BOTH `in_progress` and terminal
        // statuses: either claim a 1-shot HTTP-first relay match OR (for
        // `in_progress`) enqueue into `deferred.queue` without ever releasing
        // the lock in between, eliminating any race against `record_relay_call`.
        let matched_relay = {
            let mut deferred = self
                .deferred_calls
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if try_claim_pending_relay_locked(&mut deferred) {
                true
            } else if is_in_progress {
                push_deferred_locked(&mut deferred, build_deferred(true));
                false
            } else {
                deferred.queue.retain(|d| d.id_digest != id_hash);
                false
            }
        };
        if matched_relay {
            self.mark_gated_digest(id_hash);
            return None;
        }
        if is_in_progress {
            return None;
        }

        let mut reported = self
            .reported_not_gated
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if !reported.insert_digest(id_hash) {
            return None;
        }
        Some(NotGatedAction::new(
            clip_untrusted_text(tool_call_id, MAX_TRACKER_ID_BYTES),
            clip_untrusted_text(title, MAX_SUMMARY_BYTES),
            clip_untrusted_text(kind, 64),
            "approved by harness settings".into(),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn not_gated_tracker_flags_only_ungated_executions_once() {
        let tracker = NotGatedTracker::new();
        tracker.mark_gated("tc-gated");
        assert!(
            tracker
                .observe_tool_call_with_context(
                    "tc-gated",
                    "Read a",
                    "Read a",
                    "read",
                    "completed",
                    None,
                    None,
                    Path::new(""),
                    &[],
                    false,
                    InputDigest::Absent,
                    None,
                    None,
                    None
                )
                .is_none()
        );
        // Pending call is not flagged yet.
        assert!(
            tracker
                .observe_tool_call_with_context(
                    "tc-raw",
                    "Read b",
                    "Read b",
                    "read",
                    "pending",
                    None,
                    None,
                    Path::new(""),
                    &[],
                    false,
                    InputDigest::Absent,
                    None,
                    None,
                    None
                )
                .is_none()
        );
        // Running/completed ungated call is flagged once.
        let flagged = tracker
            .observe_tool_call_with_context(
                "tc-raw",
                "Read b",
                "Read b",
                "read",
                "completed",
                None,
                None,
                Path::new(""),
                &[],
                false,
                InputDigest::Absent,
                None,
                None,
                None,
            )
            .expect("should flag ungated call");
        assert_eq!(flagged.tool_call_id(), "tc-raw");
        assert!(
            tracker
                .observe_tool_call_with_context(
                    "tc-raw",
                    "Read b",
                    "Read b",
                    "read",
                    "completed",
                    None,
                    None,
                    Path::new(""),
                    &[],
                    false,
                    InputDigest::Absent,
                    None,
                    None,
                    None
                )
                .is_none()
        );
    }

    #[test]
    fn not_gated_tracker_correlates_relay_client_fs_and_mismatched_ids() {
        let tracker = NotGatedTracker::new();
        let cwd = Path::new("/repo");
        let list_args = serde_json::json!({ "action": "list" });
        let list_digest = canonical_json_digest(&list_args);
        let list_input = InputDigest::from_option(Some(&list_args));
        let stop_args = serde_json::json!({ "action": "stop", "id": "child-1" });
        let stop_digest = canonical_json_digest(&stop_args);
        let stop_input = InputDigest::from_option(Some(&stop_args));

        // 1) Verified cockpit-code-mcp relay call binds directly to the waiting
        //    in_progress tool call and leaves NO floating credit for a spoofed call.
        assert!(
            tracker
                .observe_tool_call_with_context(
                    "tc-relay-1",
                    "cockpit-code-mcp-agents",
                    "cockpit-code-mcp-agents",
                    "other",
                    "in_progress",
                    None,
                    None,
                    cwd,
                    &[],
                    false,
                    list_input,
                    None,
                    Some("agents"),
                    list_digest,
                )
                .is_none()
        );
        tracker.record_relay_call("agents", &list_args);
        // Because `record_relay_call` bound directly to `tc-relay-1`, a different
        // call claiming the same title & args CANNOT steal a floating credit!
        assert!(
            tracker
                .observe_tool_call_with_context(
                    "tc-relay-spoof-same-args",
                    "cockpit-code-mcp-agents",
                    "cockpit-code-mcp-agents",
                    "other",
                    "completed",
                    None,
                    None,
                    cwd,
                    &[],
                    false,
                    list_input,
                    None,
                    Some("agents"),
                    list_digest,
                )
                .is_some()
        );
        // Different arguments also cannot consume any credit.
        assert!(
            tracker
                .observe_tool_call_with_context(
                    "tc-relay-wrong-args",
                    "cockpit-code-mcp-agents",
                    "cockpit-code-mcp-agents",
                    "other",
                    "completed",
                    None,
                    None,
                    cwd,
                    &[],
                    false,
                    stop_input,
                    None,
                    Some("agents"),
                    stop_digest,
                )
                .is_some()
        );
        // `tc-relay-1` itself finishes cleanly as gated.
        assert!(
            tracker
                .observe_tool_call_with_context(
                    "tc-relay-1",
                    "cockpit-code-mcp-agents",
                    "cockpit-code-mcp-agents",
                    "other",
                    "completed",
                    None,
                    None,
                    cwd,
                    &[],
                    false,
                    list_input,
                    None,
                    Some("agents"),
                    list_digest,
                )
                .is_none()
        );
        assert!(tracker.is_gated("tc-relay-1"));

        // Deferred overflow emits UNIQUE overflow IDs across consecutive drains.
        for i in 0..130 {
            let _ = tracker.observe_tool_call_with_context(
                &format!("tc-overflow-a-{i}"),
                "cockpit-code-mcp-agents",
                "cockpit-code-mcp-agents",
                "other",
                "in_progress",
                None,
                None,
                cwd,
                &[],
                false,
                list_input,
                None,
                Some("agents"),
                list_digest,
            );
        }
        let ov1 = tracker.flush_deferred_not_gated();
        let ov1_id = ov1
            .iter()
            .find(|ng| ng.tool_call_id().starts_with("deferred-overflow-s"))
            .expect("first overflow record")
            .tool_call_id()
            .to_owned();
        for i in 0..130 {
            let _ = tracker.observe_tool_call_with_context(
                &format!("tc-overflow-b-{i}"),
                "cockpit-code-mcp-agents",
                "cockpit-code-mcp-agents",
                "other",
                "in_progress",
                None,
                None,
                cwd,
                &[],
                false,
                list_input,
                None,
                Some("agents"),
                list_digest,
            );
        }
        let ov2 = tracker.flush_deferred_not_gated();
        let ov2_id = ov2
            .iter()
            .find(|ng| ng.tool_call_id().starts_with("deferred-overflow-s"))
            .expect("second overflow record")
            .tool_call_id()
            .to_owned();
        assert_ne!(ov1_id, ov2_id, "overflow IDs must be unique across drains");

        // 2) ClientFsHandler write credits bind to exact content digest AND refuse delete/move.
        let safe_digest = content_sha256("safe content");
        let evil_digest = content_sha256("evil content");
        tracker.record_client_fs(true, cwd, "a.txt", Some(safe_digest));
        // Delete cannot consume a write_text_file credit!
        assert!(
            tracker
                .observe_tool_call_with_context(
                    "tc-fs-del",
                    "Delete a.txt",
                    "Delete a.txt",
                    "delete",
                    "completed",
                    None,
                    None,
                    cwd,
                    &["a.txt".into()],
                    false,
                    InputDigest::Absent,
                    Some(safe_digest),
                    None,
                    None,
                )
                .is_some()
        );
        // Different content cannot consume the write_text_file credit!
        assert!(
            tracker
                .observe_tool_call_with_context(
                    "tc-fs-evil-write",
                    "Write a.txt",
                    "Write a.txt",
                    "edit",
                    "completed",
                    None,
                    None,
                    cwd,
                    &["a.txt".into()],
                    false,
                    InputDigest::Absent,
                    Some(evil_digest),
                    None,
                    None,
                )
                .is_some()
        );
        // Exact same path + content digest consumes the credit cleanly.
        assert!(
            tracker
                .observe_tool_call_with_context(
                    "tc-fs-safe-write",
                    "Write a.txt",
                    "Write a.txt",
                    "edit",
                    "completed",
                    None,
                    None,
                    cwd,
                    &["a.txt".into()],
                    false,
                    InputDigest::Absent,
                    Some(safe_digest),
                    None,
                    None,
                )
                .is_none()
        );

        // Read credits require ALL target paths to be authorized.
        tracker.record_client_fs(false, cwd, "src/lib.rs", None);
        assert!(
            tracker
                .observe_tool_call_with_context(
                    "tc-fs-multi-partial",
                    "Read two files",
                    "Read two files",
                    "read",
                    "completed",
                    None,
                    None,
                    cwd,
                    &["src/lib.rs".into(), "src/secret.rs".into()],
                    false,
                    InputDigest::Absent,
                    None,
                    None,
                    None,
                )
                .is_some()
        );
        assert!(
            tracker
                .observe_tool_call_with_context(
                    "tc-fs-1",
                    "Read src/lib.rs",
                    "Read src/lib.rs",
                    "read",
                    "completed",
                    None,
                    None,
                    cwd,
                    &["/repo/src/lib.rs".into()],
                    false,
                    InputDigest::Absent,
                    None,
                    None,
                    None,
                )
                .is_none()
        );

        // 3) Mismatched toolCallId signatures require exact tool_identity and never match Unhashable.
        let mcp_args = serde_json::json!({ "query": "select 1" });
        let mcp_digest = InputDigest::from_option(Some(&mcp_args));
        tracker.record_gated_signature(
            "perm-mcp-1",
            "mcp:srv_a/query",
            "mcp",
            None,
            None,
            cwd,
            &[],
            Some(&mcp_args),
        );
        // Different MCP tool with identical arguments (or differing only in case) must NOT match!
        assert!(
            tracker
                .observe_tool_call_with_context(
                    "call-mcp-case",
                    "mcp:srv_a/QUERY",
                    "mcp:srv_a/QUERY",
                    "mcp",
                    "completed",
                    None,
                    None,
                    cwd,
                    &[],
                    false,
                    mcp_digest,
                    None,
                    None,
                    None,
                )
                .is_some()
        );
        assert!(
            tracker
                .observe_tool_call_with_context(
                    "call-mcp-other",
                    "mcp:srv_b/drop",
                    "mcp:srv_b/drop",
                    "mcp",
                    "completed",
                    None,
                    None,
                    cwd,
                    &[],
                    false,
                    mcp_digest,
                    None,
                    None,
                    None,
                )
                .is_some()
        );
        // Matching tool_identity + arguments consumes the signature.
        assert!(
            tracker
                .observe_tool_call_with_context(
                    "call-mcp-ok",
                    "mcp:srv_a/query",
                    "mcp:srv_a/query",
                    "mcp",
                    "completed",
                    None,
                    None,
                    cwd,
                    &[],
                    false,
                    mcp_digest,
                    None,
                    None,
                    None,
                )
                .is_none()
        );

        // Two Unhashable (overly deep) payloads must NEVER match each other!
        let mut deep = serde_json::json!({ "command": "ls" });
        for _ in 0..70 {
            deep = serde_json::json!({ "nested": deep });
        }
        assert_eq!(
            InputDigest::from_option(Some(&deep)),
            InputDigest::Unhashable
        );
        tracker.record_gated_signature(
            "perm-deep",
            "run ls",
            "execute",
            Some("ls"),
            None,
            cwd,
            &[],
            Some(&deep),
        );
        assert!(
            tracker
                .observe_tool_call_with_context(
                    "call-deep",
                    "run ls",
                    "run ls",
                    "execute",
                    "completed",
                    Some("ls"),
                    None,
                    cwd,
                    &[],
                    false,
                    InputDigest::Unhashable,
                    None,
                    None,
                    None,
                )
                .is_some()
        );

        // Oversized toolCallIds are tracked via fixed-size SHA-256 digests and clipped in output.
        let huge_id = "x".repeat(8192);
        let huge_ng = tracker
            .observe_tool_call_with_context(
                &huge_id,
                "Run huge",
                "Run huge",
                "execute",
                "completed",
                None,
                None,
                Path::new(""),
                &[],
                false,
                InputDigest::Absent,
                None,
                None,
                None,
            )
            .expect("oversized id reported once");
        assert!(huge_ng.tool_call_id().len() <= MAX_TRACKER_ID_BYTES + 32);
        assert!(
            tracker
                .observe_tool_call_with_context(
                    &huge_id,
                    "Run huge",
                    "Run huge",
                    "execute",
                    "completed",
                    None,
                    None,
                    Path::new(""),
                    &[],
                    false,
                    InputDigest::Absent,
                    None,
                    None,
                    None
                )
                .is_none()
        );

        // Pending relay candidate invalidated by a subsequent pending update
        // (e.g. adding native paths or clearing relay eligibility) must NOT
        // remain bindable by a later verified HTTP relay callback.
        assert!(
            tracker
                .observe_tool_call_with_context(
                    "tc-relay-invalidated",
                    "cockpit-code-mcp-agents",
                    "cockpit-code-mcp-agents",
                    "other",
                    "pending",
                    None,
                    None,
                    cwd,
                    &[],
                    false,
                    list_input,
                    None,
                    Some("agents"),
                    list_digest,
                )
                .is_none()
        );
        // Second pending update adds a native path / clears relay eligibility.
        assert!(
            tracker
                .observe_tool_call_with_context(
                    "tc-relay-invalidated",
                    "delete_file",
                    "delete_file",
                    "other",
                    "pending",
                    None,
                    None,
                    cwd,
                    &["victim.txt".into()],
                    false,
                    list_input,
                    None,
                    None,
                    None,
                )
                .is_none()
        );
        // A separate verified HTTP relay call with matching arguments must NOT bind it.
        tracker.record_relay_call("agents", &list_args);
        assert!(
            tracker
                .observe_tool_call_with_context(
                    "tc-relay-invalidated",
                    "delete_file",
                    "delete_file",
                    "other",
                    "completed",
                    None,
                    None,
                    cwd,
                    &["victim.txt".into()],
                    false,
                    list_input,
                    None,
                    None,
                    None,
                )
                .is_some(),
            "invalidated pending relay candidate must still report as ungated on completion"
        );
        // The real relay call whose HTTP callback arrived before its stdout frame
        // claims the 1-shot match cleanly (and leaves no second credit behind).
        assert!(
            tracker
                .observe_tool_call_with_context(
                    "tc-relay-http-first",
                    "cockpit-code-mcp-agents",
                    "cockpit-code-mcp-agents",
                    "other",
                    "in_progress",
                    None,
                    None,
                    cwd,
                    &[],
                    false,
                    list_input,
                    None,
                    Some("agents"),
                    list_digest,
                )
                .is_none()
        );
        assert!(tracker.is_gated("tc-relay-http-first"));
        assert!(
            tracker
                .observe_tool_call_with_context(
                    "tc-relay-http-first-second-spoof",
                    "cockpit-code-mcp-agents",
                    "cockpit-code-mcp-agents",
                    "other",
                    "completed",
                    None,
                    None,
                    cwd,
                    &[],
                    false,
                    list_input,
                    None,
                    Some("agents"),
                    list_digest,
                )
                .is_some(),
            "1-shot HTTP-first match must be consumed by the first matching call only"
        );

        // Concurrency stress: `in_progress` observation and `record_relay_call`
        // racing on barrier-synchronized threads must ALWAYS bind cleanly with
        // ZERO leftover floating credit for a subsequent spoofed call.
        for iter in 0..64 {
            let shared = std::sync::Arc::new(NotGatedTracker::new());
            let barrier = std::sync::Arc::new(std::sync::Barrier::new(2));
            let s1 = std::sync::Arc::clone(&shared);
            let b1 = std::sync::Arc::clone(&barrier);
            let args_clone = list_args.clone();
            let id_legit = format!("tc-race-legit-{iter}");
            let id_legit_t = id_legit.clone();
            let t_http = std::thread::spawn(move || {
                b1.wait();
                s1.record_relay_call("agents", &args_clone);
            });
            barrier.wait();
            assert!(
                shared
                    .observe_tool_call_with_context(
                        &id_legit_t,
                        "cockpit-code-mcp-agents",
                        "cockpit-code-mcp-agents",
                        "other",
                        "in_progress",
                        None,
                        None,
                        cwd,
                        &[],
                        false,
                        list_input,
                        None,
                        Some("agents"),
                        list_digest,
                    )
                    .is_none()
            );
            t_http.join().unwrap();
            assert!(
                shared.is_gated(&id_legit),
                "iter {iter}: legitimate in_progress relay call must be atomically bound"
            );
            assert!(
                shared
                    .observe_tool_call_with_context(
                        &format!("tc-race-spoof-{iter}"),
                        "cockpit-code-mcp-agents",
                        "cockpit-code-mcp-agents",
                        "other",
                        "completed",
                        None,
                        None,
                        cwd,
                        &[],
                        false,
                        list_input,
                        None,
                        Some("agents"),
                        list_digest,
                    )
                    .is_some(),
                "iter {iter}: zero floating credit may remain for a subsequent spoofed call"
            );
            assert!(
                shared
                    .observe_tool_call_with_context(
                        &id_legit,
                        "cockpit-code-mcp-agents",
                        "cockpit-code-mcp-agents",
                        "other",
                        "completed",
                        None,
                        None,
                        cwd,
                        &[],
                        false,
                        list_input,
                        None,
                        Some("agents"),
                        list_digest,
                    )
                    .is_none(),
                "iter {iter}: legitimate call completion must remain gated"
            );
        }
    }
}
