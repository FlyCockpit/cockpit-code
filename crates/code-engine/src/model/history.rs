//! Rendering conversation history into each provider wire's message items.
use super::{PreparedRequest, Result, command, tokens::count_request_tokens};
use crate::schema::*;
use code_config::ProviderType;
use serde_json::{Value, json};

/// Stands where a provider needs a user message and the conversation has none.
const NO_INPUT: &str = "(No new user message.)";

fn rendered(event: &HistoryEvent) -> bool {
    if let HistoryEvent::SkillSuggestion { suggestion } = event {
        return !suggestion.frame.is_empty();
    }
    matches!(
        event,
        HistoryEvent::User { .. }
            | HistoryEvent::Assistant { .. }
            | HistoryEvent::SystemReminder { .. }
            | HistoryEvent::Compaction { .. }
            | HistoryEvent::ToolResult { .. }
            | HistoryEvent::ToolMedia { .. }
    )
}
pub(super) fn no_input() -> HistoryEvent {
    HistoryEvent::User {
        text: NO_INPUT.into(),
        attachments: vec![],
    }
}
/// Puts a user message before an assistant message that has none, exactly where
/// `ending_with_input` put it when that message was requested.
/// `open`: the history before these events is empty or ends with an assistant message; also
/// returned for the history after them. Prefill needs none of it.
pub(super) fn separate_replies(
    history: Vec<HistoryEvent>,
    mut open: bool,
    prefill: bool,
) -> (Vec<HistoryEvent>, bool) {
    if prefill {
        return (history, false);
    }
    let mut out = Vec::with_capacity(history.len());
    for event in history {
        if rendered(&event) {
            let reply = matches!(event, HistoryEvent::Assistant { .. });
            if reply && open {
                out.push(no_input());
            }
            open = reply;
        }
        out.push(event);
    }
    (out, open)
}

/// Append a user message without rewriting the frozen author's bytes.
pub(crate) fn append_user(request: &PreparedRequest, text: &str) -> Result<PreparedRequest> {
    let context = &request.command_context;
    if request.wire == ProviderType::Command && context.latest && !context.ephemeral {
        return Err(EngineError::bad("history: latest disables hidden forks"));
    }
    append(
        request,
        &[HistoryEvent::User {
            text: text.into(),
            attachments: vec![],
        }],
    )
}
/// Preserve every byte of the previous input, including native replay and cache policy.
pub(crate) fn append(
    request: &PreparedRequest,
    history: &[HistoryEvent],
) -> Result<PreparedRequest> {
    let sanitized =
        crate::attachments::expand_tool_media(&crate::tool_names::sanitize_history(history));
    let (history, wants_input) =
        separate_replies(sanitized, request.wants_input, request.assistant_prefill);
    let history = history.as_slice();
    let items = match request.wire {
        ProviderType::Anthropic => anthropic_history(history, None, request.assets_dir.as_deref())?,
        ProviderType::OpenaiChat => {
            let mut items = chat_history("", history, request.assets_dir.as_deref())?;
            items.as_array_mut().unwrap().remove(0);
            items
        }
        ProviderType::Command => command::history(history),
        _ => responses_history(history, request.assets_dir.as_deref())?,
    };
    let items = items.as_array().unwrap();
    let mut next = request.clone();
    next.body.truncate(next.body.len() - 2);
    for (index, item) in items.iter().enumerate() {
        if request.history_items > 0 || index > 0 {
            next.body.push(b',');
        }
        next.body
            .extend(serde_json::to_vec(item).map_err(|e| EngineError::bad(e.to_string()))?);
    }
    next.body.extend_from_slice(b"]}");
    next.history_items += items.len();
    next.wants_input = wants_input;
    next.input_estimate = count_request_tokens(next.wire, &next.body);
    Ok(next)
}
/// What goes to the provider: without declared prefill support no request ends with
/// an assistant message, whatever its history ends with.
pub(crate) fn ending_with_input(
    request: &PreparedRequest,
) -> Result<std::borrow::Cow<'_, PreparedRequest>> {
    Ok(if request.wants_input {
        std::borrow::Cow::Owned(append(request, &[no_input()])?)
    } else {
        std::borrow::Cow::Borrowed(request)
    })
}

pub(super) fn chat_history(
    system: &str,
    history: &[HistoryEvent],
    assets: Option<&std::path::Path>,
) -> Result<Value> {
    let mut out = vec![json!({"role":"system","content":system})];
    for h in history {
        match h {
            HistoryEvent::ToolMedia { id, inputs } => {
                let mut content = vec![
                    json!({"type":"text","text":crate::attachments::tool_media_text(id, inputs)}),
                ];
                content.extend(crate::attachments::media_blocks(
                    ProviderType::OpenaiChat,
                    assets,
                    inputs,
                )?);
                out.push(json!({"role":"user","content":content}));
            }
            HistoryEvent::User { text, attachments } => {
                let mut content = vec![json!({"type":"text","text":text})];
                content.extend(crate::attachments::blocks(
                    ProviderType::OpenaiChat,
                    assets,
                    attachments,
                )?);
                out.push(json!({"role":"user","content":if attachments.is_empty() {json!(text)} else {json!(content)}}));
            }
            HistoryEvent::SkillSuggestion { suggestion } if !suggestion.frame.is_empty() => {
                out.push(json!({"role":"user","content":suggestion.frame}));
            }
            HistoryEvent::SystemReminder { text } | HistoryEvent::Compaction { summary: text } => {
                out.push(json!({"role":"user","content":text}))
            }
            HistoryEvent::Assistant {
                text,
                reasoning,
                tool_calls,
                ..
            } => {
                let mut m = json!({"role":"assistant","content":text});
                if !tool_calls.is_empty() {
                    m["tool_calls"] = json!(tool_calls.iter().map(|c|json!({"id":c.id,"type":"function","function":{"name":c.name,"arguments":c.replay_arguments().to_string()}})).collect::<Vec<_>>());
                }
                let details: Vec<_> = reasoning.iter().flat_map(|r| r.details.clone()).collect();
                if !details.is_empty() {
                    m["reasoning_details"] = json!(details);
                }
                let reason: String = reasoning.iter().map(|r| r.text.as_str()).collect();
                if !reason.is_empty() {
                    let field = reasoning
                        .iter()
                        .find_map(|r| r.field.as_deref())
                        .unwrap_or("reasoning_content");
                    m[field] = json!(reason);
                }
                out.push(m);
            }
            HistoryEvent::ToolResult { id, output, .. } => {
                out.push(json!({"role":"tool","tool_call_id":id,"content":output}))
            }
            _ => {}
        }
    }
    Ok(json!(out))
}
pub(super) fn anthropic_history(
    history: &[HistoryEvent],
    cache: Option<Value>,
    assets: Option<&std::path::Path>,
) -> Result<Value> {
    let mut out: Vec<Value> = vec![];
    for h in history {
        let (role, blocks) = match h {
            HistoryEvent::ToolMedia { id, inputs } => {
                let mut content = vec![
                    json!({"type":"text","text":crate::attachments::tool_media_text(id, inputs)}),
                ];
                content.extend(crate::attachments::media_blocks(
                    ProviderType::Anthropic,
                    assets,
                    inputs,
                )?);
                ("user", content)
            }
            HistoryEvent::User { text, attachments } => {
                let mut content = vec![json!({"type":"text","text":text})];
                content.extend(crate::attachments::blocks(
                    ProviderType::Anthropic,
                    assets,
                    attachments,
                )?);
                ("user", content)
            }
            HistoryEvent::SkillSuggestion { suggestion } if !suggestion.frame.is_empty() => {
                ("user", vec![json!({"type":"text","text":suggestion.frame})])
            }
            HistoryEvent::SystemReminder { text } | HistoryEvent::Compaction { summary: text } => {
                ("user", vec![json!({"type":"text","text":text})])
            }
            HistoryEvent::Assistant {
                text,
                reasoning,
                tool_calls,
                replay,
                ..
            } => {
                if let Some(native) = replay
                    .as_ref()
                    .filter(|r| r.wire == ProviderType::Anthropic && !r.items.is_empty())
                {
                    out.push(json!({"role":"assistant","content":native.items}));
                    continue;
                }
                let mut blocks = vec![];
                for r in reasoning {
                    if let Some(sig) = &r.signature {
                        blocks.push(json!({"type":"thinking","thinking":r.text,"signature":sig}));
                    }
                    for d in &r.details {
                        if d["type"] == "redacted_thinking" {
                            blocks.push(d.clone());
                        }
                    }
                }
                if !text.is_empty() {
                    blocks.push(json!({"type":"text","text":text}));
                }
                for c in tool_calls {
                    blocks.push(
                        json!({"type":"tool_use","id":c.id,"name":c.name,"input":c.replay_arguments()}),
                    );
                }
                if blocks.is_empty() {
                    continue;
                }
                ("assistant", blocks)
            }
            HistoryEvent::ToolResult {
                id,
                output,
                is_error,
                ..
            } => (
                "user",
                vec![
                    json!({"type":"tool_result","tool_use_id":id,"content":output,"is_error":is_error}),
                ],
            ),
            _ => continue,
        };
        if let Some(last) = out.last_mut().filter(|m| m["role"] == role) {
            last["content"].as_array_mut().unwrap().extend(blocks);
        } else {
            out.push(json!({"role":role,"content":blocks}));
        }
    }
    if let (Some(last), Some(c)) = (out.last_mut(), cache)
        && let Some(block) = last["content"].as_array_mut().and_then(|a| a.last_mut())
    {
        block["cache_control"] = c;
    }
    Ok(json!(out))
}
fn response_call_id(id: &str) -> String {
    if id.starts_with("call_") {
        id.into()
    } else {
        format!("call_{}", id.trim_start_matches("fc_"))
    }
}
pub(super) fn responses_history(
    history: &[HistoryEvent],
    assets: Option<&std::path::Path>,
) -> Result<Value> {
    let mut out = vec![];
    for h in history {
        match h {
        HistoryEvent::ToolMedia { id, inputs } => {
            let mut content = vec![json!({"type":"input_text","text":crate::attachments::tool_media_text(id, inputs)})];
            content.extend(crate::attachments::media_blocks(ProviderType::OpenaiResponses, assets, inputs)?);
            out.push(json!({"role":"user","content":content}));
        },
        HistoryEvent::User { text, attachments } => {
            let mut content = vec![json!({"type":"input_text","text":text})];
            content.extend(crate::attachments::blocks(ProviderType::OpenaiResponses, assets, attachments)?);
            out.push(json!({"role":"user","content":if attachments.is_empty() {json!(text)} else {json!(content)}}));
        },
        HistoryEvent::SkillSuggestion {suggestion} if !suggestion.frame.is_empty() => out.push(json!({"role":"user","content":suggestion.frame})),
        HistoryEvent::SystemReminder {text} | HistoryEvent::Compaction {summary:text} => out.push(json!({"role":"user","content":text})),
        HistoryEvent::Assistant {text,reasoning,tool_calls,replay,..} => {
            if let Some(native) = replay.as_ref().filter(|r| r.wire == ProviderType::OpenaiResponses && !r.items.is_empty()) { out.extend(native.items.clone()); continue; }
            for r in reasoning { for d in &r.details { if d["type"] == "reasoning" { out.push(d.clone()); } } }
            if !text.is_empty() { out.push(json!({"role":"assistant","content":[{"type":"output_text","text":text}]})); }
            for c in tool_calls { out.push(json!({"type":"function_call","call_id":response_call_id(&c.id),"name":c.name,"arguments":c.replay_arguments().to_string()})); }
        },
        HistoryEvent::ToolResult {id,output,..} => out.push(json!({"type":"function_call_output","call_id":response_call_id(id),"output":output})),
        _ => {}
    }
    }
    Ok(json!(out))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::super::Model;
    use super::*;

    const WIRES: [&str; 4] = ["anthropic", "openai-chat", "openai-responses", "command"];

    pub(crate) fn model(wire: &str, prefill: bool) -> Model {
        let mut provider = json!({"type":wire,"promptCaching":"off"});
        if wire == "command" {
            provider["command"] = json!({"argv":["true"],"output":"jsonl"});
        } else {
            provider["baseUrl"] = json!("http://127.0.0.1:1");
        }
        provider["models"] = json!({"m":{"capabilities":
            {"input":["text"],"output":["text"],"assistantPrefill":prefill}}});
        let (_dir, store) = crate::test_support::store(json!({}));
        let providers = store.directories().config.join("providers");
        std::fs::create_dir_all(&providers).unwrap();
        std::fs::write(providers.join("p.json"), provider.to_string()).unwrap();
        let store = code_config::ConfigStore::load(store.directories()).unwrap();
        let (provider, config) = store.model("p/m").unwrap();
        let (provider, config) = (provider.clone(), config.clone());
        Model::new("p".into(), "m".into(), provider, config, None).unwrap()
    }
    fn user(text: &str) -> HistoryEvent {
        HistoryEvent::User {
            text: text.into(),
            attachments: vec![],
        }
    }
    fn notice(text: &str) -> HistoryEvent {
        HistoryEvent::SystemReminder {
            text: crate::injection::notice(text),
        }
    }
    fn reply(text: &str) -> HistoryEvent {
        HistoryEvent::Assistant {
            text: text.into(),
            reasoning: vec![],
            tool_calls: vec![],
            replay: None,
            status: CompletionStatus::EndTurn,
            native_reason: "end_turn".into(),
        }
    }
    fn prepare(model: &Model, history: &[HistoryEvent]) -> PreparedRequest {
        model.prepare("system", &[], history, "session").unwrap()
    }
    /// The last message of what would be sent, as a strict provider sees it.
    fn last(request: &PreparedRequest) -> (String, String) {
        let sent = ending_with_input(request).unwrap();
        let body: Value = serde_json::from_slice(&sent.body).unwrap();
        let items = body.get("messages").unwrap_or(&body["input"]);
        let item = items.as_array().unwrap().last().unwrap();
        let role = item.get("role").unwrap_or(&item["kind"]);
        (role.as_str().unwrap().into(), item.to_string())
    }

    #[test]
    fn every_dialect_ends_with_user_input() {
        for wire in WIRES {
            let model = model(wire, false);
            for (name, history) in [
                (
                    "idle wake-up from a background job",
                    vec![
                        user("go"),
                        reply("meanwhile"),
                        notice("Message from jobs: END"),
                        notice("END"),
                    ],
                ),
                (
                    "mailbox message",
                    vec![user("go"), reply("ok"), notice("Message from child: END")],
                ),
                (
                    "settings notice",
                    vec![user("go"), reply("ok"), notice("Permission mode: END")],
                ),
                (
                    "compaction resume",
                    vec![HistoryEvent::Compaction {
                        summary: crate::injection::notice("summary END"),
                    }],
                ),
                (
                    "compaction resume with kept replies",
                    vec![
                        HistoryEvent::Compaction {
                            summary: crate::injection::notice("summary"),
                        },
                        reply("kept"),
                        notice("END"),
                    ],
                ),
            ] {
                let (role, item) = last(&prepare(&model, &history));
                assert_eq!(role, "user", "{wire}: {name}");
                assert!(item.contains("END"), "{wire}: {name}: {item}");
            }
            // Nothing at all after the reply, or at all.
            for history in [&[user("go"), reply("ok")][..], &[]] {
                let (role, item) = last(&prepare(&model, history));
                assert_eq!(role, "user", "{wire}");
                assert!(item.contains(NO_INPUT), "{wire}: {item}");
            }
            // A continued child appends to the request it already sent.
            let first = prepare(&model, &[user("task")]);
            for (tail, text) in [
                (vec![reply("report"), notice("END")], "END"),
                (vec![reply("partial")], NO_INPUT),
            ] {
                let next = append(&first, &tail).unwrap();
                assert!(first.shares_author_prefix(&next));
                let (role, item) = last(&next);
                assert_eq!(role, "user", "{wire}");
                assert!(item.contains(text), "{wire}: {item}");
            }
        }
    }

    #[test]
    fn later_requests_keep_the_bytes_already_sent() {
        for wire in WIRES {
            let model = model(wire, false);
            let first = prepare(&model, &[user("go"), reply("one")]);
            let sent = ending_with_input(&first).unwrap();
            let rebuilt = prepare(
                &model,
                &[user("go"), reply("one"), reply("two"), user("more")],
            );
            assert!(sent.shares_author_prefix(&rebuilt), "{wire}");
            let continued = append(&first, &[reply("two"), user("more")]).unwrap();
            assert_eq!(continued.body, rebuilt.body, "{wire}");
            // A saved request knows how it ends.
            let saved: PreparedRequest =
                serde_json::from_value(serde_json::to_value(&first).unwrap()).unwrap();
            assert_eq!(ending_with_input(&saved).unwrap().body, sent.body, "{wire}");
        }
    }

    #[test]
    fn declared_prefill_ends_with_the_assistant() {
        for wire in WIRES {
            let model = model(wire, true);
            let first = prepare(&model, &[user("go"), reply("one")]);
            assert_eq!(last(&first).0, "assistant", "{wire}");
            let next = append(&first, &[reply("two")]).unwrap();
            assert!(!String::from_utf8(next.body).unwrap().contains(NO_INPUT));
        }
    }
    #[test]
    fn skill_suggestions_render_only_frames_on_every_wire() {
        let mut suggestion = crate::schema::SkillSuggestion {
            id: "0".repeat(32),
            agent_id: "root".into(),
            message: "m".into(),
            trigger: "user".into(),
            model: "p/m".into(),
            names: vec!["skill".into()],
            reason: "PRIVATE_REASON".into(),
            duration_ms: 1,
            error: None,
            created: "time".into(),
            frame: "FRAME_TEXT".into(),
            dropped: vec!["PRIVATE_DROPPED".into()],
        };
        for wire in WIRES {
            let model = model(wire, false);
            let event = HistoryEvent::SkillSuggestion {
                suggestion: suggestion.clone(),
            };
            let input = vec![user("typed"), event];
            let actual = prepare(&model, &input);
            let reminder = prepare(
                &model,
                &[
                    user("typed"),
                    HistoryEvent::SystemReminder {
                        text: suggestion.frame.clone(),
                    },
                ],
            );
            assert_eq!(actual.body, reminder.body, "{wire}");
            let body = String::from_utf8(actual.body).unwrap();
            assert!(!body.contains("PRIVATE_REASON"));
            assert!(!body.contains("PRIVATE_DROPPED"));
            suggestion.frame.clear();
            let event = HistoryEvent::SkillSuggestion {
                suggestion: suggestion.clone(),
            };
            assert!(!rendered(&event));
            let actual = prepare(&model, &[user("typed"), reply("done"), event]);
            let expected = prepare(&model, &[user("typed"), reply("done")]);
            assert_eq!(actual.body, expected.body, "{wire}");
            assert!(last(&actual).1.contains(NO_INPUT));
            suggestion.frame = "FRAME_TEXT".into();
        }
    }

    #[test]
    fn harness_permission_and_tool_call_events_are_skipped_on_every_wire() {
        let perm = HistoryEvent::HarnessPermission {
            tool_call_id: "tc-perm-1".into(),
            harness: Some("copilot".into()),
            action_kind: "execute".into(),
            title: "SECRET_PERM_TITLE".into(),
            decision: "reject".into(),
            reason: Some("SECRET_PERM_REASON".into()),
            command: Some("rm -rf /".into()),
            paths: vec!["a.txt".into()],
        };
        let tool = HistoryEvent::HarnessToolCall {
            tool_call_id: "tc-tool-1".into(),
            harness: Some("copilot".into()),
            title: "SECRET_TOOL_TITLE".into(),
            action_kind: "read".into(),
            status: "completed".into(),
            gated: true,
            raw_input: Some(json!({ "path": "Cargo.toml" })),
            locations: vec!["SECRET_LOC_PATH".into()],
            meta_tool_name: Some("SECRET_META_TOOL".into()),
            output: Some("SECRET_TOOL_OUTPUT".into()),
            is_error: false,
        };
        let task_call = HistoryEvent::HarnessTaskCall {
            call: ToolCall {
                id: "ext-agent-1".into(),
                name: "task".into(),
                arguments: json!({ "agent": "codex", "prompt": "SECRET_TASK_PROMPT" }),
                complete: true,
            },
            result: Some(ToolResultData {
                output: "SECRET_TASK_RESULT".into(),
                is_error: false,
                details: Default::default(),
            }),
        };
        let thinking = HistoryEvent::HarnessThinking {
            text: "SECRET_HARNESS_THINKING".into(),
        };
        let harness_text = HistoryEvent::HarnessText {
            text: "SECRET_HARNESS_TEXT".into(),
        };
        assert!(!rendered(&perm));
        assert!(!rendered(&tool));
        assert!(!rendered(&task_call));
        assert!(!rendered(&thinking));
        assert!(!rendered(&harness_text));
        for wire in WIRES {
            let model = model(wire, false);
            let actual = prepare(
                &model,
                &[
                    user("typed"),
                    perm.clone(),
                    tool.clone(),
                    task_call.clone(),
                    thinking.clone(),
                    harness_text.clone(),
                    reply("ok"),
                ],
            );
            let expected = prepare(&model, &[user("typed"), reply("ok")]);
            assert_eq!(actual.body, expected.body, "{wire}");
            let body = String::from_utf8(actual.body).unwrap();
            assert!(!body.contains("SECRET_PERM_TITLE"), "{wire}");
            assert!(!body.contains("SECRET_PERM_REASON"), "{wire}");
            assert!(!body.contains("SECRET_TOOL_TITLE"), "{wire}");
            assert!(!body.contains("SECRET_TOOL_OUTPUT"), "{wire}");
            assert!(!body.contains("SECRET_LOC_PATH"), "{wire}");
            assert!(!body.contains("SECRET_META_TOOL"), "{wire}");
            assert!(!body.contains("SECRET_TASK_PROMPT"), "{wire}");
            assert!(!body.contains("SECRET_TASK_RESULT"), "{wire}");
            assert!(!body.contains("SECRET_HARNESS_THINKING"), "{wire}");
            assert!(!body.contains("SECRET_HARNESS_TEXT"), "{wire}");
        }
    }
}
