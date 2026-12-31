//! The engine's event stream and journal as UI events and replay items.
use super::convert::{
    change_views, error_kind, guidance_sel, guidance_view, job_view, prune_view, scope_view,
    structured_items, usage_view, user_wire,
};
use super::text::{strip_ctx, strip_guidance, summary_text};
use super::views::{
    AgentView, ApprovalView, EventRx, LocalRun, QuestionView, ReplayItem, ReviewWait, SummaryAt,
    UiEvent,
};
use super::{goal, terminal, tree};
use code_engine::Session;
#[cfg(windows)]
use code_engine::schema::{ApprovalDecision, ApprovalRequest, EngineError, ErrorKind};
use code_engine::schema::{EngineEvent, EventEnvelope, HistoryEvent};
use std::path::{Path, PathBuf};
use tokio::sync::mpsc;

pub(super) fn replay_items(
    agent: &str,
    envelopes: &[EventEnvelope],
    assets: &Path,
) -> Vec<ReplayItem> {
    let mut out = vec![];
    let mut spoke = false;
    let mut saw_harness_text = false;
    let mut request: Option<&code_engine::model::PreparedRequest> = None;
    let mut frozen: Option<&code_engine::context::FrozenContext> = None;
    let mut suggestions = std::collections::HashSet::new();
    for e in envelopes {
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
            HistoryEvent::User { text, attachments } => {
                spoke = true;
                let is_mid_turn_steer = e.root_steer_transition.as_deref().is_some_and(|t| {
                    matches!(t.status, code_engine::schema::RootSteerStatus::Accepted)
                });
                if !is_mid_turn_steer {
                    saw_harness_text = false;
                }
                let text = user_wire(text, attachments, assets);
                out.push(ReplayItem::User(text, e.ts.clone()));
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
                if !skip_dup_text {
                    let reasoning = reasoning
                        .iter()
                        .map(|r| r.text.as_str())
                        .collect::<Vec<_>>()
                        .join("\n");
                    if !text.trim().is_empty() || !reasoning.trim().is_empty() {
                        out.push(ReplayItem::Assistant {
                            text: text.clone(),
                            reasoning,
                            ts: e.ts.clone(),
                        });
                    }
                }
                for c in tool_calls {
                    out.push(ReplayItem::ToolCall {
                        id: c.id.clone(),
                        name: display_name(c.name.as_str()).into(),
                        args: c.arguments.clone(),
                    });
                }
            }
            HistoryEvent::ScriptCall {
                parent_call_id,
                call,
                result,
            } => out.push(ReplayItem::ScriptCall {
                parent: parent_call_id.clone(),
                call: code_engine::schema::ToolCall {
                    name: display_name(call.name.as_str()).into(),
                    ..call.clone()
                },
                result: result.clone().map(|mut r| {
                    r.output = strip_guidance(strip_ctx(&r.output));
                    r
                }),
            }),
            HistoryEvent::ToolResult {
                id,
                output,
                is_error,
                details,
                ..
            } => out.push(ReplayItem::ToolResult {
                id: id.clone(),
                output: strip_guidance(strip_ctx(output)),
                is_error: *is_error,
                details: details.clone(),
            }),
            HistoryEvent::TurnError { error } => {
                out.push(ReplayItem::Error(match error_kind(&error.kind) {
                    "error" => error.message.clone(),
                    k => format!("{k}: {}", error.message),
                }))
            }
            // The leading summary of a context; a trailing one duplicates the next context's.
            HistoryEvent::Compaction { summary } if !spoke => {
                saw_harness_text = false;
                out.push(ReplayItem::Compacted(summary_text(summary)))
            }
            HistoryEvent::QuestionsAnswered { answers, .. } => out.push(ReplayItem::Notice(
                format!("answered: {}", serde_json::to_string(answers).unwrap()),
            )),
            HistoryEvent::HarnessNotGated {
                title,
                action_kind,
                harness,
                ..
            } => out.push(ReplayItem::HarnessNotGated {
                title: title.clone(),
                kind: action_kind.clone(),
                harness: harness.clone(),
            }),
            HistoryEvent::HarnessPermission {
                harness,
                action_kind,
                title,
                decision,
                reason,
                ..
            } if decision == "reject" => out.push(ReplayItem::Notice(
                code_engine::schema::format_harness_permission(
                    harness.as_deref(),
                    action_kind,
                    title,
                    decision,
                    reason.as_deref(),
                ),
            )),
            HistoryEvent::HarnessToolCall {
                tool_call_id,
                title,
                action_kind,
                status,
                gated,
                raw_input,
                locations,
                meta_tool_name,
                output,
                is_error,
                ..
            } => {
                let name = format!("harness.{action_kind}");
                let mut args_obj = serde_json::Map::new();
                args_obj.insert("title".into(), serde_json::json!(title));
                args_obj.insert("kind".into(), serde_json::json!(action_kind));
                args_obj.insert("gated".into(), serde_json::json!(gated));
                if let Some(ri) = raw_input {
                    args_obj.insert("rawInput".into(), ri.clone());
                }
                if !locations.is_empty() {
                    args_obj.insert("locations".into(), serde_json::json!(locations));
                }
                if let Some(meta) = meta_tool_name {
                    args_obj.insert("metaToolName".into(), serde_json::json!(meta));
                }
                let args = serde_json::Value::Object(args_obj);
                let is_start = matches!(status.as_str(), "pending" | "in_progress");
                out.push(ReplayItem::ToolCall {
                    id: tool_call_id.clone(),
                    name,
                    args,
                });
                if !is_start {
                    let result_out = output.clone().unwrap_or_else(|| {
                        if *is_error {
                            format!("{title} ({status})")
                        } else {
                            String::new()
                        }
                    });
                    out.push(ReplayItem::ToolResult {
                        id: tool_call_id.clone(),
                        output: result_out,
                        is_error: *is_error,
                        details: code_engine::schema::ToolResultDetails::default(),
                    });
                }
            }
            HistoryEvent::HarnessTaskCall { call, result } => {
                out.push(ReplayItem::ToolCall {
                    id: call.id.clone(),
                    name: call.name.clone(),
                    args: call.arguments.clone(),
                });
                if let Some(res) = result {
                    out.push(ReplayItem::ToolResult {
                        id: call.id.clone(),
                        output: res.output.clone(),
                        is_error: res.is_error,
                        details: res.details.clone(),
                    });
                }
            }
            HistoryEvent::HarnessThinking { text } if !text.trim().is_empty() => {
                spoke = true;
                out.push(ReplayItem::Assistant {
                    text: String::new(),
                    reasoning: text.clone(),
                    ts: e.ts.clone(),
                });
            }
            HistoryEvent::HarnessText { text } if !text.trim().is_empty() => {
                spoke = true;
                saw_harness_text = true;
                out.push(ReplayItem::Assistant {
                    text: text.clone(),
                    reasoning: String::new(),
                    ts: e.ts.clone(),
                });
            }
            HistoryEvent::ModelSwitch { from, to, reason } => out.push(ReplayItem::Switched {
                from: from.clone(),
                to: to.clone(),
                reason: reason.clone(),
            }),
            HistoryEvent::CallUpdate { call, reason } => {
                if let Some(why) = reason
                    .strip_prefix("moved to background (")
                    .and_then(|r| r.strip_suffix(')'))
                {
                    out.push(ReplayItem::Moved {
                        id: call.id.clone(),
                        reason: why.to_string(),
                    })
                }
            }
            HistoryEvent::QuestionForkAnswered { id, summary, .. } => {
                out.push(ReplayItem::ForkAnswered {
                    id: id.clone(),
                    summary: summary.clone(),
                })
            }
            HistoryEvent::Message { from, to, text } if to == agent && from != "jobs" => {
                out.push(ReplayItem::Message {
                    from: from.clone(),
                    to: to.clone(),
                    text: strip_ctx(text),
                })
            }
            HistoryEvent::JobUpdate { job } if !job.running() => {
                out.push(ReplayItem::Job(job_view(job.clone())))
            }
            HistoryEvent::ScopeRequest { request } => {
                out.push(ReplayItem::Scope(scope_view(request.clone())))
            }
            HistoryEvent::SubscriptionNotice {
                changes, overflow, ..
            } => out.push(ReplayItem::Subscription {
                changes: change_views(changes.clone()),
                overflow: *overflow,
            }),
            HistoryEvent::SkillSuggestion { suggestion } => {
                if suggestions.insert(&suggestion.id) {
                    out.push(ReplayItem::SkillSuggestion(suggestion.clone()));
                }
            }
            HistoryEvent::GuidanceSelected { selection } => {
                out.push(ReplayItem::Guidance(guidance_sel(selection.clone())))
            }
            HistoryEvent::Pruned { report, .. } => {
                out.push(ReplayItem::Pruned(prune_view(report.clone())))
            }
            HistoryEvent::LocalCommand {
                command,
                exit_code,
                duration_ms,
                output_bytes,
            } => out.push(ReplayItem::LocalRun(LocalRun {
                command: command.clone(),
                exit_code: *exit_code,
                duration_ms: *duration_ms,
                output_bytes: *output_bytes,
            })),
            other => {
                if let Some((pct, used, window)) = tree::compact_suggestion(other) {
                    out.push(ReplayItem::CompactSuggested(pct, used, window));
                } else if let Some(row) = tree::tree_row(other) {
                    out.push(ReplayItem::Tree(row));
                }
            }
        }
    }
    out
}

/// Translate the long-lived session subscription into frontend events.
pub(super) fn subscribe(session: &Session, assets: PathBuf) -> EventRx {
    let mut rx = session.subscribe();
    let session = session.clone();
    let health = session.clone();
    tokio::spawn(async move {
        health.mcp_health_check().await;
    });
    let (tx, out) = mpsc::unbounded_channel();
    tokio::spawn(async move {
        let mut compacted_turn = None;
        while let Some(event) = rx.recv().await {
            #[cfg(windows)]
            if let Some(request) = approval_request(&event) {
                // Console records do not authenticate their sender. Resolve the
                // request here before it can become an interactive prompt.
                if let Some(event) = deny_console_approval(request, |id, decision| {
                    session.respond_approval(id, decision)
                }) && tx.send(event).is_err()
                {
                    break;
                }
                continue;
            }
            if let EngineEvent::Committed { envelope } = &event
                && envelope.agent_id == "root"
            {
                match &envelope.event {
                    HistoryEvent::Compaction { .. } => {
                        compacted_turn = Some(envelope.turn_id.clone());
                    }
                    HistoryEvent::User { text, attachments }
                        if !carried(envelope, compacted_turn.as_ref()) =>
                    {
                        let text = user_wire(text, attachments, &assets);
                        if tx.send(UiEvent::UserRecorded(text)).is_err() {
                            break;
                        }
                    }
                    _ => {}
                }
            }
            let at = match compaction(&event) {
                Some((agent, id)) => summary_at(&session, agent, id).await,
                None => None,
            };
            let mut translated = translate(event, Some(&session), "root");
            if let Some(UiEvent::Compacted { at: known, .. }) =
                translated.as_mut().map(|event| match event {
                    UiEvent::Child { event, .. } => &mut **event,
                    event => event,
                })
            {
                *known = at;
            }
            if let Some(event) = translated
                && tx.send(event).is_err()
            {
                break;
            }
        }
    });
    out
}

#[cfg(windows)]
fn approval_request(event: &EngineEvent) -> Option<&ApprovalRequest> {
    match event {
        EngineEvent::ApprovalRequest { request } => Some(request),
        EngineEvent::AgentEvent { event, .. } => approval_request(event),
        _ => None,
    }
}

#[cfg(windows)]
fn deny_console_approval(
    request: &ApprovalRequest,
    respond: impl FnOnce(&str, ApprovalDecision) -> Result<(), EngineError>,
) -> Option<UiEvent> {
    const REASON: &str =
        "Windows TUI tool approvals are unavailable because console input cannot be authenticated";
    let decision = ApprovalDecision::Deny {
        feedback: REASON.into(),
    };
    let status = match respond(&request.id, decision) {
        Ok(()) => Ok(format!("{} denied. {REASON}", request.tool)),
        // Cancellation or an engine decision can retire the request in flight.
        Err(error)
            if error.kind == ErrorKind::BadRequest
                && matches!(
                    error.message.as_str(),
                    "approval is not pending" | "approval caller ended"
                ) =>
        {
            return None;
        }
        // A journal error can leave the request pending. Exit the event loop
        // so the frontend shuts down the entire session and cancels its waiters.
        Err(error) => Err(format!(
            "Could not deny {} approval. Closing the session. {error}",
            request.tool
        )),
    };
    Some(UiEvent::ConsoleDecision(status))
}

#[cfg(windows)]
impl super::Engine {
    pub(crate) fn decline_console_ledger(&self, id: &str) -> Option<Result<String, String>> {
        console_decline_status(
            "approval ledger request",
            self.session.resolve_ledger_request(id, false),
            |_| {
                !self
                    .session
                    .pending_ledger_requests()
                    .iter()
                    .any(|r| r.id == id)
            },
        )
    }

    pub(crate) fn decline_console_guidance(&self, id: &str) -> Option<Result<String, String>> {
        console_decline_status(
            "project guidance trust request",
            self.session.resolve_reviewer_guidance(id, false),
            |error| {
                // A saved request can also arrive on the subscription. Only a
                // missing request is benign: a failed save can remove it in memory.
                error.kind == ErrorKind::BadRequest
                    && error.message == "reviewer guidance request not found"
            },
        )
    }
}

#[cfg(windows)]
fn console_decline_status(
    request: &str,
    result: Result<(), EngineError>,
    already_closed: impl FnOnce(&EngineError) -> bool,
) -> Option<Result<String, String>> {
    match result {
        Ok(()) => Some(Ok(format!(
            "Declined {request} because Windows TUI console input cannot be authenticated"
        ))),
        Err(error) if already_closed(&error) => None,
        Err(error) => Some(Err(format!(
            "Could not decline {request}. Closing the session. {error}"
        ))),
    }
}

/// Whether a message is a copy that a compaction made in `turn`: rotating
/// copies messages into the turn that compacts, without the user's words. What
/// the user sends within that turn has them, even if they are empty.
pub(super) fn carried(envelope: &EventEnvelope, turn: Option<&Option<String>>) -> bool {
    envelope.words.is_none() && turn == Some(&envelope.turn_id)
}

/// The agent and event id of a compaction's summary.
fn compaction(event: &EngineEvent) -> Option<(String, String)> {
    match event {
        EngineEvent::Committed { envelope } => {
            matches!(envelope.event, HistoryEvent::Compaction { .. })
                .then(|| (envelope.agent_id.clone(), envelope.id.clone()))
        }
        EngineEvent::AgentEvent { event, .. } => compaction(event),
        _ => None,
    }
}

/// Where `agent`'s journal has the summary with event id `id`.
async fn summary_at(session: &Session, agent: String, id: String) -> Option<SummaryAt> {
    let session = session.clone();
    tokio::task::spawn_blocking(move || {
        session
            .context_numbers(&agent)
            .into_iter()
            .rev()
            .find_map(|context| {
                let events = session.read_context(&agent, context).ok()?;
                let at = events.iter().position(|e| e.id == id)?;
                // A context starts with its prompt and a notice, then the summary.
                let head = context > 1 && at < 3;
                Some(SummaryAt { context, head })
            })
    })
    .await
    .ok()
    .flatten()
}

pub(super) fn translate(
    event: EngineEvent,
    session: Option<&Session>,
    agent: &str,
) -> Option<UiEvent> {
    let display_name =
        |name| session.map_or(name, |session| session.display_tool_name(agent, name));
    Some(match event {
        EngineEvent::LedgerRequest { request } => {
            UiEvent::LedgerRequest(super::convert::ledger_request(request))
        }
        EngineEvent::LedgerRequestClosed { id } => UiEvent::LedgerRequestClosed(id),
        EngineEvent::LedgerChanged { error } => UiEvent::LedgerChanged(error),
        EngineEvent::DecisionUpdated { open_count, .. } => UiEvent::Decision { open_count },
        EngineEvent::UserQueueChanged { waiting_count, .. } => UiEvent::UserQueue { waiting_count },
        EngineEvent::UserInboxChanged { unread_count } => UiEvent::UserInbox { unread_count },
        EngineEvent::UserScriptPrompt { request } => UiEvent::UserScriptPrompt(request),
        EngineEvent::UserScriptPromptClosed { item_id, prompt_id } => {
            UiEvent::UserScriptPromptClosed { item_id, prompt_id }
        }
        EngineEvent::HeartbeatChanged { active_count, .. } => UiEvent::Heartbeats { active_count },
        EngineEvent::GuidanceSelected { selection } => UiEvent::Guidance(guidance_sel(selection)),
        EngineEvent::SkillSuggested { suggestion } => UiEvent::SkillSuggestion(suggestion),
        EngineEvent::SubscriptionNotice {
            agent_id,
            changes,
            overflow,
        } => UiEvent::Subscription {
            agent: agent_id,
            changes: change_views(changes),
            overflow,
        },
        EngineEvent::ScopeRequestUpdate { request } => UiEvent::Scope(scope_view(request)),
        EngineEvent::ForkChat {
            fork_id,
            kind,
            text,
            messages,
            tool_call,
            tool_result,
            ..
        } => UiEvent::ForkChat {
            fork: fork_id,
            kind,
            text,
            messages,
            call: tool_call,
            result: tool_result,
        },
        EngineEvent::ReviewerGuidanceTrustRequest { request } => {
            UiEvent::GuidanceTrust(guidance_view(request))
        }
        EngineEvent::RootCompactionSuggested { used, window, .. } => {
            UiEvent::RootCompactionSuggested { used, window }
        }
        EngineEvent::IdleCompacted => UiEvent::IdleCompacted,
        EngineEvent::DiscoveryUpdated { .. } => UiEvent::DiscoveryUpdated,
        EngineEvent::GoalDraft { contract } => UiEvent::GoalDraft(goal::contract(&contract)),
        EngineEvent::GoalUpdate { .. } => UiEvent::GoalUpdate,
        EngineEvent::ProposalRequest { agent_id, proposal } => UiEvent::ProposalRequest {
            agent: agent_id,
            proposal: goal::proposal(&proposal),
        },
        EngineEvent::RoadblockRequest {
            agent_id,
            roadblock,
        } => UiEvent::RoadblockRequest {
            agent: agent_id,
            roadblock: goal::roadblock(&roadblock),
        },
        EngineEvent::Text { delta } => UiEvent::Text(delta),
        EngineEvent::ReplyEnd => UiEvent::ReplyEnd,
        EngineEvent::Reasoning { delta } => UiEvent::Reasoning(delta),
        EngineEvent::ToolCallDelta {
            index,
            id,
            name,
            arguments,
        } => UiEvent::ToolDelta {
            index,
            id,
            name,
            args: arguments,
        },
        // Children's reviews arrive wrapped in AgentEvent (routed below).
        EngineEvent::SafetyReview {
            call_id,
            model,
            phase,
            verdict,
            reason,
            elapsed_ms,
            ..
        } => UiEvent::SafetyReview {
            call_id,
            model,
            elapsed: elapsed_ms.map(std::time::Duration::from_millis),
            waiting: match phase.as_str() {
                "discovering" => Some(ReviewWait::Discovery),
                "queued" => Some(ReviewWait::Slot),
                _ => None,
            },
            result: (phase == "finished").then(|| {
                let verdict = verdict.unwrap_or_else(|| "error".into());
                (verdict == "safe", verdict, reason.unwrap_or_default())
            }),
        },
        EngineEvent::ToolStart { call } => UiEvent::ToolStart {
            id: call.id,
            name: display_name(call.name.as_str()).into(),
            args: call.arguments,
        },
        EngineEvent::ToolEnd {
            id,
            output,
            is_error,
            details,
            ..
        } => UiEvent::ToolEnd {
            id,
            output: strip_guidance(strip_ctx(&output)),
            is_error,
            details,
        },
        EngineEvent::MovedToBackground {
            call_id,
            job_id,
            reason,
        } => UiEvent::MovedToBackground {
            call_id,
            job: job_id,
            reason,
        },
        EngineEvent::QueueChanged => UiEvent::QueueChanged,
        EngineEvent::CompactionQueued { compaction } => UiEvent::CompactionQueued {
            focus: compaction.focus,
            model: compaction.model,
        },
        EngineEvent::CompactionStarted { compaction } => UiEvent::CompactionStarted {
            model: compaction.model,
        },
        EngineEvent::CompactionDropped { compaction } => UiEvent::CompactionDropped {
            model: compaction.model,
        },
        EngineEvent::QueuedMessageDelivered { message } => UiEvent::Message {
            from: "user".into(),
            to: message.agent,
            text: strip_ctx(&message.text),
        },
        EngineEvent::IndeterminateSteer { steer } => {
            let short = steer.steer_id.get(..8).unwrap_or(&steer.steer_id);
            UiEvent::Message {
                from: "harness".into(),
                to: "root".into(),
                text: format!(
                    "indeterminate mid-turn steer ({short}) for {}: {} — use `/steer resend` or `/steer dismiss`",
                    steer.harness, steer.reason
                ),
            }
        }
        EngineEvent::IndeterminateSteerResolved {
            steer_id,
            resolution,
        } => {
            let short = steer_id.get(..8).unwrap_or(&steer_id);
            let label = match resolution {
                code_engine::schema::IndeterminateSteerResolution::Resend => "resent",
                code_engine::schema::IndeterminateSteerResolution::Dismiss => "dismissed",
            };
            UiEvent::Message {
                from: "harness".into(),
                to: "root".into(),
                text: format!("resolved indeterminate steer ({short}): {label}"),
            }
        }
        EngineEvent::Usage { usage } => {
            if usage.partial {
                return None;
            }
            UiEvent::Usage(usage_view(&usage))
        }
        EngineEvent::Pruned { report } => UiEvent::Pruned(prune_view(report)),
        EngineEvent::Reconnecting { attempt, delay_ms } => {
            UiEvent::Reconnecting { attempt, delay_ms }
        }
        EngineEvent::ModelSwitched { from, to, reason } => {
            UiEvent::ModelSwitched { from, to, reason }
        }
        EngineEvent::Retry {
            attempt,
            delay_ms,
            reason,
        } => UiEvent::Retry {
            attempt,
            delay_ms,
            reason,
        },
        EngineEvent::StreamReset { .. } => UiEvent::StreamReset,
        EngineEvent::Error { error } => UiEvent::Error {
            kind: error_kind(&error.kind),
            message: error.message,
        },
        EngineEvent::Context { meter } => UiEvent::Context {
            used: meter.used,
            window: meter.window,
            reserved: meter.output_reservation,
            warning: meter.warning,
            known: meter.source != "unknown",
            estimate: meter.source.contains("tokenizer"),
        },
        EngineEvent::ApprovalRequest { request } => UiEvent::Approval(ApprovalView {
            call_id: request.call_id,
            parent_call_id: request.parent_call_id,
            id: request.id,
            agent: request.agent_id,
            job: request.job_id,
            tool: request.tool,
            breadcrumb: request.breadcrumb,
            target: request.target,
            diff: request.diff,
            command: request.command,
            reason: request.reason,
            grant_key: request.grant_key,
            grant_scope: request.grant_scope,
            safety_unavailable: request.safety_unavailable,
            verdict: request.sidecar_verdict.map(|v| {
                let why = request
                    .sidecar_reason
                    .into_iter()
                    .chain(request.sidecar_hint)
                    .collect::<Vec<_>>()
                    .join(" · ");
                (v, why)
            }),
        }),
        EngineEvent::Question { question } => {
            if question.recipient.is_some() {
                return None;
            }
            UiEvent::Question(QuestionView {
                questions: structured_items(&question),
                id: question.id,
                asker: question.asker,
                breadcrumb: question.breadcrumb,
                note: question.note,
                blocking: question.blocking,
            })
        }
        EngineEvent::SessionClaimed { message, .. } => UiEvent::Claimed(message),
        EngineEvent::PartialCompletion { native_reason, .. } if native_reason == "interrupted" => {
            UiEvent::Interrupted
        }
        EngineEvent::PartialCompletion { status, text, .. } => UiEvent::Partial {
            status: status.as_str().to_string(),
            text,
        },
        EngineEvent::Committed { envelope } => match envelope.event {
            HistoryEvent::QuestionsAnswered { id, .. } | HistoryEvent::QuestionDiscussed { id } => {
                UiEvent::Answered(id)
            }
            HistoryEvent::QuestionForkAnswered { id, summary, .. } => UiEvent::ForkAnswered {
                id,
                asker: envelope.agent_id,
                summary,
            },
            HistoryEvent::Goal { .. } => UiEvent::ContractChanged(envelope.agent_id),
            HistoryEvent::Compaction { summary } if envelope.agent_id == "root" => {
                UiEvent::Compacted {
                    summary: summary_text(&summary),
                    at: None,
                }
            }
            HistoryEvent::Compaction { summary } => UiEvent::Child {
                id: envelope.agent_id,
                event: Box::new(UiEvent::Compacted {
                    summary: summary_text(&summary),
                    at: None,
                }),
            },
            HistoryEvent::SettingChange { .. } => UiEvent::SettingsChanged,
            HistoryEvent::Approval { id, .. } => UiEvent::ApprovalResolved(id),
            ref other => UiEvent::Tree {
                row: tree::tree_row(other)?,
                agent: envelope.agent_id,
            },
        },
        EngineEvent::TurnEnd { stop_reason } => UiEvent::TurnEnd { stop_reason },
        EngineEvent::AgentStarted {
            agent,
            execution,
            task_call_id,
            ..
        } => UiEvent::AgentStarted(AgentView {
            id: agent.agent_id,
            parent: agent.parent_id.unwrap_or_else(|| "root".into()),
            role: agent.agent,
            model: agent.model,
            status: agent.status,
            task: execution.task,
            background: execution.background,
            created: agent.created_at,
            call_id: task_call_id,
        }),
        EngineEvent::AgentStatus {
            agent_id, status, ..
        } => UiEvent::AgentStatus {
            id: agent_id,
            status,
        },
        EngineEvent::AgentFinished {
            agent_id, status, ..
        } => UiEvent::AgentFinished {
            id: agent_id,
            status,
        },
        // Terminal metadata and user queue updates are top-level whoever asked.
        EngineEvent::AgentEvent { event, .. }
            if matches!(
                *event,
                EngineEvent::TerminalChanged { .. }
                    | EngineEvent::UserQueueChanged { .. }
                    | EngineEvent::UserInboxChanged { .. }
                    | EngineEvent::UserScriptPrompt { .. }
                    | EngineEvent::UserScriptPromptClosed { .. }
                    | EngineEvent::HeartbeatChanged { .. }
            ) =>
        {
            return translate(*event, session, agent);
        }
        EngineEvent::AgentEvent {
            agent_id, event, ..
        } => {
            let event = translate(*event, session, &agent_id)?;
            #[cfg(windows)]
            if matches!(event, UiEvent::LedgerRequest(_) | UiEvent::GuidanceTrust(_)) {
                // The owning App declines these even if the child has no view.
                return Some(event);
            }
            UiEvent::Child {
                id: agent_id,
                event: Box::new(event),
            }
        }
        // A partial report renders from its durable event (replaced in place).
        EngineEvent::AgentMessage { text, .. } if text.starts_with("Partial report: ") => {
            return None;
        }
        EngineEvent::AgentMessage { from, to, text, .. } => UiEvent::Message {
            from,
            to,
            text: strip_ctx(&text),
        },
        EngineEvent::Job { job } => UiEvent::Job(job_view(job)),
        EngineEvent::TerminalChanged { terminal } => {
            UiEvent::Terminal(terminal::term_info(terminal))
        }
        // Script progress gets its own rows in a later TUI lane.
        EngineEvent::ScriptCall {
            job_id,
            agent_id,
            call,
            parent_call_id,
            result,
            status,
            ..
        } => UiEvent::ScriptCall {
            job: job_id,
            parent: parent_call_id,
            call: code_engine::schema::ToolCall {
                name: session
                    .map_or(call.name.as_str(), |session| {
                        session.display_tool_name(&agent_id, &call.name)
                    })
                    .into(),
                ..call
            },
            result: result.map(|mut r| {
                r.output = strip_guidance(strip_ctx(&r.output));
                r
            }),
            status,
        },
        EngineEvent::TitleChanged { title, source } => UiEvent::TitleChanged {
            title,
            auto: matches!(source, code_engine::schema::TitleSource::Auto),
        },
        EngineEvent::HiddenForkFinished { outcome } => UiEvent::HiddenFork {
            purpose: outcome.purpose,
            ok: outcome.succeeded,
        },
        EngineEvent::HarnessNotGated {
            title,
            action_kind,
            harness,
            ..
        } => UiEvent::HarnessNotGated {
            title,
            kind: action_kind,
            harness,
        },
        EngineEvent::HarnessCapabilitiesUpdated { .. } | EngineEvent::HarnessesChanged => {
            UiEvent::HarnessesUpdated
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(windows)]
    #[test]
    fn windows_console_denies_received_approval_requests() {
        let request: ApprovalRequest = serde_json::from_value(serde_json::json!({
            "id": "approval",
            "callId": "call",
            "agentId": "child",
            "breadcrumb": "root › child",
            "tool": "shell",
            "requested": {},
            "resolved": {},
            "reason": "fixture",
            "grantKey": "a session grant",
            "safetyUnavailable": true
        }))
        .unwrap();
        let event = EngineEvent::AgentEvent {
            agent_id: request.agent_id.clone(),
            breadcrumb: request.breadcrumb.clone(),
            event: Box::new(EngineEvent::ApprovalRequest { request }),
        };
        let request = approval_request(&event).expect("the child request reaches the root TUI");
        let notice = deny_console_approval(request, |id, decision| {
            assert_eq!(id, "approval");
            assert!(matches!(
                decision,
                ApprovalDecision::Deny { feedback }
                    if feedback.contains("console input cannot be authenticated")
            ));
            Ok(())
        });
        assert!(matches!(
            notice,
            Some(UiEvent::ConsoleDecision(Ok(text))) if text.starts_with("shell denied.")
        ));
        for message in ["approval is not pending", "approval caller ended"] {
            assert!(
                deny_console_approval(request, |_, _| Err(EngineError::bad(message))).is_none()
            );
        }
        assert!(matches!(
            deny_console_approval(request, |_, _| Err(EngineError::bad("journal error"))),
            Some(UiEvent::ConsoleDecision(Err(error))) if error.contains("Closing the session")
        ));
    }

    #[test]
    fn skill_suggestion_replay_deduplicates_suggestion_ids() {
        let mut event = serde_json::json!({
            "version":1,"eventId":"original","sessionId":"s","agentId":"root",
            "sequence":1,"ts":"now","kind":"skill_suggestion",
            "suggestion":{"id":"pick","agentId":"root","message":"m","trigger":"user",
            "model":"p/m","names":["helper"],"reason":"private","durationMs":1,
            "created":"now","frame":"","dropped":[]}
        });
        let first: EventEnvelope = serde_json::from_value(event.clone()).unwrap();
        event["eventId"] = serde_json::json!("restored");
        event["sequence"] = serde_json::json!(2);
        let duplicate = serde_json::from_value(event.clone()).unwrap();
        event["suggestion"]["id"] = serde_json::json!("another-pick");
        let other = serde_json::from_value(event).unwrap();
        let items = replay_items("root", &[first, duplicate, other], Path::new("."));
        let ids: Vec<_> = items
            .into_iter()
            .filter_map(|item| match item {
                ReplayItem::SkillSuggestion(s) => Some(s.id),
                _ => None,
            })
            .collect();
        assert_eq!(ids, ["pick", "another-pick"]);
    }

    #[test]
    fn only_copies_count_as_carried_over_by_a_compaction() {
        let message = |turn: &str, words: Option<&str>| -> EventEnvelope {
            serde_json::from_value(serde_json::json!({
                "version":1,"eventId":"e","sessionId":"s","agentId":"root","turnId":turn,
                "sequence":1,"ts":"now","kind":"user","text":"go on","attachments":[],
                "words":words
            }))
            .unwrap()
        };
        let compacted = Some("t1".to_owned());
        assert!(carried(&message("t1", None), Some(&compacted)));
        // Sent while the turn that compacted goes on.
        assert!(!carried(&message("t1", Some("go on")), Some(&compacted)));
        assert!(!carried(&message("t1", Some("")), Some(&compacted)));
        assert!(!carried(&message("t2", None), Some(&compacted)));
        assert!(!carried(&message("t1", None), None));
    }

    #[test]
    fn a_finished_model_call_ends_the_reply_of_its_agent() {
        assert!(matches!(
            translate(EngineEvent::ReplyEnd, None, "root"),
            Some(UiEvent::ReplyEnd)
        ));
        let child = EngineEvent::AgentEvent {
            agent_id: "child".into(),
            breadcrumb: "root › child".into(),
            event: Box::new(EngineEvent::ReplyEnd),
        };
        assert!(matches!(
            translate(child, None, "root"),
            Some(UiEvent::Child { id, event }) if id == "child" && matches!(*event, UiEvent::ReplyEnd)
        ));
    }

    #[test]
    fn replay_items_preserves_interleaved_harness_thinking_and_prose_without_duplicating_assistant()
    {
        let mk = |seq: u64, event: HistoryEvent| EventEnvelope {
            version: 1,
            id: format!("ev-{seq}"),
            session_id: "s".into(),
            agent_id: "root".into(),
            turn_id: Some("t".into()),
            attempt_id: None,
            sequence: seq,
            ts: "2026-12-07T00:00:00Z".into(),
            words: None,
            root_steer_transition: None,
            event,
        };
        let envs = vec![
            mk(
                1,
                HistoryEvent::User {
                    text: "hi".into(),
                    attachments: vec![],
                },
            ),
            mk(
                2,
                HistoryEvent::HarnessThinking {
                    text: "Thought A".into(),
                },
            ),
            mk(
                3,
                HistoryEvent::HarnessText {
                    text: "Prose B".into(),
                },
            ),
            mk(
                4,
                HistoryEvent::HarnessThinking {
                    text: "Thought C".into(),
                },
            ),
            mk(
                5,
                HistoryEvent::HarnessText {
                    text: "Prose D".into(),
                },
            ),
            mk(
                6,
                HistoryEvent::Assistant {
                    text: "Prose B\n\nProse D".into(),
                    reasoning: vec![],
                    tool_calls: vec![],
                    replay: None,
                    status: code_engine::schema::CompletionStatus::EndTurn,
                    native_reason: "end_turn".into(),
                },
            ),
        ];
        let items = replay_items("root", &envs, Path::new("."));
        let rendered: Vec<(String, String)> = items
            .into_iter()
            .filter_map(|i| match i {
                ReplayItem::Assistant {
                    text, reasoning, ..
                } => Some((reasoning, text)),
                _ => None,
            })
            .collect();
        assert_eq!(
            rendered,
            vec![
                ("Thought A".into(), String::new()),
                (String::new(), "Prose B".into()),
                ("Thought C".into(), String::new()),
                (String::new(), "Prose D".into()),
            ]
        );

        // Accepted live mid-turn steer MUST preserve deduplication so the
        // turn's aggregated final `Assistant` never repeats earlier `HarnessText`.
        let mut steer_env = mk(
            4,
            HistoryEvent::User {
                text: "mid-turn steer".into(),
                attachments: vec![],
            },
        );
        steer_env.root_steer_transition =
            Some(Box::new(code_engine::schema::RootSteerTransition {
                steer_id: "st-1".into(),
                status: code_engine::schema::RootSteerStatus::Accepted,
                reason: None,
            }));
        let steer_envs = vec![
            mk(
                1,
                HistoryEvent::User {
                    text: "start".into(),
                    attachments: vec![],
                },
            ),
            mk(
                2,
                HistoryEvent::HarnessText {
                    text: "Text A".into(),
                },
            ),
            mk(
                3,
                HistoryEvent::HarnessThinking {
                    text: "Thought B".into(),
                },
            ),
            steer_env,
            mk(
                5,
                HistoryEvent::Assistant {
                    text: "Text A".into(),
                    reasoning: vec![],
                    tool_calls: vec![],
                    replay: None,
                    status: code_engine::schema::CompletionStatus::EndTurn,
                    native_reason: "end_turn".into(),
                },
            ),
        ];
        let steer_items = replay_items("root", &steer_envs, Path::new("."));
        let steer_asst: Vec<(String, String)> = steer_items
            .into_iter()
            .filter_map(|i| match i {
                ReplayItem::Assistant {
                    text, reasoning, ..
                } => Some((reasoning, text)),
                _ => None,
            })
            .collect();
        assert_eq!(
            steer_asst,
            vec![
                (String::new(), "Text A".into()),
                ("Thought B".into(), String::new()),
            ]
        );
    }
}
