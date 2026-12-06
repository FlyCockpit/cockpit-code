//! Permissive ACP v1 JSON-RPC frame parsers for external harnesses.
//!
//! Real harnesses emit vendor extensions (`_x.ai/*`, `_claude/*`, `_meta.*`,
//! duplicate snake_case capability fields, and custom `sessionUpdate` types).
//! Everything here decodes permissively and caps untrusted strings.

use crate::{
    permission::{AcpPermissionOption, HarnessActionKind, HarnessActionRequest},
    spec::{LaunchPlan, send_http_mcp_without_capability},
    types::{
        HarnessCapabilities, HarnessToolCall, HarnessUsage, MAX_UNTRUSTED_TEXT_BYTES, SteerMode,
        clip_untrusted_text,
    },
};
use code_config::HarnessKind;
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Parsed result of an ACP `initialize` response.
#[derive(Clone, Debug)]
pub struct InitInfo {
    capabilities: HarnessCapabilities,
    raw_http_mcp: bool,
}

impl InitInfo {
    pub fn capabilities(&self) -> &HarnessCapabilities {
        &self.capabilities
    }

    pub fn should_send_http_mcp(&self, kind: Option<HarnessKind>) -> bool {
        self.raw_http_mcp || send_http_mcp_without_capability(kind)
    }
}

/// Decode `initialize` response result permissively for a built-in or custom ACP harness.
pub fn parse_initialize_result(
    harness_name: &str,
    kind: Option<HarnessKind>,
    read_text_file: bool,
    write_text_file: bool,
    mid_turn_steer_override: Option<bool>,
    result: &Value,
) -> InitInfo {
    let agent_info = result.get("agentInfo").or_else(|| result.get("agent_info"));
    let agent_name = agent_info
        .and_then(|v| v.get("name"))
        .and_then(Value::as_str)
        .unwrap_or(harness_name)
        .to_owned();
    let agent_version = agent_info
        .and_then(|v| v.get("version"))
        .and_then(Value::as_str)
        .map(ToOwned::to_owned);

    let caps = result
        .get("agentCapabilities")
        .or_else(|| result.get("agent_capabilities"));
    let raw_http_mcp = caps
        .and_then(|c| {
            c.get("mcpCapabilities")
                .or_else(|| c.get("mcp_capabilities"))
        })
        .and_then(|m| m.get("http"))
        .and_then(Value::as_bool)
        .unwrap_or(false);

    let supports_acp_steering = result
        .get("_meta")
        .and_then(|m| m.get("steering"))
        .and_then(|s| s.get("supported"))
        .and_then(Value::as_bool)
        .or_else(|| {
            caps.and_then(|c| c.get("_meta"))
                .and_then(|m| m.get("steering"))
                .and_then(|s| s.get("supported"))
                .and_then(Value::as_bool)
        })
        .unwrap_or(false);

    let steer_mode = match mid_turn_steer_override {
        Some(false) => SteerMode::EndOfTurnQueue,
        Some(true) => {
            if supports_acp_steering || matches!(kind, None | Some(HarnessKind::Claude)) {
                SteerMode::AcpSteering
            } else if matches!(kind, Some(HarnessKind::Agy)) {
                SteerMode::AcpConcurrentPrompt
            } else {
                SteerMode::EndOfTurnQueue
            }
        }
        None => {
            if supports_acp_steering {
                SteerMode::AcpSteering
            } else if matches!(kind, Some(HarnessKind::Agy)) {
                SteerMode::AcpConcurrentPrompt
            } else {
                SteerMode::EndOfTurnQueue
            }
        }
    };

    let capabilities = HarnessCapabilities::new(
        harness_name,
        agent_name,
        agent_version,
        steer_mode,
        raw_http_mcp || send_http_mcp_without_capability(kind),
        read_text_file,
        write_text_file,
    );
    InitInfo {
        capabilities,
        raw_http_mcp,
    }
}

/// Convenience wrapper decoding `initialize` for a [`LaunchPlan`].
pub fn parse_initialize_result_for_plan(plan: &LaunchPlan, result: &Value) -> InitInfo {
    parse_initialize_result(
        plan.name(),
        plan.kind(),
        plan.read_text_file(),
        plan.write_text_file(),
        plan.mid_turn_steer_override(),
        result,
    )
}

/// One model advertised in ACP `session/new` (`models` or `configOptions`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DiscoveredAcpModel {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub is_default: bool,
}

/// Parsed fields from ACP `session/new` response.
#[derive(Clone, Debug)]
pub struct NewSessionInfo {
    session_id: String,
    current_mode: Option<String>,
    available_modes: Vec<String>,
    current_model: Option<String>,
    available_models: Vec<DiscoveredAcpModel>,
    model_config_option_id: Option<String>,
    effort_config_option_id: Option<String>,
    available_efforts: Vec<String>,
    default_effort: Option<String>,
}

impl NewSessionInfo {
    pub fn session_id(&self) -> &str {
        &self.session_id
    }

    pub fn current_mode(&self) -> Option<&str> {
        self.current_mode.as_deref()
    }

    pub fn has_mode(&self, mode: &str) -> bool {
        self.available_modes.iter().any(|m| m == mode)
    }

    pub fn current_model(&self) -> Option<&str> {
        self.current_model.as_deref()
    }

    pub fn available_models(&self) -> &[DiscoveredAcpModel] {
        &self.available_models
    }

    pub fn model_config_option_id(&self) -> Option<&str> {
        self.model_config_option_id.as_deref()
    }

    pub fn effort_config_option_id(&self) -> Option<&str> {
        self.effort_config_option_id.as_deref()
    }

    pub fn available_efforts(&self) -> &[String] {
        &self.available_efforts
    }

    pub fn default_effort(&self) -> Option<&str> {
        self.default_effort.as_deref()
    }
}

pub fn parse_new_session_result(result: &Value) -> Option<NewSessionInfo> {
    let session_id = result
        .get("sessionId")
        .or_else(|| result.get("session_id"))
        .and_then(Value::as_str)?
        .to_owned();
    let modes = result.get("modes");
    let mut current_mode = modes
        .and_then(|m| m.get("currentModeId").or_else(|| m.get("current_mode_id")))
        .and_then(Value::as_str)
        .map(ToOwned::to_owned);
    const MAX_PARSED_MODES: usize = 64;
    const MAX_PARSED_EFFORTS: usize = 32;
    const MAX_SHORT_OPTION_BYTES: usize = 128;

    let mut available_modes: Vec<String> = Vec::new();
    let mut seen_modes: std::collections::HashSet<String> = std::collections::HashSet::new();
    if let Some(arr) = modes
        .and_then(|m| m.get("availableModes").or_else(|| m.get("available_modes")))
        .and_then(Value::as_array)
    {
        for m in arr {
            if available_modes.len() >= MAX_PARSED_MODES {
                break;
            }
            if let Some(raw) = m.get("id").and_then(Value::as_str)
                && !raw.is_empty()
            {
                let clipped = crate::types::clip_untrusted_text(raw, MAX_SHORT_OPTION_BYTES);
                if seen_modes.insert(clipped.clone()) {
                    available_modes.push(clipped);
                }
            }
        }
    }

    let models_obj = result.get("models");
    let mut current_model = models_obj
        .and_then(|m| {
            m.get("currentModelId")
                .or_else(|| m.get("current_model_id"))
        })
        .and_then(Value::as_str)
        .map(ToOwned::to_owned)
        .or_else(|| {
            result
                .pointer("/_meta/x.ai~1sessionDetail/currentModelId")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned)
        });
    let mut available_models: Vec<DiscoveredAcpModel> = Vec::new();
    let mut model_index: std::collections::HashMap<String, usize> =
        std::collections::HashMap::new();
    const MAX_PARSED_MODELS: usize = 256;
    const MAX_MODEL_FIELD_BYTES: usize = 256;
    let mut push_model = |id: String, name: String, description: String, current: Option<&str>| {
        let trimmed = id.trim();
        if trimmed.is_empty() || trimmed.contains('/') || trimmed.contains('\0') {
            return;
        }
        let clipped_id = crate::types::clip_untrusted_text(trimmed, MAX_MODEL_FIELD_BYTES);
        let clipped_desc = crate::types::clip_untrusted_text(&description, 1024);
        if let Some(&idx) = model_index.get(&clipped_id) {
            let existing = &mut available_models[idx];
            if existing.description.is_empty() && !clipped_desc.is_empty() {
                existing.description = clipped_desc;
            }
            if current == Some(trimmed) {
                existing.is_default = true;
            }
            return;
        }
        if available_models.len() >= MAX_PARSED_MODELS {
            return;
        }
        let clipped_name = if name.trim().is_empty() {
            clipped_id.clone()
        } else {
            crate::types::clip_untrusted_text(name.trim(), MAX_MODEL_FIELD_BYTES)
        };
        let idx = available_models.len();
        model_index.insert(clipped_id.clone(), idx);
        available_models.push(DiscoveredAcpModel {
            id: clipped_id,
            name: clipped_name,
            description: clipped_desc,
            is_default: current == Some(trimmed),
        });
    };

    if let Some(arr) = models_obj
        .and_then(|m| {
            m.get("availableModels")
                .or_else(|| m.get("available_models"))
        })
        .and_then(Value::as_array)
    {
        for entry in arr {
            let Some(id) = entry
                .get("modelId")
                .or_else(|| entry.get("model_id"))
                .or_else(|| entry.get("id"))
                .and_then(Value::as_str)
            else {
                continue;
            };
            let name = entry
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or(id)
                .to_owned();
            let desc = entry
                .get("description")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            push_model(id.to_owned(), name, desc, current_model.as_deref());
        }
    }

    let mut model_config_option_id = None;
    let mut effort_config_option_id = None;
    let mut available_efforts = Vec::new();
    let mut default_effort = None;

    if let Some(config_opts) = result
        .get("configOptions")
        .or_else(|| result.get("config_options"))
        .and_then(Value::as_array)
    {
        for opt in config_opts {
            let opt_id = opt.get("id").and_then(Value::as_str).unwrap_or("");
            let category = opt
                .get("category")
                .and_then(Value::as_str)
                .unwrap_or(opt_id);
            let cur_val = opt
                .get("currentValue")
                .or_else(|| opt.get("current_value"))
                .and_then(Value::as_str);

            if category.eq_ignore_ascii_case("model") || opt_id.eq_ignore_ascii_case("model") {
                if !opt_id.is_empty() {
                    model_config_option_id = Some(opt_id.to_owned());
                }
                if current_model.is_none()
                    && let Some(cv) = cur_val
                {
                    current_model = Some(cv.to_owned());
                }
                if let Some(options) = opt.get("options").and_then(Value::as_array) {
                    for item in options {
                        extract_select_options(item, &mut |val, name, desc| {
                            push_model(val, name, desc, current_model.as_deref());
                        });
                    }
                }
            } else if matches!(
                category.to_ascii_lowercase().as_str(),
                "thought_level" | "reasoning_effort" | "effort"
            ) || matches!(
                opt_id.to_ascii_lowercase().as_str(),
                "thought_level" | "reasoning_effort" | "effort"
            ) {
                if !opt_id.is_empty() && effort_config_option_id.is_none() {
                    effort_config_option_id = Some(opt_id.to_owned());
                }
                if default_effort.is_none()
                    && let Some(cv) = cur_val
                {
                    default_effort = Some(cv.to_owned());
                }
                if let Some(options) = opt.get("options").and_then(Value::as_array) {
                    let mut seen_efforts: std::collections::HashSet<String> =
                        available_efforts.iter().cloned().collect();
                    for item in options {
                        if available_efforts.len() >= MAX_PARSED_EFFORTS {
                            break;
                        }
                        extract_select_options(item, &mut |val, _, _| {
                            if !val.is_empty() && available_efforts.len() < MAX_PARSED_EFFORTS {
                                let clipped =
                                    crate::types::clip_untrusted_text(&val, MAX_SHORT_OPTION_BYTES);
                                if seen_efforts.insert(clipped.clone()) {
                                    available_efforts.push(clipped);
                                }
                            }
                        });
                    }
                }
            } else if category.eq_ignore_ascii_case("mode") || opt_id.eq_ignore_ascii_case("mode") {
                if current_mode.is_none()
                    && let Some(cv) = cur_val
                {
                    current_mode = Some(crate::types::clip_untrusted_text(
                        cv,
                        MAX_SHORT_OPTION_BYTES,
                    ));
                }
                if let Some(options) = opt.get("options").and_then(Value::as_array) {
                    for item in options {
                        if available_modes.len() >= MAX_PARSED_MODES {
                            break;
                        }
                        extract_select_options(item, &mut |val, _, _| {
                            if !val.is_empty() && available_modes.len() < MAX_PARSED_MODES {
                                let clipped =
                                    crate::types::clip_untrusted_text(&val, MAX_SHORT_OPTION_BYTES);
                                if seen_modes.insert(clipped.clone()) {
                                    available_modes.push(clipped);
                                }
                            }
                        });
                    }
                }
            }
        }
    }

    if let Some(cur) = current_model.as_deref()
        && !cur.is_empty()
    {
        push_model(cur.to_owned(), cur.to_owned(), String::new(), Some(cur));
    }

    Some(NewSessionInfo {
        session_id,
        current_mode,
        available_modes,
        current_model,
        available_models,
        model_config_option_id,
        effort_config_option_id,
        available_efforts,
        default_effort,
    })
}

fn extract_select_options(item: &Value, emit: &mut impl FnMut(String, String, String)) {
    if let Some(group) = item.get("options").and_then(Value::as_array) {
        for sub in group {
            extract_select_options(sub, emit);
        }
        return;
    }
    if let Some(val) = item
        .get("value")
        .or_else(|| item.get("id"))
        .and_then(Value::as_str)
    {
        let name = item
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or(val)
            .to_owned();
        let desc = item
            .get("description")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        emit(val.to_owned(), name, desc);
    }
}

/// Decoded ACP `session/request_permission` payload.
#[derive(Clone, Debug)]
pub struct ParsedPermissionRequest {
    request: HarnessActionRequest,
    options: Vec<AcpPermissionOption>,
}

impl ParsedPermissionRequest {
    pub fn request(&self) -> &HarnessActionRequest {
        &self.request
    }

    pub fn options(&self) -> &[AcpPermissionOption] {
        &self.options
    }
}

pub fn parse_permission_request(
    harness_name: &str,
    params: &Value,
) -> Option<ParsedPermissionRequest> {
    let tool_call = params.get("toolCall").or_else(|| params.get("tool_call"))?;
    let tool_call_id = tool_call
        .get("toolCallId")
        .or_else(|| tool_call.get("tool_call_id"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let title = tool_call
        .get("title")
        .and_then(Value::as_str)
        .unwrap_or("External harness tool call")
        .to_owned();
    let mut action_kind =
        HarnessActionKind::from_acp_kind(tool_call.get("kind").and_then(Value::as_str));
    let raw_input = tool_call
        .get("rawInput")
        .or_else(|| tool_call.get("raw_input"))
        .cloned();
    let command = raw_input.as_ref().and_then(extract_command_from_input);
    // GitHub Copilot CLI (and some generic ACP agents) report command/edit/MCP
    // requests under `kind: "read"`, `"search"`, or `"other"`; refine upward
    // conservatively so shell commands and file edits always hit the strict gate rules.
    if matches!(
        action_kind,
        HarnessActionKind::Read | HarnessActionKind::Search | HarnessActionKind::Other
    ) {
        if command.is_some() || raw_input.as_ref().is_some_and(input_looks_like_execution) {
            action_kind = HarnessActionKind::Execute;
        } else if raw_input.as_ref().is_some_and(input_looks_like_edit) {
            action_kind = HarnessActionKind::Edit;
        }
    }
    let mut paths: Vec<String> = tool_call
        .get("locations")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|loc| {
                    loc.get("path")
                        .and_then(Value::as_str)
                        .map(ToOwned::to_owned)
                })
                .collect()
        })
        .unwrap_or_default();
    if let Some(input) = raw_input.as_ref() {
        for key in [
            "path",
            "file_path",
            "filePath",
            "new_path",
            "newPath",
            "old_path",
            "oldPath",
            "source",
            "destination",
            "target_path",
            "targetPath",
        ] {
            if let Some(p) = input.get(key).and_then(Value::as_str)
                && !p.is_empty()
                && !paths.iter().any(|existing| existing == p)
            {
                paths.push(p.to_owned());
            }
        }
        if let Some(arr) = input.get("paths").and_then(Value::as_array) {
            for item in arr {
                if let Some(p) = item.as_str()
                    && !p.is_empty()
                    && !paths.iter().any(|existing| existing == p)
                {
                    paths.push(p.to_owned());
                }
            }
        }
    }

    let options = params
        .get("options")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|opt| {
                    let option_id = opt
                        .get("optionId")
                        .or_else(|| opt.get("option_id"))
                        .and_then(Value::as_str)?
                        .to_owned();
                    let opt_kind = opt
                        .get("kind")
                        .and_then(Value::as_str)
                        .unwrap_or("allow_once")
                        .to_owned();
                    let name = opt
                        .get("name")
                        .and_then(Value::as_str)
                        .unwrap_or(&option_id)
                        .to_owned();
                    Some(AcpPermissionOption::new(option_id, opt_kind, name))
                })
                .collect()
        })
        .unwrap_or_default();

    let request = HarnessActionRequest::new(harness_name, tool_call_id, action_kind, title)
        .with_command(command)
        .with_paths(paths)
        .with_raw_input(raw_input);
    Some(ParsedPermissionRequest { request, options })
}

fn shell_quote_arg(arg: &str) -> String {
    let mut out = String::with_capacity(arg.len() + 2);
    out.push('\'');
    for ch in arg.chars() {
        if ch == '\'' {
            out.push_str("'\\''");
        } else {
            out.push(ch);
        }
    }
    out.push('\'');
    out
}

fn format_argv_array(arr: &[Value]) -> Option<String> {
    if arr.is_empty() {
        return None;
    }
    let mut parts = Vec::with_capacity(arr.len());
    for item in arr {
        let s = item.as_str()?;
        if s.contains('\0') {
            return None;
        }
        parts.push(shell_quote_arg(s));
    }
    Some(parts.join(" "))
}

fn extract_command_from_input(v: &Value) -> Option<String> {
    let args_val = v.get("args").filter(|val| !val.is_null());
    let arguments_val = v.get("arguments").filter(|val| !val.is_null());
    // Fail closed (None -> opaque "mcp") if both `args` and `arguments` are present.
    if args_val.is_some() && arguments_val.is_some() {
        return None;
    }
    let separate_args = args_val.or(arguments_val);

    // Fail closed if more than one execution key is non-null (ambiguous payload).
    // External ACP agents may use the JSON key "ba"+"sh" for shell input.
    let exec_keys = [
        "command",
        "cmd",
        "script",
        "shell",
        concat!("ba", "sh"),
        "argv",
        "code",
    ];
    let mut found: Option<(&str, &Value)> = None;
    for key in exec_keys {
        if let Some(val) = v.get(key).filter(|val| !val.is_null()) {
            if found.is_some() {
                return None;
            }
            found = Some((key, val));
        }
    }
    let (key, val) = found?;
    if key == "code" {
        return None;
    }
    if key == "argv" {
        if separate_args.is_some() {
            return None;
        }
        return val.as_array().and_then(|arr| format_argv_array(arr));
    }
    if let Some(s) = val.as_str() {
        if s.trim().is_empty() || s.contains('\0') {
            return None;
        }
        if let Some(args_v) = separate_args {
            let arr = args_v.as_array()?;
            let mut parts = Vec::with_capacity(1 + arr.len());
            parts.push(shell_quote_arg(s));
            for item in arr {
                let a = item.as_str()?;
                if a.contains('\0') {
                    return None;
                }
                parts.push(shell_quote_arg(a));
            }
            return Some(parts.join(" "));
        }
        return Some(s.to_owned());
    }
    if let Some(arr) = val.as_array() {
        if separate_args.is_some() {
            return None;
        }
        return format_argv_array(arr);
    }
    None
}

fn input_looks_like_execution(v: &Value) -> bool {
    [
        "command",
        "cmd",
        "script",
        "shell",
        concat!("ba", "sh"),
        "argv",
        "code",
    ]
    .iter()
    .any(|k| v.get(*k).is_some_and(|val| !val.is_null()))
}

fn input_looks_like_edit(v: &Value) -> bool {
    [
        "content",
        "file_content",
        "fileContent",
        "file_text",
        "fileText",
        "new_string",
        "newString",
        "old_string",
        "oldString",
        "new_str",
        "old_str",
        "newText",
        "oldText",
        "new_source",
        "replacement",
        "insert_text",
        "patch",
        "diff",
        "edits",
        "changes",
        "new_path",
        "newPath",
        "destination",
        "target_path",
        "targetPath",
    ]
    .iter()
    .any(|k| v.get(*k).is_some_and(|val| !val.is_null()))
}

/// Decoded variant of an ACP `session/update` notification.
#[derive(Clone, Debug)]
pub enum ParsedSessionUpdate {
    TextDelta(String),
    ThinkingDelta(String),
    ToolCall(HarnessToolCall),
    ModeChanged(String),
    Usage(HarnessUsage),
    Notice(String),
    Ignored,
}

pub fn parse_session_update(
    params: &Value,
    is_gated: impl Fn(&str) -> bool,
) -> ParsedSessionUpdate {
    let Some(update) = params.get("update") else {
        return ParsedSessionUpdate::Ignored;
    };
    let kind = update
        .get("sessionUpdate")
        .or_else(|| update.get("session_update"))
        .and_then(Value::as_str)
        .unwrap_or("");

    match kind {
        "agent_message_chunk" => extract_content_text(update)
            .map(|t| {
                ParsedSessionUpdate::TextDelta(clip_untrusted_text(&t, MAX_UNTRUSTED_TEXT_BYTES))
            })
            .unwrap_or(ParsedSessionUpdate::Ignored),
        "agent_thought_chunk" => extract_content_text(update)
            .map(|t| {
                ParsedSessionUpdate::ThinkingDelta(clip_untrusted_text(
                    &t,
                    MAX_UNTRUSTED_TEXT_BYTES,
                ))
            })
            .unwrap_or(ParsedSessionUpdate::Ignored),
        "tool_call" | "tool_call_update" => {
            let id = update
                .get("toolCallId")
                .or_else(|| update.get("tool_call_id"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            let title = update
                .get("title")
                .and_then(Value::as_str)
                .unwrap_or("tool call")
                .to_owned();
            let tool_kind = update
                .get("kind")
                .and_then(Value::as_str)
                .unwrap_or("other")
                .to_owned();
            let default_status = if kind == "tool_call" {
                "pending"
            } else {
                "in_progress"
            };
            let status = update
                .get("status")
                .and_then(Value::as_str)
                .unwrap_or(default_status)
                .to_owned();
            let raw_input = update
                .get("rawInput")
                .or_else(|| update.get("raw_input"))
                .cloned();
            let gated = is_gated(&id);
            ParsedSessionUpdate::ToolCall(HarnessToolCall::new(
                id,
                clip_untrusted_text(&title, MAX_UNTRUSTED_TEXT_BYTES),
                tool_kind,
                status,
                gated,
                raw_input,
            ))
        }
        "current_mode_update" => update
            .get("currentModeId")
            .or_else(|| update.get("current_mode_id"))
            .and_then(Value::as_str)
            .map(|m| ParsedSessionUpdate::ModeChanged(m.to_owned()))
            .unwrap_or(ParsedSessionUpdate::Ignored),
        "usage_update" => {
            let context_used = update.get("used").and_then(Value::as_u64);
            let context_window = update.get("size").and_then(Value::as_u64);
            let input_tokens = update
                .get("inputTokens")
                .or_else(|| update.get("input_tokens"))
                .and_then(Value::as_u64)
                .unwrap_or(0);
            let output_tokens = update
                .get("outputTokens")
                .or_else(|| update.get("output_tokens"))
                .and_then(Value::as_u64)
                .unwrap_or(0);
            let cost_usd = update.get("cost").and_then(|c| {
                c.get("amount")
                    .and_then(Value::as_f64)
                    .or_else(|| c.as_f64())
            });
            ParsedSessionUpdate::Usage(HarnessUsage {
                input_tokens,
                output_tokens,
                context_used,
                context_window,
                cost_usd,
            })
        }
        _ => {
            // Surface sideload / warning notices if present in `_meta.notice`.
            if let Some(msg) = update
                .get("_meta")
                .and_then(|m| m.get("notice"))
                .and_then(Value::as_str)
            {
                ParsedSessionUpdate::Notice(clip_untrusted_text(msg, MAX_UNTRUSTED_TEXT_BYTES))
            } else {
                ParsedSessionUpdate::Ignored
            }
        }
    }
}

fn extract_content_text(update: &Value) -> Option<String> {
    let content = update.get("content")?;
    if let Some(text) = content.get("text").and_then(Value::as_str) {
        return Some(text.to_owned());
    }
    if let Some(arr) = content.as_array() {
        let joined: String = arr
            .iter()
            .filter_map(|item| item.get("text").and_then(Value::as_str))
            .collect();
        if !joined.is_empty() {
            return Some(joined);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn parses_agy_and_claude_capabilities_permissively() {
        let agy_init = json!({
            "protocolVersion": 1,
            "agentInfo": { "name": "Antigravity ACP Server", "version": "1.5.25" },
            "agentCapabilities": { "loadSession": true, "load_session": true }
        });
        let info =
            parse_initialize_result("agy", Some(HarnessKind::Agy), true, false, None, &agy_init);
        assert!(info.should_send_http_mcp(Some(HarnessKind::Agy)));
        assert_eq!(
            info.capabilities().steer_mode(),
            SteerMode::AcpConcurrentPrompt
        );
        assert!(info.capabilities().supports_client_fs_read());
        assert!(!info.capabilities().supports_client_fs_write());

        let claude_init = json!({
            "protocolVersion": 1,
            "agentInfo": { "name": "@agentclientprotocol/claude-agent-acp", "version": "0.115.0" },
            "agentCapabilities": { "mcpCapabilities": { "http": true } },
            "_meta": { "steering": { "supported": true } }
        });
        let info = parse_initialize_result(
            "claude",
            Some(HarnessKind::Claude),
            false,
            true,
            None,
            &claude_init,
        );
        assert!(info.should_send_http_mcp(Some(HarnessKind::Claude)));
        assert_eq!(info.capabilities().steer_mode(), SteerMode::AcpSteering);
        assert!(!info.capabilities().supports_client_fs_read());
        assert!(info.capabilities().supports_client_fs_write());
    }

    #[test]
    fn parses_new_session_models_and_config_options() {
        let agy_new = json!({
            "sessionId": "s-1",
            "models": {
                "currentModelId": "gemini-4-neon-high",
                "availableModels": [
                    { "modelId": "gemini-4-neon-high", "name": "Gemini 4 Neon High" },
                    { "modelId": "gemini-4-flash", "name": "Gemini 4 Flash" }
                ]
            },
            "configOptions": [
                {
                    "id": "thought_level",
                    "category": "thought_level",
                    "currentValue": "high",
                    "options": [{ "value": "low", "name": "Low" }, { "value": "high", "name": "High" }]
                }
            ]
        });
        let info = parse_new_session_result(&agy_new).unwrap();
        assert_eq!(info.current_model(), Some("gemini-4-neon-high"));
        assert_eq!(info.available_models().len(), 2);
        assert_eq!(info.available_efforts(), &["low", "high"]);
        assert_eq!(info.default_effort(), Some("high"));

        let opencode_new = json!({
            "sessionId": "s-2",
            "configOptions": [
                {
                    "id": "model",
                    "category": "model",
                    "currentValue": "claude-sonnet",
                    "options": [
                        { "value": "claude-sonnet", "name": "Claude Sonnet" },
                        { "value": "gpt-6", "name": "GPT-6" }
                    ]
                }
            ]
        });
        let info2 = parse_new_session_result(&opencode_new).unwrap();
        assert_eq!(info2.current_model(), Some("claude-sonnet"));
        assert_eq!(info2.model_config_option_id(), Some("model"));
        assert_eq!(info2.available_models().len(), 2);
    }
}
