//! Tool-call rows: the one-line head of a call (its key argument, run
//! time, status), its expanded body (diffs, output, script host calls,
//! reviews) and the live preview of a call still being written.
use super::{BoxInfo, Pending, SPINNER, Tool, boxed};
use crate::diff;
use crate::engine::ReviewWait;
use crate::rows::{Btn, Meta, Row, plain, wrap_rows};
use crate::theme::theme;
use crate::wrap::{fmt_bytes, rel, truncate};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use serde_json::Value;
use std::time::Duration;
use unicode_width::UnicodeWidthStr;

const COLLAPSED_DIFF_ROWS: usize = 12;
/// Rows kept from a tool result before the box (the box scrolls within them).
const MAX_OUTPUT_LINES: usize = 5000;
/// Visible rows of an expanded tool result (Cockpit's `TOOLCALL_RESULT_VISIBLE`).
const RESULT_VISIBLE: usize = 20;
/// Visible rows of the live preview of a write/edit being written.
const PREVIEW_VISIBLE: usize = 8;
/// Maximum bytes/lines rendered for expanded external-harness `rawInput`.
const MAX_HARNESS_INPUT_BYTES: usize = 4 * 1024;
const MAX_HARNESS_INPUT_LINES: usize = 30;

/// A write/edit result that is a scope request: (status, owner). The
/// no-wait form is `{requestId, owner, status, applied:false}`; a waited
/// one is the whole request (`requester`, `owner`, `status`).
pub(super) fn scope_result(output: &str) -> Option<(String, String)> {
    let v: Value = serde_json::from_str(output.lines().next()?.trim()).ok()?;
    let is_request =
        v.get("requestId").is_some() || (v.get("requester").is_some() && v.get("call").is_some());
    if !is_request {
        return None;
    }
    let status = v["status"].as_str()?.to_string();
    let owner = v["owner"].as_str().unwrap_or("its owner").to_string();
    Some((status, owner))
}

/// The argument that identifies a call at a glance.
pub(super) fn key_arg(tool: &Tool) -> String {
    call_arg(&tool.name, &tool.args)
}

/// [`key_arg`] for any call by name and arguments (script inner calls too).
fn call_arg(name: &str, a: &Value) -> String {
    if let Some(sub) = name.strip_prefix("harness.") {
        return harness_call_arg(sub, a);
    }
    if matches!(name, "mcp.search" | "mcp.describe") {
        return generic_arg(a);
    }
    // Script host functions such as `criteria.propose`: the tool's own
    // summary, without repeating the action the name already shows.
    if let Some((base, action)) = name.split_once('.')
        && a.get("action").is_none()
        && let Some(obj) = a.as_object()
    {
        let mut with = obj.clone();
        with.insert("action".into(), Value::String(action.into()));
        let full = call_arg(base, &Value::Object(with));
        return full
            .strip_prefix(action)
            .map(|r| r.trim_start().to_string())
            .unwrap_or(full);
    }
    let s = |k: &str| rel(a[k].as_str().unwrap_or_default());
    match name {
        "read" => {
            let mut p = s("path");
            if let Some(o) = a["offset"].as_u64().filter(|&o| o > 1) {
                p.push_str(&format!(":{o}"));
            }
            p
        }
        "write" | "edit" => s("path"),
        "shell" => {
            let mut cmd = s("command").lines().next().unwrap_or_default().to_string();
            if let Some(shell) = a["shell"].as_str() {
                cmd.push_str(&format!("  ({shell})"));
            }
            if a["background"].as_bool() == Some(true) {
                format!("{cmd}  (background)")
            } else {
                cmd
            }
        }
        "grep" => {
            let path = s("path");
            if path.is_empty() {
                s("pattern")
            } else {
                format!("{}  in {path}", s("pattern"))
            }
        }
        "glob" => s("pattern"),
        "script" => {
            let code = a["code"].as_str().unwrap_or_default();
            let first = code
                .lines()
                .find(|l| !l.trim().is_empty())
                .unwrap_or_default();
            if a["background"].as_bool() == Some(true) {
                format!("{}  (background)", first.trim())
            } else {
                first.trim().to_string()
            }
        }
        // The child's durable title, else the brief's first line.
        "task" => {
            let title = s("title");
            if title.trim().is_empty() {
                s("prompt").lines().next().unwrap_or_default().to_string()
            } else {
                title
            }
        }
        // `criteria {action, id?, text?, evidence?, kind?}`.
        "criteria" => {
            let action = a["action"].as_str().unwrap_or("show");
            let id = a["id"]
                .as_str()
                .map(|i| format!("{} ", i.chars().take(8).collect::<String>()))
                .unwrap_or_default();
            let kind = a["kind"]
                .as_str()
                .map(|k| format!("{k} "))
                .unwrap_or_default();
            let detail = [
                "text",
                "evidence",
                "change",
                "reason",
                "objective",
                "status",
            ]
            .iter()
            .find_map(|k| a[*k].as_str())
            .unwrap_or_default();
            format!(
                "{action} {kind}{id}{}",
                detail.lines().next().unwrap_or_default()
            )
            .trim_end()
            .to_string()
        }
        // `question {questions: [{text, ...}]}`: the first question.
        "question" => {
            let qs = a["questions"].as_array().cloned().unwrap_or_default();
            let first = qs
                .first()
                .and_then(|q| q["text"].as_str())
                .or_else(|| a["text"].as_str())
                .unwrap_or_default();
            let first = first.lines().next().unwrap_or_default();
            if qs.len() > 1 {
                format!("{first}  +{} more", qs.len() - 1)
            } else {
                first.to_string()
            }
        }
        // `escalate {questionId, note?}`: the note says why.
        "escalate" => a["note"]
            .as_str()
            .map(|n| n.lines().next().unwrap_or_default().to_string())
            .unwrap_or_else(|| "question to the user".into()),
        "mcp" => format!(
            "{}.{}",
            a["server"].as_str().unwrap_or("?"),
            a["tool"].as_str().unwrap_or("?")
        ),
        _ => generic_arg(a),
    }
}

fn is_generic_harness_title(sub: &str, title: &str) -> bool {
    let t = title.trim();
    t.is_empty()
        || t.eq_ignore_ascii_case("tool call")
        || t.eq_ignore_ascii_case("external harness tool call")
        || t.eq_ignore_ascii_case("file change")
        || t.eq_ignore_ascii_case("run command")
        || t.eq_ignore_ascii_case("web search")
        || t.eq_ignore_ascii_case(sub)
}

fn first_nonempty_line(s: &str) -> Option<String> {
    s.lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .map(ToOwned::to_owned)
}

fn shell_quote_arg(arg: &str) -> String {
    if !arg.is_empty()
        && arg.bytes().all(|b| {
            b.is_ascii_alphanumeric()
                || matches!(b, b'_' | b'-' | b'.' | b'/' | b':' | b'=' | b'+' | b'@')
        })
    {
        arg.to_owned()
    } else {
        format!("'{}'", arg.replace('\'', "'\\''"))
    }
}

fn extract_harness_command(raw: &Value) -> Option<String> {
    let keys = ["command", "cmd", "script", concat!("ba", "sh"), "argv"];
    for key in keys {
        if let Some(val) = raw.get(key) {
            if let Some(s) = val.as_str()
                && !s.trim().is_empty()
            {
                let mut cmd = s.to_owned();
                if let Some(args) = raw
                    .get("args")
                    .or_else(|| raw.get("arguments"))
                    .and_then(Value::as_array)
                    && !args.is_empty()
                    && args.iter().all(Value::is_string)
                {
                    for arg in args.iter().filter_map(Value::as_str) {
                        cmd.push(' ');
                        cmd.push_str(&shell_quote_arg(arg));
                    }
                }
                return Some(cmd);
            }
            if let Some(arr) = val.as_array()
                && !arr.is_empty()
                && arr.iter().all(Value::is_string)
                && arr[0].as_str().is_some_and(|s| !s.trim().is_empty())
            {
                let parts: Vec<String> = arr
                    .iter()
                    .filter_map(Value::as_str)
                    .enumerate()
                    .map(|(i, s)| {
                        if i == 0 {
                            s.to_owned()
                        } else {
                            shell_quote_arg(s)
                        }
                    })
                    .collect();
                return Some(parts.join(" "));
            }
        }
    }
    None
}

fn raw_input_fully_shown_by_command(raw: Option<&Value>) -> bool {
    let Some(obj) = raw.and_then(Value::as_object) else {
        return true;
    };
    let mut cmd_keys = 0usize;
    let mut cmd_is_array = false;
    let mut args_keys = 0usize;
    for (k, v) in obj {
        match k.as_str() {
            "command" | "cmd" | "script" | "argv" | concat!("ba", "sh") => {
                cmd_keys += 1;
                if cmd_keys > 1 {
                    return false;
                }
                if v.as_str().is_some_and(|s| !s.trim().is_empty()) {
                    // Covered string command.
                } else if let Some(arr) = v.as_array()
                    && !arr.is_empty()
                    && arr.iter().all(Value::is_string)
                    && arr[0].as_str().is_some_and(|s| !s.trim().is_empty())
                {
                    cmd_is_array = true;
                } else {
                    return false;
                }
            }
            "args" | "arguments" => {
                args_keys += 1;
                if args_keys > 1
                    || !v
                        .as_array()
                        .is_some_and(|arr| arr.iter().all(Value::is_string))
                {
                    return false;
                }
            }
            _ => return false,
        }
    }
    cmd_keys == 1 && !(cmd_is_array && args_keys > 0)
}

fn extract_harness_path(raw: Option<&Value>, a: &Value) -> Option<String> {
    if let Some(r) = raw {
        for key in [
            "path",
            "file_path",
            "filePath",
            "new_path",
            "newPath",
            "old_path",
            "oldPath",
            "target_path",
            "targetPath",
        ] {
            if let Some(p) = r.get(key).and_then(Value::as_str)
                && !p.trim().is_empty()
            {
                return Some(rel(p));
            }
        }
        if let Some(changes) = r.get("changes").and_then(Value::as_array) {
            let paths: Vec<String> = changes
                .iter()
                .filter_map(|c| {
                    c.as_str()
                        .or_else(|| c.get("path").and_then(Value::as_str))
                        .or_else(|| c.get("filePath").and_then(Value::as_str))
                        .or_else(|| c.get("file_path").and_then(Value::as_str))
                })
                .filter(|p| !p.trim().is_empty())
                .map(rel)
                .collect();
            if let Some(first) = paths.first() {
                return Some(if paths.len() > 1 {
                    format!("{first} (+{} more)", paths.len() - 1)
                } else {
                    first.clone()
                });
            }
        }
    }
    if let Some(locs) = a.get("locations").and_then(Value::as_array) {
        let paths: Vec<String> = locs
            .iter()
            .filter_map(Value::as_str)
            .filter(|p| !p.trim().is_empty())
            .map(rel)
            .collect();
        if let Some(first) = paths.first() {
            return Some(if paths.len() > 1 {
                format!("{first} (+{} more)", paths.len() - 1)
            } else {
                first.clone()
            });
        }
    }
    None
}

fn format_relay_agents_args(args: &Value) -> Option<String> {
    let action = args
        .get("action")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())?;
    let target = args
        .get("id")
        .or_else(|| args.get("agentId"))
        .or_else(|| args.get("to"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    match (action, target) {
        ("list", _) => {
            let mut parts = vec!["agents list".to_owned()];
            if let Some(st) = args
                .get("state")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            {
                parts.push(format!("state={st}"));
            }
            if let Some(q) = args
                .get("query")
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())
            {
                parts.push(format!("query={q}"));
            }
            Some(parts.join(" "))
        }
        (act, Some(t)) => Some(format!("agents {act} {t}")),
        (act, None) => Some(format!("agents {act}")),
    }
}

fn is_relay_agents_meta(clean: &str) -> bool {
    let lower = clean.to_ascii_lowercase();
    lower == "cockpit-code-mcp.agents"
        || lower == "mcp__cockpit-code-mcp__agents"
        || lower.ends_with(".cockpit-code-mcp.agents")
        || lower == "cockpit-code-mcp/agents"
}

fn format_harness_mcp_label(raw: Option<&Value>, a: &Value) -> Option<String> {
    if let Some(r) = raw
        && let (Some(srv), Some(tool)) = (
            r.get("server")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty()),
            r.get("tool")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty()),
        )
    {
        if srv.eq_ignore_ascii_case("cockpit-code-mcp")
            && tool.eq_ignore_ascii_case("agents")
            && let Some(inner_args) = r.get("arguments").filter(|v| v.is_object())
            && let Some(formatted) = format_relay_agents_args(inner_args)
        {
            return Some(formatted);
        }
        let mut label = format!("{srv}.{tool}");
        if let Some(inner_args) = r.get("arguments").filter(|v| v.is_object()) {
            let detail = generic_arg(inner_args);
            if !detail.is_empty() && detail != "{}" {
                label.push_str(&format!("  {detail}"));
            }
        }
        return Some(label);
    }
    if let Some(meta) = a
        .get("metaToolName")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let clean = meta
            .strip_prefix("mcp:")
            .map(|s| s.replace('/', "."))
            .unwrap_or_else(|| meta.to_owned());
        if is_relay_agents_meta(&clean)
            && let Some(r) = raw.filter(|v| v.is_object())
            && let Some(formatted) = format_relay_agents_args(r)
        {
            return Some(formatted);
        }
        if let Some(r) = raw.filter(|v| v.is_object()) {
            let detail = generic_arg(r);
            if !detail.is_empty() && detail != "{}" {
                return Some(format!("{clean}  {detail}"));
            }
        }
        return Some(clean);
    }
    None
}

/// One-line collapsed summary for `harness.<kind>` tool rows: shows the real
/// command, path, search pattern, URL, MCP server.tool, or non-generic title
/// instead of letting `split_once('.')` erase the header.
fn harness_call_arg(sub: &str, a: &Value) -> String {
    let raw = a.get("rawInput").filter(|v| !v.is_null());
    let title = a
        .get("title")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|t| !is_generic_harness_title(sub, t));
    match sub {
        "execute" => raw
            .and_then(extract_harness_command)
            .and_then(|c| first_nonempty_line(&c))
            .or_else(|| title.and_then(first_nonempty_line))
            .or_else(|| extract_harness_path(raw, a))
            .unwrap_or_default(),
        "read" | "edit" | "delete" | "move" => {
            if let Some(mut p) = extract_harness_path(raw, a) {
                if sub == "read"
                    && let Some(o) = raw
                        .and_then(|r| r.get("offset").or_else(|| r.get("line")))
                        .and_then(Value::as_u64)
                        .filter(|&o| o > 1)
                {
                    p.push_str(&format!(":{o}"));
                }
                p
            } else {
                title.and_then(first_nonempty_line).unwrap_or_default()
            }
        }
        "search" => {
            let pat = raw.and_then(|r| {
                ["pattern", "query", "regex", "glob"]
                    .iter()
                    .find_map(|k| r.get(*k).and_then(Value::as_str))
                    .and_then(first_nonempty_line)
            });
            let path = extract_harness_path(raw, a);
            match (pat, path) {
                (Some(p), Some(dir)) => format!("{p}  in {dir}"),
                (Some(p), None) => p,
                (None, Some(dir)) => title.and_then(first_nonempty_line).unwrap_or(dir),
                (None, None) => title.and_then(first_nonempty_line).unwrap_or_default(),
            }
        }
        "fetch" => raw
            .and_then(|r| {
                ["url", "uri", "query"]
                    .iter()
                    .find_map(|k| r.get(*k).and_then(Value::as_str))
                    .or_else(|| {
                        r.get("queries")
                            .and_then(Value::as_array)
                            .and_then(|arr| arr.first())
                            .and_then(Value::as_str)
                    })
                    .and_then(first_nonempty_line)
            })
            .or_else(|| title.and_then(first_nonempty_line))
            .unwrap_or_default(),
        "mcp" => format_harness_mcp_label(raw, a)
            .or_else(|| title.and_then(first_nonempty_line))
            .unwrap_or_default(),
        _ => raw
            .and_then(extract_harness_command)
            .and_then(|c| first_nonempty_line(&c))
            .or_else(|| format_harness_mcp_label(raw, a))
            .or_else(|| extract_harness_path(raw, a))
            .or_else(|| {
                raw.and_then(|r| {
                    ["pattern", "query", "url"]
                        .iter()
                        .find_map(|k| r.get(*k).and_then(Value::as_str))
                        .and_then(first_nonempty_line)
                })
            })
            .or_else(|| title.and_then(first_nonempty_line))
            .or_else(|| {
                raw.filter(|v| v.is_object())
                    .map(generic_arg)
                    .filter(|s| !s.is_empty() && s != "{}")
            })
            .unwrap_or_default(),
    }
}

fn clip_block_for_display(raw: &str, max_bytes: usize, max_lines: usize) -> String {
    let mut clipped = if raw.len() <= max_bytes {
        raw.to_owned()
    } else {
        let mut end = max_bytes;
        while end > 0 && !raw.is_char_boundary(end) {
            end -= 1;
        }
        format!("{}… [truncated]", &raw[..end])
    };
    let lines: Vec<&str> = clipped.lines().collect();
    if lines.len() > max_lines {
        let kept = lines[..max_lines].join("\n");
        clipped = format!("{kept}\n… ({} more lines)", lines.len() - max_lines);
    }
    clipped
}

fn format_harness_raw_input(tool: &Tool) -> Option<String> {
    if !tool.name.starts_with("harness.") {
        return None;
    }
    let raw = tool.args.get("rawInput").filter(|v| !v.is_null())?;
    let rendered = match raw {
        Value::String(s) if !s.trim().is_empty() => s.clone(),
        Value::Object(map) if map.is_empty() => return None,
        Value::Array(arr) if arr.is_empty() => return None,
        other => serde_json::to_string_pretty(other).unwrap_or_else(|_| other.to_string()),
    };
    let trimmed = rendered.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(clip_block_for_display(
            trimmed,
            MAX_HARNESS_INPUT_BYTES,
            MAX_HARNESS_INPUT_LINES,
        ))
    }
}

/// Any other call at a glance: its action and main string argument, else
/// its scalar arguments as `key=value`, else the compact JSON.
fn generic_arg(a: &Value) -> String {
    const KEYS: [&str; 12] = [
        "path",
        "file_path",
        "url",
        "query",
        "pattern",
        "prompt",
        "text",
        "message",
        "name",
        "symbol",
        "agent",
        "id",
    ];
    let action = a["action"].as_str().filter(|s| !s.is_empty());
    let main = KEYS
        .iter()
        .find_map(|k| a[*k].as_str().filter(|s| !s.trim().is_empty()))
        .map(|v| rel(v.lines().next().unwrap_or_default()));
    match (action, main) {
        (Some(ac), Some(m)) => format!("{ac} {m}"),
        (Some(ac), None) => ac.to_string(),
        (None, Some(m)) => m,
        (None, None) => {
            let Some(obj) = a.as_object() else {
                return String::new();
            };
            if obj.values().all(|v| !v.is_object() && !v.is_array()) {
                obj.iter()
                    .map(|(k, v)| match v.as_str() {
                        Some(s) => format!("{k}={s}"),
                        None => format!("{k}={v}"),
                    })
                    .collect::<Vec<_>>()
                    .join("  ")
            } else {
                a.to_string()
            }
        }
    }
}

/// A write/edit call as a unified diff with path headers (copy diff).
pub(super) fn unified_diff(tool: &Tool) -> Option<String> {
    let path = rel(tool.args["path"].as_str().unwrap_or_default());
    if matches!(tool.name.as_str(), "edit" | "write") && !tool.edits.is_empty() {
        let new_file = tool
            .edits
            .iter()
            .all(|e| e.hunks.iter().all(|h| h.old_text.is_empty()));
        return Some(diff::unified_from_edits(&path, &tool.edits, new_file));
    }
    let (old, new, from) = match tool.name.as_str() {
        "edit" => (
            tool.args["old_string"].as_str().unwrap_or_default(),
            tool.args["new_string"].as_str().unwrap_or_default(),
            format!("a/{path}"),
        ),
        "write" => (
            "",
            tool.args["content"].as_str().unwrap_or_default(),
            "/dev/null".to_string(),
        ),
        _ => return None,
    };
    // Edit fragments rarely end in a newline; avoid "\ No newline" noise.
    let nl = |s: &str| {
        if s.is_empty() || s.ends_with('\n') {
            s.to_string()
        } else {
            format!("{s}\n")
        }
    };
    let (old, new) = (nl(old), nl(new));
    let diff = similar::TextDiff::configure()
        .algorithm(similar::Algorithm::RawMyers)
        .diff_lines(&old, &new);
    Some(
        diff.unified_diff()
            .context_radius(3)
            .header(&from, &format!("b/{path}"))
            .to_string(),
    )
}

/// Format one variation note (self-evaluated writes, auto-mode `improve`)
/// as `(summary, judge rationale)`. Candidate numbers are zero-based and 0
/// is the original call:
/// "self-evaluated 3 candidates; applied variation 2: …" → "self-evaluated 3 · applied #2",
/// "… variation 0: …" → "self-evaluated 3 · kept original",
/// "synthesized from candidates [1,2]: …" → "synthesized from #1+#2".
fn format_variation_note(line: &str) -> (String, String) {
    if let Some(after) = line.strip_prefix("synthesized from candidates ") {
        let (list, why) = after.split_once(": ").unwrap_or((after, ""));
        let nums: Vec<String> = list
            .trim_matches(['[', ']'])
            .split(',')
            .map(|n| n.trim())
            .filter(|n| !n.is_empty())
            .map(|n| format!("#{n}"))
            .collect();
        return (
            format!("synthesized from {}", nums.join("+")),
            why.trim().to_string(),
        );
    }
    if let Some((kind, after)) = ["self-evaluated ", "improved "]
        .iter()
        .find_map(|k| line.strip_prefix(k).map(|a| (k.trim(), a)))
        && let Some((count, after)) = after.split_once(" candidates; ")
    {
        let (how, why) = after.split_once(": ").unwrap_or((after, ""));
        let (why, invalid) = match why.strip_suffix("; synthesis invalid; used best single pick") {
            Some(w) => (w, true),
            None => (why, false),
        };
        let mut how = match how.strip_prefix("applied variation ") {
            Some("0") => "kept original".to_string(),
            Some(k) => format!("applied #{k}"),
            None => how.to_string(),
        };
        if invalid {
            how.push_str(" (synthesis invalid)");
        }
        return (format!("{kind} {count} · {how}"), why.trim().to_string());
    }
    (line.trim().to_string(), String::new())
}

const TAMPER: &str = "REVIEWER-GUIDANCE TAMPER";

/// A reviewer-guidance tamper flag in a tool result: (a short reading of the flag,
/// the output without it). JSON results carry it as `reviewerGuidanceTamper`.
pub(super) fn tamper_flag(out: &str) -> (Option<String>, Option<String>) {
    if !out.contains(TAMPER) {
        return (None, None);
    }
    let (flag, rest) = match serde_json::from_str::<Value>(out.trim()) {
        Ok(Value::Object(mut o)) if o.contains_key("reviewerGuidanceTamper") => {
            let f = o
                .remove("reviewerGuidanceTamper")
                .and_then(|v| v.as_str().map(str::to_string))
                .unwrap_or_default();
            (f, Value::Object(o).to_string())
        }
        _ => {
            let at = out.find(TAMPER).unwrap_or(out.len());
            (
                out[at..].trim().to_string(),
                out[..at].trim_end().to_string(),
            )
        }
    };
    let rest = rest.trim_end().trim_end_matches('[').trim_end().to_string();
    let detail = flag
        .trim_start_matches('[')
        .trim_end_matches(']')
        .strip_prefix(TAMPER)
        .map(|d| d.trim_start_matches(':').trim())
        .unwrap_or(&flag);
    // The usual flag reads short: what changed, what the engine did.
    let short = detail
        .split_once(" changed without a user-approved write; ")
        .map(|(path, after)| {
            let what = after.split(". ").next().unwrap_or(after);
            format!(
                "{} changed without your approval · {what} · approval asked",
                rel(path)
            )
        });
    (
        Some(format!(
            "reviewer guidance: {}",
            short.unwrap_or_else(|| rel(detail))
        )),
        Some(rest),
    )
}

/// A shell result (`[Error: ]exit: N\nstdout:\n…\nstderr:\n…`) for
/// display: stdout, then stderr, then the exit status when it is not 0.
/// The model still gets the labelled original.
fn shell_display(out: &str) -> Option<String> {
    let rest = out.strip_prefix("Error: ").unwrap_or(out);
    let (status, rest) = rest.strip_prefix("exit: ")?.split_once('\n')?;
    let rest = rest.strip_prefix("stdout:\n")?;
    let (stdout, stderr) = match rest.rfind("\nstderr:\n") {
        Some(i) => (&rest[..i], &rest[i + "\nstderr:\n".len()..]),
        None => (rest.strip_suffix("\nstderr:").unwrap_or(rest), ""),
    };
    let mut parts: Vec<String> = vec![];
    for p in [stdout, stderr] {
        let p = p.trim_end_matches('\n');
        if !p.trim().is_empty() {
            parts.push(p.to_string());
        }
    }
    if status != "0" {
        parts.push(format!("exit {status}"));
    }
    Some(parts.join("\n"))
}

/// A script result (`{"stdout": …, "value": …}`) for display: the printed
/// text, then `→ value` when the final expression has one.
fn script_display(out: &str) -> Option<String> {
    let v: Value = serde_json::from_str(out.trim()).ok()?;
    let obj = v.as_object()?;
    // Guidance notices printed by the script show as their own row.
    let stdout = crate::engine::strip_guidance(obj.get("stdout")?.as_str()?.to_string());
    let mut parts: Vec<String> = vec![];
    if !stdout.trim().is_empty() {
        parts.push(stdout.trim_end_matches('\n').to_string());
    }
    match obj.get("value") {
        None | Some(Value::Null) => {}
        Some(Value::String(s)) => {
            let s = crate::engine::strip_guidance(s.clone());
            parts.push(format!("→ {}", shell_display(&s).unwrap_or(s)))
        }
        Some(v) => parts.push(format!(
            "→ {}",
            serde_json::to_string_pretty(v).unwrap_or_default()
        )),
    }
    Some(parts.join("\n"))
}

/// The diff of a write or edit call.
pub(super) fn edit_diff(tool: &Tool) -> Option<diff::Diff> {
    let path = tool.args["path"].as_str().unwrap_or_default();
    match tool.name.as_str() {
        // A finished call: the engine's hunks, with line numbers.
        "edit" | "write" if !tool.edits.is_empty() => Some(diff::render_edits(path, &tool.edits)),
        "edit" => Some(diff::render_file(
            path,
            tool.args["old_string"].as_str().unwrap_or_default(),
            tool.args["new_string"].as_str().unwrap_or_default(),
            None,
        )),
        "write" => Some(diff::render_file(
            path,
            "",
            tool.args["content"].as_str().unwrap_or_default(),
            Some((1, 1)),
        )),
        _ => None,
    }
}
pub(super) fn fmt_duration(d: Duration) -> String {
    let ms = d.as_millis();
    if ms < 1000 {
        format!("{ms}ms")
    } else if ms < 60_000 {
        format!("{:.1}s", ms as f64 / 1000.0)
    } else {
        format!("{}m{:02}s", ms / 60_000, (ms / 1000) % 60)
    }
}

fn fmt_chars(n: usize) -> String {
    if n >= 1000 {
        format!("{:.1}k chars", n as f64 / 1000.0)
    } else {
        format!("{n} chars")
    }
}

pub(super) fn render_tool(
    tool: &Tool,
    expanded: bool,
    box_scroll: Option<usize>,
    width: usize,
    tick: usize,
) -> (Vec<Row>, Option<BoxInfo>) {
    let t = theme();
    let reviewing = tool.review.as_ref().is_some_and(|r| r.result.is_none());
    // An out-of-scope write/edit returns a request, not a write.
    let scope = matches!(tool.name.as_str(), "write" | "edit")
        .then_some(tool.output.as_deref())
        .flatten()
        .and_then(scope_result);
    let (icon, color) = match (&tool.output, tool.is_error) {
        (None, _) if reviewing => (SPINNER[tick % SPINNER.len()], t.link),
        (None, _) => (SPINNER[tick % SPINNER.len()], t.yellow),
        _ if scope.as_ref().is_some_and(|s| s.0 != "applied") => {
            match scope.as_ref().unwrap().0.as_str() {
                "rejected" | "failed" => ("✗", t.red),
                _ => ("⇄", t.yellow),
            }
        }
        (Some(_), false) => ("✓", t.green),
        (Some(_), true) => ("✗", t.red),
    };
    let diff = edit_diff(tool);
    let duration = tool.run_time();
    let mut tail = vec![];
    if let Some(r) = &tool.review {
        let took = r
            .elapsed
            .map(|d| format!(" · reviewed in {}", fmt_duration(d)))
            .unwrap_or_default();
        match &r.result {
            None => tail.push(Span::styled(
                match r.waiting {
                    Some(ReviewWait::Discovery) => {
                        format!("  Discovering safety model… ({})", r.model)
                    }
                    Some(ReviewWait::Slot) => format!("  review queued for {}…", r.model),
                    None => format!("  reviewing with {}…", r.model),
                },
                Style::default().fg(t.link),
            )),
            Some((true, _, _)) => tail.push(Span::styled(
                format!("  ✓ safe{took}"),
                Style::default().fg(t.green),
            )),
            Some((false, verdict, _)) if verdict == "timeout" => tail.push(Span::styled(
                "  ✗ review timed out",
                Style::default().fg(t.red),
            )),
            Some((false, verdict, reason)) => {
                let why = reason.lines().next().unwrap_or_default();
                tail.push(Span::styled(
                    format!("  ✗ {verdict}: {}{took}", truncate(why, 40)),
                    Style::default().fg(t.red),
                ))
            }
        }
    }
    // A tamper flag the engine added to the result shows as its own
    // row; the output shows without it.
    let (tamper, stripped) = tool.output.as_deref().map(tamper_flag).unwrap_or_default();
    let body = stripped.as_deref().or(tool.output.as_deref()).unwrap_or("");
    let notes: Vec<(String, String)> = tool
        .variation_notes
        .iter()
        .map(|line| format_variation_note(line))
        .collect();
    if let Some(d) = &diff {
        tail.push(Span::styled(
            format!(" +{}", d.added),
            Style::default().fg(t.green),
        ));
        if d.removed > 0 {
            tail.push(Span::styled(
                format!(" -{}", d.removed),
                Style::default().fg(t.red),
            ));
        }
    }
    if let Some((status, owner)) = &scope
        && status != "applied"
    {
        let what = match status.as_str() {
            "pending" | "applying" => format!("requested from {owner} · not applied yet"),
            "granted" => "scope granted · not applied; retry".to_string(),
            "rejected" => format!("rejected by {owner} · not applied"),
            "stale" => "stale · re-read and retry".to_string(),
            "unavailable" => "owner unavailable · not applied".to_string(),
            other => format!("{other} · not applied"),
        };
        tail.push(Span::styled(
            format!("  {what}"),
            Style::default().fg(color),
        ));
    }
    // A follow-up's context choice ("fresh" when the cache is cold).
    let task_context = (tool.name == "task")
        .then_some(tool.output.as_deref())
        .flatten()
        .and_then(|o| serde_json::from_str::<Value>(o).ok())
        .and_then(|v| {
            let c = v["context"].as_str()?.to_string();
            Some((
                c,
                v["contextReason"].as_str().unwrap_or_default().to_string(),
            ))
        });
    if let Some((c, _)) = &task_context {
        tail.push(Span::styled(
            format!("  {c} context"),
            Style::default().fg(t.link),
        ));
    }
    for (summary, _) in &notes {
        tail.push(Span::styled(
            format!("  {summary}"),
            Style::default().fg(t.link),
        ));
    }
    if tool.local {
        tail.push(Span::styled(
            "  local · output not sent to the model",
            t.faint(),
        ));
    }
    // A question's time is the user's, not the tool's.
    let asks = matches!(tool.name.as_str(), "question" | "escalate");
    if tool.wait_from.is_some() && tool.duration.is_none() {
        tail.push(Span::styled(
            "  awaiting approval",
            Style::default().fg(t.yellow),
        ));
    } else if asks && tool.output.is_none() && tool.args["blocking"] != false {
        tail.push(Span::styled(
            "  waiting on you",
            Style::default().fg(t.yellow),
        ));
    } else if !tool.replayed && !asks {
        tail.push(Span::styled(
            format!("  {}", fmt_duration(duration)),
            t.faint(),
        ));
    }
    let diff_btn = diff.is_some();
    let btn_w = if diff_btn {
        2 + Btn::Diff.label().width()
    } else {
        0
    };
    let tail_w: usize = tail.iter().map(|s| s.content.width()).sum::<usize>() + btn_w;
    let head = format!("  {icon} ");
    let name = if tool.local {
        "! ".to_string()
    } else {
        format!("{} ", tool.name)
    };
    let mut row = vec![
        Span::styled(head.clone(), Style::default().fg(color)),
        Span::styled(name.clone(), t.bold()),
    ];
    let mut used = head.width() + name.width();
    if tool.name == "task" {
        // The child, its live status, then the prompt: `build#1 running · prompt`.
        let (who, status) = match &tool.child {
            Some(c) => (
                format!(
                    "{}{} ",
                    c.label,
                    if c.follow_up { " follow-up" } else { "" }
                ),
                crate::engine::status_text(&c.status),
            ),
            None => (
                format!("{} ", tool.args["agent"].as_str().unwrap_or("agent")),
                if tool.output.is_none() {
                    "starting".into()
                } else {
                    String::new()
                },
            ),
        };
        let status_color = match status.as_str() {
            "done" => t.green,
            "roadblocked" => t.keyword,
            "failed" | "killed" => t.red,
            _ => t.yellow,
        };
        let status = if status.is_empty() {
            String::new()
        } else {
            format!("{status} · ")
        };
        used += who.width() + status.width();
        row.push(Span::styled(
            who,
            Style::default().fg(t.accent).add_modifier(Modifier::BOLD),
        ));
        row.push(Span::styled(status, Style::default().fg(status_color)));
    }
    let room = width.saturating_sub(used + tail_w + 1);
    let key = truncate(&key_arg(tool), room);
    used += key.width();
    row.push(Span::styled(key, t.muted()));
    used += tail.iter().map(|s| s.content.width()).sum::<usize>();
    row.extend(tail);
    let mut meta = Meta::header(4);
    if diff_btn {
        row.push(Span::raw("  "));
        let x = used + 2;
        meta.buttons
            .push((x as u16, (x + Btn::Diff.label().width()) as u16, Btn::Diff));
        row.push(Span::styled(Btn::Diff.label(), Style::default().fg(t.dim)));
    }
    let mut out: Vec<Row> = vec![(Line::from(row), meta)];
    let gutter = Span::styled("    │ ", Style::default().fg(t.rule));
    let g = std::slice::from_ref(&gutter);
    // The child's write scope and subscriptions, always visible.
    if tool.name == "task" {
        let list = |k: &str| -> Option<String> {
            let v = tool.args[k].as_array()?;
            Some(if v.is_empty() {
                "none".to_string()
            } else {
                v.iter()
                    .filter_map(|p| p.as_str())
                    .map(rel)
                    .collect::<Vec<_>>()
                    .join(", ")
            })
        };
        let mut parts = vec![];
        if let Some(sc) = list("scope") {
            parts.push(format!("writes {sc}"));
        }
        if let Some(sub) = list("subscribe") {
            parts.push(format!("watches {sub}"));
        }
        if !parts.is_empty() {
            let line = Line::from(Span::styled(parts.join(" · "), t.faint()));
            out.extend(wrap_rows(plain(vec![line], 0), width, g, g));
        }
    }
    let more_row = |text: String| -> Row {
        (
            Line::from(vec![gutter.clone(), Span::styled(text, t.faint())]),
            Meta {
                skip: true,
                header: true,
                ..Meta::default()
            },
        )
    };

    // Expanded shell, script, and harness.execute rows show the whole command
    // or code, highlighted, above the output.
    let harness_cmd = (tool.name == "harness.execute")
        .then(|| {
            tool.args
                .get("rawInput")
                .and_then(extract_harness_command)
                .map(|c| {
                    clip_block_for_display(&c, MAX_HARNESS_INPUT_BYTES, MAX_HARNESS_INPUT_LINES)
                })
        })
        .flatten();
    let source: Option<(&str, &str)> = match tool.name.as_str() {
        "shell" => tool.args["command"].as_str().map(|c| ("bash", c)),
        "script" => tool.args["code"].as_str().map(|c| ("python", c)),
        "harness.execute" => harness_cmd.as_deref().map(|c| (concat!("ba", "sh"), c)),
        _ => None,
    };
    // A one-line command the header shows whole is not repeated.
    let source = source.filter(|(_, code)| {
        !matches!(tool.name.as_str(), "shell" | "harness.execute")
            || code.trim().lines().count() > 1
            || key_arg(tool).width() > room
    });
    let mut rendered_harness_input = false;
    let harness_input_covered_by_cmd =
        harness_cmd.is_some() && raw_input_fully_shown_by_command(tool.args.get("rawInput"));
    if expanded && let Some((lang, code)) = source {
        rendered_harness_input = tool.name == "harness.execute";
        let mut hl = crate::highlight::Highlighter::new(lang);
        let lines: Vec<Line<'static>> = code
            .trim_end()
            .lines()
            .map(|l| Line::from(hl.line(&l.replace('\t', "    "), Style::default())))
            .collect();
        out.extend(wrap_rows(plain(lines, 0), width, g, g));
        out.push((
            Line::from(gutter.clone()),
            Meta {
                skip: true,
                ..Meta::default()
            },
        ));
    }
    if expanded
        && tool.name.starts_with("harness.")
        && !harness_input_covered_by_cmd
        && let Some(input_text) = format_harness_raw_input(tool)
    {
        rendered_harness_input = true;
        let mut lines = vec![Line::from(Span::styled("input", t.faint()))];
        lines.extend(
            input_text
                .lines()
                .map(|l| Line::from(Span::styled(l.replace('\t', "    "), t.muted()))),
        );
        out.extend(wrap_rows(plain(lines, 0), width, g, g));
        out.push((
            Line::from(gutter.clone()),
            Meta {
                skip: true,
                ..Meta::default()
            },
        ));
    }
    if let Some(flag) = &tamper {
        let text = format!("! {flag}");
        let mark = Span::styled("    ", Style::default());
        let mut rows = wrap_rows(
            plain(
                vec![Line::from(Span::styled(
                    text,
                    Style::default().fg(t.yellow).add_modifier(Modifier::BOLD),
                ))],
                0,
            ),
            width,
            std::slice::from_ref(&mark),
            &[Span::raw("      ")],
        );
        if !expanded {
            rows.truncate(2);
        }
        out.extend(rows);
    }
    // The whole output went to a file: its size and an open button.
    if let Some((bytes, lines, path)) = tool.output.as_deref().and_then(full_output) {
        let name = path
            .file_name()
            .map(|n| format!("outputs/{}", n.to_string_lossy()))
            .unwrap_or_else(|| path.display().to_string());
        let head = format!(
            "    ↳ full output · {} · {} line{} · ",
            fmt_bytes(bytes),
            lines,
            if lines == 1 { "" } else { "s" }
        );
        let label = Btn::Output.label();
        let room = width.saturating_sub(head.width() + label.width() + 2);
        let name = truncate(&name, room);
        let x = head.width() + name.width() + 2;
        let mut meta = Meta {
            skip: true,
            ..Meta::default()
        };
        meta.buttons
            .push((x as u16, (x + label.width()) as u16, Btn::Output));
        out.push((
            Line::from(vec![
                Span::styled(head, Style::default().fg(t.fog)),
                Span::styled(name, t.faint()),
                Span::raw("  "),
                Span::styled(label, Style::default().fg(t.link)),
            ]),
            meta,
        ));
    }
    if let Some(reason) = &tool.moved {
        out.push((
            Line::from(Span::styled(
                format!("    ↳ moved to background ({reason})"),
                Style::default().fg(t.fog),
            )),
            Meta {
                skip: true,
                ..Meta::default()
            },
        ));
    }
    if expanded && let Some((c, why)) = task_context.as_ref().filter(|(_, w)| !w.is_empty()) {
        out.extend(wrap_rows(
            plain(
                vec![Line::from(vec![
                    Span::styled(format!("{c} context — "), Style::default().fg(t.link)),
                    Span::styled(why.clone(), Style::default().fg(t.fog)),
                ])],
                0,
            ),
            width,
            g,
            g,
        ));
    }
    if expanded {
        for (summary, why) in notes.iter().filter(|(_, w)| !w.is_empty()) {
            out.extend(wrap_rows(
                plain(
                    vec![Line::from(vec![
                        Span::styled(format!("{summary} — judge: "), Style::default().fg(t.link)),
                        Span::styled(why.clone(), Style::default().fg(t.fog)),
                    ])],
                    0,
                ),
                width,
                g,
                g,
            ));
        }
    }
    if expanded
        && let Some(r) = &tool.review
        && let Some((_, verdict, reason)) = &r.result
    {
        let text = format!("safety review ({}): {verdict} — {}", r.model, reason.trim());
        out.extend(wrap_rows(
            plain(
                vec![Line::from(Span::styled(text, Style::default().fg(t.fog)))],
                0,
            ),
            width,
            g,
            g,
        ));
    }
    if !tool.inner.is_empty() {
        // Script inner calls, newest last; collapsed shows the latest few.
        let n = tool.inner.len();
        let limit = if expanded { n } else { 6 };
        if n > limit {
            out.push(more_row(format!("… {} earlier calls", n - limit)));
        }
        for (k, c) in tool.inner.iter().enumerate().skip(n - limit.min(n)) {
            let (icon, color) = match (&c.output, c.is_error) {
                (Some(_), false) => ("✓", t.green),
                (Some(_), true) => ("✗", t.red),
                (None, _) => (SPINNER[(tick + k) % SPINNER.len()], t.yellow),
            };
            let branch = if k + 1 == n { "└ " } else { "├ " };
            let head = format!("    {branch}");
            let inner_notes: Vec<(String, String)> = c
                .variation_notes
                .iter()
                .map(|line| format_variation_note(line))
                .collect();
            let mut tail = Vec::new();
            for (summary, _) in &inner_notes {
                tail.push(Span::styled(
                    format!("  {summary}"),
                    Style::default().fg(t.link),
                ));
            }
            if c.waiting {
                tail.push(Span::styled(
                    "  awaiting approval",
                    Style::default().fg(t.yellow),
                ));
            } else {
                let d = c.duration.unwrap_or_else(|| c.started.elapsed());
                tail.push(Span::styled(format!("  {}", fmt_duration(d)), t.faint()));
            }
            let tail_w: usize = tail.iter().map(|s| s.content.width()).sum();
            let room = width.saturating_sub(head.width() + c.name.width() + 4 + tail_w);
            let mut spans = vec![
                Span::styled(head, Style::default().fg(t.rule)),
                Span::styled(format!("{icon} "), Style::default().fg(color)),
                Span::styled(format!("{} ", c.name), t.bold()),
                Span::styled(
                    truncate(&call_arg(&c.name, &c.args).replace('\n', " "), room),
                    t.muted(),
                ),
            ];
            spans.extend(tail);
            out.push((Line::from(spans), Meta::gutter(6)));
            if expanded {
                let bar = if k + 1 == n { "      " } else { "    │ " };
                let bar_span = Span::styled(bar, Style::default().fg(t.rule));
                let bg = std::slice::from_ref(&bar_span);
                for (summary, why) in inner_notes.iter().filter(|(_, w)| !w.is_empty()) {
                    out.extend(wrap_rows(
                        plain(
                            vec![Line::from(vec![
                                Span::styled(
                                    format!("  {summary} — judge: "),
                                    Style::default().fg(t.link),
                                ),
                                Span::styled(why.clone(), Style::default().fg(t.fog)),
                            ])],
                            0,
                        ),
                        width,
                        bg,
                        bg,
                    ));
                }
            }
            // A failed host call says why on the next row.
            if c.is_error
                && let Some(why) = c
                    .output
                    .as_deref()
                    .map(|o| o.strip_prefix("Error: ").unwrap_or(o))
                && let Some(first) = why.lines().find(|l| !l.trim().is_empty())
            {
                let bar = if k + 1 == n { "      " } else { "    │ " };
                let room = width.saturating_sub(bar.width() + 2);
                out.push((
                    Line::from(vec![
                        Span::styled(bar, Style::default().fg(t.rule)),
                        Span::styled(
                            format!("  {}", truncate(first.trim(), room)),
                            Style::default().fg(t.red),
                        ),
                    ]),
                    Meta::gutter(8),
                ));
            }
        }
    }
    if let Some(d) = diff {
        let total = d.lines.len();
        let limit = if expanded { total } else { COLLAPSED_DIFF_ROWS };
        let hang = [gutter.clone(), Span::raw(" ".repeat(d.indent))];
        out.extend(wrap_rows(
            plain(d.lines.into_iter().take(limit).collect(), d.indent),
            width,
            g,
            &hang,
        ));
        if total > limit {
            out.push(more_row(format!(
                "… {} more rows (click to expand)",
                total - limit
            )));
        }
    }
    let mut boxinfo = None;
    if tool.output.is_some() {
        let shell = match tool.name.as_str() {
            "shell" => shell_display(body),
            "script" => script_display(body),
            _ => None,
        };
        let output = shell.as_deref().unwrap_or(body);
        // The ✗ and the red already say it failed.
        let output = if tool.is_error {
            output.strip_prefix("Error: ").unwrap_or(output)
        } else {
            output
        };
        let show_output = expanded || tool.is_error;
        if show_output {
            let style = if tool.is_error {
                Style::default().fg(t.red)
            } else {
                Style::default().fg(t.fog)
            };
            let all: Vec<&str> = output.lines().collect();
            let limit = if expanded { MAX_OUTPUT_LINES } else { 3 };
            let lines = all
                .iter()
                .take(limit)
                .map(|l| Line::from(Span::styled(l.replace('\t', "    "), style)))
                .collect();
            let body_w = if expanded {
                width.saturating_sub(1)
            } else {
                width
            };
            let body = wrap_rows(plain(lines, 0), body_w, g, g);
            if expanded {
                boxinfo = boxed(&mut out, body, RESULT_VISIBLE, box_scroll, false, &gutter);
            } else {
                out.extend(body);
            }
            if all.len() > limit {
                out.push(more_row(format!("… {} more lines", all.len() - limit)));
            }
            if all.is_empty() && expanded && !rendered_harness_input {
                out.push(more_row("(no output)".into()));
            }
        }
    }
    (out, boxinfo)
}

pub(super) fn render_pending(
    p: &Pending,
    scroll: Option<usize>,
    width: usize,
    tick: usize,
) -> (Vec<Row>, Option<BoxInfo>) {
    let t = theme();
    let name = if p.name.is_empty() { "tool" } else { &p.name };
    if p.abandoned.is_some() {
        let text = format!("  · {name} {} (abandoned)", p.key);
        return (
            vec![(
                Line::from(Span::styled(
                    truncate(&text, width),
                    Style::default()
                        .fg(t.dim)
                        .add_modifier(Modifier::CROSSED_OUT),
                )),
                Meta::gutter(4),
            )],
            None,
        );
    }
    let head = format!("  {} ", SPINNER[tick % SPINNER.len()]);
    let label = format!("writing {name}");
    let size = format!("  {}", fmt_chars(p.args.chars().count()));
    let room = width.saturating_sub(head.width() + label.width() + size.width() + 4);
    let key = if p.key.is_empty() {
        String::new()
    } else {
        format!(" · {}", truncate(&p.key, room))
    };
    let mut out = vec![(
        Line::from(vec![
            Span::styled(head, Style::default().fg(t.yellow)),
            Span::styled(
                label,
                Style::default().fg(t.fog).add_modifier(Modifier::BOLD),
            ),
            Span::styled(key, t.muted()),
            Span::styled(size, t.faint()),
        ]),
        Meta::gutter(4),
    )];
    let mut boxinfo = None;
    if let Some(preview) = p.preview.as_deref().filter(|s| !s.is_empty()) {
        let gutter = Span::styled("    ┊ ", Style::default().fg(t.rule));
        let lines = preview
            .lines()
            .map(|l| Line::from(Span::styled(l.replace('\t', "    "), t.faint())))
            .collect();
        let body = wrap_rows(
            plain(lines, 0),
            width.saturating_sub(1),
            std::slice::from_ref(&gutter),
            std::slice::from_ref(&gutter),
        );
        boxinfo = boxed(&mut out, body, PREVIEW_VISIBLE, scroll, true, &gutter);
    }
    (out, boxinfo)
}

/// The key field of a call being written, parsed tolerantly from partial JSON.
pub(super) fn pending_key(name: &str, args: &str) -> String {
    let keys: &[&str] = match name {
        "read" | "write" | "edit" => &["path", "file_path"],
        "shell" => &["command"],
        "grep" | "glob" => &["pattern"],
        "task" => &["prompt", "continue"],
        "question" => &["text"],
        _ => &[
            "path",
            "file_path",
            "command",
            "pattern",
            "query",
            "url",
            "prompt",
        ],
    };
    let v = partial_field(args, keys).unwrap_or_default();
    rel(v.lines().next().unwrap_or_default())
}

/// The string value of the first of `keys` in a (possibly unterminated)
/// JSON object text, decoded as far as it goes.
pub(super) fn partial_field(json: &str, keys: &[&str]) -> Option<String> {
    for key in keys {
        let pat = format!("\"{key}\"");
        let mut from = 0;
        while let Some(at) = json[from..].find(&pat) {
            let after = from + at + pat.len();
            let rest = json[after..].trim_start();
            if let Some(rest) = rest.strip_prefix(':') {
                let rest = rest.trim_start();
                if let Some(body) = rest.strip_prefix('"') {
                    return Some(decode_partial(body));
                }
                if rest.is_empty() {
                    return Some(String::new());
                }
            } else if rest.is_empty() {
                return Some(String::new());
            }
            from = after;
        }
    }
    None
}

fn decode_partial(body: &str) -> String {
    let mut out = String::new();
    let mut chars = body.chars();
    while let Some(c) = chars.next() {
        match c {
            '"' => break,
            '\\' => match chars.next() {
                Some('n') => out.push('\n'),
                Some('t') => out.push('\t'),
                Some('r') => {}
                Some('b') | Some('f') => {}
                Some('u') => {
                    let hex: String = chars.by_ref().take(4).collect();
                    if let Some(ch) = u32::from_str_radix(&hex, 16).ok().and_then(char::from_u32) {
                        out.push(ch);
                    }
                }
                Some(other) => out.push(other),
                None => break,
            },
            c => out.push(c),
        }
    }
    out
}

/// `full output (N bytes, M lines): <path> — use read/grep on it`
/// in a tool result: (bytes, lines, path).
pub(super) fn full_output(output: &str) -> Option<(u64, u64, std::path::PathBuf)> {
    let at = output.find("full output (")?;
    let rest = &output[at + "full output (".len()..];
    let (bytes, rest) = rest.split_once(" bytes, ")?;
    let (lines, rest) = rest.split_once(" line")?;
    let (_, rest) = rest.split_once("): ")?;
    let path = rest
        .split(" — ")
        .next()?
        .lines()
        .next()?
        .trim()
        .trim_matches('`');
    if path.is_empty() {
        return None;
    }
    Some((
        bytes.trim().parse().ok()?,
        lines.trim().parse().ok()?,
        std::path::PathBuf::from(path),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transcript::Transcript;

    #[test]
    fn a_review_shows_its_queue_wait_latency_and_timeout() {
        let shown = |waiting, result: Option<(bool, &str, &str)>, secs: Option<f64>| {
            let mut tr = Transcript::default();
            let args = serde_json::json!({"command": "make"});
            tr.tool_start("call".into(), "shell".into(), args);
            let result = result.map(|(safe, v, r)| (safe, v.to_string(), r.to_string()));
            let elapsed = secs.map(Duration::from_secs_f64);
            assert!(tr.review("call", "m".into(), waiting, result, elapsed));
            let last = tr.len() - 1;
            let rows = tr[last].render(120, 0);
            rows.lines.iter().map(|l| l.to_string()).collect::<String>()
        };
        let finding = shown(Some(ReviewWait::Discovery), None, None);
        assert!(finding.contains("Discovering safety model… (m)"));
        assert!(shown(Some(ReviewWait::Slot), None, None).contains("review queued for m…"));
        assert!(shown(None, None, None).contains("reviewing with m…"));
        let safe = shown(None, Some((true, "safe", "fine")), Some(4.2));
        assert!(safe.contains("✓ safe · reviewed in 4.2s"), "{safe}");
        let unsafe_ = shown(None, Some((false, "unsafe", "no")), Some(0.3));
        assert!(
            unsafe_.contains("unsafe: no · reviewed in 300ms"),
            "{unsafe_}"
        );
        let late = shown(None, Some((false, "timeout", "x")), Some(60.0));
        assert!(late.contains("✗ review timed out"), "{late}");
        assert!(!late.contains("reviewing"), "{late}");
    }

    #[test]
    fn shell_calls_are_distinct_from_local_commands() {
        let args = || serde_json::json!({"command": "make", "shell": "zsh", "background": true});
        let rows = |name: &str, live: bool| {
            let mut tr = Transcript::default();
            if live {
                tr.tool_start("call".into(), name.into(), args());
            } else {
                tr.replayed_tool("call".into(), name.into(), args());
            }
            tr.tool_end(
                "call",
                "exit: 0\nstdout:\nbuilt\nstderr:\n".into(),
                false,
                Default::default(),
            );
            let rows = tr[0].render(120, 0);
            rows.lines.iter().map(|l| l.to_string()).collect::<Vec<_>>()
        };
        for live in [true, false] {
            let shell = rows("shell", live);
            assert!(shell[0].contains("make  (zsh)  (background)"), "{shell:?}");
            assert!(!shell[0].contains("local"), "{shell:?}");
        }
        let mut tr = Transcript::default();
        tr.local_command("local".into(), "make");
        let row = tr[0].render(120, 0).lines[0].to_string();
        assert!(
            row.contains("! make") && row.contains("not sent to the model"),
            "{row}"
        );
    }

    #[test]
    fn criteria_ids_render_on_character_boundaries() {
        for id in ["界界界", "界界界界界界界界界", "123456789"] {
            let args = serde_json::json!({"action": "done", "id": id});
            let expected = format!("done {}", id.chars().take(8).collect::<String>());
            assert_eq!(call_arg("criteria", &args), expected);
            let mut tr = Transcript::default();
            tr.tool_start("call".into(), "criteria".into(), args);
            let last = tr.len() - 1;
            let rendered = tr[last].render(80, 0);
            assert!(!rendered.lines.is_empty());
        }
    }

    #[test]
    fn harness_tool_rows_show_real_collapsed_headers_and_expanded_inputs_and_outputs() {
        let cases = [
            (
                "harness.execute",
                serde_json::json!({
                    "title": "Run command",
                    "kind": "execute",
                    "rawInput": { "command": "cargo test -p code-tui" }
                }),
                "cargo test -p code-tui",
            ),
            (
                "harness.read",
                serde_json::json!({
                    "title": "View file",
                    "kind": "read",
                    "rawInput": { "path": "Cargo.toml", "offset": 12 }
                }),
                "Cargo.toml:12",
            ),
            (
                "harness.edit",
                serde_json::json!({
                    "title": "File change",
                    "kind": "edit",
                    "locations": ["src/lib.rs", "src/main.rs"]
                }),
                "src/lib.rs (+1 more)",
            ),
            (
                "harness.search",
                serde_json::json!({
                    "title": "Grep",
                    "kind": "search",
                    "rawInput": { "pattern": "HarnessToolCall", "path": "crates/code-harness" }
                }),
                "HarnessToolCall  in crates/code-harness",
            ),
            (
                "harness.fetch",
                serde_json::json!({
                    "title": "Web search",
                    "kind": "fetch",
                    "rawInput": { "query": "acp tool_call_update schema" }
                }),
                "acp tool_call_update schema",
            ),
            (
                "harness.mcp",
                serde_json::json!({
                    "title": "MCP docs.lookup",
                    "kind": "mcp",
                    "rawInput": {
                        "server": "docs",
                        "tool": "lookup",
                        "arguments": { "query": "ratatui" }
                    }
                }),
                "docs.lookup  ratatui",
            ),
            (
                "harness.mcp",
                serde_json::json!({
                    "title": "MCP cockpit-code-mcp.agents",
                    "kind": "mcp",
                    "rawInput": {
                        "server": "cockpit-code-mcp",
                        "tool": "agents",
                        "arguments": { "action": "show", "id": "build#1" }
                    }
                }),
                "agents show build#1",
            ),
            (
                "harness.mcp",
                serde_json::json!({
                    "title": "cockpit-code-mcp/agents",
                    "kind": "mcp",
                    "metaToolName": "mcp__cockpit-code-mcp__agents",
                    "rawInput": { "action": "list", "state": "active" }
                }),
                "agents list state=active",
            ),
            (
                "harness.other",
                serde_json::json!({
                    "title": "Inspect workspace metadata",
                    "kind": "other"
                }),
                "Inspect workspace metadata",
            ),
            (
                "harness.execute",
                serde_json::json!({
                    "title": "Run python",
                    "kind": "execute",
                    "rawInput": { "command": "python", "args": ["-c", "print(1)"] }
                }),
                "python -c 'print(1)'",
            ),
            (
                "harness.execute",
                serde_json::json!({
                    "title": "Run argv",
                    "kind": "execute",
                    "rawInput": { "argv": ["python", "-c", "", "sentinel"] }
                }),
                "python -c '' sentinel",
            ),
        ];
        for (name, args, expected) in cases {
            assert_eq!(call_arg(name, &args), expected, "call_arg for {name}");
        }

        // Expanded non-execute harness row renders redacted rawInput above output.
        let mut tr = Transcript::default();
        tr.tool_start(
            "tc-read".into(),
            "harness.read".into(),
            serde_json::json!({
                "title": "View Cargo.toml",
                "kind": "read",
                "rawInput": { "path": "Cargo.toml" }
            }),
        );
        tr.tool_end(
            "tc-read",
            "[workspace]\nmembers = []".into(),
            false,
            Default::default(),
        );
        let collapsed = tr[0].render(100, 0).lines[0].to_string();
        assert!(
            collapsed.contains("harness.read") && collapsed.contains("Cargo.toml"),
            "collapsed header missing key arg: {collapsed}"
        );
        tr.open_tool("tc-read");
        let expanded: Vec<String> = tr[0]
            .render(100, 0)
            .lines
            .iter()
            .map(ToString::to_string)
            .collect();
        let joined = expanded.join("\n");
        assert!(
            joined.contains("input")
                && joined.contains("\"path\": \"Cargo.toml\"")
                && joined.contains("[workspace]"),
            "expanded harness.read missing input/output:\n{joined}"
        );

        // Expanded multiline harness.execute with extra fields (e.g. cwd) shows
        // BOTH the highlighted command and the uncovered rawInput block.
        let mut tr2 = Transcript::default();
        tr2.tool_start(
            "tc-exec-extra".into(),
            "harness.execute".into(),
            serde_json::json!({
                "title": "Run script",
                "kind": "execute",
                "rawInput": { "command": "echo first\necho second", "cwd": "/work/sub" }
            }),
        );
        tr2.tool_end(
            "tc-exec-extra",
            "first\nsecond".into(),
            false,
            Default::default(),
        );
        tr2.open_tool("tc-exec-extra");
        let exec_joined = tr2[0]
            .render(100, 0)
            .lines
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            exec_joined.contains("echo second")
                && exec_joined.contains("input")
                && exec_joined.contains("/work/sub"),
            "expanded multiline harness.execute with cwd must show both command and input:\n{exec_joined}"
        );

        // Simultaneous `args` and `arguments` aliases must not suppress the
        // expanded `input` block, so `arguments` remains inspectable.
        let mut tr3 = Transcript::default();
        tr3.tool_start(
            "tc-exec-alias".into(),
            "harness.execute".into(),
            serde_json::json!({
                "title": "Run python",
                "kind": "execute",
                "rawInput": {
                    "command": "python",
                    "args": ["safe"],
                    "arguments": ["sentinel"]
                }
            }),
        );
        tr3.tool_end("tc-exec-alias", "ok".into(), false, Default::default());
        tr3.open_tool("tc-exec-alias");
        let alias_joined = tr3[0]
            .render(100, 0)
            .lines
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            alias_joined.contains("input") && alias_joined.contains("sentinel"),
            "expanded harness.execute with both args and arguments must show input block:\n{alias_joined}"
        );
    }

    #[test]
    fn variation_notes_render_from_details_without_mutating_tool_output() {
        let mut tr = Transcript::default();
        tr.tool_start(
            "tc-var".into(),
            "shell".into(),
            serde_json::json!({"command": "echo hi"}),
        );
        tr.tool_end(
            "tc-var",
            "improved 3 candidates; applied variation 1: literal stdout line\nactual output".into(),
            false,
            crate::engine::ToolResultDetails {
                variation_notes: vec![
                    "improved 3 candidates; applied variation 2: safer quoting".into(),
                ],
                ..Default::default()
            },
        );
        tr.open_tool("tc-var");
        let rendered = tr[0]
            .render(120, 0)
            .lines
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(rendered.contains("improved 3 · applied #2"), "{rendered}");
        assert!(rendered.contains("safer quoting"), "{rendered}");
        // Raw stdout lines that happen to look like variation notes are kept untouched.
        assert!(
            rendered.contains("literal stdout line") && rendered.contains("actual output"),
            "{rendered}"
        );

        // Nested script host calls preserve and render variation notes too.
        let mut tr2 = Transcript::default();
        tr2.replayed_tool(
            "sc-1".into(),
            "script".into(),
            serde_json::json!({"code": "edit(path='a.txt', old_string='a', new_string='b')"}),
        );
        tr2.script_call(
            Some("sc-1"),
            None,
            crate::engine::ToolCall {
                id: "inner-1".into(),
                name: "edit".into(),
                arguments: serde_json::json!({"path": "a.txt"}),
                complete: true,
            },
            Some(crate::engine::ToolResultData {
                output: "edited a.txt".into(),
                is_error: false,
                details: crate::engine::ToolResultDetails {
                    variation_notes: vec![
                        "self-evaluated 3 candidates; applied variation 1: cleaner diff".into(),
                    ],
                    ..Default::default()
                },
            }),
            "completed",
        );
        tr2.tool_end("sc-1", "done".into(), false, Default::default());
        tr2.open_tool("sc-1");
        let nested = tr2[0]
            .render(120, 0)
            .lines
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(nested.contains("self-evaluated 3 · applied #1"), "{nested}");
        assert!(nested.contains("cleaner diff"), "{nested}");
    }
}
