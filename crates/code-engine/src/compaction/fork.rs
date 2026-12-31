//! Compaction as a fork of the live conversation: the agent's last request,
//! byte for byte, plus what happened since and one handoff instruction, so the
//! provider's prompt cache serves nearly all of the input.
//!
//! Invariants (proved in `fork_tests`):
//! - The fork starts with the exact bytes the last real request sent; only
//!   the `tool_choice` value may differ, and never on the Anthropic wire.
//! - A command helper gets forks only if it declares and is passed both
//!   `{toolChoice}` and `{ephemeral}`; it sees the fork as ephemeral, so
//!   neither it nor the engine keeps it in the provider-side conversation.
//! - Nothing of the fork is kept: no request checkpoint, no reply, no handoff
//!   instruction enters history. Rejected drafts are recorded as before.
//! - Tools stay offered but are never callable: a draft with a tool call is
//!   rejected, its call deltas never reach the frontend, and nothing here
//!   dispatches tools.
//! - Whenever a fork cannot serve, the caller drafts from the transcript.
use super::{SYSTEM, valid};
use crate::{
    State,
    model::{self, EventSender, PreparedRequest, history},
    schema::*,
};
use code_config::ProviderType;
use tokio_util::sync::CancellationToken;

/// The validated handoff, or `None` when the transcript draft has to do.
/// `history[tail_start..]` stays verbatim after compaction. Errors only for
/// cancellation and a lost session: a fork failure is never fatal.
pub(crate) async fn fork(
    state: &mut State,
    model: &model::Model,
    history: &[HistoryEvent],
    tail_start: usize,
    focus: &str,
    tx: &EventSender,
    cancel: &CancellationToken,
) -> Result<Option<String>, EngineError> {
    // Everything stays verbatim: a fork would only repeat it.
    if tail_start == 0 {
        return Ok(None);
    }
    for attempt in 0..2u32 {
        let handoff = handoff(focus, history.get(tail_start), attempt);
        let Some((request, max_output_tokens, bytes)) = request(state, model, &handoff) else {
            return Ok(None);
        };
        let revision = state.control.request_limits.revision(&model.id());
        // The session's own failures (cancellation, a journal that cannot
        // record the fork's usage) propagate; only the model call's fall back.
        let c = match stream(state, model, &request, tx, cancel).await? {
            // A command answers a cancellation with a cancelled completion.
            Ok(_) if cancel.is_cancelled() => return Err(EngineError::cancelled()),
            Ok(c) => c,
            Err(e) if cancel.is_cancelled() => return Err(e),
            // Overflow, a rejected parameter, an outage: the transcript draft
            // decides, with a byte limit learned from this request.
            Err(e) => {
                state.control.learn_window(&model.id(), e.context_limit);
                if model::command::is_too_large(&e.message) {
                    let limits = &state.control.request_limits;
                    limits.rejected(&model.id(), bytes, &revision);
                }
                return Ok(None);
            }
        };
        if c.status.executable() && c.tool_calls.is_empty() && valid(&c.text) {
            return Ok(Some(c.text.trim().to_owned()));
        }
        // The author's output limit is part of the cached prefix: a second
        // attempt would be cut off at the same place.
        let truncated = c.status == CompletionStatus::OutputLimit;
        // A journal that cannot record propagates, as every compaction write.
        state.control.commit(
            &state.agent_id,
            HistoryEvent::CompactionDraftRejected {
                draft: c.text,
                attempt: attempt + 1,
                reason: if !c.status.executable() {
                    format!("fork: completion status {:?}", c.status)
                } else if !c.tool_calls.is_empty() {
                    "fork: draft invoked tools".into()
                } else {
                    "fork: empty, invalid headings/content, refusal or task continuation".into()
                },
                stop_reason: c.stop_reason,
                max_output_tokens,
            },
        )?;
        if truncated {
            break;
        }
    }
    Ok(None)
}

/// Streams like a turn, but tool calls the fork may attempt never reach the
/// frontend. The outer error is the session's, the inner the model call's.
async fn stream(
    state: &State,
    model: &model::Model,
    request: &PreparedRequest,
    tx: &EventSender,
    cancel: &CancellationToken,
) -> Result<Result<model::Completion, EngineError>, EngineError> {
    let shown = |event: &EngineEvent| !matches!(event, EngineEvent::ToolCallDelta { .. });
    super::filtered(tx, shown, |private| async move {
        state
            .stream_observed(model, request, &private, cancel)
            .await
    })
    .await
}

/// The instruction appended to the conversation as one user message.
fn handoff(focus: &str, retained: Option<&HistoryEvent>, attempt: u32) -> String {
    let kept = match retained {
        Some(HistoryEvent::User { text, .. }) => {
            let start: String = text.chars().take(160).collect();
            format!(
                "The conversation from the user message beginning {start:?} onward stays verbatim after this handoff: cover everything before it in full, and that part only as far as continuity needs."
            )
        }
        Some(HistoryEvent::Assistant {
            text, tool_calls, ..
        }) => {
            let start: String = text.trim_start().chars().take(160).collect();
            let named = match tool_calls.first() {
                _ if !start.is_empty() => format!("beginning {start:?}"),
                Some(call) => {
                    let arguments: String =
                        call.arguments.to_string().chars().take(160).collect();
                    format!("that calls `{}` with arguments beginning {arguments}", call.name)
                }
                None => "after them".into(),
            };
            format!(
                "Your most recent steps, from the assistant message {named} onward, stay after this handoff with their tool results (very long results may be shortened): cover everything before that message in full, the user's requests included, and those steps only as far as continuity needs."
            )
        }
        Some(_) => "The most recent exchanges stay verbatim after this handoff; cover everything before them in full.".into(),
        None => "Nothing stays verbatim: cover the whole conversation.".into(),
    };
    let retry = if attempt > 0 {
        " Your previous handoff was rejected (a tool call, missing headings, or task continuation): use every required heading in order, summarize facts only, call no tools and do not continue the task."
    } else {
        ""
    };
    crate::injection::notice(format!(
        "Compaction handoff. Stop working on the task: tools are disabled for this reply and any tool call discards it. The conversation above is the transcript; your reply replaces it as the only record of earlier work. {SYSTEM} {kept} Focus: {focus}.{retry}"
    ))
}

/// The fork of the agent's last request, its output limit and the bytes it
/// sends, if it can stand for the live conversation and fits; `None` sends
/// compaction to the transcript draft.
fn request(
    state: &State,
    model: &model::Model,
    handoff: &str,
) -> Option<(PreparedRequest, u64, u64)> {
    // Any other command helper could not turn tools off, or would keep the
    // fork in its native conversation. Without a warm cache (expired, or
    // Anthropic's turned off) the fork costs more than the transcript.
    let command = model.wire() == ProviderType::Command;
    let uncached = model.wire() == ProviderType::Anthropic
        && model.caching() == code_config::PromptCaching::Off;
    if command && !model.command_takes_forks() || uncached || state.cache_expired(model) {
        return None;
    }
    // The journal holds checkpoints bound to this session (`Journal::bind`),
    // even a session fork's copies of its ancestor's.
    let (checkpoint, context) = {
        let journal = state.control.journal.lock().unwrap();
        (
            journal.checkpoint(&state.agent_id).cloned()?,
            journal.contexts.get(&state.agent_id).copied(),
        )
    };
    let mut author = checkpoint.request.clone();
    if command {
        // This agent's context now, as an ephemeral request: the helper and
        // the engine resume the conversation's state and keep nothing.
        author.command_context = state.command_context(model);
        author.command_context.ephemeral = true;
    }
    let author = &author;
    let history = state.history();
    // Only the very conversation the provider has cached: same model, wire
    // and cache policy, same context generation, and history that only grew.
    if !model.matches_checkpoint(&checkpoint)
        || checkpoint.caching != model.caching()
        || context != Some(checkpoint.context)
        || history.len() < checkpoint.history_len
        || model::history_hash(&history[..checkpoint.history_len]) != checkpoint.history_hash
    {
        return None;
    }
    let mut since = history[checkpoint.history_len..].to_vec();
    crate::attachments::validate(model.capabilities(), &since, author.assets_dir.as_deref())
        .ok()?;
    // As a fresh request would: another model's native replay does not go back.
    for event in &mut since {
        if let HistoryEvent::Assistant {
            replay, reasoning, ..
        } = event
            && replay.as_ref().is_some_and(|r| {
                r.provider != model.provider_id
                    || r.model != model.model_id
                    || r.wire != model.wire()
            })
        {
            *replay = None;
            reasoning.clear();
        }
    }
    let mut fork = crate::hidden_fork::branch(author, &since, handoff).ok()?;
    // A `history: latest` helper resumes its own conversation or not at all.
    if command && !model.command_resumes(&fork) {
        return None;
    }
    // What the provider caches is what was sent: compare the bytes after every
    // send-time transformation (an inserted user message, legacy tool fields,
    // a saved Gemini body rewritten whole).
    let sent = |r: &PreparedRequest| model.http_body(&*history::ending_with_input(r).ok()?).ok();
    let (last, first) = (sent(author)?, sent(&fork)?);
    if last.len() < 2 || !first.starts_with(&last[..last.len() - 2]) {
        return None;
    }
    // Anthropic: a changed tool_choice invalidates its messages cache tier,
    // which is nearly all of the input, so the choice stays and a tool call
    // rejects the draft instead. Elsewhere the choice is not in the prompt.
    if model.wire() != ProviderType::Anthropic {
        fork.refuse_tool_calls().ok()?;
    }
    fork.kind = "compaction".into();
    // The transcript draft is the fallback: retry once at most.
    fork.fallback_ready = true;
    fork.retry_limit = 1;
    // The output limit is the author's, already in the prefix.
    let max_output_tokens = checkpoint.config.max_output_tokens.unwrap_or(8192);
    let used = state.context_used(fork.input_estimate).0;
    let bytes = model.http_body(&fork).ok()?.len() as u64;
    if state
        .control
        .effective_window_for(model)
        .is_some_and(|window| used.saturating_add(max_output_tokens) >= window)
        || bytes > state.control.request_limits.get(&model.id())
    {
        return None;
    }
    Some((fork, max_output_tokens, bytes))
}
