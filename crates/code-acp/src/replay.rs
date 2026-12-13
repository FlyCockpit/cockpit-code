//! `session/load` history replay: the root agent's contexts as
//! `session/update` notifications, oldest first.

use crate::mapping::{self, clip, text_block};
use crate::rpc::Out;
use base64::Engine as _;
use code_engine::Session;
use code_engine::schema::HistoryEvent;
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::path::Path;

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
    let mut request: Option<&code_engine::model::PreparedRequest> = None;
    let mut frozen: Option<&code_engine::context::FrozenContext> = None;
    let mut spoke = false;
    let mut saw_harness_text = false;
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
            request = None;
            frozen = None;
            spoke = false;
            saw_harness_text = false;
        }
        let display_name = |name| {
            if let Some(request) = request {
                request.display_tool_name(name)
            } else {
                frozen.map_or(name, |context| context.display_tool_name(name))
            }
        };
        match &e.event {
            HistoryEvent::AgentRequest { checkpoint } => request = Some(&checkpoint.request),
            HistoryEvent::PromptContext { context } => frozen = Some(context),
            HistoryEvent::SkillSuggestion { suggestion } => {
                if let Some(update) = crate::skill_suggestion::update(suggestion) {
                    out.update(sid, update);
                }
            }
            HistoryEvent::TurnError { error } => out.update(sid, json!({"sessionUpdate":"agent_message_chunk","content":text_block(&format!("Error: {}",error.message))})),
            HistoryEvent::User { text, attachments } => {
                spoke = true;
                let is_mid_turn_steer = e.root_steer_transition.as_deref().is_some_and(|t| {
                    matches!(t.status, code_engine::schema::RootSteerStatus::Accepted)
                });
                if !is_mid_turn_steer {
                    saw_harness_text = false;
                }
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
                let skip_dup_text =
                    saw_harness_text && reasoning.is_empty() && tool_calls.is_empty();
                saw_harness_text = false;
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
                if !skip_dup_text && !text.trim().is_empty() {
                    out.update(
                        sid,
                        json!({"sessionUpdate": "agent_message_chunk", "content": text_block(text)}),
                    );
                }
                for c in tool_calls {
                    let name = display_name(c.name.as_str());
                    let base = mapping::start_content(name, &c.arguments, &cwd, None);
                    out.update(
                        sid,
                        json!({
                            "sessionUpdate": "tool_call", "toolCallId": c.id,
                            "title": mapping::tool_title(name, &c.arguments, Some(&cwd)),
                            "kind": mapping::tool_kind(name), "status": "in_progress",
                            "content": base, "rawInput": c.arguments,
                            "locations": mapping::locations(name, &c.arguments, &cwd),
                        }),
                    );
                    calls.insert(c.id.clone(), (name.into(), base));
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
                    let name = display_name(call.name.as_str());
                    out.update(sid, json!({"sessionUpdate":"tool_call", "toolCallId":call.id,
                        "title":mapping::tool_title(name,&call.arguments,Some(&cwd)),
                        "kind":mapping::tool_kind(name), "status":"in_progress", "rawInput":call.arguments}));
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
            event @ HistoryEvent::HarnessToolCall { .. } => {
                replay_harness_tool_call(out, sid, &cwd, &mut harness_calls_started, event);
            }
            HistoryEvent::HarnessTaskCall { call, result } => {
                if harness_calls_started.insert(call.id.clone()) {
                    out.update(
                        sid,
                        json!({
                            "sessionUpdate": "tool_call",
                            "toolCallId": call.id,
                            "title": mapping::tool_title(&call.name, &call.arguments, Some(&cwd)),
                            "kind": mapping::tool_kind_with_args(&call.name, &call.arguments),
                            "status": if result.is_some() { "in_progress" } else { "pending" },
                            "content": mapping::start_content(&call.name, &call.arguments, &cwd, None),
                            "rawInput": call.arguments,
                            "locations": mapping::locations(&call.name, &call.arguments, &cwd),
                        }),
                    );
                }
                if let Some(res) = result {
                    let mut update = json!({
                        "sessionUpdate": "tool_call_update",
                        "toolCallId": call.id,
                        "status": if res.is_error { "failed" } else { "completed" },
                        "rawOutput": {"output": clip(&res.output, 16 * 1024), "isError": res.is_error, "details": res.details},
                    });
                    if let Some(text) = mapping::end_text(&call.name, &res.output, res.is_error) {
                        update["content"] = json!([mapping::text_content(&text)]);
                    }
                    out.update(sid, update);
                }
            }
            HistoryEvent::HarnessThinking { text } if !text.trim().is_empty() => {
                spoke = true;
                out.update(
                    sid,
                    json!({"sessionUpdate": "agent_thought_chunk", "content": text_block(text)}),
                );
            }
            HistoryEvent::HarnessText { text } if !text.trim().is_empty() => {
                spoke = true;
                saw_harness_text = true;
                out.update(
                    sid,
                    json!({"sessionUpdate": "agent_message_chunk", "content": text_block(text)}),
                );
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

fn replay_harness_tool_call(
    out: &Out,
    sid: &str,
    cwd: &Path,
    harness_calls_started: &mut HashSet<String>,
    event: &HistoryEvent,
) {
    let HistoryEvent::HarnessToolCall {
        tool_call_id,
        title,
        action_kind,
        status,
        raw_input,
        locations,
        output,
        is_error,
        ..
    } = event
    else {
        return;
    };
    let is_start = matches!(status.as_str(), "pending" | "in_progress");
    let loc_vals = mapping::locations(
        &format!("harness.{action_kind}"),
        &json!({ "locations": locations }),
        cwd,
    );
    if harness_calls_started.insert(tool_call_id.clone()) {
        let mut start_frame = json!({
            "sessionUpdate": "tool_call",
            "toolCallId": tool_call_id,
            "title": clip(title, 160),
            "kind": action_kind,
            "status": if is_start { status.as_str() } else { "in_progress" },
            "rawInput": raw_input,
        });
        if !loc_vals.is_empty() {
            start_frame["locations"] = json!(loc_vals);
        }
        out.update(sid, start_frame);
    }
    if !is_start {
        let mut update = json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": tool_call_id,
            "title": clip(title, 160),
            "kind": action_kind,
            "status": if *is_error { "failed" } else { "completed" },
        });
        if let Some(ri) = raw_input {
            update["rawInput"] = ri.clone();
        }
        if !loc_vals.is_empty() {
            update["locations"] = json!(loc_vals);
        }
        if let Some(o) = output.as_deref().filter(|s| !s.is_empty()) {
            update["content"] = json!([mapping::text_content(&clip(o, 4096))]);
        } else if *is_error {
            let fallback = format!("{} ({status})", clip(title, 160));
            update["content"] = json!([mapping::text_content(&fallback)]);
        }
        out.update(sid, update);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::sync::mpsc;

    #[test]
    fn replayed_harness_locations_match_live_resolution() {
        let cwd = Path::new("/tmp/session-root");
        let rel_locs = vec!["Cargo.toml".to_owned(), "src/lib.rs".to_owned()];
        let live_locs = mapping::locations("harness.edit", &json!({ "locations": rel_locs }), cwd);

        let (tx, mut rx) = mpsc::unbounded_channel();
        let out = Out::new(tx);
        let event = HistoryEvent::HarnessToolCall {
            tool_call_id: "hc-loc-1".into(),
            harness: Some("codex".into()),
            title: "Edit Cargo.toml".into(),
            action_kind: "edit".into(),
            status: "completed".into(),
            gated: true,
            raw_input: Some(json!({ "paths": ["Cargo.toml", "src/lib.rs"] })),
            locations: rel_locs,
            meta_tool_name: None,
            output: Some("edited Cargo.toml, src/lib.rs".into()),
            is_error: false,
        };
        let mut started = HashSet::new();
        replay_harness_tool_call(&out, "acp-sess", cwd, &mut started, &event);

        let start: Value = serde_json::from_str(&rx.try_recv().unwrap()).unwrap();
        let end: Value = serde_json::from_str(&rx.try_recv().unwrap()).unwrap();
        assert_eq!(start["params"]["update"]["sessionUpdate"], "tool_call");
        assert_eq!(
            start["params"]["update"]["locations"],
            json!(live_locs),
            "replayed start locations must match live mapping::locations"
        );
        assert_eq!(end["params"]["update"]["sessionUpdate"], "tool_call_update");
        assert_eq!(
            end["params"]["update"]["locations"],
            json!(live_locs),
            "replayed update locations must match live mapping::locations"
        );
    }
}
