//! What the user allowed or ruled out, as short rules at three levels: this
//! session, this project, and every project. A small call to the safety model,
//! the writer, reads each message the user typed, and only that, and proposes
//! changes; the engine sorts them, has a second call, the verifier, check every
//! one that could allow more, and alone writes the ledgers. Safety reviews read
//! them. No agent can.
mod context;
mod legacy;
mod plan;
mod session;
mod store;
mod verifier;
mod writer;
mod writing;

pub(crate) use context::{LedgerError, PROMPT, links};
pub(crate) use session::{Ledger, REVOKED, Shown};
pub(crate) use store::{Levels, Store, end as end_stored};
pub(crate) use verifier::{Checked, VERIFIER};
pub(crate) use writer::{Proposal, WRITER};
pub(crate) use writing::Writing;
/// How a message of the user's is marked where it is shown.
pub(crate) mod marks {
    /// Stands for a message whose words no longer count.
    pub(crate) const WITHDRAWN: &str =
        "[no longer applies: a rule from this message ended, so its words count for nothing]";
    /// Marks a message kept whole because it could not be written.
    pub(crate) const UNREAD: &str = "[not written into the approval ledger: it allows nothing]";
    /// Marks a message kept whole because the ledger may miss what it says.
    pub(crate) const KEPT_WHOLE: &str =
        "[kept whole in the approval ledger as a restriction: it allows nothing by itself]";
    /// Marks a message that allowed something for one time.
    pub(crate) const ONCE: &str = "[for one time only]";
    /// Marks one whose one-time permission an action used.
    pub(crate) const USED: &str = "[for one time only, used]";
    /// Marks a message whose permission waits for the user to lift a restriction.
    pub(crate) const AWAITING: &str = "[asks to lift a standing project or global restriction: until the user confirms, that restriction holds and these words allow nothing against it]";
    /// Ends a message cut short.
    pub(crate) const CLIPPED: &str = "\n[truncated]";
}
/// `text` cut to what a review may read of it, and whether it was cut.
pub(crate) fn clip(text: &str) -> (&str, bool) {
    if text.len() <= READ_MESSAGE {
        return (text, false);
    }
    let mut end = READ_MESSAGE;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    (&text[..end], true)
}

use crate::user_words::UserWords;
use serde::{Deserialize, Serialize};

/// Where a rule holds.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[serde(rename_all = "snake_case")]
pub enum Level {
    /// This session only.
    Session,
    /// Every session in this project.
    Project,
    /// Every session anywhere.
    Global,
}
impl Level {
    pub fn name(self) -> &'static str {
        match self {
            Self::Session => "session",
            Self::Project => "project",
            Self::Global => "global",
        }
    }
}
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    Permission,
    Restriction,
}
/// The user's message a rule came from.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Source {
    /// Project and global rules outlive the session.
    pub session: String,
    /// The journal event that delivered it.
    pub message: String,
    pub sequence: u64,
    /// The agent it was sent to.
    pub agent: String,
    pub time: String,
    /// What the user typed, kept with project and global rules, which outlive the
    /// session's journal.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub typed: Option<String>,
    /// A rule from the message ended or was withdrawn: its words count for
    /// nothing, and no review may read them. They are still shown to the user.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub withdrawn: bool,
}
impl Source {
    pub(crate) fn of(words: &UserWords, session: &str) -> Self {
        Self {
            session: session.into(),
            message: words.message.clone(),
            sequence: words.sequence,
            agent: words.agent.clone(),
            time: words.time.clone(),
            typed: None,
            withdrawn: false,
        }
    }
}
/// How a rule came to be.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Origin {
    /// The writer's summary, checked by the engine.
    #[default]
    Writer,
    /// The message could not be summarized: it is kept whole, as a restriction.
    Unread { reason: String },
    /// The verifier did not confirm that the summaries keep every limit the
    /// message set: the message is kept whole too, as a restriction.
    Coverage { reason: String },
    /// A passage of the message, word for word, from a session that predates rules.
    Quoted,
}
/// One rule.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct LedgerEntry {
    pub id: String,
    pub level: Level,
    /// Set by the writer; it never changes.
    pub kind: Kind,
    /// The writer's own words, or the user's where the entry is kept verbatim.
    pub summary: String,
    /// A permission for one action, until the user writes to the agent again.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub once: bool,
    pub source: Source,
    pub created: String,
    /// The entry this one replaced.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub updated_from: Option<String>,
    /// Why it no longer applies.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ended: Option<String>,
    /// The tool of the action that used a one-time permission.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub used: Option<String>,
    #[serde(default)]
    pub origin: Origin,
    /// The restrictions of broader levels this permission lifts: the user
    /// confirmed each.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub lifts: Vec<String>,
    /// The confirmation request it waits for: it would lift a restriction of a
    /// broader level, and allows nothing until the user approves.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub awaiting: Option<String>,
    /// A session rule kept at a broader level: the id of the stored copy. When
    /// that ends, wherever it is ended, so does this.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kept: Option<String>,
}
impl LedgerEntry {
    pub(crate) fn new(level: Level, kind: Kind, summary: &str, source: Source) -> Self {
        Self {
            id: uuid::Uuid::new_v4().to_string(),
            level,
            kind,
            summary: summary.into(),
            once: false,
            source,
            created: now(),
            updated_from: None,
            ended: None,
            used: None,
            origin: Origin::Writer,
            lifts: vec![],
            awaiting: None,
            kept: None,
        }
    }
    /// The user's words kept whole, as a session restriction.
    pub(crate) fn verbatim(words: &UserWords, session: &str, origin: Origin) -> Self {
        Self {
            origin,
            ..Self::new(
                Level::Session,
                Kind::Restriction,
                &words.text,
                Source::of(words, session),
            )
        }
    }
    pub fn live(&self) -> bool {
        self.ended.is_none()
    }
    /// A live permission that allows something now.
    pub fn allows(&self) -> bool {
        self.kind == Kind::Permission && self.live() && self.awaiting.is_none()
    }
    /// It keeps the user's words whole.
    pub fn verbatim_words(&self) -> bool {
        matches!(self.origin, Origin::Unread { .. } | Origin::Coverage { .. })
    }
}
/// What a confirmation request asks the user.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Action {
    /// Keep a session rule at the project or global level.
    Elevate,
    /// Let a session permission lift restrictions of broader levels.
    Lift,
    /// Change a project or global rule.
    Update,
    /// Remove a project or global restriction.
    Remove,
}
/// A restriction a permission would lift.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Lifted {
    pub id: String,
    pub level: Level,
    pub summary: String,
    /// What the user typed where they set it, if it is known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub typed: Option<String>,
}
/// A change only the user can confirm.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct LedgerRequest {
    pub id: String,
    pub action: Action,
    /// The level the rule would hold at.
    pub level: Level,
    pub kind: Kind,
    /// The rule as it would be.
    pub summary: String,
    /// For an update: the rule as it is.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub old_summary: Option<String>,
    /// The session entry it is about: the one to raise, or the one that lifts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub entry: Option<String>,
    /// The project or global entry to change or remove.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub lifts: Vec<Lifted>,
    /// For a rule to keep: restrictions it contradicts, which stay in force, as
    /// a kept rule never lifts one.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub stays: Vec<Lifted>,
    /// What the user typed, where they asked for it.
    pub typed: String,
    pub source: Source,
    /// The restrictions the verifier was shown: one kept at its level that is not
    /// among them was never checked against it.
    #[serde(default)]
    pub checked: Vec<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub once: bool,
}
/// One step of what the engine made of a message.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum Step {
    /// A new session entry, or the record of one added at another level.
    Add { entry: LedgerEntry },
    /// The session entry `id` is replaced by `entry`.
    Update { id: String, entry: LedgerEntry },
    /// The entry `id` of `level` ends.
    Remove {
        id: String,
        level: Level,
        reason: String,
    },
    /// A request for the user's confirmation opens.
    Request { request: LedgerRequest },
    /// A proposed change the engine did not take, and why.
    Dropped {
        change: serde_json::Value,
        reason: String,
    },
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum LedgerChange {
    /// Sessions from before rules: what the user's message `message` allowed and
    /// ruled out, as passages of it.
    Read {
        message: String,
        entries: Vec<legacy::Entry>,
    },
    /// Sessions from before rules: a message could not be read.
    Unread { entry: legacy::Entry },
    /// Sessions from before rules: the user ended the entry `id`, the passage
    /// `quote` said to `agent`.
    Revoked {
        id: String,
        #[serde(default)]
        restriction: bool,
        #[serde(default)]
        quote: String,
        #[serde(default)]
        agent: String,
    },
    /// One action of `agent`, with `tool`, used the one-time permissions `ids`.
    Used {
        ids: Vec<String>,
        agent: String,
        tool: String,
    },
    /// What the engine made of the user's message `message`.
    Written { message: String, steps: Vec<Step> },
    /// The message could not be written: it is kept whole, and it ends what the
    /// session allowed before it, which it may have withdrawn.
    Unwritten { entry: LedgerEntry },
    /// The user ended `entry`, as it was then.
    Revoke { entry: Box<LedgerEntry> },
    /// The user answered the request `request`. `note`: why it could not be done;
    /// `kept`: the id of the rule stored for it.
    Resolved {
        request: String,
        approved: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        note: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        kept: Option<String>,
    },
}
/// The longest summary a writer may give.
pub(crate) const SUMMARY: usize = 300;
/// Live permissions kept per level; the oldest session ones end first.
pub(crate) const SESSION_PERMISSIONS: usize = 60;
pub(crate) const STORED_PERMISSIONS: usize = 100;
/// Ended entries kept per level.
pub(crate) const ENDED_KEPT: usize = 200;
/// The longest message the writer reads; a longer one is kept whole.
pub(crate) const MESSAGE: usize = 48 * 1024;
/// The most a review is shown of a message it asks for.
pub(crate) const READ_MESSAGE: usize = 8 * 1024;
/// The most one-time permissions a review is shown, and used ones it is reminded of.
pub(crate) const ONE_TIME_SHOWN: usize = 16;

pub(crate) fn now() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Micros, true)
}
/// A model's answer without a code fence around it.
pub(crate) fn unfenced(answer: &str) -> &str {
    answer
        .trim()
        .trim_start_matches("```json")
        .trim_start_matches("```")
        .trim_end_matches("```")
        .trim()
}
