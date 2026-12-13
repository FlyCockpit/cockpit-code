//! One message on its way into the ledger: what the writer is asked and answers,
//! what the verifier is asked and answers, and what the engine makes of both.
use super::{
    LedgerChange, LedgerEntry, Level, MESSAGE, Origin, Proposal, Source, Step, plan,
    verifier::{self, Checked},
    writer,
};
use crate::user_words::UserWords;

pub(crate) struct Writing {
    words: UserWords,
    session: String,
    /// The live rules of every level when it started.
    live: Vec<LedgerEntry>,
    /// What the writer proposed, once it did.
    proposals: Option<Vec<Proposal>>,
}
impl Writing {
    /// The models read what the user typed whole: a message is written once, and
    /// what it allows ends if the user revoked a permission after sending it,
    /// while what it rules out must never be lost.
    pub fn new(words: &UserWords, session: &str, live: Vec<LedgerEntry>) -> Self {
        Self {
            words: words.clone(),
            session: session.into(),
            live,
            proposals: None,
        }
    }
    /// The message cannot be written: it is kept whole, as a restriction.
    pub fn unwritten(words: &UserWords, session: &str, reason: String) -> LedgerChange {
        let entry = LedgerEntry::verbatim(words, session, Origin::Unread { reason });
        LedgerChange::Unwritten {
            entry: Box::new(entry),
        }
    }
    /// Too long for the writer to read: it is kept whole.
    pub fn too_long(&self) -> Option<LedgerChange> {
        let long = self.words.text.len() > MESSAGE;
        long.then(|| Self::unwritten(&self.words, &self.session, "it is too long to write".into()))
    }
    fn live(&self) -> Vec<&LedgerEntry> {
        self.live.iter().collect()
    }
    /// What the writer proposed, if it already did.
    pub fn proposed(mut self, proposals: Option<Vec<Proposal>>) -> Self {
        self.proposals = proposals;
        self
    }
    pub fn has_proposals(&self) -> bool {
        self.proposals.is_some()
    }
    /// The writer's request.
    pub fn writer(&self) -> String {
        let w = &self.words;
        writer::request(&w.text, &w.message, &w.agent, &w.time, &self.live())
    }
    /// What the writer's answer proposes.
    pub fn propose(&self, answer: &str) -> Result<Vec<Proposal>, &'static str> {
        writer::answer(answer, &self.live())
    }
    fn written_proposals(&self) -> &[Proposal] {
        self.proposals.as_deref().unwrap_or_default()
    }
    /// The verifier's request: every less-safe proposal, the broader restrictions
    /// a permission could lift, and the ledger as it would be after.
    pub fn verifier(&self) -> String {
        let live = self.live();
        let proposals = self.written_proposals();
        let source = Source::of(&self.words, &self.session);
        let after = plan::after(proposals, &live, &source);
        let checks = plan::checks(proposals, &live);
        verifier::request(
            &self.words.text,
            &checks,
            &plan::restrictions(&live),
            &after,
        )
    }
    /// Takes the verifier's answer.
    pub fn verified(&self, answer: &str) -> Result<Checked, &'static str> {
        let live = self.live();
        let checks = plan::checks(self.written_proposals(), &live);
        verifier::answer(answer, &checks, &plan::restrictions(&live))
    }
    /// What the engine makes of the message, given what the verifier found, or
    /// why it found nothing, against the rules `live` now. `remove` ends a project
    /// or global permission the user's words removed: that only allows less, and
    /// needs no one's confirmation.
    pub fn settle(
        &self,
        checked: Result<&Checked, &str>,
        live: &[LedgerEntry],
        mut remove: impl FnMut(Level, &str) -> Result<(), String>,
    ) -> LedgerChange {
        // The verifier judged the rules as they were when the message was written:
        // if they changed since, nothing it accepted is taken.
        let changed = live != self.live.as_slice();
        let checked = if changed {
            Err("the rules changed while the message was checked")
        } else {
            checked
        };
        let live: Vec<&LedgerEntry> = live.iter().collect();
        let proposals = self.written_proposals();
        let settled = plan::settle(&self.words, &self.session, proposals, &live, checked);
        let mut steps = settled.steps;
        let covered = |steps: &[Step]| {
            steps.iter().any(|s| matches!(s, Step::Add { entry } if matches!(entry.origin, Origin::Coverage { .. })))
        };
        if changed && !covered(&steps) {
            let why = "the rules changed while the message was checked".to_owned();
            steps.push(plan::fallback(&self.words, &self.session, why));
        }
        for (level, id) in settled.stored {
            if let Err(why) = remove(level, &id) {
                // The permission stays: the user's words must still hold against it.
                if !covered(&steps) {
                    steps.push(plan::fallback(
                        &self.words,
                        &self.session,
                        format!("a removal could not be made: {why}"),
                    ));
                }
                for step in &mut steps {
                    if matches!(step, Step::Remove { id: removed, .. } if removed == &id) {
                        *step = Step::Dropped {
                            change: serde_json::json!({"op":"remove","id":id}),
                            reason: why.clone(),
                        };
                    }
                }
            }
        }
        LedgerChange::Written {
            message: self.words.message.clone(),
            steps,
        }
    }
}
#[cfg(test)]
#[path = "tests/writing.rs"]
mod tests;
