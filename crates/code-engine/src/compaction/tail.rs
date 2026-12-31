//! What a compaction keeps word for word: a recent stretch of the history
//! that starts where a provider accepts it, sized by what a request carries.
use crate::{injection, model, schema::*};
use serde_json::json;
use std::collections::BTreeSet;

/// Marks a request that an earlier compaction restated.
pub(super) const UNANSWERED: &str = "Latest unanswered";
/// Notices that the head of a new context states afresh.
const RESTATED: [&str; 7] = [
    "cwd: ",
    "Your current contract",
    "Open decisions made on the user's behalf",
    "Running background work:",
    "Authoritative write scope and unresolved requests:",
    "Context token budget:",
    "Root context is at ",
];

/// Size of a part of a request, as JSON.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) struct Size {
    pub tokens: u64,
    pub bytes: u64,
}
impl Size {
    pub(super) fn of(value: &impl serde::Serialize) -> Self {
        let bytes = serde_json::to_vec(value).unwrap_or_default();
        Self {
            tokens: model::count_tokens(&bytes),
            bytes: bytes.len() as u64,
        }
    }
    pub(super) fn plus(self, other: Self) -> Self {
        Self {
            tokens: self.tokens.saturating_add(other.tokens),
            bytes: self.bytes.saturating_add(other.bytes),
        }
    }
    pub(super) fn over(self, parts: u64) -> Self {
        Self {
            tokens: self.tokens / parts,
            bytes: self.bytes / parts,
        }
    }
    pub(super) fn max(self, other: Self) -> Self {
        Self {
            tokens: self.tokens.max(other.tokens),
            bytes: self.bytes.max(other.bytes),
        }
    }
    pub(super) fn min(self, other: Self) -> Self {
        Self {
            tokens: self.tokens.min(other.tokens),
            bytes: self.bytes.min(other.bytes),
        }
    }
    fn within(self, budget: Self) -> bool {
        self.tokens <= budget.tokens && self.bytes <= budget.bytes
    }
}

/// Whether a kept stretch repeats `event`. State records stay behind: the
/// journal has their latest values, and repeating them would restore old ones.
fn kept(event: &HistoryEvent) -> bool {
    match event {
        HistoryEvent::SystemReminder { text } => {
            let text = injection::body(text).unwrap_or(text);
            !RESTATED.iter().any(|prefix| text.starts_with(prefix))
        }
        HistoryEvent::User { .. }
        | HistoryEvent::Assistant { .. }
        | HistoryEvent::ToolCall { .. }
        | HistoryEvent::ToolResult { .. }
        | HistoryEvent::ToolMedia { .. }
        | HistoryEvent::ScriptCall { .. }
        | HistoryEvent::SkillSuggestion { .. }
        | HistoryEvent::GuidanceSelected { .. }
        | HistoryEvent::Message { .. } => true,
        _ => false,
    }
}
/// What `event` adds to a request; nothing for one that is never sent.
fn size(event: &HistoryEvent) -> Size {
    match event {
        HistoryEvent::Assistant {
            text,
            reasoning,
            tool_calls,
            replay,
            ..
        } => {
            // A provider gets one of the two forms.
            let plain = Size::of(&(text, reasoning, tool_calls));
            replay
                .as_ref()
                .map_or(plain, |native| plain.max(Size::of(&native.items)))
        }
        HistoryEvent::ToolResult {
            id,
            output,
            details,
            ..
        } => Size::of(&(id, output, &details.media)),
        HistoryEvent::SkillSuggestion { suggestion } => Size::of(&suggestion.frame),
        HistoryEvent::User { .. }
        | HistoryEvent::ToolMedia { .. }
        | HistoryEvent::SystemReminder { .. }
            if kept(event) =>
        {
            Size::of(event)
        }
        _ => Size::default(),
    }
}
pub(super) fn total(history: &[HistoryEvent]) -> Size {
    history
        .iter()
        .fold(Size::default(), |sum, event| sum.plus(size(event)))
}

/// Where the kept stretch starts: the earliest user message within the budget
/// that has a reply after it, else the earliest assistant message. A stretch
/// with a tool result whose call is not in it is never chosen.
pub(crate) fn tail_start(history: &[HistoryEvent], tokens: u64, bytes: u64) -> usize {
    let budget = Size { tokens, bytes };
    let mut spent = Size::default();
    // Results whose call is further back. Ids may repeat between replies, so
    // each result belongs to the nearest call before it.
    let mut open = BTreeSet::new();
    let (mut exchange, mut step) = (None, None);
    // The prompt is recorded where a conversation begins. It counts there:
    // keeping a short conversation whole would leave little to compact.
    let begins = history
        .iter()
        .position(|event| matches!(event, HistoryEvent::PromptContext { .. }));
    for (index, event) in history.iter().enumerate().rev() {
        spent = spent.plus(if begins == Some(index) {
            Size::of(event)
        } else {
            size(event)
        });
        if !spent.within(budget) {
            break;
        }
        match event {
            HistoryEvent::ToolResult { id, .. } | HistoryEvent::ToolMedia { id, .. } => {
                open.insert(id.as_str());
            }
            HistoryEvent::Assistant { tool_calls, .. } => {
                for call in tool_calls {
                    open.remove(call.id.as_str());
                }
                if open.is_empty() {
                    step = Some(index);
                }
            }
            HistoryEvent::User { .. } if step.is_some() && open.is_empty() => {
                exchange = Some(index);
            }
            _ => {}
        }
    }
    exchange.or(step).unwrap_or(history.len())
}

/// `text` with its middle left out, so that it stays within `limit`; `None`
/// if it is already. `pointer` says where all of it is.
fn excerpt(text: &str, limit: Size, pointer: &str) -> Option<String> {
    // A byte takes up to six in JSON, and a token at least one: most need no tokenizer.
    let fits = |text: &str| {
        text.len() as u64 * 6 + 2 <= limit.tokens.min(limit.bytes) || Size::of(&text).within(limit)
    };
    if fits(text) {
        return None;
    }
    let mut keep = (text.len() as u64)
        .min(limit.bytes)
        .min(limit.tokens.saturating_mul(8)) as usize;
    loop {
        let head = text.floor_char_boundary(keep / 4 * 3);
        let tail = text.ceil_char_boundary(text.len() - keep / 4);
        let short = format!(
            "{}\n[{} of {} bytes left out here to save context; {pointer}]\n{}",
            &text[..head],
            tail - head,
            text.len(),
            &text[tail..]
        );
        if keep < 4 || fits(&short) {
            return Some(short);
        }
        keep = keep / 4 * 3;
    }
}
fn pointer(names: &crate::tool_names::Names, context: u32, kind: &str, query: &str) -> String {
    let query =
        json!({"action":"query","agent":"self","context":context,"kinds":[kind],"query":query});
    names.rewrite(&format!(
        "all of it is in earlier context {context}: use `history` {query}"
    ))
}

/// A copy of `history` in which every tool result above `limit` is an excerpt.
/// Its id, status and media stay. `context` holds the originals.
pub(super) fn shortened(
    history: &[HistoryEvent],
    limit: Size,
    names: &crate::tool_names::Names,
    context: u32,
) -> Vec<HistoryEvent> {
    let mut copy = history.to_vec();
    for event in &mut copy {
        if let HistoryEvent::ToolResult { id, output, .. } = event
            && let Some(short) = excerpt(output, limit, &pointer(names, context, "tool_result", id))
        {
            *output = short;
        }
    }
    copy
}

/// The kept copy of `history[start..]`.
pub(super) fn copy(history: &[HistoryEvent], start: usize) -> Vec<HistoryEvent> {
    history[start..]
        .iter()
        .filter(|event| kept(event))
        .cloned()
        .map(|event| match event {
            // The new context wraps notices again.
            HistoryEvent::SystemReminder { text } => HistoryEvent::SystemReminder {
                text: injection::body(&text).unwrap_or(&text).to_owned(),
            },
            event => event,
        })
        .collect()
}
pub(super) fn steps(events: &[HistoryEvent]) -> usize {
    events
        .iter()
        .filter(|event| matches!(event, HistoryEvent::Assistant { .. }))
        .count()
}

/// The request that `agent` has not finished answering.
pub(super) fn unanswered(history: &[HistoryEvent], agent: &str) -> Option<usize> {
    let at = history.iter().rposition(|event| match event {
        HistoryEvent::User { .. } => true,
        HistoryEvent::SystemReminder { text } => injection::body(text)
            .unwrap_or(text)
            .starts_with(UNANSWERED),
        HistoryEvent::Message { to, .. } => to == agent,
        _ => false,
    })?;
    let answered = history[at + 1..].iter().any(|event| {
        matches!(event, HistoryEvent::Assistant { tool_calls, status, .. }
            if tool_calls.is_empty()
                && matches!(status, CompletionStatus::EndTurn | CompletionStatus::Refusal | CompletionStatus::Filtered))
    });
    (!answered).then_some(at)
}
/// An unanswered request as the new context states it, within `limit`.
pub(super) fn restated(
    request: &HistoryEvent,
    limit: Size,
    names: &crate::tool_names::Names,
    context: u32,
) -> HistoryEvent {
    let short = |text: &str, kind: &str| {
        excerpt(text, limit, &pointer(names, context, kind, "")).unwrap_or_else(|| text.to_owned())
    };
    match request {
        HistoryEvent::Message { from, text, .. } => HistoryEvent::SystemReminder {
            text: format!(
                "{UNANSWERED} message from {from} (continue from the summary; do not repeat completed steps): {}",
                short(text, "message")
            ),
        },
        HistoryEvent::User { text, attachments } if !attachments.is_empty() => HistoryEvent::User {
            text: short(text, "user"),
            attachments: attachments.clone(),
        },
        HistoryEvent::User { text, .. } => HistoryEvent::SystemReminder {
            text: format!(
                "{UNANSWERED} user request (continue from the summary; do not repeat completed steps): {}",
                short(text, "user")
            ),
        },
        HistoryEvent::SystemReminder { text } => HistoryEvent::SystemReminder {
            text: short(injection::body(text).unwrap_or(text), "system_reminder"),
        },
        event => event.clone(),
    }
}
