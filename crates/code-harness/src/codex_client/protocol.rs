//! Codex `app-server` JSON-RPC 2.0 request builders and notification parsers.

use crate::{
    relay::codex_mcp_server_config,
    types::{
        HarnessToolCall, HarnessUsage, MAX_UNTRUSTED_TEXT_BYTES, RelayConnectionInfo, RelayToken,
        clip_redacted_text,
    },
};
use serde_json::{Map, Value, json};
use std::path::Path;

pub fn initialize_params() -> Value {
    json!({
        "clientInfo": {
            "name": "cockpit-code",
            "title": "cockpit-code",
            "version": env!("CARGO_PKG_VERSION"),
        },
        "capabilities": {
            "experimentalApi": true,
            "optOutNotificationMethods": ["turn/diff/updated"],
        }
    })
}

pub fn thread_start_params(
    cwd: &Path,
    relay: Option<&RelayConnectionInfo>,
    model: Option<&str>,
    toolless: bool,
    read_only_scope: bool,
) -> Value {
    let mut params = Map::new();
    params.insert("cwd".into(), json!(cwd.to_string_lossy()));
    if let Some(m) = model.filter(|s| !s.trim().is_empty()) {
        params.insert("model".into(), json!(m));
    }
    if toolless {
        params.insert("ephemeral".into(), json!(true));
        params.insert("approvalPolicy".into(), json!("untrusted"));
        params.insert("approvalsReviewer".into(), json!("user"));
        params.insert("sandbox".into(), json!("read-only"));
        params.insert(
            "developerInstructions".into(),
            json!(
                "You are running in a tool-less text-only auxiliary session. You have no tools. Do not run commands, read or write files, search the web, or call MCP servers. Answer directly in plain text."
            ),
        );
        let mut cfg = Map::new();
        cfg.insert("mcp_servers".into(), json!({}));
        cfg.insert("web_search".into(), json!("disabled"));
        cfg.insert(
            "features".into(),
            json!({
                "shell_tool": false,
                "unified_exec": false,
                "view_image": false,
                "sleep_tool": false,
                "apps": false,
                "web_search_request": false,
            }),
        );
        params.insert("config".into(), Value::Object(cfg));
    } else {
        let mut cfg = Map::new();
        if let Some(info) = relay {
            let (key, val) = codex_mcp_server_config(info);
            cfg.insert(key, val);
        }
        if read_only_scope {
            params.insert("sandbox".into(), json!("read-only"));
            cfg.insert(
                "features".into(),
                json!({
                    "shell_tool": false,
                    "unified_exec": false,
                }),
            );
        }
        if !cfg.is_empty() {
            params.insert("config".into(), Value::Object(cfg));
        }
    }
    Value::Object(params)
}

/// Strictest ask-everything turn configuration: `approvalPolicy: "untrusted"`
/// and `approvalsReviewer: "user"` so cockpit-code is always the judge.
/// Tool-less auxiliary sessions and read-only (`scope: []`) children force
/// `sandboxPolicy: { "type": "readOnly", "networkAccess": false }`.
pub fn turn_start_params(
    thread_id: &str,
    text: &str,
    toolless: bool,
    read_only_scope: bool,
    effort: Option<&str>,
) -> Value {
    let sandbox = if toolless || read_only_scope {
        json!({ "type": "readOnly", "networkAccess": false })
    } else {
        json!({ "type": "workspaceWrite" })
    };
    let mut params = Map::new();
    params.insert("threadId".into(), json!(thread_id));
    params.insert("input".into(), json!([{ "type": "text", "text": text }]));
    params.insert("approvalPolicy".into(), json!("untrusted"));
    params.insert("approvalsReviewer".into(), json!("user"));
    params.insert("sandboxPolicy".into(), sandbox);
    if let Some(e) = effort.filter(|s| !s.trim().is_empty()) {
        params.insert("effort".into(), json!(e));
    }
    Value::Object(params)
}

pub fn turn_steer_params(thread_id: &str, expected_turn_id: &str, text: &str) -> Value {
    json!({
        "threadId": thread_id,
        "expectedTurnId": expected_turn_id,
        "input": [{ "type": "text", "text": text }],
    })
}

pub fn turn_interrupt_params(thread_id: &str, turn_id: &str) -> Value {
    json!({
        "threadId": thread_id,
        "turnId": turn_id,
    })
}

pub fn parse_thread_id(result: &Value) -> Option<String> {
    result
        .get("thread")
        .and_then(|t| t.get("id"))
        .and_then(Value::as_str)
        .or_else(|| result.get("threadId").and_then(Value::as_str))
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
}

pub fn parse_turn_id(value: &Value) -> Option<String> {
    value
        .get("turn")
        .and_then(|t| t.get("id"))
        .and_then(Value::as_str)
        .or_else(|| value.get("turnId").and_then(Value::as_str))
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
}

pub fn extract_approval_item_id(params: &Value) -> Option<String> {
    params
        .get("itemId")
        .or_else(|| params.get("approvalId"))
        .or_else(|| params.get("elicitationId"))
        .and_then(Value::as_str)
        .map(ToOwned::to_owned)
        .or_else(|| {
            params
                .get("serverName")
                .and_then(Value::as_str)
                .map(|s| format!("mcp-elicitation:{s}"))
        })
}

/// Decoded inbound notification from `codex app-server`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CodexTokenCounts {
    pub total_tokens: Option<u64>,
    pub input_tokens: Option<u64>,
    pub cache_read_tokens: Option<u64>,
    pub output_tokens: Option<u64>,
    pub reasoning_tokens: Option<u64>,
}

impl CodexTokenCounts {
    fn from_value(obj: &Value) -> Option<Self> {
        if !obj.is_object() {
            return None;
        }
        let u = HarnessUsage::from_json_object(obj);
        let total_tokens = obj
            .get("totalTokens")
            .or_else(|| obj.get("total_tokens"))
            .and_then(Value::as_u64);
        let counts = Self {
            total_tokens,
            input_tokens: u.as_ref().and_then(|v| v.input_tokens),
            cache_read_tokens: u.as_ref().and_then(|v| v.cache_read_tokens),
            output_tokens: u.as_ref().and_then(|v| v.output_tokens),
            reasoning_tokens: u.as_ref().and_then(|v| v.reasoning_tokens),
        };
        (counts.total_tokens.is_some()
            || counts.input_tokens.is_some()
            || counts.output_tokens.is_some()
            || counts.cache_read_tokens.is_some()
            || counts.reasoning_tokens.is_some())
        .then_some(counts)
    }

    fn has_nonzero(&self) -> bool {
        self.input_tokens.unwrap_or(0) > 0
            || self.output_tokens.unwrap_or(0) > 0
            || self.cache_read_tokens.unwrap_or(0) > 0
            || self.reasoning_tokens.unwrap_or(0) > 0
    }

    fn context_tokens(&self) -> Option<u64> {
        self.total_tokens
            .or_else(|| match (self.input_tokens, self.output_tokens) {
                (Some(i), Some(o)) => Some(i.saturating_add(o)),
                (Some(i), None) => Some(i),
                (None, Some(o)) => Some(o),
                (None, None) => None,
            })
    }

    fn monotonic_delta(&self, prev: &Self) -> Option<Self> {
        let sub_opt = |cur: Option<u64>, old: Option<u64>| -> Result<Option<u64>, ()> {
            match (cur, old) {
                (Some(c), Some(o)) if c >= o => Ok(Some(c - o)),
                (Some(_), Some(_)) => Err(()),
                (Some(c), None) => Ok(Some(c)),
                (None, _) => Ok(None),
            }
        };
        Some(Self {
            total_tokens: sub_opt(self.total_tokens, prev.total_tokens).ok()?,
            input_tokens: sub_opt(self.input_tokens, prev.input_tokens).ok()?,
            cache_read_tokens: sub_opt(self.cache_read_tokens, prev.cache_read_tokens).ok()?,
            output_tokens: sub_opt(self.output_tokens, prev.output_tokens).ok()?,
            reasoning_tokens: sub_opt(self.reasoning_tokens, prev.reasoning_tokens).ok()?,
        })
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct CodexTokenUsageSnapshot {
    pub total: Option<CodexTokenCounts>,
    pub last: Option<CodexTokenCounts>,
    pub context_window: Option<u64>,
    pub cost_usd: Option<f64>,
    pub cost_is_cumulative: bool,
}

/// Tracks cumulative Codex `thread/tokenUsage/updated` snapshots per session so
/// repeated or multi-step updates emit exact non-duplicated per-step token
/// deltas and accurate current context occupancy (`last`).
#[derive(Default)]
pub struct CodexTokenUsageTracker {
    last_total: Option<CodexTokenCounts>,
    last_cumulative_cost_usd: Option<f64>,
    last_context: Option<(Option<u64>, Option<u64>)>,
}

impl CodexTokenUsageTracker {
    pub fn record(&mut self, snap: &CodexTokenUsageSnapshot) -> Option<HarnessUsage> {
        let context_used = snap
            .last
            .as_ref()
            .and_then(CodexTokenCounts::context_tokens)
            .filter(|&v| v > 0);
        let context_window = snap.context_window;

        let delta = match (&snap.total, &self.last_total) {
            (Some(total), Some(prev)) => {
                let d = total
                    .monotonic_delta(prev)
                    .or_else(|| snap.last.clone())
                    .unwrap_or_else(|| total.clone());
                self.last_total = Some(total.clone());
                Some(d)
            }
            (Some(total), None) => {
                let d = snap
                    .last
                    .as_ref()
                    .filter(|l| l.has_nonzero())
                    .cloned()
                    .unwrap_or_else(|| total.clone());
                self.last_total = Some(total.clone());
                Some(d)
            }
            (None, _) => snap.last.clone(),
        };

        let effective_tokens = delta.filter(CodexTokenCounts::has_nonzero);
        let effective_cost = match (snap.cost_usd, snap.cost_is_cumulative) {
            (Some(total_c), true) => match self.last_cumulative_cost_usd {
                Some(prev) if total_c > prev + 1e-12 => {
                    self.last_cumulative_cost_usd = Some(total_c);
                    Some(total_c - prev)
                }
                Some(_) => None,
                None => {
                    self.last_cumulative_cost_usd = Some(total_c);
                    Some(total_c)
                }
            },
            (Some(c), false) => {
                if snap.total.is_some() && effective_tokens.is_none() {
                    None
                } else {
                    Some(c)
                }
            }
            (None, _) => None,
        };

        let ctx_pair = (context_used, context_window);
        let ctx_changed = (context_used.is_some() || context_window.is_some())
            && self.last_context != Some(ctx_pair);
        if ctx_changed {
            self.last_context = Some(ctx_pair);
        }

        if effective_tokens.is_none() && effective_cost.is_none() && !ctx_changed {
            return None;
        }
        let usage = HarnessUsage {
            input_tokens: effective_tokens.as_ref().and_then(|d| d.input_tokens),
            output_tokens: effective_tokens.as_ref().and_then(|d| d.output_tokens),
            cache_read_tokens: effective_tokens.as_ref().and_then(|d| d.cache_read_tokens),
            cache_write_tokens: None,
            reasoning_tokens: effective_tokens.as_ref().and_then(|d| d.reasoning_tokens),
            context_used,
            context_window,
            cost_usd: effective_cost,
            cost_is_cumulative: false,
        };
        (usage.has_reported_usage()
            || usage.context_used.is_some()
            || usage.context_window.is_some())
        .then_some(usage)
    }
}

#[derive(Clone, Debug)]
pub enum CodexNotification {
    TurnStarted {
        turn_id: String,
    },
    TurnCompleted {
        turn_id: String,
        status: String,
    },
    TextDelta {
        turn_id: String,
        text: String,
    },
    ThinkingDelta {
        turn_id: String,
        text: String,
    },
    ToolItem {
        turn_id: String,
        call: Box<HarnessToolCall>,
    },
    TokenUsage {
        turn_id: Option<String>,
        snapshot: Box<CodexTokenUsageSnapshot>,
    },
    Notice(String),
    Ignored,
}

pub fn parse_notification_with_secret(
    method: &str,
    params: &Value,
    secret: Option<&RelayToken>,
    is_gated: impl Fn(&str) -> bool,
) -> CodexNotification {
    match method {
        "turn/started" => parse_turn_id(params)
            .map(|turn_id| CodexNotification::TurnStarted { turn_id })
            .unwrap_or(CodexNotification::Ignored),
        "turn/completed" => {
            let Some(turn_id) = parse_turn_id(params) else {
                return CodexNotification::Ignored;
            };
            let status = params
                .get("turn")
                .and_then(|t| t.get("status"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            CodexNotification::TurnCompleted { turn_id, status }
        }
        "item/agentMessage/delta" | "item/agent_message/delta" => {
            let Some(turn_id) = parse_turn_id(params) else {
                return CodexNotification::Ignored;
            };
            // Do NOT clip streaming deltas before `TurnOutputSink`'s stateful
            // `StreamFilter`: clipping here would sever a relay token split
            // across consecutive notifications. `LineReader` bounds frame size
            // and `StreamFilter` enforces `MAX_UNTRUSTED_TEXT_BYTES`.
            params
                .get("delta")
                .and_then(Value::as_str)
                .map(|d| CodexNotification::TextDelta {
                    turn_id,
                    text: d.to_owned(),
                })
                .unwrap_or(CodexNotification::Ignored)
        }
        "item/reasoning/summaryTextDelta" | "item/reasoning/textDelta" => {
            let Some(turn_id) = parse_turn_id(params) else {
                return CodexNotification::Ignored;
            };
            params
                .get("delta")
                .and_then(Value::as_str)
                .map(|d| CodexNotification::ThinkingDelta {
                    turn_id,
                    text: d.to_owned(),
                })
                .unwrap_or(CodexNotification::Ignored)
        }
        "item/started" | "item/completed" => {
            let Some(turn_id) = parse_turn_id(params) else {
                return CodexNotification::Ignored;
            };
            let Some(item) = params.get("item") else {
                return CodexNotification::Ignored;
            };
            let item_type = item.get("type").and_then(Value::as_str).unwrap_or("");
            if !matches!(
                item_type,
                "commandExecution" | "fileChange" | "mcpToolCall" | "webSearch"
            ) {
                return CodexNotification::Ignored;
            }
            let item_id = item
                .get("id")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            // Codex emits `item/started` *before* `item/*/requestApproval`, so
            // treat `item/started` as `"pending"` and only evaluate NotGated on
            // `item/completed` to avoid false positives on gated calls.
            let status = if method == "item/completed" {
                item.get("status")
                    .and_then(Value::as_str)
                    .unwrap_or("completed")
            } else {
                "pending"
            };
            let mut locations = Vec::new();
            let mut meta_tool_name = None;
            let mut raw_input = None;
            let mut raw_output = None;
            let mut content = None;
            let (kind, title) = match item_type {
                "commandExecution" => {
                    let cmd = item
                        .get("command")
                        .and_then(Value::as_str)
                        .unwrap_or("Run command")
                        .to_owned();
                    let mut in_obj = Map::new();
                    if let Some(c) = item.get("command").filter(|v| !v.is_null()) {
                        in_obj.insert("command".into(), c.clone());
                    }
                    if let Some(a) = item
                        .get("args")
                        .or_else(|| item.get("arguments"))
                        .filter(|v| !v.is_null())
                    {
                        in_obj.insert("args".into(), a.clone());
                    }
                    if let Some(cwd) = item.get("cwd").filter(|v| !v.is_null()) {
                        in_obj.insert("cwd".into(), cwd.clone());
                    }
                    if !in_obj.is_empty() {
                        raw_input = Some(Value::Object(in_obj));
                    }
                    if method == "item/completed" {
                        let agg = item
                            .get("aggregatedOutput")
                            .or_else(|| item.get("aggregated_output"))
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|s| !s.is_empty());
                        let stdout = item
                            .get("stdout")
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|s| !s.is_empty());
                        let stderr = item
                            .get("stderr")
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|s| !s.is_empty());
                        let exit_code = item
                            .get("exitCode")
                            .or_else(|| item.get("exit_code"))
                            .and_then(Value::as_i64);
                        let mut parts = Vec::new();
                        if let Some(a) = agg {
                            parts.push(a.to_owned());
                        } else {
                            if let Some(o) = stdout {
                                parts.push(o.to_owned());
                            }
                            if let Some(e) = stderr {
                                parts.push(e.to_owned());
                            }
                        }
                        if let Some(code) = exit_code
                            && code != 0
                        {
                            parts.push(format!("exit {code}"));
                        }
                        if !parts.is_empty() {
                            content = Some(clip_redacted_text(
                                &parts.join("\n"),
                                MAX_UNTRUSTED_TEXT_BYTES,
                                secret,
                            ));
                        }
                        let mut out_obj = Map::new();
                        if let Some(code) = exit_code {
                            out_obj.insert("exitCode".into(), json!(code));
                        }
                        if let Some(a) = agg {
                            out_obj.insert(
                                "output".into(),
                                json!(clip_redacted_text(a, MAX_UNTRUSTED_TEXT_BYTES, secret)),
                            );
                        } else {
                            if let Some(o) = stdout {
                                out_obj.insert(
                                    "stdout".into(),
                                    json!(clip_redacted_text(o, MAX_UNTRUSTED_TEXT_BYTES, secret)),
                                );
                            }
                            if let Some(e) = stderr {
                                out_obj.insert(
                                    "stderr".into(),
                                    json!(clip_redacted_text(e, MAX_UNTRUSTED_TEXT_BYTES, secret)),
                                );
                            }
                        }
                        if !out_obj.is_empty() {
                            raw_output = Some(Value::Object(out_obj));
                        }
                    }
                    ("execute", cmd)
                }
                "fileChange" => {
                    if let Some(changes) = item.get("changes").and_then(Value::as_array) {
                        for ch in changes {
                            let p = ch
                                .as_str()
                                .or_else(|| ch.get("path").and_then(Value::as_str))
                                .or_else(|| ch.get("filePath").and_then(Value::as_str))
                                .or_else(|| ch.get("file_path").and_then(Value::as_str));
                            if let Some(path) = p.filter(|s| !s.is_empty())
                                && !locations.iter().any(|existing| existing == path)
                            {
                                locations.push(path.to_owned());
                            }
                        }
                    }
                    if let Some(p) = item.get("path").and_then(Value::as_str)
                        && !p.is_empty()
                        && !locations.iter().any(|existing| existing == p)
                    {
                        locations.push(p.to_owned());
                    }
                    let title = match locations.len() {
                        0 => "File change".to_owned(),
                        1 => format!("Edit {}", locations[0]),
                        n => format!("Edit {} (+{} more)", locations[0], n - 1),
                    };
                    if method == "item/completed" && !locations.is_empty() {
                        content = Some(format!("edited {}", locations.join(", ")));
                    }
                    let mut in_obj = Map::new();
                    if !locations.is_empty() {
                        in_obj.insert("paths".into(), json!(locations));
                    }
                    if let Some(changes) = item.get("changes").and_then(Value::as_array) {
                        let summary: Vec<Value> = changes
                            .iter()
                            .filter_map(|ch| {
                                let path = ch
                                    .as_str()
                                    .or_else(|| ch.get("path").and_then(Value::as_str))
                                    .or_else(|| ch.get("filePath").and_then(Value::as_str))
                                    .or_else(|| ch.get("file_path").and_then(Value::as_str))?;
                                let mut entry = Map::new();
                                entry.insert("path".into(), json!(path));
                                if let Some(k) = ch.get("kind").and_then(Value::as_str) {
                                    entry.insert("kind".into(), json!(k));
                                }
                                Some(Value::Object(entry))
                            })
                            .collect();
                        if !summary.is_empty() {
                            in_obj.insert("changes".into(), Value::Array(summary));
                        }
                    }
                    if !in_obj.is_empty() {
                        raw_input = Some(Value::Object(in_obj));
                    }
                    ("edit", title)
                }
                "mcpToolCall" => {
                    let server = item.get("server").and_then(Value::as_str).unwrap_or("mcp");
                    let tool = item.get("tool").and_then(Value::as_str).unwrap_or("tool");
                    meta_tool_name = Some(format!("mcp:{server}/{tool}"));
                    let mut in_obj = Map::new();
                    in_obj.insert("server".into(), json!(server));
                    in_obj.insert("tool".into(), json!(tool));
                    if let Some(args) = item.get("arguments").filter(|v| !v.is_null()) {
                        in_obj.insert("arguments".into(), args.clone());
                    }
                    raw_input = Some(Value::Object(in_obj));
                    if method == "item/completed" {
                        if let Some(err) = item.get("error").filter(|v| !v.is_null()) {
                            raw_output = Some(err.clone());
                            let msg = err
                                .get("message")
                                .and_then(Value::as_str)
                                .or_else(|| err.as_str())
                                .map(ToOwned::to_owned)
                                .unwrap_or_else(|| err.to_string());
                            if !msg.trim().is_empty() {
                                content = Some(clip_redacted_text(
                                    &msg,
                                    MAX_UNTRUSTED_TEXT_BYTES,
                                    secret,
                                ));
                            }
                        } else if let Some(res) = item.get("result").filter(|v| !v.is_null()) {
                            raw_output = Some(res.clone());
                            if let Some(arr) = res.get("content").and_then(Value::as_array) {
                                let texts: Vec<&str> = arr
                                    .iter()
                                    .filter_map(|c| c.get("text").and_then(Value::as_str))
                                    .filter(|s| !s.trim().is_empty())
                                    .collect();
                                if !texts.is_empty() {
                                    content = Some(clip_redacted_text(
                                        &texts.join("\n"),
                                        MAX_UNTRUSTED_TEXT_BYTES,
                                        secret,
                                    ));
                                }
                            } else if let Some(s) = res.as_str()
                                && !s.trim().is_empty()
                            {
                                content =
                                    Some(clip_redacted_text(s, MAX_UNTRUSTED_TEXT_BYTES, secret));
                            }
                        }
                    }
                    ("mcp", format!("MCP {server}.{tool}"))
                }
                _ => {
                    let query = item
                        .get("query")
                        .and_then(Value::as_str)
                        .or_else(|| {
                            item.get("queries")
                                .and_then(Value::as_array)
                                .and_then(|arr| arr.first())
                                .and_then(Value::as_str)
                        })
                        .map(str::trim)
                        .filter(|s| !s.is_empty());
                    let title = match query {
                        Some(q) => format!("Web search: {q}"),
                        None => "Web search".to_owned(),
                    };
                    let mut in_obj = Map::new();
                    if let Some(q) = item.get("query").filter(|v| !v.is_null()) {
                        in_obj.insert("query".into(), q.clone());
                    }
                    if let Some(qs) = item.get("queries").filter(|v| !v.is_null()) {
                        in_obj.insert("queries".into(), qs.clone());
                    }
                    if !in_obj.is_empty() {
                        raw_input = Some(Value::Object(in_obj));
                    }
                    ("fetch", title)
                }
            };
            let gated = is_gated(&item_id);
            CodexNotification::ToolItem {
                turn_id,
                call: Box::new(
                    HarnessToolCall::new(
                        item_id,
                        clip_redacted_text(&title, MAX_UNTRUSTED_TEXT_BYTES, secret),
                        kind.into(),
                        status.into(),
                        gated,
                        raw_input,
                    )
                    .with_raw_output(raw_output)
                    .with_content(content)
                    .with_locations(locations)
                    .with_meta_tool_name(meta_tool_name),
                ),
            }
        }
        "thread/tokenUsage/updated" | "thread/token_usage/updated" => {
            let usage_obj = params
                .get("tokenUsage")
                .or_else(|| params.get("token_usage"))
                .or_else(|| params.get("usage"))
                .unwrap_or(params);
            let total = usage_obj
                .get("total")
                .and_then(CodexTokenCounts::from_value);
            let last = usage_obj
                .get("last")
                .and_then(CodexTokenCounts::from_value)
                .or_else(|| {
                    total
                        .is_none()
                        .then(|| CodexTokenCounts::from_value(usage_obj))
                        .flatten()
                });
            let context_window = usage_obj
                .get("modelContextWindow")
                .or_else(|| usage_obj.get("model_context_window"))
                .or_else(|| usage_obj.get("contextWindow"))
                .or_else(|| usage_obj.get("context_window"))
                .and_then(Value::as_u64);
            let parsed_cost = HarnessUsage::parse_cost_usd_with_kind(usage_obj)
                .or_else(|| HarnessUsage::parse_cost_usd_with_kind(params));
            let cost_usd = parsed_cost.map(|(c, _)| c);
            let cost_is_cumulative = parsed_cost.is_some_and(|(_, cum)| cum);
            if total.is_none() && last.is_none() && context_window.is_none() && cost_usd.is_none() {
                return CodexNotification::Ignored;
            }
            CodexNotification::TokenUsage {
                turn_id: parse_turn_id(params),
                snapshot: Box::new(CodexTokenUsageSnapshot {
                    total,
                    last,
                    context_window,
                    cost_usd,
                    cost_is_cumulative,
                }),
            }
        }
        "mcpServer/startupFailed" => {
            let msg = params
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("MCP server startup failed");
            CodexNotification::Notice(clip_redacted_text(msg, MAX_UNTRUSTED_TEXT_BYTES, secret))
        }
        _ => CodexNotification::Ignored,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn enriches_codex_file_change_web_search_command_and_mcp_items() {
        let fc = parse_notification_with_secret(
            "item/completed",
            &json!({
                "turnId": "t-1",
                "item": {
                    "id": "fc-1",
                    "type": "fileChange",
                    "status": "completed",
                    "changes": [{ "path": "src/lib.rs", "kind": "update" }, { "path": "src/main.rs", "kind": "update" }]
                }
            }),
            None,
            |_| true,
        );
        let CodexNotification::ToolItem { call, .. } = fc else {
            panic!("expected ToolItem");
        };
        assert_eq!(call.kind(), "edit");
        assert_eq!(call.title(), "Edit src/lib.rs (+1 more)");
        assert_eq!(call.locations(), &["src/lib.rs", "src/main.rs"]);
        assert_eq!(call.content(), Some("edited src/lib.rs, src/main.rs"));

        let ws = parse_notification_with_secret(
            "item/started",
            &json!({
                "turnId": "t-1",
                "item": {
                    "id": "ws-1",
                    "type": "webSearch",
                    "query": "rust acp protocol"
                }
            }),
            None,
            |_| false,
        );
        let CodexNotification::ToolItem { call, .. } = ws else {
            panic!("expected ToolItem");
        };
        assert_eq!(call.kind(), "fetch");
        assert_eq!(call.title(), "Web search: rust acp protocol");

        let cmd = parse_notification_with_secret(
            "item/completed",
            &json!({
                "turnId": "t-1",
                "item": {
                    "id": "cmd-1",
                    "type": "commandExecution",
                    "status": "completed",
                    "command": "cargo check",
                    "aggregatedOutput": "Finished dev profile",
                    "exitCode": 0
                }
            }),
            None,
            |_| true,
        );
        let CodexNotification::ToolItem { call, .. } = cmd else {
            panic!("expected ToolItem");
        };
        assert_eq!(call.content(), Some("Finished dev profile"));
        assert!(call.raw_output().is_some());
        let cmd_in = call.raw_input().expect("command raw_input");
        assert_eq!(
            cmd_in.get("command").and_then(Value::as_str),
            Some("cargo check")
        );
        assert!(
            cmd_in.get("aggregatedOutput").is_none(),
            "raw_input must not duplicate command output: {cmd_in}"
        );

        let mcp = parse_notification_with_secret(
            "item/completed",
            &json!({
                "turnId": "t-1",
                "item": {
                    "id": "mcp-1",
                    "type": "mcpToolCall",
                    "status": "completed",
                    "server": "docs",
                    "tool": "lookup",
                    "arguments": { "query": "acp" },
                    "result": { "content": [{ "type": "text", "text": "found 3 hits" }] }
                }
            }),
            None,
            |_| true,
        );
        let CodexNotification::ToolItem { call, .. } = mcp else {
            panic!("expected ToolItem");
        };
        assert_eq!(call.meta_tool_name(), Some("mcp:docs/lookup"));
        assert_eq!(call.content(), Some("found 3 hits"));
        let mcp_in = call.raw_input().expect("mcp raw_input");
        assert_eq!(mcp_in.get("server").and_then(Value::as_str), Some("docs"));
        assert!(
            mcp_in.get("result").is_none(),
            "mcp raw_input must not include result: {mcp_in}"
        );
    }

    #[test]
    fn oversized_split_token_streaming_deltas_redact_through_turn_output_sink() {
        use crate::types::TurnOutputSink;
        let token_str = "TOK_43_CHARS_SECRET_1234567890ABCDEFGHIJKLM";
        assert_eq!(token_str.len(), 43);
        let tok = RelayToken::new(token_str.to_owned());
        let first_payload = format!(
            "{}{}",
            "a".repeat(MAX_UNTRUSTED_TEXT_BYTES - 41),
            &token_str[..42]
        );
        let second_payload = &token_str[42..];

        for (method, is_thinking) in [
            ("item/agentMessage/delta", false),
            ("item/reasoning/summaryTextDelta", true),
        ] {
            let mut sink = TurnOutputSink::new(Some(tok.clone()));
            let mut live = String::new();
            for delta in [first_payload.as_str(), second_payload] {
                let notif = parse_notification_with_secret(
                    method,
                    &json!({ "turnId": "t-1", "delta": delta }),
                    Some(&tok),
                    |_| false,
                );
                let out = match notif {
                    CodexNotification::TextDelta { text, .. } => sink.on_text_chunk(&text),
                    CodexNotification::ThinkingDelta { text, .. } => sink.on_thinking_chunk(&text),
                    other => panic!("unexpected notification: {other:?}"),
                };
                live.push_str(if is_thinking {
                    &out.thinking_delta
                } else {
                    &out.text_delta
                });
            }
            let (full, final_out) = sink.finish_turn();
            live.push_str(if is_thinking {
                &final_out.thinking_delta
            } else {
                &final_out.text_delta
            });
            assert!(
                !live.contains("TOK_43_CHARS"),
                "{method}: token prefix leaked into live stream"
            );
            assert!(
                live.contains("[redacted]"),
                "{method}: expected [redacted] in live stream"
            );
            if !is_thinking {
                assert!(
                    !full.contains("TOK_43_CHARS"),
                    "{method}: token prefix leaked into persisted text"
                );
                assert!(full.contains("[redacted]"));
            }
        }
    }

    #[test]
    fn codex_token_usage_parses_and_tracks_non_duplicated_deltas() {
        let mut tracker = CodexTokenUsageTracker::default();

        // Initial zero snapshot only emits context_window, never fabricates 0-token call.
        let init = parse_notification_with_secret(
            "thread/tokenUsage/updated",
            &json!({
                "threadId": "thr-1",
                "turnId": "t-1",
                "tokenUsage": {
                    "total": { "inputTokens": 0, "outputTokens": 0, "totalTokens": 0 },
                    "last": { "inputTokens": 0, "outputTokens": 0, "totalTokens": 0 },
                    "modelContextWindow": 258400
                }
            }),
            None,
            |_| false,
        );
        let CodexNotification::TokenUsage { turn_id, snapshot } = init else {
            panic!("expected TokenUsage");
        };
        assert_eq!(turn_id.as_deref(), Some("t-1"));
        let u0 = tracker.record(&snapshot).expect("context window update");
        assert!(!u0.has_reported_usage());
        assert_eq!(u0.context_window, Some(258400));

        // Step 1: 400 in, 100 out, 50 cached, 20 reasoning.
        let s1 = parse_notification_with_secret(
            "thread/tokenUsage/updated",
            &json!({
                "threadId": "thr-1",
                "turnId": "t-1",
                "tokenUsage": {
                    "total": { "totalTokens": 500, "inputTokens": 400, "cachedInputTokens": 50, "outputTokens": 100, "reasoningOutputTokens": 20 },
                    "last": { "totalTokens": 500, "inputTokens": 400, "cachedInputTokens": 50, "outputTokens": 100, "reasoningOutputTokens": 20 },
                    "modelContextWindow": 258400
                }
            }),
            None,
            |_| false,
        );
        let CodexNotification::TokenUsage { snapshot, .. } = s1 else {
            panic!("expected TokenUsage");
        };
        let u1 = tracker.record(&snapshot).expect("step 1 usage");
        assert_eq!(u1.input_tokens, Some(400));
        assert_eq!(u1.output_tokens, Some(100));
        assert_eq!(u1.cache_read_tokens, Some(50));
        assert_eq!(u1.reasoning_tokens, Some(20));
        assert_eq!(u1.context_used, Some(500));

        // Duplicate snapshot MUST NOT double-count!
        assert!(tracker.record(&snapshot).is_none());

        // Step 2: cumulative total grows by +600 in, +150 out, +100 cached, +30 reasoning.
        let s2 = parse_notification_with_secret(
            "thread/tokenUsage/updated",
            &json!({
                "threadId": "thr-1",
                "turnId": "t-1",
                "tokenUsage": {
                    "total": { "totalTokens": 1250, "inputTokens": 1000, "cachedInputTokens": 150, "outputTokens": 250, "reasoningOutputTokens": 50 },
                    "last": { "totalTokens": 750, "inputTokens": 600, "cachedInputTokens": 100, "outputTokens": 150, "reasoningOutputTokens": 30 },
                    "modelContextWindow": 258400
                }
            }),
            None,
            |_| false,
        );
        let CodexNotification::TokenUsage { snapshot, .. } = s2 else {
            panic!("expected TokenUsage");
        };
        let u2 = tracker.record(&snapshot).expect("step 2 delta");
        assert_eq!(u2.input_tokens, Some(600));
        assert_eq!(u2.output_tokens, Some(150));
        assert_eq!(u2.cache_read_tokens, Some(100));
        assert_eq!(u2.reasoning_tokens, Some(30));
        // Context occupancy uses `last` (750), not cumulative `total` (1250).
        assert_eq!(u2.context_used, Some(750));
    }
}
