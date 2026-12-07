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
    types::RELAY_SERVER_NAME,
};
use serde_json::Value;
use std::collections::{HashMap, HashSet, VecDeque};

const MAX_CACHED_TOOL_CALL_META: usize = 1024;
const MAX_PATHS_PER_TOOL_CALL: usize = 64;
const MAX_PATH_BYTES: usize = 4096;
const MAX_TITLE_BYTES: usize = 1024;
const MAX_META_TOOL_BYTES: usize = 256;
const MAX_CACHED_RAW_INPUT_BYTES: usize = 64 * 1024;
const MAX_TOTAL_CACHE_BYTES: usize = 4 * 1024 * 1024;

fn clip_cache_str(s: &str, max_bytes: usize) -> String {
    if s.len() <= max_bytes {
        return s.to_owned();
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    s[..end].to_owned()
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

impl CachedToolCallMeta {
    fn approx_bytes(&self) -> usize {
        self.approx_bytes
    }

    fn recompute_bytes(&mut self) -> usize {
        let mut total = self.title.as_ref().map_or(0, String::len)
            + self.kind.as_ref().map_or(0, String::len)
            + self.raw_input_bytes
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
        title: &str,
        kind: &str,
        paths: &[String],
        raw_input: Option<&Value>,
    ) -> (usize, usize) {
        let old_bytes = self.approx_bytes;
        let t = title.trim();
        if !t.is_empty() && !t.eq_ignore_ascii_case("external harness tool call") {
            self.title = Some(clip_cache_str(t, MAX_TITLE_BYTES));
        }
        let k = kind.trim();
        if !k.is_empty() && (!k.eq_ignore_ascii_case("other") || self.kind.is_none()) {
            self.kind = Some(clip_cache_str(k, 64));
        }
        if matches!(self.input_digest, InputDigest::Absent)
            && let Some(ri) = raw_input
        {
            let cur_title = self.title.as_deref().unwrap_or(title);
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
        self.push_paths(paths.iter().cloned());
        let new_bytes = self.recompute_bytes();
        (old_bytes, new_bytes)
    }

    fn merge_raw(&mut self, raw: RawToolCallUpdate) -> (MergedToolCall, usize, usize) {
        let old_bytes = self.approx_bytes;
        if let Some(title) = raw.title {
            self.title = Some(clip_cache_str(&title, MAX_TITLE_BYTES));
        }
        if let Some(kind) = raw.kind {
            self.kind = Some(clip_cache_str(&kind, 64));
        }
        if let Some(meta) = raw.meta_tool_name {
            self.meta_tool_name = Some(clip_cache_str(&meta, MAX_META_TOOL_BYTES));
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
        self.push_paths(raw.paths);
        let new_bytes = self.recompute_bytes();
        let out = MergedToolCall {
            title: self.title.clone().unwrap_or_else(|| "tool call".into()),
            kind: self.kind.clone().unwrap_or_else(|| "other".into()),
            raw_input: self.raw_input.clone(),
            raw_input_dropped: self.raw_input_dropped,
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
}

impl ToolCallMetaCache {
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

    pub(super) fn seed_permission(
        &mut self,
        id: &str,
        title: &str,
        kind: &str,
        paths: &[String],
        raw_input: Option<&Value>,
    ) {
        if id.is_empty() {
            return;
        }
        self.ensure_entry(id);
        let entry = self.map.get_mut(id).expect("inserted above");
        let (old_bytes, new_bytes) = entry.seed_permission(title, kind, paths, raw_input);
        self.total_bytes = self
            .total_bytes
            .saturating_sub(old_bytes)
            .saturating_add(new_bytes);
        self.evict_if_needed(id);
    }

    pub(super) fn merge_update(&mut self, raw: RawToolCallUpdate) -> MergedToolCall {
        if raw.tool_call_id.is_empty() {
            return CachedToolCallMeta::default().merge_raw(raw).0;
        }
        let id = raw.tool_call_id.clone();
        self.ensure_entry(&id);
        let entry = self.map.get_mut(&id).expect("inserted above");
        let (out, old_bytes, new_bytes) = entry.merge_raw(raw);
        self.total_bytes = self
            .total_bytes
            .saturating_sub(old_bytes)
            .saturating_add(new_bytes);
        self.evict_if_needed(&id);
        out
    }
}
