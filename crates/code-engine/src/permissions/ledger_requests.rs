//! What the user sees of the approval ledger and decides about it: the entries of
//! every level, revoking one, and the requests only they can confirm.
use crate::{
    Control, LedgerChange, LedgerEntry, LedgerRequest, Session,
    approval_ledger::{self as ledger, Action, Kind, Level, STORED_PERMISSIONS},
    schema::{EngineError, EngineEvent, HistoryEvent},
};
use serde_json::json;
use std::collections::BTreeSet;

impl Control {
    /// Records a change of the session's ledger, and tells the front ends which
    /// requests opened or closed. Unattended, nobody can confirm one: each that
    /// opens is declined. The caller holds the store's turn
    /// ([`ledger::Store::one_at_a_time`]).
    pub(super) fn ledger_change(&self, change: LedgerChange) -> Result<(), EngineError> {
        let open = self.open_requests();
        self.commit("root", HistoryEvent::ApprovalLedger { change })?;
        self.changed.notify_waiters();
        self.forget_withdrawn();
        let now = self.journal.lock().unwrap().ledger_requests();
        self.closed(&open, &now);
        let opened: Vec<LedgerRequest> =
            now.into_iter().filter(|r| !open.contains(&r.id)).collect();
        self.emit(EngineEvent::LedgerChanged { error: None });
        for request in opened {
            if self.unattended() {
                self.answer_ledger_request(&request.id, false)?;
            } else {
                self.emit(EngineEvent::LedgerRequest { request });
            }
        }
        Ok(())
    }
    /// Tells the front ends which of `open` are no longer among `now`.
    fn closed(&self, open: &BTreeSet<String>, now: &[LedgerRequest]) {
        for id in open.iter().filter(|id| !now.iter().any(|r| &r.id == *id)) {
            self.emit(EngineEvent::LedgerRequestClosed { id: id.clone() });
        }
    }
    /// Stored rules from messages whose words stopped counting forget them.
    fn forget_withdrawn(&self) {
        let mut gone = vec![];
        let mut journal = self.journal.lock().unwrap();
        journal.forget_withdrawn(|messages| gone = messages.to_vec());
        drop(journal);
        if gone.is_empty() {
            return;
        }
        // The files are written without the journal held: a load holds the
        // store's lock, then takes the journal.
        // Not marked: handed out again next time, and the user is told.
        if let Err(error) = self.ledger_store.forget(&gone) {
            self.journal.lock().unwrap().withdrawn_again(gone);
            self.emit(EngineEvent::LedgerChanged {
                error: Some(format!(
                    "words the user withdrew are still kept with a project or global rule: {error}"
                )),
            });
        }
    }
    fn open_requests(&self) -> BTreeSet<String> {
        let journal = self.journal.lock().unwrap();
        journal
            .ledger_requests()
            .into_iter()
            .map(|r| r.id)
            .collect()
    }
    /// Loads the project and global rules if their files changed. A level that
    /// cannot be read is shown to the user, and no review relies on the ledger.
    pub(crate) fn refresh_ledger_levels(&self) {
        let mut changed = None;
        let open = self.open_requests();
        self.ledger_store.load(|levels| {
            changed = self.journal.lock().unwrap().set_ledger_levels(levels);
        });
        if let Some(error) = changed {
            let error = error
                .map(|e| format!("{e}. Fix or remove that file; until then safety reviews fail."));
            let now = self.journal.lock().unwrap().ledger_requests();
            self.closed(&open, &now);
            self.forget_withdrawn();
            self.changed.notify_waiters();
            self.emit(EngineEvent::LedgerChanged { error });
        }
    }
    /// Declines every open request: the session became unattended.
    pub(crate) fn refuse_ledger_requests(&self) {
        for id in self.open_requests() {
            let _ = self.resolve_ledger_request(&id, false);
        }
    }
    /// Answers the request `id`. A request that can no longer be carried out
    /// closes as declined, and the error says why.
    pub(crate) fn resolve_ledger_request(
        &self,
        id: &str,
        approve: bool,
    ) -> Result<(), EngineError> {
        self.ledger_store
            .one_at_a_time(|| self.answer_ledger_request(id, approve))
    }
    /// [`Self::resolve_ledger_request`], in the store's turn.
    fn answer_ledger_request(&self, id: &str, approve: bool) -> Result<(), EngineError> {
        self.refresh_ledger_levels();
        let request = self.journal.lock().unwrap().ledger_request(id);
        let request = request.ok_or_else(|| EngineError::bad("no such approval ledger request"))?;
        let done = match approve {
            // Nobody is there who could have approved it.
            true if self.unattended() => Err(
                "the session is unattended: nobody can confirm a change of the approval ledger"
                    .into(),
            ),
            true => self.carry_out(&request),
            false => Ok(None),
        };
        let (kept, note) = match done {
            Ok(kept) => (kept, None),
            Err(note) => (None, Some(note)),
        };
        self.ledger_change(LedgerChange::Resolved {
            request: id.into(),
            approved: approve && note.is_none(),
            note: note.clone(),
            kept,
        })?;
        self.refresh_ledger_levels();
        match note {
            Some(note) => Err(EngineError::bad(note)),
            None => Ok(()),
        }
    }
    /// Makes the change `request` asks for at its level; for an elevation, the id
    /// of the rule kept.
    fn carry_out(&self, request: &LedgerRequest) -> Result<Option<String>, String> {
        let session_entry = || {
            let journal = self.journal.lock().unwrap();
            let entry = request
                .entry
                .as_deref()
                .and_then(|id| journal.session_rule(id));
            entry.ok_or("the session rule ended meanwhile".to_owned())
        };
        let level = request.level;
        let changed_meanwhile = || format!("the {} rule changed meanwhile", level.name());
        // Its words no longer count here already: nor do they where it is kept.
        let withdrawn = {
            let journal = self.journal.lock().unwrap();
            journal.withdrawn_message(&request.source.message)
        };
        // A stored rule never lifts a restriction: that holds for one session.
        let kept = |kind: Kind, summary: &str| {
            let mut source = request.source.clone();
            source.typed = Some(clipped(&request.typed));
            source.withdrawn = withdrawn;
            LedgerEntry::new(level, kind, summary, source)
        };
        match request.action {
            Action::Lift => {
                let entry = session_entry()?;
                if entry.awaiting.as_deref() != Some(request.id.as_str()) {
                    return Err("the session rule changed meanwhile".into());
                }
                Ok(None)
            }
            Action::Elevate => {
                let entry = session_entry()?;
                self.ledger_store.change(level, |entries| {
                    // Kept already, by an approval whose answer was not recorded,
                    // or in a fork: the same rule is not kept twice.
                    let same = entries.iter().find(|e| {
                        e.live()
                            && e.kind == entry.kind
                            && e.summary == entry.summary
                            && (&e.source.session, &e.source.message)
                                == (&request.source.session, &request.source.message)
                    });
                    if let Some(same) = same {
                        return Ok(Some(same.id.clone()));
                    }
                    stale(entries, request)?;
                    let permissions = entries.iter().filter(|e| e.allows()).count();
                    if entry.kind == Kind::Permission && permissions >= STORED_PERMISSIONS {
                        return Err(format!(
                            "the {} ledger already holds {STORED_PERMISSIONS} permissions: revoke one to keep another",
                            level.name()
                        ));
                    }
                    let stored = kept(entry.kind, &entry.summary);
                    let id = stored.id.clone();
                    entries.push(stored);
                    Ok(Some(id))
                })
            }
            Action::Update => self.ledger_store.change(level, |entries| {
                stale(entries, request)?;
                let target = request.target.as_deref().unwrap_or_default();
                let old = entries.iter().find(|e| e.id == target && e.live());
                let kind = old.ok_or_else(changed_meanwhile)?.kind;
                ledger::end_stored(entries, target, "updated")?;
                let mut entry = kept(kind, &request.summary);
                entry.updated_from = Some(target.into());
                entries.push(entry);
                Ok(None)
            }),
            Action::Remove => self.ledger_store.change(level, |entries| {
                let target = request.target.as_deref().unwrap_or_default();
                ledger::end_stored(entries, target, "removed at the user's word").map(|()| None)
            }),
        }
    }
}
impl Control {
    /// Whether `path` lies in Cockpit Code's data directory.
    pub(crate) fn holds_data(&self, path: &std::path::Path) -> bool {
        let canonical = |p: &std::path::Path| {
            p.ancestors().find_map(|a| {
                crate::paths::existing(a)
                    .ok()
                    .map(|c| c.join(p.strip_prefix(a).unwrap_or(p)))
            })
        };
        let data = canonical(&self.data_dir);
        path.starts_with(&self.data_dir)
            || canonical(path)
                .zip(data)
                .is_some_and(|(p, d)| p.starts_with(d))
    }
    /// A message of the user's that the ledger links, for a review that asks:
    /// as the ledger shows it, and only where `links` has it.
    pub(crate) fn linked_message(
        &self,
        arguments: &serde_json::Value,
        links: &BTreeSet<(String, String)>,
    ) -> String {
        let (Some(session), Some(message)) =
            (arguments["session"].as_str(), arguments["message"].as_str())
        else {
            return json!({"error":"session and message are required"}).to_string();
        };
        if !links.contains(&(session.to_owned(), message.to_owned())) {
            return json!({"error":"only a message that an approvalLedger entry shown to this review links to can be read"}).to_string();
        }
        let text = self.journal.lock().unwrap().linked_words(session, message);
        let Some(text) = text else {
            return json!({"available":false,"text":"not available"}).to_string();
        };
        let (shown, cut) = ledger::clip(&text);
        let truncated = cut || shown.ends_with(ledger::marks::CLIPPED);
        json!({"available":true,"text":shown,"truncated":truncated,
            "note":"This only explains the approvalLedger entry that links to it: it allows nothing beyond that entry."})
        .to_string()
    }
}
/// A permission to keep or change at a level that holds a restriction the
/// verifier was never shown: the user is asked anew, so it is checked.
fn stale(entries: &[LedgerEntry], request: &LedgerRequest) -> Result<(), String> {
    let unchecked = entries
        .iter()
        .any(|e| e.live() && e.kind == Kind::Restriction && !request.checked.contains(&e.id));
    if request.kind == Kind::Permission && unchecked {
        return Err(format!(
            "the {} rules hold a restriction this was never checked against: say it again, so it is",
            request.level.name()
        ));
    }
    Ok(())
}
/// What the user typed, as a stored rule keeps it.
fn clipped(typed: &str) -> String {
    let (text, cut) = ledger::clip(typed);
    if cut {
        format!("{text}{}", ledger::marks::CLIPPED)
    } else {
        text.into()
    }
}
impl Session {
    /// The rules of every level, oldest first, with those that ended: the
    /// session's, then the project's and the global ones.
    pub fn approval_ledger(&self) -> Vec<LedgerEntry> {
        self.control.refresh_ledger_levels();
        self.control.journal.lock().unwrap().approvals()
    }
    /// Why the project or global rules cannot be used, if they cannot.
    pub fn approval_ledger_error(&self) -> Option<String> {
        self.control.refresh_ledger_levels();
        self.control.journal.lock().unwrap().ledger_error()
    }
    /// The files that keep the project's and the global rules, unless those levels
    /// are off (see [`Self::approval_ledger_error`]).
    pub fn approval_ledger_files(&self) -> (std::path::PathBuf, std::path::PathBuf) {
        self.control.ledger_store.paths()
    }
    /// Why no project or global rule can be kept from this session, if none can.
    pub fn approval_ledger_read_only(&self) -> Option<String> {
        self.control.ledger_store.read_only().map(str::to_owned)
    }
    /// Ends a rule of any level, from the next review on. The user's word needs no
    /// check.
    pub fn revoke_approval(&self, id: &str) -> Result<(), EngineError> {
        self.control.check_owner()?;
        let control = &self.control;
        control.ledger_store.one_at_a_time(|| {
            let all = self.approval_ledger();
            let Some(entry) = all.iter().find(|e| e.id == id && e.live()).cloned() else {
                // Kept at a broader level meanwhile: that is the rule to revoke.
                let kept = all.iter().find(|e| e.id == id).and_then(|e| e.kept.clone());
                return Err(EngineError::bad(match kept {
                    Some(kept) => {
                        format!("it is now kept at a broader level: revoke rule {kept} there")
                    }
                    None => "no such approval, or it already ended".into(),
                }));
            };
            if entry.level != Level::Session {
                let revoked = control.ledger_store.change(entry.level, |entries| {
                    ledger::end_stored(entries, id, ledger::REVOKED)
                });
                revoked.map_err(EngineError::bad)?;
                control.refresh_ledger_levels();
            }
            control.ledger_change(LedgerChange::Revoke {
                entry: Box::new(entry),
            })
        })
    }
    /// The requests waiting for the user's confirmation.
    pub fn pending_ledger_requests(&self) -> Vec<LedgerRequest> {
        self.control.journal.lock().unwrap().ledger_requests()
    }
    /// Approves or declines a request. Until approved, nothing it asks for holds
    /// beyond this session, and a permission that lifts a broader restriction
    /// allows nothing.
    pub fn resolve_ledger_request(&self, id: &str, approve: bool) -> Result<(), EngineError> {
        self.control.check_owner()?;
        self.control.resolve_ledger_request(id, approve)
    }
}
