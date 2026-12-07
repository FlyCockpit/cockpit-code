//! Bounded per-session ACP tool-call metadata cache.
//!
//! ACP `tool_call_update` notifications frequently omit fields (`title`, `kind`,
//! `rawInput`, `locations`) that were sent on the initial `tool_call` or on
//! `session/request_permission`. This cache merges fields per `toolCallId` while
//! keeping total memory bounded.

use crate::{
    acp_client::parse::{
        RawToolCallUpdate, extract_command_from_input, extract_relay_tool_name,
        extract_write_content_from_input, input_looks_like_edit, input_looks_like_execution,
    },
    permission::{InputDigest, canonical_json_digest, content_sha256},
    types::{RELAY_SERVER_NAME, RelayToken, redact_token},
};
use serde_json::Value;
use std::collections::{HashMap, HashSet, VecDeque};

const MAX_CACHED_TOOL_CALL_META: usize = 1024;
const MAX_PATHS_PER_TOOL_CALL: usize = 64;
const MAX_PATH_BYTES: usize = 4096;
const MAX_TITLE_BYTES: usize = 1024;
const MAX_META_TOOL_BYTES: usize = 256;
const MAX_CACHED_RAW_INPUT_BYTES: usize = 64 * 1024;
const MAX_CACHED_RAW_OUTPUT_BYTES: usize = 64 * 1024;
const MAX_CACHED_CONTENT_BYTES: usize = 32 * 1024;
const MAX_TOTAL_CACHE_BYTES: usize = 4 * 1024 * 1024;

fn is_generic_title(t: &str) -> bool {
    let trimmed = t.trim();
    trimmed.is_empty()
        || trimmed.eq_ignore_ascii_case("tool call")
        || trimmed.eq_ignore_ascii_case("external harness tool call")
}

fn extract_raw_output_excerpt(val: &Value, secret: Option<&RelayToken>) -> Option<String> {
    if val.is_null() {
        return None;
    }
    if let Some(s) = val.as_str() {
        let trimmed = s.trim();
        return (!trimmed.is_empty())
            .then(|| clip_cache_str(trimmed, MAX_CACHED_CONTENT_BYTES, secret));
    }
    if let Some(obj) = val.as_object() {
        if let Some(arr) = obj.get("content").and_then(Value::as_array) {
            let texts: Vec<&str> = arr
                .iter()
                .filter_map(|item| {
                    item.get("text").and_then(Value::as_str).or_else(|| {
                        item.get("content")
                            .and_then(|c| c.get("text"))
                            .and_then(Value::as_str)
                    })
                })
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .collect();
            if !texts.is_empty() {
                return Some(clip_cache_str(
                    &texts.join("\n"),
                    MAX_CACHED_CONTENT_BYTES,
                    secret,
                ));
            }
        }
        let mut parts = Vec::new();
        for key in ["output", "stdout", "stderr", "error", "message"] {
            if let Some(v) = obj.get(key) {
                if let Some(s) = v.as_str() {
                    let trimmed = s.trim();
                    if !trimmed.is_empty() {
                        parts.push(clip_cache_str(trimmed, MAX_CACHED_CONTENT_BYTES, secret));
                    }
                } else if let Some(msg) = v.get("message").and_then(Value::as_str) {
                    let trimmed = msg.trim();
                    if !trimmed.is_empty() {
                        parts.push(clip_cache_str(trimmed, MAX_CACHED_CONTENT_BYTES, secret));
                    }
                }
            }
        }
        if let Some(code) = obj
            .get("exitCode")
            .or_else(|| obj.get("exit_code"))
            .and_then(Value::as_i64)
            && code != 0
        {
            parts.push(format!("exit {code}"));
        }
        if !parts.is_empty() {
            return Some(clip_cache_str(
                &parts.join("\n"),
                MAX_CACHED_CONTENT_BYTES,
                secret,
            ));
        }
    }
    let rendered = val.to_string();
    let trimmed = rendered.trim();
    (!trimmed.is_empty() && trimmed != "{}" && trimmed != "[]")
        .then(|| clip_cache_str(trimmed, MAX_CACHED_CONTENT_BYTES, secret))
}

fn bounded_raw_output(
    val: Value,
    secret: Option<&RelayToken>,
) -> (Option<Value>, usize, Option<String>) {
    let serialized_len = serde_json::to_vec(&val)
        .map(|v| v.len())
        .unwrap_or(usize::MAX);
    if serialized_len <= MAX_CACHED_RAW_OUTPUT_BYTES {
        (Some(val), serialized_len, None)
    } else {
        let excerpt = extract_raw_output_excerpt(&val, secret);
        (None, 0, excerpt)
    }
}

fn clip_cache_str(s: &str, max_bytes: usize, secret: Option<&RelayToken>) -> String {
    let redacted = redact_token(s, secret);
    if redacted.len() <= max_bytes {
        return redacted;
    }
    let mut end = max_bytes;
    while end > 0 && !redacted.is_char_boundary(end) {
        end -= 1;
    }
    redacted[..end].to_owned()
}

struct BoundedRawInput {
    value: Option<Value>,
    digest: InputDigest,
    write_digest: Option<[u8; 32]>,
    bytes: usize,
    looks_exec: bool,
    looks_edit: bool,
    dropped: bool,
    relay_tool_from_input: Option<&'static str>,
    relay_args_digest: Option<[u8; 32]>,
}

fn bounded_raw_input(val: Value, title: &str, meta_tool_name: Option<&str>) -> BoundedRawInput {
    let digest = InputDigest::from_option(Some(&val));
    let write_digest = extract_write_content_from_input(&val).map(content_sha256);
    let looks_exec = extract_command_from_input(&val).is_some() || input_looks_like_execution(&val);
    let looks_edit = input_looks_like_edit(&val);
    let relay_tool_from_input = extract_relay_tool_name(title, Some(&val), meta_tool_name);
    let relay_args_digest = if relay_tool_from_input.is_some() {
        if val
            .get("server")
            .and_then(Value::as_str)
            .is_some_and(|s| s.eq_ignore_ascii_case(RELAY_SERVER_NAME))
            && let Some(args) = val.get("arguments")
        {
            canonical_json_digest(args)
        } else if let InputDigest::Present(d) = digest {
            Some(d)
        } else {
            None
        }
    } else {
        None
    };
    let serialized_len = serde_json::to_vec(&val)
        .map(|v| v.len())
        .unwrap_or(usize::MAX);
    if serialized_len <= MAX_CACHED_RAW_INPUT_BYTES {
        BoundedRawInput {
            value: Some(val),
            digest,
            write_digest,
            bytes: serialized_len,
            looks_exec,
            looks_edit,
            dropped: false,
            relay_tool_from_input,
            relay_args_digest,
        }
    } else {
        BoundedRawInput {
            value: None,
            digest,
            write_digest,
            bytes: 0,
            looks_exec,
            looks_edit,
            dropped: true,
            relay_tool_from_input,
            relay_args_digest,
        }
    }
}

#[derive(Clone, Default)]
struct CachedToolCallMeta {
    title: Option<String>,
    kind: Option<String>,
    raw_input: Option<Value>,
    raw_input_bytes: usize,
    raw_input_dropped: bool,
    raw_output: Option<Value>,
    raw_output_bytes: usize,
    content: Option<String>,
    looks_exec: bool,
    looks_edit: bool,
    relay_tool_from_input: Option<&'static str>,
    relay_args_digest: Option<[u8; 32]>,
    input_digest: InputDigest,
    write_content_digest: Option<[u8; 32]>,
    paths: Vec<String>,
    path_set: HashSet<String>,
    paths_truncated: bool,
    meta_tool_name: Option<String>,
    approx_bytes: usize,
}

pub(super) struct PermissionSeed<'a> {
    pub(super) id: &'a str,
    pub(super) title: &'a str,
    pub(super) kind: &'a str,
    pub(super) paths: &'a [String],
    pub(super) raw_input: Option<&'a Value>,
    pub(super) raw_output: Option<Value>,
    pub(super) content: Option<String>,
    pub(super) meta_tool_name: Option<&'a str>,
}

impl CachedToolCallMeta {
    fn approx_bytes(&self) -> usize {
        self.approx_bytes
    }

    fn recompute_bytes(&mut self) -> usize {
        let mut total = self.title.as_ref().map_or(0, String::len)
            + self.kind.as_ref().map_or(0, String::len)
            + self.raw_input_bytes
            + self.raw_output_bytes
            + self.content.as_ref().map_or(0, String::len)
            + self.meta_tool_name.as_ref().map_or(0, String::len);
        for p in &self.paths {
            total = total.saturating_add(p.len().saturating_mul(2));
        }
        self.approx_bytes = total;
        total
    }

    fn push_paths(&mut self, paths: impl IntoIterator<Item = String>) {
        for p in paths {
            if p.is_empty() {
                continue;
            }
            if p.len() > MAX_PATH_BYTES {
                self.paths_truncated = true;
                continue;
            }
            if self.path_set.contains(&p) {
                continue;
            }
            if self.paths.len() >= MAX_PATHS_PER_TOOL_CALL {
                self.paths_truncated = true;
                continue;
            }
            self.path_set.insert(p.clone());
            self.paths.push(p);
        }
    }

    fn seed_permission(
        &mut self,
        seed: PermissionSeed<'_>,
        secret: Option<&RelayToken>,
    ) -> (usize, usize) {
        let old_bytes = self.approx_bytes;
        let t = seed.title.trim();
        if !t.is_empty()
            && !t.eq_ignore_ascii_case("external harness tool call")
            && (!is_generic_title(t) || self.title.is_none())
        {
            self.title = Some(clip_cache_str(t, MAX_TITLE_BYTES, secret));
        }
        let k = seed.kind.trim();
        if !k.is_empty() && (!k.eq_ignore_ascii_case("other") || self.kind.is_none()) {
            self.kind = Some(clip_cache_str(k, 64, secret));
        }
        if let Some(meta) = seed.meta_tool_name.map(str::trim).filter(|s| !s.is_empty()) {
            self.meta_tool_name = Some(clip_cache_str(meta, MAX_META_TOOL_BYTES, secret));
        }
        if matches!(self.input_digest, InputDigest::Absent)
            && let Some(ri) = seed.raw_input
        {
            let cur_title = self.title.as_deref().unwrap_or(seed.title);
            let b = bounded_raw_input(ri.clone(), cur_title, self.meta_tool_name.as_deref());
            self.raw_input = b.value;
            self.raw_input_bytes = b.bytes;
            self.raw_input_dropped = b.dropped;
            self.looks_exec |= b.looks_exec;
            self.looks_edit |= b.looks_edit;
            self.relay_tool_from_input = b.relay_tool_from_input;
            self.relay_args_digest = b.relay_args_digest;
            self.input_digest = b.digest;
            self.write_content_digest = b.write_digest;
        }
        let mut raw_output_excerpt = None;
        if self.raw_output.is_none()
            && let Some(raw_output) = seed.raw_output
        {
            let (val, bytes, excerpt) = bounded_raw_output(raw_output, secret);
            self.raw_output = val;
            self.raw_output_bytes = bytes;
            raw_output_excerpt = excerpt;
        }
        if self.content.is_none() {
            if let Some(content) = seed.content
                && !content.trim().is_empty()
            {
                self.content = Some(clip_cache_str(&content, MAX_CACHED_CONTENT_BYTES, secret));
            } else if let Some(excerpt) = raw_output_excerpt {
                self.content = Some(excerpt);
            }
        }
        self.push_paths(seed.paths.iter().cloned());
        let new_bytes = self.recompute_bytes();
        (old_bytes, new_bytes)
    }

    fn merge_raw(
        &mut self,
        raw: RawToolCallUpdate,
        secret: Option<&RelayToken>,
    ) -> (MergedToolCall, usize, usize) {
        let old_bytes = self.approx_bytes;
        if let Some(title) = raw.title
            && (!is_generic_title(&title) || self.title.is_none())
        {
            self.title = Some(clip_cache_str(&title, MAX_TITLE_BYTES, secret));
        }
        if let Some(kind) = raw.kind
            && (!kind.eq_ignore_ascii_case("other") || self.kind.is_none())
        {
            self.kind = Some(clip_cache_str(&kind, 64, secret));
        }
        if let Some(meta) = raw.meta_tool_name {
            self.meta_tool_name = Some(clip_cache_str(&meta, MAX_META_TOOL_BYTES, secret));
            if self.raw_input_dropped {
                let meta_ok = extract_relay_tool_name("", None, self.meta_tool_name.as_deref());
                if meta_ok != self.relay_tool_from_input {
                    self.relay_tool_from_input = None;
                    self.relay_args_digest = None;
                }
            }
        }
        if let Some(raw_input) = raw.raw_input {
            let cur_title = self.title.as_deref().unwrap_or("tool call");
            let b = bounded_raw_input(raw_input, cur_title, self.meta_tool_name.as_deref());
            self.raw_input = b.value;
            self.raw_input_bytes = b.bytes;
            self.raw_input_dropped = b.dropped;
            self.looks_exec |= b.looks_exec;
            self.looks_edit |= b.looks_edit;
            self.relay_tool_from_input = b.relay_tool_from_input;
            self.relay_args_digest = b.relay_args_digest;
            self.input_digest = b.digest;
            self.write_content_digest = b.write_digest;
        }
        let mut raw_output_excerpt = None;
        let mut fresh_displayable_raw_output = false;
        if let Some(raw_output) = raw.raw_output {
            let has_display = extract_raw_output_excerpt(&raw_output, secret).is_some();
            let (val, bytes, excerpt) = bounded_raw_output(raw_output, secret);
            self.raw_output = val;
            self.raw_output_bytes = bytes;
            raw_output_excerpt = excerpt;
            fresh_displayable_raw_output = has_display;
        }
        if let Some(content) = raw.content
            && !content.trim().is_empty()
        {
            self.content = Some(clip_cache_str(&content, MAX_CACHED_CONTENT_BYTES, secret));
        } else if let Some(excerpt) = raw_output_excerpt {
            self.content = Some(excerpt);
        } else if fresh_displayable_raw_output {
            // Clear stale earlier progress content so a fresh terminal
            // `rawOutput` (e.g. `{"stdout":"Done"}`) is never hidden behind
            // an earlier `"Running..."` content string.
            self.content = None;
        }
        self.push_paths(raw.paths);
        let new_bytes = self.recompute_bytes();
        let out = MergedToolCall {
            title: self.title.clone().unwrap_or_else(|| "tool call".into()),
            kind: self.kind.clone().unwrap_or_else(|| "other".into()),
            raw_input: self.raw_input.clone(),
            raw_input_dropped: self.raw_input_dropped,
            raw_output: self.raw_output.clone(),
            content: self.content.clone(),
            looks_exec: self.looks_exec,
            looks_edit: self.looks_edit,
            relay_tool_from_input: self.relay_tool_from_input,
            relay_args_digest: self.relay_args_digest,
            input_digest: self.input_digest,
            write_content_digest: self.write_content_digest,
            paths: self.paths.clone(),
            paths_truncated: self.paths_truncated,
            meta_tool_name: self.meta_tool_name.clone(),
        };
        (out, old_bytes, new_bytes)
    }
}

pub(super) struct MergedToolCall {
    pub(super) title: String,
    pub(super) kind: String,
    pub(super) raw_input: Option<Value>,
    pub(super) raw_input_dropped: bool,
    pub(super) raw_output: Option<Value>,
    pub(super) content: Option<String>,
    pub(super) looks_exec: bool,
    pub(super) looks_edit: bool,
    pub(super) relay_tool_from_input: Option<&'static str>,
    pub(super) relay_args_digest: Option<[u8; 32]>,
    pub(super) input_digest: InputDigest,
    pub(super) write_content_digest: Option<[u8; 32]>,
    pub(super) paths: Vec<String>,
    pub(super) paths_truncated: bool,
    pub(super) meta_tool_name: Option<String>,
}

#[derive(Default)]
pub(super) struct ToolCallMetaCache {
    map: HashMap<String, CachedToolCallMeta>,
    order: VecDeque<String>,
    total_bytes: usize,
    secret: Option<RelayToken>,
}

impl ToolCallMetaCache {
    pub(super) fn new(secret: Option<RelayToken>) -> Self {
        Self {
            secret,
            ..Self::default()
        }
    }
    fn evict_if_needed(&mut self, protect_id: &str) {
        while self.order.len() > MAX_CACHED_TOOL_CALL_META
            || (self.total_bytes > MAX_TOTAL_CACHE_BYTES && self.order.len() > 1)
        {
            if self.order.front().map(String::as_str) == Some(protect_id) {
                if let Some(id) = self.order.pop_front() {
                    self.order.push_back(id);
                }
                if self.order.len() <= 1 {
                    break;
                }
            }
            if let Some(old) = self.order.pop_front()
                && let Some(removed) = self.map.remove(&old)
            {
                self.total_bytes = self
                    .total_bytes
                    .saturating_sub(removed.approx_bytes().saturating_add(old.len()));
            }
        }
    }

    fn ensure_entry(&mut self, id: &str) {
        if !self.map.contains_key(id) {
            self.order.push_back(id.to_owned());
            self.map
                .insert(id.to_owned(), CachedToolCallMeta::default());
            self.total_bytes = self.total_bytes.saturating_add(id.len());
        }
    }

    pub(super) fn seed_permission(&mut self, seed: PermissionSeed<'_>) {
        if seed.id.is_empty() {
            return;
        }
        let id = seed.id.to_owned();
        let secret = self.secret.clone();
        self.ensure_entry(&id);
        let entry = self.map.get_mut(&id).expect("inserted above");
        let (old_bytes, new_bytes) = entry.seed_permission(seed, secret.as_ref());
        self.total_bytes = self
            .total_bytes
            .saturating_sub(old_bytes)
            .saturating_add(new_bytes);
        self.evict_if_needed(&id);
    }

    pub(super) fn merge_update(&mut self, raw: RawToolCallUpdate) -> MergedToolCall {
        let secret = self.secret.clone();
        if raw.tool_call_id.is_empty() {
            return CachedToolCallMeta::default()
                .merge_raw(raw, secret.as_ref())
                .0;
        }
        let id = raw.tool_call_id.clone();
        self.ensure_entry(&id);
        let entry = self.map.get_mut(&id).expect("inserted above");
        let (out, old_bytes, new_bytes) = entry.merge_raw(raw, secret.as_ref());
        self.total_bytes = self
            .total_bytes
            .saturating_sub(old_bytes)
            .saturating_add(new_bytes);
        self.evict_if_needed(&id);
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn merges_permission_start_and_update_without_clobbering_real_metadata() {
        let mut cache = ToolCallMetaCache::default();
        let raw_in = json!({ "command": "cargo check" });
        let paths = vec!["Cargo.toml".to_owned()];
        cache.seed_permission(PermissionSeed {
            id: "tc-1",
            title: "Run cargo check",
            kind: "execute",
            paths: &paths,
            raw_input: Some(&raw_in),
            raw_output: Some(json!({ "preview": "seeded output" })),
            content: Some("diff: Cargo.toml".into()),
            meta_tool_name: Some("shell"),
        });

        let started = cache.merge_update(RawToolCallUpdate {
            tool_call_id: "tc-1".into(),
            title: Some("tool call".into()),
            kind: Some("other".into()),
            status: "in_progress".into(),
            raw_input: None,
            raw_output: None,
            content: None,
            paths: vec![],
            meta_tool_name: None,
        });
        assert_eq!(started.title, "Run cargo check");
        assert_eq!(started.kind, "execute");
        assert_eq!(started.raw_input, Some(json!({ "command": "cargo check" })));
        assert_eq!(started.paths, vec!["Cargo.toml"]);
        assert_eq!(started.meta_tool_name.as_deref(), Some("shell"));
        assert_eq!(started.content.as_deref(), Some("diff: Cargo.toml"));
        assert_eq!(
            started.raw_output,
            Some(json!({ "preview": "seeded output" }))
        );

        let finished = cache.merge_update(RawToolCallUpdate {
            tool_call_id: "tc-1".into(),
            title: None,
            kind: None,
            status: "completed".into(),
            raw_input: None,
            raw_output: Some(json!({ "exitCode": 0, "stdout": "Finished dev" })),
            content: Some("Finished dev".into()),
            paths: vec!["src/lib.rs".into()],
            meta_tool_name: None,
        });
        assert_eq!(finished.title, "Run cargo check");
        assert_eq!(finished.kind, "execute");
        assert_eq!(finished.content.as_deref(), Some("Finished dev"));
        assert_eq!(
            finished.raw_output,
            Some(json!({ "exitCode": 0, "stdout": "Finished dev" }))
        );
        assert_eq!(finished.paths, vec!["Cargo.toml", "src/lib.rs"]);
    }

    #[test]
    fn fresh_raw_output_clears_stale_earlier_progress_content() {
        let mut cache = ToolCallMetaCache::default();
        let started = cache.merge_update(RawToolCallUpdate {
            tool_call_id: "tc-prog".into(),
            title: Some("Run cargo check".into()),
            kind: Some("execute".into()),
            status: "in_progress".into(),
            raw_input: Some(json!({ "command": "cargo check" })),
            raw_output: None,
            content: Some("Running...".into()),
            paths: vec![],
            meta_tool_name: None,
        });
        assert_eq!(started.content.as_deref(), Some("Running..."));

        let finished = cache.merge_update(RawToolCallUpdate {
            tool_call_id: "tc-prog".into(),
            title: None,
            kind: None,
            status: "completed".into(),
            raw_input: None,
            raw_output: Some(json!({ "stdout": "Done" })),
            content: None,
            paths: vec![],
            meta_tool_name: None,
        });
        assert!(
            finished.content.is_none(),
            "stale progress content must not mask fresh rawOutput"
        );
        assert_eq!(finished.raw_output, Some(json!({ "stdout": "Done" })));
    }

    #[test]
    fn oversized_raw_output_preserves_bounded_excerpt_in_content() {
        let mut cache = ToolCallMetaCache::default();
        let big_stdout = format!(
            "HEAD_MARKER\n{}",
            "x".repeat(MAX_CACHED_RAW_OUTPUT_BYTES + 4096)
        );
        let finished = cache.merge_update(RawToolCallUpdate {
            tool_call_id: "tc-big-out".into(),
            title: Some("Run verbose build".into()),
            kind: Some("execute".into()),
            status: "completed".into(),
            raw_input: Some(json!({ "command": "cargo test" })),
            raw_output: Some(json!({ "exitCode": 0, "stdout": big_stdout })),
            content: None,
            paths: vec![],
            meta_tool_name: None,
        });
        assert!(finished.raw_output.is_none());
        let content = finished
            .content
            .as_deref()
            .expect("oversized rawOutput must preserve a bounded content excerpt");
        assert!(content.starts_with("HEAD_MARKER\n"));
        assert!(content.len() <= MAX_CACHED_CONTENT_BYTES);
    }

    #[test]
    fn oversized_raw_output_redacts_token_straddling_clip_boundary() {
        let token_str = "TOK_43_CHARS_SECRET_1234567890ABCDEFGHIJKLM";
        assert_eq!(token_str.len(), 43);
        let mut cache = ToolCallMetaCache::new(Some(RelayToken::new(token_str.to_owned())));
        // Place token starting 42 bytes before the 32 KiB excerpt clip boundary
        // so clipping before redaction would leave a 42-char unmatched prefix.
        let prefix = "a".repeat(MAX_CACHED_CONTENT_BYTES - 42);
        let suffix = "z".repeat(MAX_CACHED_RAW_OUTPUT_BYTES);
        let big_stdout = format!("{prefix}{token_str}{suffix}");
        let finished = cache.merge_update(RawToolCallUpdate {
            tool_call_id: "tc-secret-clip".into(),
            title: Some("Run verbose build".into()),
            kind: Some("execute".into()),
            status: "completed".into(),
            raw_input: Some(json!({ "command": "cargo test" })),
            raw_output: Some(json!({ "stdout": big_stdout })),
            content: None,
            paths: vec![],
            meta_tool_name: None,
        });
        let content = finished
            .content
            .as_deref()
            .expect("oversized rawOutput must preserve redacted excerpt");
        assert!(
            !content.contains("TOK_43_CHARS"),
            "token prefix leaked across clip boundary: tail={:?}",
            &content[content.len().saturating_sub(64)..]
        );
        assert!(
            content.contains("[redacted]"),
            "redacted placeholder must appear at boundary, got tail={:?}",
            &content[content.len().saturating_sub(64)..]
        );
    }
}
