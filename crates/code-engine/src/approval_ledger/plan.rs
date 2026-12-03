//! What the engine makes of the writer's proposals: it sorts each into safer or
//! less safe, has the verifier check the less safe, applies what may be applied
//! and asks the user for the rest.
use super::{
    Action, Kind, LedgerEntry, LedgerRequest, Level, Lifted, Origin, Proposal, Source, Step,
    verifier::{Check, Checked, Verdict},
};
use crate::user_words::UserWords;

/// Which way a change moves what is allowed.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum Direction {
    Safer,
    LessSafe,
}
/// The engine's sorting, from the change and the kind of rule it is about.
pub(crate) fn direction(proposal: &Proposal, target: Option<Kind>) -> Direction {
    match proposal {
        Proposal::Add {
            kind: Kind::Restriction,
            elevate: None,
            ..
        } => Direction::Safer,
        Proposal::Remove { .. } if target == Some(Kind::Permission) => Direction::Safer,
        // A permission, a lifted restriction, a changed rule (free text cannot be
        // compared) and any rule made to last.
        _ => Direction::LessSafe,
    }
}
/// The rule a proposal is about.
fn target<'a>(proposal: &Proposal, live: &[&'a LedgerEntry]) -> Option<&'a LedgerEntry> {
    match proposal {
        Proposal::Update { id, .. } | Proposal::Remove { id, .. } => {
            live.iter().find(|e| &e.id == id).copied()
        }
        Proposal::Add { .. } => None,
    }
}
/// The proposals the verifier checks, numbered from 1 in the writer's order.
pub(crate) fn checks<'a>(proposals: &[Proposal], live: &[&'a LedgerEntry]) -> Vec<Check<'a>> {
    let numbered = proposals.iter().enumerate();
    numbered
        .filter_map(|(i, p)| {
            let current = target(p, live);
            let less = direction(p, current.map(|e| e.kind)) == Direction::LessSafe;
            less.then(|| Check {
                n: i + 1,
                change: p.record(),
                current,
            })
        })
        .collect()
}
/// The live project and global restrictions a permission could lift.
pub(crate) fn restrictions<'a>(live: &[&'a LedgerEntry]) -> Vec<&'a LedgerEntry> {
    let broader = live.iter().filter(|e| e.level != Level::Session);
    broader
        .filter(|e| e.kind == Kind::Restriction)
        .copied()
        .collect()
}
/// The ledger as it would be if every proposal were taken.
pub(crate) fn after(
    proposals: &[Proposal],
    live: &[&LedgerEntry],
    source: &Source,
) -> Vec<LedgerEntry> {
    let mut after: Vec<LedgerEntry> = live.iter().map(|e| (*e).clone()).collect();
    for proposal in proposals {
        match proposal {
            Proposal::Add {
                kind,
                summary,
                elevate,
                ..
            } => {
                let level = elevate.unwrap_or(Level::Session);
                after.push(LedgerEntry::new(level, *kind, summary, source.clone()));
            }
            Proposal::Update { id, summary, .. } => {
                if let Some(entry) = after.iter_mut().find(|e| &e.id == id) {
                    entry.summary = summary.clone();
                }
            }
            Proposal::Remove { id, .. } => after.retain(|e| &e.id != id),
        }
    }
    after
}
/// What the engine makes of a message.
pub(crate) struct Settled {
    /// For the journal, in order.
    pub steps: Vec<Step>,
    /// Project and global permissions to remove at once: that only allows less.
    pub stored: Vec<(Level, String)>,
}
/// Settles the proposals for `words` of `session`, given the live rules they were
/// written against and what the verifier found, or why it found nothing.
pub(crate) fn settle(
    words: &UserWords,
    session: &str,
    proposals: &[Proposal],
    live: &[&LedgerEntry],
    checked: Result<&Checked, &str>,
) -> Settled {
    let source = Source::of(words, session);
    let mut settled = Settled {
        steps: vec![],
        stored: vec![],
    };
    // Why the ledger may miss a limit the words set.
    let mut gap = match checked {
        Ok(checked) => checked.gap.clone(),
        Err(why) => Some(format!("not verified: {why}")),
    };
    let verdict = |n: usize| -> Result<&Verdict, String> {
        match checked {
            Ok(checked) => checked.verdicts.get(&n).ok_or("no verdict".into()),
            Err(why) => Err(why.into()),
        }
    };
    let ask = |action, level, entry: &LedgerEntry, lifts: Vec<Lifted>| LedgerRequest {
        id: uuid::Uuid::new_v4().to_string(),
        action,
        level,
        kind: entry.kind,
        summary: entry.summary.clone(),
        old_summary: None,
        entry: Some(entry.id.clone()),
        target: None,
        lifts,
        stays: vec![],
        typed: words.text.clone(),
        source: source.clone(),
        checked: restrictions(live).iter().map(|e| e.id.clone()).collect(),
        once: entry.once,
    };
    for (i, proposal) in proposals.iter().enumerate() {
        let current = target(proposal, live);
        let steps = &mut settled.steps;
        let mut dropped = |why: String| {
            steps.push(Step::Dropped {
                change: proposal.record(),
                reason: why,
            })
        };
        // A change the verifier did not accept, and why.
        let accepted = match direction(proposal, current.map(|e| e.kind)) {
            Direction::Safer => None,
            Direction::LessSafe => Some(match verdict(i + 1) {
                Ok(v) if v.accept => Ok(lifted(&v.lifts, live)),
                Ok(v) => Err(format!("the verifier rejected it: {}", v.reason)),
                Err(why) => Err(format!("not verified: {why}")),
            }),
        };
        match (proposal, current, accepted) {
            (
                Proposal::Add {
                    kind: Kind::Restriction,
                    summary,
                    elevate,
                    ..
                },
                _,
                accepted,
            ) => {
                // What it rules out holds at once; only keeping it needs the checks.
                let entry =
                    LedgerEntry::new(Level::Session, Kind::Restriction, summary, source.clone());
                settled.steps.push(Step::Add {
                    entry: entry.clone(),
                });
                match (elevate, accepted) {
                    (Some(level), Some(Ok(_))) => settled.steps.push(Step::Request {
                        request: ask(Action::Elevate, *level, &entry, vec![]),
                    }),
                    (Some(_), Some(Err(why))) => settled.steps.push(Step::Dropped {
                        change: proposal.record(),
                        reason: format!("kept for this session only: {why}"),
                    }),
                    _ => {}
                }
            }
            (
                Proposal::Add {
                    kind: Kind::Permission,
                    summary,
                    once,
                    elevate,
                },
                _,
                Some(Ok(lifts)),
            ) => {
                let mut entry =
                    LedgerEntry::new(Level::Session, Kind::Permission, summary, source.clone());
                entry.once = *once;
                let (requests, refused) = raise(&mut entry, *elevate, lifts, &ask);
                settled.steps.push(Step::Add { entry });
                settled.steps.extend(
                    requests
                        .into_iter()
                        .map(|request| Step::Request { request }),
                );
                settled.steps.extend(refused.map(|reason| Step::Dropped {
                    change: proposal.record(),
                    reason,
                }));
            }
            (
                Proposal::Update {
                    id,
                    summary,
                    elevate,
                },
                Some(old),
                Some(Ok(lifts)),
            ) => {
                let lifts = if old.kind == Kind::Permission {
                    lifts
                } else {
                    vec![]
                };
                if old.level == Level::Session {
                    let mut entry =
                        LedgerEntry::new(Level::Session, old.kind, summary, source.clone());
                    entry.once = old.once;
                    entry.updated_from = Some(id.clone());
                    let (requests, refused) = raise(&mut entry, *elevate, lifts, &ask);
                    settled.steps.push(Step::Update {
                        id: id.clone(),
                        entry,
                    });
                    settled.steps.extend(
                        requests
                            .into_iter()
                            .map(|request| Step::Request { request }),
                    );
                    settled.steps.extend(refused.map(|reason| Step::Dropped {
                        change: proposal.record(),
                        reason,
                    }));
                } else if let Some(reason) = overrides(&lifts, old.level) {
                    dropped(reason);
                } else {
                    // A stored rule never carries a lift: what it contradicts stays.
                    let mut request = ask(Action::Update, old.level, old, vec![]);
                    request.summary = summary.clone();
                    request.old_summary = Some(old.summary.clone());
                    request.stays = lifts;
                    (request.entry, request.target) = (None, Some(id.clone()));
                    settled.steps.push(Step::Request { request });
                }
            }
            (Proposal::Remove { id, reason }, Some(old), accepted) => {
                let removed = Step::Remove {
                    id: id.clone(),
                    level: old.level,
                    reason: reason.clone(),
                };
                match (old.level, accepted) {
                    (Level::Session, None | Some(Ok(_))) => settled.steps.push(removed),
                    (level, None) => {
                        settled.stored.push((level, id.clone()));
                        settled.steps.push(removed);
                    }
                    (level, Some(Ok(_))) => {
                        let mut request = ask(Action::Remove, level, old, vec![]);
                        (request.entry, request.target) = (None, Some(id.clone()));
                        settled.steps.push(Step::Request { request });
                    }
                    (_, Some(Err(why))) => dropped(why),
                }
            }
            (Proposal::Update { .. }, _, accepted) => {
                dropped(match accepted {
                    Some(Err(why)) => why,
                    _ => "the rule it changes ended meanwhile".into(),
                });
            }
            (_, _, Some(Err(why))) => dropped(why),
            (_, _, _) => dropped("the rule it changes ended meanwhile".into()),
        }
    }
    // The verifier checked the ledger as if every change were made: where one
    // is not, or waits for the user, what it said may be missing.
    let unmade = settled.steps.iter().any(|s| match s {
        Step::Dropped { .. } => true,
        Step::Request { request } => request.action != Action::Elevate,
        _ => false,
    });
    if unmade {
        gap.get_or_insert_with(|| "a change was not made, or waits for the user".into());
    }
    if let Some(reason) = gap {
        settled.steps.push(fallback(words, session, reason));
    }
    settled
}
/// The user's words kept whole, as a session restriction: whatever the ledger may
/// miss of them still holds.
pub(super) fn fallback(words: &UserWords, session: &str, reason: String) -> Step {
    let entry = LedgerEntry::verbatim(words, session, Origin::Coverage { reason });
    Step::Add { entry }
}
/// The requests that let `entry` lift `lifts` for this session and raise it to
/// `elevate`, and why it is not raised, if it is not. Until the lift is approved,
/// it allows nothing. A raised rule never carries a lift: that holds for this
/// session only.
fn raise(
    entry: &mut LedgerEntry,
    elevate: Option<Level>,
    lifts: Vec<Lifted>,
    ask: &impl Fn(Action, Level, &LedgerEntry, Vec<Lifted>) -> LedgerRequest,
) -> (Vec<LedgerRequest>, Option<String>) {
    let mut requests = vec![];
    let mut refused = None;
    match elevate.map(|level| (level, overrides(&lifts, level))) {
        Some((_, Some(why))) => refused = Some(why),
        Some((level, None)) => {
            let mut elevated = ask(Action::Elevate, level, entry, vec![]);
            elevated.stays = lifts.clone();
            requests.push(elevated);
        }
        None => {}
    }
    if !lifts.is_empty() {
        let lift = ask(Action::Lift, Level::Session, entry, lifts);
        entry.awaiting = Some(lift.id.clone());
        requests.insert(0, lift);
    }
    (requests, refused)
}
/// Why a rule kept at `level` may not be, if it contradicts a restriction at that
/// level: within a level the newer rule wins, so it would override what the user
/// only lifted for this session, if at all. One of another level stays in force.
fn overrides(lifts: &[Lifted], level: Level) -> Option<String> {
    let standing = lifts.iter().find(|l| l.level == level)?;
    Some(format!(
        "not kept at the {} level: it contradicts the {} restriction \"{}\"; lift that for this session, or remove it first",
        level.name(),
        standing.level.name(),
        standing.summary
    ))
}
/// The restrictions `ids` names, as a request shows them.
fn lifted(ids: &[String], live: &[&LedgerEntry]) -> Vec<Lifted> {
    let named = live.iter().filter(|e| ids.contains(&e.id));
    named
        .map(|e| Lifted {
            id: e.id.clone(),
            level: e.level,
            summary: e.summary.clone(),
            typed: e.source.typed.clone(),
        })
        .collect()
}
#[cfg(test)]
#[path = "tests/plan.rs"]
mod tests;
