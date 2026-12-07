//! `session/load` history replay: the root agent's contexts as
//! `session/update` notifications, oldest first.

use crate::mapping::{self, clip, text_block};
use crate::rpc::Out;
use base64::Engine as _;
use code_engine::Session;
use code_engine::schema::HistoryEvent;
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};

pub fn replay(out: &Out, sid: &str, session: &Session) {
    let Ok(snapshot) = session.snapshot() else {
        return;
    };
    let cwd = session.cwd();
    let mut view = crate::view::View::default();
    let mut events = Vec::new();
    for (agent, contexts) in &snapshot.contexts {
        for (context, envelopes) in contexts {
            events.extend(
                envelopes
                    .iter()
                    .filter(|e| {
                        agent == "root"
                            || matches!(
                                e.event,
                                HistoryEvent::SkillSuggestion { .. }
                                    | HistoryEvent::HarnessNotGated { .. }
                            )
                    })
                    .map(|e| (agent, context, e)),
            );
        }
    }
    events.sort_by_key(|(_, _, e)| e.sequence);
    let mut calls: HashMap<String, (String, Vec<Value>)> = HashMap::new();
    let mut harness_calls_started: HashSet<String> = HashSet::new();
    let mut context = None;
    let mut spoke = false;
    let mut suggestions = HashSet::new();
    for (agent, current, e) in events {
        if let HistoryEvent::SkillSuggestion { suggestion } = &e.event
            && !suggestions.insert(&suggestion.id)
        {
            continue;
        }
        if agent != "root" {
            let mut chain = vec![agent.as_str()];
            while let Some(parent) = snapshot
                .agents
                .get(*chain.last().unwrap())
                .and_then(|a| a.parent_id.as_deref())
            {
                if chain.contains(&parent) {
                    break;
                }
                chain.push(parent);
            }
            chain.reverse();
            let crumb = chain.join(" › ");
            match &e.event {
                HistoryEvent::SkillSuggestion { suggestion } => {
                    view.child(
                        out,
                        sid,
                        Some((agent, &crumb)),
                        code_engine::schema::EngineEvent::SkillSuggested {
                            suggestion: suggestion.clone(),
                        },
                    );
                }
                HistoryEvent::HarnessNotGated {
                    tool_call_id,
                    title,
                    action_kind,
                    harness,
                } => {
                    let msg = format!(
                        "\n\n_[{crumb} {}]_\n\n",
                        code_engine::schema::format_harness_preapproved(
                            harness.as_deref(),
                            action_kind,
                            &clip(title, 160),
                        )
                    );
                    let _ = tool_call_id;
                    out.update(
                        sid,
                        json!({"sessionUpdate":"agent_message_chunk","content":text_block(&msg)}),
                    );
                }
                _ => {}
            }
            continue;
        }
        if context != Some(current) {
            context = Some(current);
            spoke = false;
        }
        match &e.event {
            HistoryEvent::SkillSuggestion { suggestion } => {
                if let Some(update) = crate::skill_suggestion::update(suggestion) {
                    out.update(sid, update);
                }
            }
            HistoryEvent::TurnError { error } => out.update(sid, json!({"sessionUpdate":"agent_message_chunk","content":text_block(&format!("Error: {}",error.message))})),
            HistoryEvent::User { text, attachments } => {
                spoke = true;
                out.update(
                    sid,
                    json!({"sessionUpdate": "user_message_chunk", "content": text_block(text)}),
                );
                for attachment in attachments {
                    if let Ok(bytes) = session.attachment_bytes(attachment) {
                        let data = base64::engine::general_purpose::STANDARD.encode(bytes);
                        let content = if attachment.mime_type.starts_with("image/") || attachment.mime_type.starts_with("audio/") {
                            json!({"type":if attachment.mime_type.starts_with("image/") {"image"} else {"audio"},"data":data,"mimeType":attachment.mime_type})
                        } else { json!({"type":"resource","resource":{"uri":format!("file:///assets/{}",attachment.path),"mimeType":attachment.mime_type,"blob":data}}) };
                        out.update(sid, json!({"sessionUpdate":"user_message_chunk","content":content}));
                    }
                }
            }
            HistoryEvent::Assistant {
                text,
                reasoning,
                tool_calls,
                ..
            } => {
                spoke = true;
                let thought = reasoning
                    .iter()
                    .map(|r| r.text.as_str())
                    .collect::<Vec<_>>()
                    .join("\n");
                if !thought.trim().is_empty() {
                    out.update(
                        sid,
                        json!({"sessionUpdate": "agent_thought_chunk", "content": text_block(&thought)}),
                    );
                }
                if !text.trim().is_empty() {
                    out.update(
                        sid,
                        json!({"sessionUpdate": "agent_message_chunk", "content": text_block(text)}),
                    );
                }
                for c in tool_calls {
                    let base = mapping::start_content(&c.name, &c.arguments, &cwd, None);
                    out.update(
                        sid,
                        json!({
                            "sessionUpdate": "tool_call", "toolCallId": c.id,
                            "title": mapping::tool_title(&c.name, &c.arguments, Some(&cwd)),
                            "kind": mapping::tool_kind(&c.name), "status": "in_progress",
                            "content": base, "rawInput": c.arguments,
                            "locations": mapping::locations(&c.name, &c.arguments, &cwd),
                        }),
                    );
                    calls.insert(c.id.clone(), (c.name.clone(), base));
                }
            }
            HistoryEvent::ToolResult {
                id,
                output,
                is_error,
                details,
                ..
            } => {
                let Some((name, base)) = calls.get(id) else {
                    continue;
                };
                let mut content = base.clone();
                if let Some(t) = mapping::end_text(name, output, *is_error) {
                    content.push(mapping::text_content(&t));
                }
                let mut update = json!({
                        "sessionUpdate": "tool_call_update", "toolCallId": id,
                        "status": if *is_error { "failed" } else { "completed" },
                        "content": content,
                        "rawOutput": {"output": clip(output, 16 * 1024), "isError": is_error, "details": details},
                    });
                if !details.edits.is_empty() {
                    update["locations"] = json!(mapping::edit_locations(details));
                }
                out.update(sid, update);
            }
            HistoryEvent::ScriptCall { call, result, .. } => {
                if let Some(result) = result {
                    out.update(sid, json!({"sessionUpdate":"tool_call_update", "toolCallId":call.id,
                        "status":if result.is_error {"failed"} else {"completed"},
                        "content":[mapping::text_content(&result.output)], "rawOutput":result,
                        "locations":mapping::edit_locations(&result.details)}));
                } else {
                    out.update(sid, json!({"sessionUpdate":"tool_call", "toolCallId":call.id,
                        "title":mapping::tool_title(&call.name,&call.arguments,Some(&cwd)),
                        "kind":mapping::tool_kind(&call.name), "status":"in_progress", "rawInput":call.arguments}));
                }
            }
            HistoryEvent::HarnessPermission {
                harness,
                action_kind,
                title,
                decision,
                reason,
                ..
            } if decision == "reject" => {
                let clipped_reason = reason.as_deref().map(|r| clip(r, 240));
                let msg = format!(
                    "\n\n_[{}]_\n\n",
                    code_engine::schema::format_harness_permission(
                        harness.as_deref(),
                        action_kind,
                        &clip(title, 160),
                        decision,
                        clipped_reason.as_deref(),
                    )
                );
                out.update(
                    sid,
                    json!({"sessionUpdate":"agent_message_chunk","content":text_block(&msg)}),
                );
            }
            HistoryEvent::HarnessToolCall {
                tool_call_id,
                title,
                action_kind,
                status,
                raw_input,
                output,
                is_error,
                ..
            } => {
                let is_start = matches!(status.as_str(), "pending" | "in_progress");
                if harness_calls_started.insert(tool_call_id.clone()) {
                    out.update(
                        sid,
                        json!({
                            "sessionUpdate": "tool_call",
                            "toolCallId": tool_call_id,
                            "title": clip(title, 160),
                            "kind": action_kind,
                            "status": if is_start { status.as_str() } else { "in_progress" },
                            "rawInput": raw_input,
                        }),
                    );
                }
                if !is_start {
                    let text_out = output
                        .as_deref()
                        .map(|o| clip(o, 4096))
                        .unwrap_or_else(|| format!("{} ({status})", clip(title, 160)));
                    out.update(
                        sid,
                        json!({
                            "sessionUpdate": "tool_call_update",
                            "toolCallId": tool_call_id,
                            "status": if *is_error { "failed" } else { "completed" },
                            "content": [mapping::text_content(&text_out)],
                        }),
                    );
                }
            }
            // The leading summary of a later context.
            HistoryEvent::Compaction { summary } if !spoke => out.update(
                sid,
                json!({"sessionUpdate": "agent_message_chunk", "content": text_block(&format!("\n\n_Context compacted._\n\n{}\n\n", clip(summary, 16 * 1024)))}),
            ),
            _ => {}
        }
    }
    let title = session.title();
    if !title.is_empty() {
        out.update(
            sid,
            json!({"sessionUpdate": "session_info_update", "title": title}),
        );
    }
}
