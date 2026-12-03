//! Entries of sessions from before rules: passages of the user's messages, word
//! for word. They are read on and shown as session rules, the passage as summary.
use super::{Kind, LedgerEntry, Level, Origin, Source};
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Entry {
    id: String,
    restriction: bool,
    #[serde(default)]
    unread: Option<String>,
    /// Why a passage named as a permission gave none.
    #[serde(default)]
    dropped: Option<String>,
    quote: String,
    message: String,
    sequence: u64,
    agent: String,
    time: String,
    #[serde(default)]
    ended: Option<String>,
    #[serde(default)]
    once: bool,
    #[serde(default)]
    used: Option<String>,
}
impl Entry {
    /// As a session entry of `session`; `None` for a permission that never gave
    /// any. A one-time permission was recorded as dropped, and stays usable.
    pub(super) fn rule(&self, session: &str) -> Option<LedgerEntry> {
        // Named for one time but not usable: it allows nothing, and its message
        // stays marked as for one time.
        let one_time = self.dropped.as_deref() == Some("for one time");
        if !self.restriction && self.dropped.is_some() && !one_time {
            return None;
        }
        let kind = if self.restriction {
            Kind::Restriction
        } else {
            Kind::Permission
        };
        let source = Source {
            session: session.into(),
            message: self.message.clone(),
            sequence: self.sequence,
            agent: self.agent.clone(),
            time: self.time.clone(),
            typed: None,
            withdrawn: false,
        };
        let unusable = one_time && !self.once && !self.restriction;
        Some(LedgerEntry {
            id: self.id.clone(),
            once: self.once || unusable,
            created: self.time.clone(),
            ended: match (&self.ended, unusable) {
                (None, true) => Some("for one time, and no action may use it".into()),
                (ended, _) => ended.clone(),
            },
            used: self.used.clone(),
            origin: match &self.unread {
                Some(reason) => Origin::Unread {
                    reason: reason.clone(),
                },
                None => Origin::Quoted,
            },
            ..LedgerEntry::new(Level::Session, kind, &self.quote, source)
        })
    }
}
/// The longest passage the old reader numbered.
const PASSAGE: usize = 800;
/// `text` split as the old reader split a message into passages: at blank lines,
/// and long paragraphs at whitespace into parts of at most [`PASSAGE`] characters.
pub(super) fn passages(text: &str) -> Vec<&str> {
    let mut out = Vec::new();
    for paragraph in paragraphs(text) {
        let mut rest = paragraph;
        while let Some((limit, _)) = rest.char_indices().nth(PASSAGE) {
            let cut = rest[..limit].rfind(char::is_whitespace);
            let (part, tail) = rest.split_at(cut.filter(|at| *at > 0).unwrap_or(limit));
            out.push(part);
            rest = tail.trim_start();
        }
        if !rest.is_empty() {
            out.push(rest);
        }
    }
    out
}
/// `text` split at lines with nothing but white space.
fn paragraphs(text: &str) -> Vec<&str> {
    let (mut out, mut start, mut at) = (Vec::new(), None, 0);
    for line in text.split_inclusive('\n') {
        if line.trim().is_empty() {
            if let Some(from) = start.take() {
                out.push(text[from..at].trim());
            }
        } else {
            start.get_or_insert(at);
        }
        at += line.len();
    }
    if let Some(from) = start {
        out.push(text[from..].trim());
    }
    out
}
#[cfg(test)]
pub(super) fn entry(json: serde_json::Value) -> Entry {
    serde_json::from_value(json).unwrap()
}
