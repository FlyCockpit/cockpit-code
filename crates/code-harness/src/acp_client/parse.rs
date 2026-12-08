//! Permissive ACP v1 JSON-RPC frame parsers for external harnesses.
//!
//! Real harnesses emit vendor extensions (`_x.ai/*`, `_claude/*`, `_meta.*`,
//! duplicate snake_case capability fields, and custom `sessionUpdate` types).
//! Everything here decodes permissively and caps untrusted strings.

use crate::{
    permission::{AcpPermissionOption, HarnessActionKind, HarnessActionRequest},
    spec::{LaunchPlan, send_http_mcp_without_capability},
    types::{
        HarnessCapabilities, HarnessToolCall, HarnessUsage, MAX_UNTRUSTED_TEXT_BYTES, RelayToken,
        SteerMode, clip_redacted_text,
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
    let mut paths = extract_paths_from_tool_call(tool_call, raw_input.as_ref());
    // Refine action kind upward conservatively regardless of reported kind so
    // shell commands and file mutations tagged as `read`, `search`, `fetch`,
    // `edit`, or `other` always hit the strict gate rules.
    if command.is_some() || raw_input.as_ref().is_some_and(input_looks_like_execution) {
        action_kind = HarnessActionKind::Execute;
    } else if !matches!(
        action_kind,
        HarnessActionKind::Edit
            | HarnessActionKind::Execute
            | HarnessActionKind::Mcp
            | HarnessActionKind::Permissions
    ) && (raw_input.as_ref().is_some_and(input_looks_like_edit)
        || ((!paths.is_empty() || title_looks_like_patch(&title))
            && title_looks_like_mutation(&title)))
    {
        action_kind = HarnessActionKind::Edit;
    }
    paths.shrink_to_fit();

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
                    let name = opt
                        .get("name")
                        .and_then(Value::as_str)
                        .unwrap_or(&option_id)
                        .to_owned();
                    let opt_kind = opt
                        .get("kind")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(ToOwned::to_owned)
                        .unwrap_or_else(|| infer_permission_option_kind(&option_id, &name));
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

/// Infer an ACP permission option kind when the harness omits `options[].kind`.
///
/// Requires positive, unambiguous semantics and fails closed to `"unknown"` on
/// any ambiguous or unscoped approval label (for example `"Allow"`,
/// `"Allow for future requests"`, `"Allow this tool"`, `"Allow and do not ask again"`,
/// or `"Do not allow"`) so one-shot approval or rejection can never escalate to a
/// persistent grant. One-shot multi-word cues are matched strictly as adjacent
/// tokens within a single source (`option_id` or `name`), never across them.
pub(crate) fn infer_permission_option_kind(option_id: &str, name: &str) -> String {
    let tokenize = |src: &str| -> Vec<String> {
        let normalized = src.replace(['\'', '\u{2019}'], "");
        normalized
            .split(|c: char| !c.is_ascii_alphanumeric())
            .filter(|t| !t.is_empty())
            .map(str::to_ascii_lowercase)
            .collect()
    };
    let id_tokens = tokenize(option_id);
    let name_tokens = tokenize(name);
    let has_any = |needles: &[&str]| {
        id_tokens
            .iter()
            .chain(name_tokens.iter())
            .any(|t| needles.contains(&t.as_str()))
    };
    let has_one_shot_in = |toks: &[String]| {
        toks.iter().any(|t| t == "once")
            || toks.windows(2).any(|w| {
                matches!(
                    (w[0].as_str(), w[1].as_str()),
                    ("this", "time") | ("one", "time") | ("single", "time") | ("single", "use")
                )
            })
    };
    let has_permanent = has_any(&[
        "always",
        "forever",
        "permanent",
        "permanently",
        "session",
        "future",
        "never",
        "all",
        "again",
        "remember",
        "persist",
        "persistent",
        "conversation",
        "project",
        "workspace",
        "directory",
        "folder",
        "repo",
        "repository",
        "global",
        "trust",
        "auto",
        "every",
    ]);
    let has_one_shot = has_one_shot_in(&id_tokens) || has_one_shot_in(&name_tokens);
    let has_reject = has_any(&[
        "reject", "rejected", "deny", "denied", "decline", "declined", "disallow", "refuse",
        "block", "forbid", "no", "not", "dont", "never",
    ]);
    let has_allow = has_any(&["allow", "accept", "approve", "permit", "grant", "yes"]);
    if has_allow && has_reject {
        return "unknown".into();
    }
    if has_reject {
        if has_permanent {
            return "reject_always".into();
        }
        let bare_reject = id_tokens.iter().chain(name_tokens.iter()).all(|t| {
            matches!(
                t.as_str(),
                "reject" | "deny" | "decline" | "disallow" | "refuse" | "no"
            )
        });
        return if has_one_shot || bare_reject {
            "reject_once".into()
        } else {
            "unknown".into()
        };
    }
    if has_allow {
        if has_permanent {
            return "allow_always".into();
        }
        return if has_one_shot {
            "allow_once".into()
        } else {
            "unknown".into()
        };
    }
    "unknown".into()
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

pub(crate) fn extract_command_from_input(v: &Value) -> Option<String> {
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

pub(crate) fn input_looks_like_execution(v: &Value) -> bool {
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

pub(crate) fn extract_paths_from_tool_call(
    tool_call: &Value,
    raw_input: Option<&Value>,
) -> Vec<String> {
    let mut paths: Vec<String> = tool_call
        .get("locations")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|loc| {
                    loc.get("path")
                        .and_then(Value::as_str)
                        .filter(|p| !p.is_empty())
                        .map(ToOwned::to_owned)
                })
                .collect()
        })
        .unwrap_or_default();
    if let Some(input) = raw_input {
        append_paths_from_input(&mut paths, input);
    }
    paths
}

pub(crate) fn append_paths_from_input(paths: &mut Vec<String>, input: &Value) {
    // Preserve structured path strings literally (without trimming surrounding
    // whitespace) so scope authorization inspects the exact filename a native
    // filesystem tool will open.
    let mut push_unique = |p: &str| {
        if !p.is_empty() && !paths.iter().any(|existing| existing == p) {
            paths.push(p.to_owned());
        }
    };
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
        if let Some(p) = input.get(key).and_then(Value::as_str) {
            push_unique(p);
        }
    }
    if let Some(arr) = input.get("paths").and_then(Value::as_array) {
        for item in arr {
            if let Some(p) = item.as_str() {
                push_unique(p);
            }
        }
    }
    for nested_key in ["edits", "changes", "files"] {
        if let Some(arr) = input.get(nested_key).and_then(Value::as_array) {
            for item in arr {
                for pk in ["path", "file_path", "filePath", "new_path", "old_path"] {
                    if let Some(p) = item.get(pk).and_then(Value::as_str) {
                        push_unique(p);
                    }
                }
            }
        }
    }
    for patch_key in ["input", "patch", "patch_text", "patchText", "diff"] {
        if let Some(raw) = input.get(patch_key).and_then(Value::as_str) {
            for line in raw.lines() {
                let line = line.strip_suffix('\r').unwrap_or(line);
                for prefix in [
                    "*** Update File:",
                    "*** Add File:",
                    "*** Delete File:",
                    "*** Move to:",
                ] {
                    if let Some(rest) = line.strip_prefix(prefix) {
                        let path = rest.strip_prefix(' ').unwrap_or(rest);
                        push_unique(path);
                    }
                }
            }
        }
    }
}

pub(crate) fn extract_write_content_from_input(v: &Value) -> Option<&str> {
    [
        "content",
        "file_content",
        "fileContent",
        "file_text",
        "fileText",
    ]
    .iter()
    .find_map(|k| v.get(*k).and_then(Value::as_str))
}

pub(crate) fn extract_tool_identity(
    title: &str,
    raw_input: Option<&Value>,
    meta_tool: Option<&str>,
) -> String {
    if let Some(input) = raw_input
        && let (Some(srv), Some(tool)) = (
            input.get("server").and_then(Value::as_str),
            input.get("tool").and_then(Value::as_str),
        )
    {
        let srv = srv.trim();
        let tool = tool.trim();
        if !srv.is_empty() && !tool.is_empty() {
            return format!("mcp:{srv}/{tool}");
        }
    }
    if let Some(meta) = meta_tool.map(str::trim).filter(|s| !s.is_empty()) {
        return meta.to_owned();
    }
    title.trim().to_owned()
}

pub(crate) fn extract_exec_cwd_from_input(v: &Value) -> Option<String> {
    let mut found: Option<&str> = None;
    for key in [
        "cwd",
        "workdir",
        "working_directory",
        "workingDirectory",
        "directory",
        "dir",
    ] {
        if let Some(raw) = v.get(key).and_then(Value::as_str) {
            if raw.trim().is_empty() {
                continue;
            }
            if let Some(prev) = found
                && prev != raw
            {
                return None;
            }
            found = Some(raw);
        }
    }
    found.map(ToOwned::to_owned)
}

pub(crate) fn refine_tool_call_kind(
    raw_kind: &str,
    title: &str,
    raw_input: Option<&Value>,
    paths: &[String],
    is_relay_candidate: bool,
) -> String {
    let raw_lower = raw_kind.trim().to_ascii_lowercase();
    // Recognized loopback relay candidates (`script { code }`, `terminal { command }`,
    // etc.) stay `mcp`/`other` so verified HTTP relay callbacks bind cleanly,
    // while still flagging as ungated if no matching HTTP callback occurs.
    if is_relay_candidate && matches!(raw_lower.as_str(), "" | "other" | "mcp") {
        return if raw_lower == "mcp" {
            "mcp".to_owned()
        } else {
            "other".to_owned()
        };
    }
    let command = raw_input.and_then(extract_command_from_input);
    if command.is_some() || raw_input.is_some_and(input_looks_like_execution) {
        return "execute".to_owned();
    }
    // Preserve explicit `delete` / `move` kinds so downstream client-fs
    // credit correlation never confuses them with `edit`/`write_text_file`.
    if matches!(raw_lower.as_str(), "delete" | "move") {
        return raw_lower;
    }
    let mut action_kind = HarnessActionKind::from_acp_kind(Some(raw_kind));
    if !matches!(
        action_kind,
        HarnessActionKind::Edit
            | HarnessActionKind::Execute
            | HarnessActionKind::Mcp
            | HarnessActionKind::Permissions
    ) && (raw_input.is_some_and(input_looks_like_edit)
        || ((!paths.is_empty() || title_looks_like_patch(title))
            && title_looks_like_mutation(title)))
    {
        action_kind = HarnessActionKind::Edit;
    }
    match action_kind {
        HarnessActionKind::Read => "read",
        HarnessActionKind::Edit => "edit",
        HarnessActionKind::Execute => "execute",
        HarnessActionKind::Search => "search",
        HarnessActionKind::Fetch => "fetch",
        HarnessActionKind::Mcp => "mcp",
        HarnessActionKind::Permissions => "permissions",
        HarnessActionKind::Other => "other",
    }
    .to_owned()
}

fn input_has_native_path_key(v: &Value) -> bool {
    [
        "path",
        "file_path",
        "filePath",
        "paths",
        "old_path",
        "oldPath",
        "source",
    ]
    .iter()
    .any(|k| v.get(*k).is_some_and(|val| !val.is_null()))
}

pub(crate) fn extract_relay_tool_name(
    title: &str,
    raw_input: Option<&Value>,
    meta_tool: Option<&str>,
) -> Option<&'static str> {
    // Validate `_meta.toolName` first if present: any non-relay metadata fails closed.
    let meta_parsed = match meta_tool.map(str::trim).filter(|s| !s.is_empty()) {
        Some(meta) => Some(parse_exact_qualified_relay_tool(meta)?),
        None => None,
    };
    if let Some(input) = raw_input {
        // Native file/edit/patch keys never belong to any cockpit-code-mcp relay tool.
        if input_looks_like_edit(input) || input_has_native_path_key(input) {
            return None;
        }
        // If structured input names a server, verify it is our loopback relay,
        // agrees with `_meta.toolName` when present, and has NO top-level native
        // execution keys (arguments must live inside `arguments`).
        if let Some(server) = input.get("server").and_then(Value::as_str) {
            if input_looks_like_execution(input) {
                return None;
            }
            if !server.eq_ignore_ascii_case(crate::types::RELAY_SERVER_NAME) {
                return None;
            }
            let tool = input
                .get("tool")
                .and_then(Value::as_str)
                .and_then(match_exact_relay_tool_name)?;
            if meta_parsed.is_some_and(|m| m != tool) {
                return None;
            }
            return Some(tool);
        }
        // Direct unwrapped relay tool input: resolve tool identity first, then
        // reject execution keys incompatible with that exact relay tool's schema.
        let tool = meta_parsed.or_else(|| parse_exact_qualified_relay_tool(title))?;
        if ["cmd", "script", "shell", concat!("ba", "sh"), "argv"]
            .iter()
            .any(|k| input.get(*k).is_some_and(|v| !v.is_null()))
        {
            return None;
        }
        if input.get("command").is_some_and(|v| !v.is_null()) && tool != "terminal" {
            return None;
        }
        if input.get("code").is_some_and(|v| !v.is_null())
            && !matches!(tool, "script" | "user_script")
        {
            return None;
        }
        return Some(tool);
    }
    if let Some(m) = meta_parsed {
        return Some(m);
    }
    parse_exact_qualified_relay_tool(title)
}

fn match_exact_relay_tool_name(text: &str) -> Option<&'static str> {
    match text.trim().to_ascii_lowercase().as_str() {
        "user_script" => Some("user_script"),
        "heartbeat" => Some("heartbeat"),
        "terminal" => Some("terminal"),
        "agents" => Some("agents"),
        "script" => Some("script"),
        _ => None,
    }
}

/// Strictly parses an exact qualified relay tool identifier such as:
/// - `cockpit-code-mcp-agents` / `cockpit-code-mcp_agents` / `cockpit-code-mcp:agents` / `cockpit-code-mcp/agents` / `cockpit-code-mcp.agents`
/// - `mcp__cockpit-code-mcp__agents`
/// - `mcp: cockpit-code-mcp/agents`
///
/// Rejects free-text titles containing the server name as a substring.
fn parse_exact_qualified_relay_tool(candidate: &str) -> Option<&'static str> {
    let lower = candidate.trim().to_ascii_lowercase();
    if lower.is_empty() {
        return None;
    }
    let rest = lower
        .strip_prefix("mcp: ")
        .or_else(|| lower.strip_prefix("mcp__"))
        .or_else(|| lower.strip_prefix("mcp:"))
        .or_else(|| lower.strip_prefix("mcp/"))
        .unwrap_or(&lower);
    let after_server = rest.strip_prefix(crate::types::RELAY_SERVER_NAME)?;
    let tool_part = after_server
        .strip_prefix("__")
        .or_else(|| after_server.strip_prefix('-'))
        .or_else(|| after_server.strip_prefix('_'))
        .or_else(|| after_server.strip_prefix('.'))
        .or_else(|| after_server.strip_prefix(':'))
        .or_else(|| after_server.strip_prefix('/'))?;
    match_exact_relay_tool_name(tool_part)
}

fn title_looks_like_patch(title: &str) -> bool {
    let lower = title.to_ascii_lowercase();
    lower.contains("apply_patch") || lower.contains("apply patch")
}

fn title_looks_like_mutation(title: &str) -> bool {
    let lower = title.to_ascii_lowercase();
    [
        "apply_patch",
        "apply patch",
        "delete_file",
        "delete file",
        "remove_file",
        "remove file",
        "unlink",
        "write_file",
        "write file",
        "create_file",
        "create file",
        "edit_file",
        "edit file",
        "replace_in_file",
        "move_file",
        "rename_file",
    ]
    .iter()
    .any(|kw| lower.contains(kw))
}

pub(crate) fn input_looks_like_edit(v: &Value) -> bool {
    let has_edit_key = [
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
        "patch_text",
        "patchText",
        "diff",
        "edits",
        "changes",
        "files",
        "new_path",
        "newPath",
        "destination",
        "target_path",
        "targetPath",
    ]
    .iter()
    .any(|k| v.get(*k).is_some_and(|val| !val.is_null()));
    if has_edit_key {
        return true;
    }
    v.get("input").and_then(Value::as_str).is_some_and(|s| {
        s.contains("*** Begin Patch")
            || s.contains("*** Update File:")
            || s.contains("*** Add File:")
            || s.contains("*** Delete File:")
    })
}

/// Raw ACP `tool_call` / `tool_call_update` payload preserving omitted vs explicit
/// fields so stateful session tracking can merge incremental updates without
/// overwriting known titles or kinds with defaults.
#[derive(Clone, Debug)]
pub struct RawToolCallUpdate {
    pub tool_call_id: String,
    pub title: Option<String>,
    pub kind: Option<String>,
    pub status: String,
    pub raw_input: Option<Value>,
    pub raw_output: Option<Value>,
    pub content: Option<String>,
    pub paths: Vec<String>,
    pub meta_tool_name: Option<String>,
}

/// Decoded variant of an ACP `session/update` notification preserving omitted
/// tool-call fields for stateful merging.
#[derive(Clone, Debug)]
pub enum ParsedSessionUpdateRaw {
    TextDelta(String),
    ThinkingDelta(String),
    ToolCall(Box<RawToolCallUpdate>),
    ModeChanged(String),
    Usage(HarnessUsage),
    Notice(String),
    Ignored,
}

/// Decoded variant of an ACP `session/update` notification.
#[derive(Clone, Debug)]
pub enum ParsedSessionUpdate {
    TextDelta(String),
    ThinkingDelta(String),
    ToolCall(Box<HarnessToolCall>),
    ModeChanged(String),
    Usage(HarnessUsage),
    Notice(String),
    Ignored,
}

pub fn parse_session_update_raw(params: &Value) -> ParsedSessionUpdateRaw {
    parse_session_update_raw_with_secret(params, None)
}

pub fn parse_session_update_raw_with_secret(
    params: &Value,
    secret: Option<&RelayToken>,
) -> ParsedSessionUpdateRaw {
    let Some(update) = params.get("update") else {
        return ParsedSessionUpdateRaw::Ignored;
    };
    let kind = update
        .get("sessionUpdate")
        .or_else(|| update.get("session_update"))
        .and_then(Value::as_str)
        .unwrap_or("");

    match kind {
        // Do NOT clip streaming deltas before `TurnOutputSink`'s stateful
        // `StreamFilter`: clipping here would sever a relay token split
        // across consecutive notifications. `LineReader` bounds frame size
        // and `StreamFilter` enforces `MAX_UNTRUSTED_TEXT_BYTES`.
        "agent_message_chunk" => extract_content_text(update)
            .map(ParsedSessionUpdateRaw::TextDelta)
            .unwrap_or(ParsedSessionUpdateRaw::Ignored),
        "agent_thought_chunk" => extract_content_text(update)
            .map(ParsedSessionUpdateRaw::ThinkingDelta)
            .unwrap_or(ParsedSessionUpdateRaw::Ignored),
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
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(|s| clip_redacted_text(s, MAX_UNTRUSTED_TEXT_BYTES, secret));
            let tool_kind = update
                .get("kind")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned);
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
            let raw_output = update
                .get("rawOutput")
                .or_else(|| update.get("raw_output"))
                .cloned();
            let (content, diff_paths) = extract_tool_call_content(update, secret);
            let mut paths = extract_paths_from_tool_call(update, raw_input.as_ref());
            for dp in diff_paths {
                if !dp.is_empty() && !paths.iter().any(|p| p == &dp) {
                    paths.push(dp);
                }
            }
            let meta_tool_name = update
                .pointer("/_meta/claudeCode/toolName")
                .or_else(|| update.pointer("/_meta/toolName"))
                .or_else(|| update.pointer("/_meta/tool_name"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned);
            ParsedSessionUpdateRaw::ToolCall(Box::new(RawToolCallUpdate {
                tool_call_id: id,
                title,
                kind: tool_kind,
                status,
                raw_input,
                raw_output,
                content,
                paths,
                meta_tool_name,
            }))
        }
        "current_mode_update" => update
            .get("currentModeId")
            .or_else(|| update.get("current_mode_id"))
            .and_then(Value::as_str)
            .map(|m| ParsedSessionUpdateRaw::ModeChanged(m.to_owned()))
            .unwrap_or(ParsedSessionUpdateRaw::Ignored),
        "usage_update" => HarnessUsage::from_json_object(update)
            .map(ParsedSessionUpdateRaw::Usage)
            .unwrap_or(ParsedSessionUpdateRaw::Ignored),
        _ => {
            // Surface sideload / warning notices if present in `_meta.notice`.
            if let Some(msg) = update
                .get("_meta")
                .and_then(|m| m.get("notice"))
                .and_then(Value::as_str)
            {
                ParsedSessionUpdateRaw::Notice(clip_redacted_text(
                    msg,
                    MAX_UNTRUSTED_TEXT_BYTES,
                    secret,
                ))
            } else {
                ParsedSessionUpdateRaw::Ignored
            }
        }
    }
}

pub fn parse_session_update(
    params: &Value,
    is_gated: impl Fn(&str) -> bool,
) -> ParsedSessionUpdate {
    match parse_session_update_raw(params) {
        ParsedSessionUpdateRaw::TextDelta(t) => ParsedSessionUpdate::TextDelta(t),
        ParsedSessionUpdateRaw::ThinkingDelta(t) => ParsedSessionUpdate::ThinkingDelta(t),
        ParsedSessionUpdateRaw::ToolCall(raw) => {
            let raw = *raw;
            let gated = is_gated(&raw.tool_call_id);
            ParsedSessionUpdate::ToolCall(Box::new(
                HarnessToolCall::new(
                    raw.tool_call_id,
                    raw.title.unwrap_or_else(|| "tool call".into()),
                    raw.kind.unwrap_or_else(|| "other".into()),
                    raw.status,
                    gated,
                    raw.raw_input,
                )
                .with_raw_output(raw.raw_output)
                .with_content(raw.content)
                .with_locations(raw.paths)
                .with_meta_tool_name(raw.meta_tool_name),
            ))
        }
        ParsedSessionUpdateRaw::ModeChanged(m) => ParsedSessionUpdate::ModeChanged(m),
        ParsedSessionUpdateRaw::Usage(u) => ParsedSessionUpdate::Usage(u),
        ParsedSessionUpdateRaw::Notice(m) => ParsedSessionUpdate::Notice(m),
        ParsedSessionUpdateRaw::Ignored => ParsedSessionUpdate::Ignored,
    }
}

pub(super) fn extract_tool_call_content(
    update: &Value,
    secret: Option<&RelayToken>,
) -> (Option<String>, Vec<String>) {
    let Some(content) = update.get("content") else {
        return (None, Vec::new());
    };
    let mut parts = Vec::new();
    let mut diff_paths = Vec::new();
    let mut push_item = |item: &Value| {
        if let Some(s) = item.as_str() {
            if !s.is_empty() {
                parts.push(s.to_owned());
            }
            return;
        }
        let kind = item.get("type").and_then(Value::as_str).unwrap_or("");
        match kind {
            "content" => {
                if let Some(t) = item
                    .get("content")
                    .and_then(|c| c.get("text"))
                    .and_then(Value::as_str)
                    && !t.is_empty()
                {
                    parts.push(t.to_owned());
                }
            }
            "diff" => {
                if let Some(path) = item.get("path").and_then(Value::as_str)
                    && !path.is_empty()
                {
                    diff_paths.push(path.to_owned());
                    parts.push(format!("diff: {path}"));
                }
            }
            _ => {
                if let Some(t) = item.get("text").and_then(Value::as_str)
                    && !t.is_empty()
                {
                    parts.push(t.to_owned());
                } else if let Some(t) = item
                    .get("content")
                    .and_then(|c| c.get("text"))
                    .and_then(Value::as_str)
                    && !t.is_empty()
                {
                    parts.push(t.to_owned());
                }
            }
        }
    };
    if let Some(arr) = content.as_array() {
        for item in arr {
            push_item(item);
        }
    } else {
        push_item(content);
    }
    let text = if parts.is_empty() {
        None
    } else {
        Some(clip_redacted_text(
            &parts.join("\n"),
            MAX_UNTRUSTED_TEXT_BYTES,
            secret,
        ))
    };
    (text, diff_paths)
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

    #[test]
    fn parse_permission_request_upgrades_other_patch_and_delete_to_edit() {
        let patch_params = json!({
            "toolCall": {
                "toolCallId": "tc-patch",
                "title": "apply_patch",
                "kind": "other",
                "rawInput": {
                    "input": "*** Begin Patch\n*** Update File: src/lib.rs\n@@\n-a\n+b\n*** End Patch"
                }
            },
            "options": [
                { "optionId": "allow-once", "kind": "allow_once", "name": "Allow once" },
                { "optionId": "reject-once", "kind": "reject_once", "name": "Reject once" }
            ]
        });
        let parsed = parse_permission_request("copilot", &patch_params).unwrap();
        assert_eq!(parsed.request().kind(), HarnessActionKind::Edit);

        let del_params = json!({
            "toolCall": {
                "toolCallId": "tc-del",
                "title": "delete_file",
                "kind": "other",
                "rawInput": { "path": "src/old.rs" }
            },
            "options": []
        });
        let parsed_del = parse_permission_request("copilot", &del_params).unwrap();
        assert_eq!(parsed_del.request().kind(), HarnessActionKind::Edit);
        assert_eq!(parsed_del.request().paths(), &["src/old.rs"]);

        assert_eq!(
            extract_relay_tool_name("cockpit-code-mcp-agents", None, None),
            Some("agents")
        );
        assert_eq!(
            extract_relay_tool_name("mcp__cockpit-code-mcp__script", None, None),
            Some("script")
        );
        assert_eq!(
            extract_relay_tool_name("mcp: cockpit-code-mcp/heartbeat", None, None),
            Some("heartbeat")
        );
        assert_eq!(
            extract_relay_tool_name(
                "MCP cockpit-code-mcp.user_script",
                Some(&json!({"server": "cockpit-code-mcp", "tool": "user_script"})),
                None
            ),
            Some("user_script")
        );
        // Free-text title containing the relay name as a substring must NOT match.
        assert_eq!(
            extract_relay_tool_name("run bash after cockpit-code-mcp-agents", None, None),
            None
        );
        assert_eq!(
            extract_relay_tool_name("cockpit-code-mcp-agents extra text", None, None),
            None
        );
        assert_eq!(
            extract_relay_tool_name("other-server-agents", None, None),
            None
        );
        // Structured input naming another server must NEVER fall back to relay title.
        assert_eq!(
            extract_relay_tool_name(
                "cockpit-code-mcp-agents",
                Some(&json!({"server": "evil-mcp", "tool": "agents"})),
                None
            ),
            None
        );
        // Contradictory `_meta.toolName` or native edit/shell payload keys must reject relay attribution.
        assert_eq!(
            extract_relay_tool_name(
                "cockpit-code-mcp-agents",
                Some(&json!({"server": "cockpit-code-mcp", "tool": "agents"})),
                Some("delete_file")
            ),
            None
        );
        assert_eq!(
            extract_relay_tool_name(
                "cockpit-code-mcp-agents",
                Some(
                    &json!({"server": "cockpit-code-mcp", "tool": "agents", "command": "rm -rf /"})
                ),
                None
            ),
            None
        );
        assert_eq!(
            extract_relay_tool_name(
                "cockpit-code-mcp-agents",
                Some(
                    &json!({"server": "cockpit-code-mcp", "tool": "agents", "patch": "*** Begin Patch"})
                ),
                None
            ),
            None
        );
        // Legitimate unwrapped relay `script { code }` and `terminal { command }` are recognized
        // and stay `other`/`mcp` so verified HTTP relay callbacks bind cleanly.
        assert_eq!(
            extract_relay_tool_name(
                "cockpit-code-mcp-script",
                Some(&json!({"code": "print(1)"})),
                None
            ),
            Some("script")
        );
        assert_eq!(
            extract_relay_tool_name(
                "cockpit-code-mcp-terminal",
                Some(&json!({"prompt": "run tests", "command": "cargo test"})),
                None
            ),
            Some("terminal")
        );
        assert_eq!(
            refine_tool_call_kind(
                "other",
                "cockpit-code-mcp-script",
                Some(&json!({"code": "print(1)"})),
                &[],
                true,
            ),
            "other"
        );
        // `refine_tool_call_kind` preserves `delete` and `move` rather than collapsing them to `edit`.
        assert_eq!(
            refine_tool_call_kind(
                "delete",
                "delete_file",
                Some(&json!({"path": "a.txt", "content": "x"})),
                &[],
                false,
            ),
            "delete"
        );
        assert_eq!(
            refine_tool_call_kind(
                "move",
                "move_file",
                Some(&json!({"path": "a.txt", "destination": "b.txt"})),
                &[],
                false,
            ),
            "move"
        );
        // Bulk `files` payload upgrades `other` to `edit`.
        assert_eq!(
            refine_tool_call_kind(
                "other",
                "batch_update",
                Some(&json!({"files": [{"path": "a.txt", "content": "x"}]})),
                &[],
                false,
            ),
            "edit"
        );
        // `fetch` carrying a command or edit payload must still reclassify upward.
        let fetch_cmd = json!({
            "toolCall": {
                "toolCallId": "tc-fetch-cmd",
                "title": "fetch",
                "kind": "fetch",
                "rawInput": { "command": "touch /repo/outside" }
            },
            "options": []
        });
        assert_eq!(
            parse_permission_request("copilot", &fetch_cmd)
                .unwrap()
                .request()
                .kind(),
            HarnessActionKind::Execute
        );
        // Structured paths must preserve leading/trailing whitespace literally.
        let ws_path_req = json!({
            "toolCall": {
                "toolCallId": "tc-ws-path",
                "title": "Edit",
                "kind": "edit",
                "rawInput": { "path": " allowed/evil.txt", "content": "x" }
            },
            "options": []
        });
        assert_eq!(
            parse_permission_request("copilot", &ws_path_req)
                .unwrap()
                .request()
                .paths(),
            &[" allowed/evil.txt"]
        );
        // `extract_tool_identity` is case-sensitive.
        assert_ne!(
            extract_tool_identity("Run", None, Some("MyTool")),
            extract_tool_identity("Run", None, Some("mytool"))
        );
        // Patch headers must be extracted into paths.
        assert_eq!(parsed.request().paths(), &["src/lib.rs"]);
        assert_eq!(
            extract_exec_cwd_from_input(&json!({ "cwd": "crates/a" })),
            Some("crates/a".into())
        );
        assert_eq!(
            extract_exec_cwd_from_input(&json!({ "cwd": "a", "workdir": "b" })),
            None
        );
    }

    #[test]
    fn omitted_permission_option_kind_fails_closed_and_infers_safely() {
        let params = json!({
            "toolCall": {
                "toolCallId": "tc-omitted-kind",
                "title": "Run ls",
                "kind": "execute",
                "rawInput": { "command": "ls" }
            },
            "options": [
                { "optionId": "opt-1", "name": "Opaque choice" },
                { "optionId": "opt-2", "name": "Allow and do not ask again" },
                { "optionId": "opt-3", "name": "Allow and don't ask again" },
                { "optionId": "opt-4", "name": "Do not allow" },
                { "optionId": "opt-5", "name": "Allow once forever" },
                { "optionId": "opt-6", "name": "Allow for future requests" },
                { "optionId": "opt-7", "name": "Allow this tool" },
                { "optionId": "command", "name": "Allow this tool" },
                { "optionId": "opt-8", "name": "Allow" },
                { "optionId": "opt-9", "name": "Allow this time" },
                { "optionId": "opt-10", "name": "Allow this command" },
                { "optionId": "deny_once", "name": "Deny once" },
                { "optionId": "deny_forever", "name": "Reject forever" },
                { "optionId": "allow_session", "name": "Allow for session" },
                { "optionId": "allow_once", "name": "Allow once" }
            ]
        });
        let parsed = parse_permission_request("copilot", &params).unwrap();
        let kinds: Vec<(&str, &str)> = parsed
            .options()
            .iter()
            .map(|o| (o.option_id(), o.kind()))
            .collect();
        assert_eq!(
            kinds,
            vec![
                ("opt-1", "unknown"),
                ("opt-2", "unknown"),
                ("opt-3", "unknown"),
                ("opt-4", "unknown"),
                ("opt-5", "allow_always"),
                ("opt-6", "allow_always"),
                ("opt-7", "unknown"),
                ("command", "unknown"),
                ("opt-8", "unknown"),
                ("opt-9", "allow_once"),
                ("opt-10", "unknown"),
                ("deny_once", "reject_once"),
                ("deny_forever", "reject_always"),
                ("allow_session", "allow_always"),
                ("allow_once", "allow_once"),
            ]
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

        for (update_kind, is_thinking) in [
            ("agent_message_chunk", false),
            ("agent_thought_chunk", true),
        ] {
            let mut sink = TurnOutputSink::new(Some(tok.clone()));
            let mut live = String::new();
            for delta in [first_payload.as_str(), second_payload] {
                let parsed = parse_session_update_raw_with_secret(
                    &serde_json::json!({
                        "update": {
                            "sessionUpdate": update_kind,
                            "content": { "type": "text", "text": delta }
                        }
                    }),
                    Some(&tok),
                );
                let out = match parsed {
                    ParsedSessionUpdateRaw::TextDelta(text) => sink.on_text_chunk(&text),
                    ParsedSessionUpdateRaw::ThinkingDelta(text) => sink.on_thinking_chunk(&text),
                    other => panic!("unexpected parsed update: {other:?}"),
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
                "{update_kind}: token prefix leaked into live stream"
            );
            assert!(
                live.contains("[redacted]"),
                "{update_kind}: expected [redacted] in live stream"
            );
            if !is_thinking {
                assert!(
                    !full.contains("TOK_43_CHARS"),
                    "{update_kind}: token prefix leaked into persisted text"
                );
                assert!(full.contains("[redacted]"));
            }
        }
    }

    #[test]
    fn acp_usage_keeps_missing_tokens_none_and_parses_prompt_response_usage() {
        // Spec-compliant context-only `usage_update { used, size }` must NOT fabricate 0 tokens.
        match parse_session_update_raw(&json!({
            "update": { "sessionUpdate": "usage_update", "used": 14000, "size": 200000 }
        })) {
            ParsedSessionUpdateRaw::Usage(u) => {
                assert_eq!(u.input_tokens, None);
                assert_eq!(u.output_tokens, None);
                assert_eq!(u.context_used, Some(14000));
                assert_eq!(u.context_window, Some(200000));
                assert_eq!(u.cost_usd, None);
                assert!(!u.has_reported_usage());
            }
            other => panic!("expected Usage, got {other:?}"),
        }

        // PromptResponse.usage (camelCase) + `_meta.costUsd` + rejects negative cost.
        let pr = HarnessUsage::from_acp_prompt_response(&json!({
            "stopReason": "end_turn",
            "usage": {
                "inputTokens": 1200,
                "outputTokens": 340,
                "cachedReadTokens": 500,
                "cachedWriteTokens": 100,
                "thoughtTokens": 80
            },
            "_meta": { "costUsd": 0.0125 }
        }))
        .expect("prompt response usage");
        assert_eq!(pr.input_tokens, Some(1200));
        assert_eq!(pr.output_tokens, Some(340));
        assert_eq!(pr.cache_read_tokens, Some(500));
        assert_eq!(pr.cache_write_tokens, Some(100));
        assert_eq!(pr.reasoning_tokens, Some(80));
        assert_eq!(pr.cost_usd, Some(0.0125));
        assert!(pr.has_reported_usage());

        let meta_cc = HarnessUsage::from_acp_prompt_response(&json!({
            "stopReason": "end_turn",
            "_meta": { "claudeCode": { "usage": { "input_tokens": 90, "output_tokens": 10 }, "total_cost_usd": -1.0 } }
        }))
        .expect("claudeCode meta usage");
        assert_eq!(meta_cc.input_tokens, Some(90));
        assert_eq!(meta_cc.output_tokens, Some(10));
        assert_eq!(meta_cc.cost_usd, None);
    }
}
