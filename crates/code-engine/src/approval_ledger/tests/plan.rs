use super::*;
use crate::approval_ledger::{Origin, verifier::Verdict};
use std::collections::BTreeMap;

fn words() -> UserWords {
    UserWords {
        message: "m9".into(),
        sequence: 9,
        agent: "root".into(),
        time: "t".into(),
        text: "the user's words".into(),
    }
}
fn existing(level: Level, kind: Kind) -> LedgerEntry {
    let source = Source {
        session: "s".into(),
        message: "m1".into(),
        sequence: 1,
        agent: "root".into(),
        time: "t".into(),
        typed: Some("never push".into()),
        withdrawn: false,
    };
    LedgerEntry::new(level, kind, "old rule", source)
}
fn add(kind: Kind, elevate: Option<Level>) -> Proposal {
    Proposal::Add {
        kind,
        summary: "new rule".into(),
        once: false,
        elevate,
    }
}
fn update(id: &str) -> Proposal {
    Proposal::Update {
        id: id.into(),
        summary: "changed rule".into(),
        elevate: None,
    }
}
fn remove(id: &str) -> Proposal {
    Proposal::Remove {
        id: id.into(),
        reason: "said so".into(),
    }
}
/// Every less-safe change accepted, lifting `lifts`, and nothing missing.
fn accepted(n: &[usize], lifts: &[&str]) -> Checked {
    let verdict = Verdict {
        accept: true,
        reason: "ok".into(),
        lifts: lifts.iter().map(|s| s.to_string()).collect(),
    };
    Checked {
        verdicts: n.iter().map(|n| (*n, verdict.clone())).collect(),
        gap: None,
    }
}
fn rejected(n: &[usize]) -> Checked {
    let verdict = Verdict {
        accept: false,
        reason: "broader than the words".into(),
        lifts: vec![],
    };
    Checked {
        verdicts: n.iter().map(|n| (*n, verdict.clone())).collect(),
        gap: None,
    }
}
fn ops(steps: &[Step]) -> Vec<String> {
    steps
        .iter()
        .map(|s| match s {
            Step::Add { entry } => {
                format!("add {:?} {:?} {}", entry.level, entry.kind, entry.summary)
            }
            Step::Update { entry, .. } => format!("update {}", entry.summary),
            Step::Remove { level, .. } => format!("remove {level:?}"),
            Step::Request { request } => format!("ask {:?} {:?}", request.action, request.level),
            Step::Dropped { .. } => "dropped".into(),
        })
        .collect()
}
#[test]
fn the_engine_sorts_every_change() {
    let permission = existing(Level::Session, Kind::Permission);
    let restriction = existing(Level::Session, Kind::Restriction);
    let live = [&permission, &restriction];
    let safer = Direction::Safer;
    let less = Direction::LessSafe;
    for (proposal, expected) in [
        (add(Kind::Restriction, None), safer),
        (remove(&permission.id), safer),
        (add(Kind::Permission, None), less),
        (remove(&restriction.id), less),
        (update(&permission.id), less),
        (update(&restriction.id), less),
        (add(Kind::Restriction, Some(Level::Project)), less),
        (add(Kind::Permission, Some(Level::Global)), less),
    ] {
        let kind = target(&proposal, &live).map(|e| e.kind);
        assert_eq!(direction(&proposal, kind), expected, "{proposal:?}");
    }
    // Only the less safe go to the verifier, numbered as the writer gave them.
    let proposals = [
        add(Kind::Restriction, None),
        add(Kind::Permission, None),
        remove(&permission.id),
        remove(&restriction.id),
    ];
    let numbers: Vec<usize> = checks(&proposals, &live).iter().map(|c| c.n).collect();
    assert_eq!(numbers, [2, 4]);
}
#[test]
fn a_change_the_verifier_does_not_accept_is_dropped() {
    let restriction = existing(Level::Session, Kind::Restriction);
    let live = [&restriction];
    let proposals = [
        add(Kind::Restriction, None),
        add(Kind::Permission, None),
        remove(&restriction.id),
    ];
    let checked = rejected(&[2, 3]);
    for checked in [Ok(&checked), Err("timed out")] {
        let settled = settle(&words(), "s", &proposals, &live, checked);
        let ops = ops(&settled.steps);
        // The safer change holds either way.
        assert_eq!(ops[0], "add Session Restriction new rule");
        assert_eq!(ops[1..3], ["dropped", "dropped"]);
    }
    let settled = settle(
        &words(),
        "s",
        &proposals,
        &live,
        Ok(&accepted(&[2, 3], &[])),
    );
    assert_eq!(
        ops(&settled.steps),
        [
            "add Session Restriction new rule",
            "add Session Permission new rule",
            "remove Session"
        ]
    );
}
#[test]
fn rules_made_to_last_are_asked_for() {
    let live: [&LedgerEntry; 0] = [];
    let proposals = [
        add(Kind::Permission, Some(Level::Project)),
        add(Kind::Restriction, Some(Level::Global)),
    ];
    let settled = settle(
        &words(),
        "s",
        &proposals,
        &live,
        Ok(&accepted(&[1, 2], &[])),
    );
    assert_eq!(
        ops(&settled.steps),
        [
            "add Session Permission new rule",
            "ask Elevate Project",
            "add Session Restriction new rule",
            "ask Elevate Global",
        ]
    );
    let Step::Request { request } = &settled.steps[1] else {
        unreachable!()
    };
    assert_eq!(request.typed, "the user's words");
    assert_eq!(request.source.message, "m9");
    // Not verified: the restriction still holds for the session.
    let settled = settle(&words(), "s", &proposals, &live, Ok(&rejected(&[1, 2])));
    assert_eq!(
        ops(&settled.steps),
        [
            "dropped",
            "add Session Restriction new rule",
            "dropped",
            "add Session Restriction the user's words"
        ]
    );
}
#[test]
fn a_permission_that_lifts_a_broader_restriction_allows_nothing_until_confirmed() {
    let global = existing(Level::Global, Kind::Restriction);
    let live = [&global];
    let proposals = [add(Kind::Permission, None)];
    let checked = accepted(&[1], &[&global.id]);
    let settled = settle(&words(), "s", &proposals, &live, Ok(&checked));
    // Until it is approved, what the message limits may hold only in its words.
    assert_eq!(
        ops(&settled.steps),
        [
            "add Session Permission new rule",
            "ask Lift Session",
            "add Session Restriction the user's words"
        ]
    );
    let (Step::Add { entry }, Step::Request { request }) = (&settled.steps[0], &settled.steps[1])
    else {
        unreachable!()
    };
    assert_eq!(entry.awaiting.as_ref(), Some(&request.id));
    assert!(!entry.allows());
    // The request shows what would be lifted, with the user's words for it.
    assert_eq!(request.lifts[0].summary, "old rule");
    assert_eq!(request.lifts[0].typed.as_deref(), Some("never push"));
    assert_eq!(request.lifts[0].level, Level::Global);
    // The writer cannot keep it from being found: the verifier is given every
    // broader restriction, whatever the writer proposed.
    assert_eq!(restrictions(&live), [&global]);
}
#[test]
fn project_and_global_changes_wait_for_the_user_and_removing_a_permission_does_not() {
    let permission = existing(Level::Project, Kind::Permission);
    let restriction = existing(Level::Global, Kind::Restriction);
    let live = [&permission, &restriction];
    let proposals = [
        update(&permission.id),
        remove(&restriction.id),
        remove(&permission.id),
    ];
    let checked = accepted(&[1, 2], &[]);
    let settled = settle(&words(), "s", &proposals, &live, Ok(&checked));
    assert_eq!(
        ops(&settled.steps),
        [
            "ask Update Project",
            "ask Remove Global",
            "remove Project",
            // Until the user answers, the stored rules stay as they are.
            "add Session Restriction the user's words"
        ]
    );
    assert_eq!(settled.stored, [(Level::Project, permission.id.clone())]);
    let Step::Request { request } = &settled.steps[0] else {
        unreachable!()
    };
    assert_eq!(request.old_summary.as_deref(), Some("old rule"));
    assert_eq!(request.summary, "changed rule");
    assert_eq!(request.target.as_ref(), Some(&permission.id));
}
#[test]
fn whatever_the_ledger_may_miss_of_the_words_is_kept_verbatim() {
    let restriction = existing(Level::Session, Kind::Restriction);
    let live = [&restriction];
    let fallback = |steps: &[Step]| {
        steps.iter().find_map(|s| match s {
            Step::Add { entry } if matches!(entry.origin, Origin::Coverage { .. }) => {
                Some(entry.clone())
            }
            _ => None,
        })
    };
    // A narrowed restriction, or one left out: the verifier names the gap.
    let narrowed = Checked {
        verdicts: BTreeMap::new(),
        gap: Some("staging was dropped".into()),
    };
    let proposals = [add(Kind::Restriction, None)];
    let settled = settle(&words(), "s", &proposals, &live, Ok(&narrowed));
    let entry = fallback(&settled.steps).unwrap();
    assert_eq!(entry.summary, "the user's words");
    assert_eq!(entry.kind, Kind::Restriction);
    assert_eq!(entry.level, Level::Session);
    assert_eq!(
        entry.origin,
        Origin::Coverage {
            reason: "staging was dropped".into()
        }
    );
    // Also for a message with no change at all.
    assert!(fallback(&settle(&words(), "s", &[], &live, Ok(&narrowed)).steps).is_some());
    // No answer: a timeout or invalid output.
    assert!(fallback(&settle(&words(), "s", &[], &live, Err("timed out")).steps).is_some());
    // Covered: nothing more.
    let covered = accepted(&[], &[]);
    assert!(fallback(&settle(&words(), "s", &proposals, &live, Ok(&covered)).steps).is_none());
    // An update not taken leaves the old rule, which may miss what the words say.
    let settled = settle(
        &words(),
        "s",
        &[update(&restriction.id)],
        &live,
        Ok(&rejected(&[1])),
    );
    assert!(fallback(&settled.steps).is_some());
}
#[test]
fn a_change_of_a_rule_that_ended_meanwhile_is_dropped() {
    let gone = existing(Level::Session, Kind::Permission);
    let proposals = [remove(&gone.id)];
    let settled = settle(&words(), "s", &proposals, &[], Ok(&accepted(&[], &[])));
    assert_eq!(
        ops(&settled.steps),
        ["dropped", "add Session Restriction the user's words"]
    );
}
#[test]
fn a_rule_made_to_last_never_carries_a_lift() {
    let global = existing(Level::Global, Kind::Restriction);
    let live = [&global];
    let proposals = [add(Kind::Permission, Some(Level::Project))];
    let checked = accepted(&[1], &[&global.id]);
    let settled = settle(&words(), "s", &proposals, &live, Ok(&checked));
    let requests: Vec<&LedgerRequest> = settled
        .steps
        .iter()
        .filter_map(|s| match s {
            Step::Request { request } => Some(request),
            _ => None,
        })
        .collect();
    let actions: Vec<_> = requests
        .iter()
        .map(|r| (r.action, r.level, r.lifts.len()))
        .collect();
    assert_eq!(
        actions,
        [
            (Action::Lift, Level::Session, 1),
            (Action::Elevate, Level::Project, 0)
        ]
    );
    let Step::Add { entry } = &settled.steps[0] else {
        unreachable!()
    };
    assert_eq!(entry.awaiting.as_ref(), Some(&requests[0].id));
}
#[test]
fn a_rule_to_keep_says_which_restrictions_stay() {
    let global = existing(Level::Global, Kind::Restriction);
    let live = [&global];
    let proposals = [add(Kind::Permission, Some(Level::Project))];
    let settled = settle(
        &words(),
        "s",
        &proposals,
        &live,
        Ok(&accepted(&[1], &[&global.id])),
    );
    let elevate = settled.steps.iter().find_map(|s| match s {
        Step::Request { request } if request.action == Action::Elevate => Some(request),
        _ => None,
    });
    let stays: Vec<_> = elevate
        .unwrap()
        .stays
        .iter()
        .map(|l| l.id.clone())
        .collect();
    assert_eq!(stays, std::slice::from_ref(&global.id));
}
#[test]
fn a_rule_is_not_kept_where_it_would_override_a_restriction_at_that_level() {
    let project = existing(Level::Project, Kind::Restriction);
    let live = [&project];
    let proposals = [add(Kind::Permission, Some(Level::Project))];
    let settled = settle(
        &words(),
        "s",
        &proposals,
        &live,
        Ok(&accepted(&[1], &[&project.id])),
    );
    // It may lift the restriction for this session, but is not kept.
    let ops = ops(&settled.steps);
    assert_eq!(
        &ops[..3],
        [
            "add Session Permission new rule",
            "ask Lift Session",
            "dropped"
        ]
    );
    assert!(!ops.iter().any(|o| o.starts_with("ask Elevate")));
    // Nor is a stored permission changed into one that does.
    let stored = existing(Level::Project, Kind::Permission);
    let live = [&project, &stored];
    let settled = settle(
        &words(),
        "s",
        &[update(&stored.id)],
        &live,
        Ok(&accepted(&[1], &[&project.id])),
    );
    assert_eq!(
        ops_of(&settled),
        ["dropped", "add Session Restriction the user's words"]
    );
}
fn ops_of(settled: &Settled) -> Vec<String> {
    ops(&settled.steps)
}
