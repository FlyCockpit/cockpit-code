use super::*;
use crate::approval_ledger::{Lifted, Origin, Source, legacy, store::Stored};
use serde_json::json;

pub(super) fn words(text: &str, sequence: u64) -> UserWords {
    UserWords {
        message: format!("m{sequence}"),
        sequence,
        agent: "root".into(),
        time: "t".into(),
        text: text.into(),
    }
}
fn rule(kind: Kind, summary: &str, sequence: u64) -> LedgerEntry {
    LedgerEntry::new(
        Level::Session,
        kind,
        summary,
        Source::of(&words(summary, sequence), "s"),
    )
}
fn write(ledger: &mut Ledger, sequence: u64, steps: Vec<Step>) {
    let words = words("x", sequence);
    ledger.said(&words);
    let change = LedgerChange::Written {
        message: words.message,
        steps,
    };
    ledger.apply(&change, (sequence, "s"), "s");
}
fn add(ledger: &mut Ledger, kind: Kind, summary: &str, sequence: u64) -> String {
    let entry = rule(kind, summary, sequence);
    let id = entry.id.clone();
    write(ledger, sequence, vec![Step::Add { entry }]);
    id
}
fn live(ledger: &Ledger) -> Vec<String> {
    ledger.live().map(|e| e.summary.clone()).collect()
}

#[test]
fn a_message_is_written_once() {
    let mut ledger = Ledger::default();
    let entry = rule(Kind::Permission, "push to dev", 1);
    let change = LedgerChange::Written {
        message: "m1".into(),
        steps: vec![Step::Add { entry }],
    };
    ledger.said(&words("x", 1));
    assert!(ledger.next().is_some());
    ledger.apply(&change, (2, "s"), "s");
    ledger.apply(&change, (3, "s"), "s");
    assert!(ledger.next().is_none());
    assert_eq!(live(&ledger), ["push to dev"]);
}
#[test]
fn updates_and_removals_end_the_old_rule_and_its_words() {
    let mut ledger = Ledger::default();
    let id = add(&mut ledger, Kind::Permission, "push to dev", 1);
    let mut entry = rule(Kind::Permission, "push to dev and main", 2);
    entry.updated_from = Some(id.clone());
    let new = entry.id.clone();
    write(
        &mut ledger,
        2,
        vec![Step::Update {
            id: id.clone(),
            entry,
        }],
    );
    assert_eq!(live(&ledger), ["push to dev and main"]);
    assert_eq!(ledger.entries[0].ended.as_deref(), Some("updated"));
    // What the user said there no longer counts as said.
    assert_eq!(ledger.shown("m1"), Shown::Withdrawn);
    assert_eq!(ledger.shown("m2"), Shown::Whole);
    let remove = Step::Remove {
        id: new,
        level: Level::Session,
        reason: "the user said stop".into(),
    };
    write(&mut ledger, 3, vec![remove]);
    assert!(live(&ledger).is_empty());
    // An update of a rule the user revoked meanwhile adds nothing.
    let kept = add(&mut ledger, Kind::Restriction, "never push", 4);
    ledger.apply(&revoke(&kept), (5, "s"), "s");
    let entry = rule(Kind::Restriction, "never push to main", 6);
    write(&mut ledger, 6, vec![Step::Update { id: kept, entry }]);
    assert!(live(&ledger).is_empty());
}
fn revoke(id: &str) -> LedgerChange {
    let mut entry = rule(Kind::Permission, "revoked", 0);
    entry.id = id.into();
    LedgerChange::Revoke {
        entry: Box::new(entry),
    }
}
#[test]
fn a_message_written_after_a_revocation_it_predates_allows_nothing() {
    let mut ledger = Ledger::default();
    let id = add(&mut ledger, Kind::Permission, "push", 1);
    // Sent at 2, revoked at 3, written at 4.
    ledger.said(&words("x", 2));
    ledger.apply(&revoke(&id), (3, "s"), "s");
    let entries = vec![
        Step::Add {
            entry: rule(Kind::Permission, "push", 2),
        },
        Step::Add {
            entry: rule(Kind::Restriction, "never to main", 2),
        },
    ];
    let change = LedgerChange::Written {
        message: "m2".into(),
        steps: entries,
    };
    ledger.apply(&change, (4, "s"), "s");
    assert_eq!(live(&ledger), ["never to main"]);
    assert_eq!(ledger.shown("m2"), Shown::Withdrawn);
    // A message sent after it counts again.
    add(&mut ledger, Kind::Permission, "push", 5);
    assert_eq!(live(&ledger), ["never to main", "push"]);
}
#[test]
fn an_unwritten_message_ends_what_was_allowed_before_it() {
    let mut ledger = Ledger::default();
    add(&mut ledger, Kind::Permission, "push", 1);
    add(&mut ledger, Kind::Restriction, "never to main", 2);
    let later = add(&mut ledger, Kind::Permission, "deploy", 9);
    let said = words("stop all that", 5);
    ledger.said(&said);
    let entry = LedgerEntry::verbatim(
        &said,
        "s",
        Origin::Unread {
            reason: "why".into(),
        },
    );
    ledger.apply(&LedgerChange::Unwritten { entry }, (10, "s"), "s");
    let summaries = live(&ledger);
    assert_eq!(summaries, ["never to main", "deploy", "stop all that"]);
    assert!(ledger.next().is_none());
    assert_eq!(ledger.shown("m5"), Shown::Unread);
    assert_eq!(ledger.shown("m1"), Shown::Withdrawn);
    assert!(ledger.entries.iter().any(|e| e.id == later && e.live()));
}
#[test]
fn standing_permissions_beyond_the_cap_end_oldest_first() {
    let mut ledger = Ledger::default();
    add(&mut ledger, Kind::Restriction, "never push", 1);
    for i in 0..SESSION_PERMISSIONS as u64 + 5 {
        add(&mut ledger, Kind::Permission, &format!("do {i}"), 2 + i);
    }
    let permissions = ledger.live().filter(|e| e.allows()).count();
    assert_eq!(permissions, SESSION_PERMISSIONS);
    assert_eq!(ledger.entries[5].ended.as_deref(), Some(EVICTED));
    assert!(ledger.entries[6].live());
    assert_eq!(ledger.shown("m6"), Shown::Withdrawn);
    assert!(live(&ledger).contains(&"never push".to_owned()));
}
#[test]
fn ended_entries_are_pruned_beyond_what_is_kept() {
    let mut ledger = Ledger::default();
    for i in 0..ENDED_KEPT as u64 + 20 {
        let id = add(
            &mut ledger,
            Kind::Restriction,
            &format!("never {i}"),
            1 + 2 * i,
        );
        ledger.apply(&revoke(&id), (2 + 2 * i, "s"), "s");
    }
    let ended = ledger.entries.iter().filter(|e| !e.live()).count();
    assert_eq!(ended, ENDED_KEPT);
    assert_eq!(ledger.entries[0].summary, "never 20");
    // A pruned entry's words still count for nothing.
    assert_eq!(ledger.shown("m1"), Shown::Withdrawn);
}
#[test]
fn a_one_time_permission_is_used_once() {
    let mut ledger = Ledger::default();
    let mut entry = rule(Kind::Permission, "read a.csv now", 1);
    entry.once = true;
    let id = entry.id.clone();
    write(&mut ledger, 1, vec![Step::Add { entry }]);
    assert_eq!(ledger.once_for("root").count(), 1);
    assert_eq!(ledger.once_for("child").count(), 0);
    assert!(ledger.standing().is_empty());
    assert_eq!(ledger.shown("m1"), Shown::Once { used: false });
    let used = LedgerChange::Used {
        ids: vec![id],
        agent: "root".into(),
        tool: "read".into(),
    };
    ledger.apply(&used, (2, "s"), "s");
    assert_eq!(ledger.once_for("root").count(), 0);
    assert_eq!(ledger.shown("m1"), Shown::Once { used: true });
    assert_eq!(ledger.used_by("root").count(), 1);
}
fn request(action: Action, entry: &LedgerEntry, lifts: Vec<Lifted>) -> LedgerRequest {
    LedgerRequest {
        id: uuid::Uuid::new_v4().to_string(),
        action,
        level: if action == Action::Lift {
            Level::Session
        } else {
            Level::Project
        },
        kind: entry.kind,
        summary: entry.summary.clone(),
        old_summary: None,
        entry: Some(entry.id.clone()),
        target: None,
        lifts,
        stays: vec![],
        typed: "always push".into(),
        source: entry.source.clone(),
        checked: vec![],
        once: false,
    }
}
fn resolved(request: &LedgerRequest, approved: bool) -> LedgerChange {
    LedgerChange::Resolved {
        request: request.id.clone(),
        approved,
        note: None,
        kept: approved.then(|| "kept".into()),
    }
}
#[test]
fn an_elevated_rule_holds_for_the_session_until_it_is_kept_at_its_level() {
    for approved in [true, false] {
        let mut ledger = Ledger::default();
        let entry = rule(Kind::Permission, "push to dev", 1);
        let asked = request(Action::Elevate, &entry, vec![]);
        let steps = vec![
            Step::Add {
                entry: entry.clone(),
            },
            Step::Request {
                request: asked.clone(),
            },
        ];
        write(&mut ledger, 1, steps);
        assert_eq!(ledger.requests().count(), 1);
        assert!(ledger.entries[0].allows());
        ledger.apply(&resolved(&asked, approved), (2, "s"), "s");
        assert_eq!(ledger.requests().count(), 0);
        let ended = ledger.entries[0].ended.as_deref();
        if approved {
            // The project entry carries it on; its words still count.
            assert_eq!(ended, Some("kept at the project level"));
            assert_eq!(ledger.shown("m1"), Shown::Whole);
        } else {
            assert_eq!(ended, None);
        }
    }
}
#[test]
fn a_permission_that_lifts_a_broader_restriction_waits_for_the_user() {
    let lifted = Lifted {
        id: "g1".into(),
        level: Level::Global,
        summary: "never push".into(),
        typed: None,
    };
    for approved in [true, false] {
        let mut ledger = Ledger::default();
        let mut entry = rule(Kind::Permission, "push to dev", 1);
        let asked = request(Action::Lift, &entry, vec![lifted.clone()]);
        entry.awaiting = Some(asked.id.clone());
        let steps = vec![
            Step::Add { entry },
            Step::Request {
                request: asked.clone(),
            },
        ];
        write(&mut ledger, 1, steps);
        assert!(!ledger.entries[0].allows());
        assert!(ledger.standing().is_empty());
        ledger.apply(&resolved(&asked, approved), (2, "s"), "s");
        let entry = &ledger.entries[0];
        assert_eq!(entry.allows(), approved);
        if approved {
            assert_eq!(entry.lifts, ["g1"]);
        } else {
            assert_eq!(entry.ended.as_deref(), Some(DECLINED));
            assert_eq!(ledger.shown("m1"), Shown::Withdrawn);
        }
    }
}
#[test]
fn revoking_a_rule_closes_its_request() {
    let mut ledger = Ledger::default();
    let entry = rule(Kind::Restriction, "never push", 1);
    let asked = request(Action::Elevate, &entry, vec![]);
    let id = entry.id.clone();
    write(
        &mut ledger,
        1,
        vec![Step::Add { entry }, Step::Request { request: asked }],
    );
    ledger.apply(&revoke(&id), (2, "s"), "s");
    assert_eq!(ledger.requests().count(), 0);
}
#[test]
fn project_and_global_rules_count_with_the_sessions() {
    let mut ledger = Ledger::default();
    let before = ledger.changes();
    let mut stored = rule(Kind::Permission, "run the tests", 1);
    stored.level = Level::Project;
    let levels = Levels {
        project: Stored {
            entries: vec![stored.clone()],
            error: None,
        },
        global: Stored::default(),
    };
    ledger.set_levels(levels.clone());
    assert_eq!(ledger.changes(), before + 1);
    ledger.set_levels(levels);
    assert_eq!(ledger.changes(), before + 1);
    assert_eq!(ledger.standing(), [stored.id.clone()]);
    // Stored rules keep verdicts from being shared too: one may name one file.
    assert!(ledger.speaks());
    let revoked = LedgerChange::Revoke {
        entry: Box::new(stored),
    };
    ledger.apply(&revoked, (2, "s"), "s");
    assert_eq!(ledger.shown("m1"), Shown::Withdrawn);
}
#[test]
fn an_old_journal_reads_as_session_rules() {
    let old = |json: serde_json::Value| legacy::entry(json);
    let base = json!({"message":"m1","sequence":1,"agent":"root","time":"t"});
    let with = |extra: serde_json::Value| {
        let mut entry = base.clone();
        entry
            .as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        old(entry)
    };
    let mut ledger = Ledger::default();
    ledger.said(&words("x", 1));
    let read = LedgerChange::Read {
        message: "m1".into(),
        entries: vec![
            with(json!({"id":"p","restriction":false,"quote":"You may push."})),
            with(json!({"id":"r","restriction":true,"quote":"Never to main."})),
            with(
                json!({"id":"o","restriction":false,"quote":"Push now.","dropped":"for one time","once":true}),
            ),
            with(
                json!({"id":"d","restriction":false,"quote":"Maybe deploy.","dropped":"a part of a long message"}),
            ),
        ],
    };
    // As it was journaled.
    let read: LedgerChange = serde_json::from_value(serde_json::to_value(&read).unwrap()).unwrap();
    ledger.apply(&read, (2, "old"), "old");
    let summaries: Vec<_> = ledger
        .entries
        .iter()
        .map(|e| (e.id.as_str(), e.kind, e.once))
        .collect();
    assert_eq!(
        summaries,
        [
            ("p", Kind::Permission, false),
            ("r", Kind::Restriction, false),
            ("o", Kind::Permission, true),
        ]
    );
    assert_eq!(ledger.entries[0].summary, "You may push.");
    assert_eq!(ledger.entries[0].origin, Origin::Quoted);
    assert_eq!(ledger.entries[0].source.session, "old");
    // An old revocation, with the fields it had.
    let revoked: LedgerChange = serde_json::from_value(
        json!({"type":"revoked","id":"p","restriction":false,"quote":"You may push.","agent":"root"}),
    )
    .unwrap();
    ledger.apply(&revoked, (3, "old"), "old");
    assert_eq!(ledger.entries[0].ended.as_deref(), Some(REVOKED));
    // An old unread message.
    ledger.said(&words("x", 4));
    let unread: LedgerChange = serde_json::from_value(json!({"type":"unread","entry":{"id":"u","restriction":true,"unread":"why","quote":"stop","message":"m4","sequence":4,"agent":"root","time":"t"}})).unwrap();
    ledger.apply(&unread, (5, "old"), "old");
    assert!(ledger.next().is_none());
    assert_eq!(ledger.shown("m4"), Shown::Unread);
    // It ended the one-time permission from before it.
    assert!(ledger.once_for("root").next().is_none());
}
#[test]
fn a_stored_rule_ended_elsewhere_withdraws_its_message_here() {
    let mut ledger = Ledger::default();
    let mut stored = rule(Kind::Permission, "push to main", 1);
    stored.level = Level::Project;
    let levels = |stored: &LedgerEntry| Levels {
        project: Stored {
            entries: vec![stored.clone()],
            error: None,
        },
        global: Stored::default(),
    };
    ledger.set_levels(levels(&stored));
    assert_eq!(ledger.shown("m1"), Shown::Whole);
    // Another session revoked it.
    stored.ended = Some(REVOKED.into());
    ledger.set_levels(levels(&stored));
    assert_eq!(ledger.shown("m1"), Shown::Withdrawn);
    let shown = ledger.context("root", &[]).unwrap();
    assert_eq!(shown["endedPermissions"], json!(["push to main"]));
}
#[test]
fn revoking_a_stored_permission_ends_what_older_unwritten_messages_allow() {
    let mut ledger = Ledger::default();
    let mut stored = rule(Kind::Permission, "push", 1);
    stored.level = Level::Global;
    ledger.said(&words("x", 2));
    let revoked = LedgerChange::Revoke {
        entry: Box::new(stored),
    };
    ledger.apply(&revoked, (3, "s"), "s");
    let change = LedgerChange::Written {
        message: "m2".into(),
        steps: vec![Step::Add {
            entry: rule(Kind::Permission, "push", 2),
        }],
    };
    ledger.apply(&change, (4, "s"), "s");
    assert!(live(&ledger).is_empty());
}
#[test]
fn an_old_revocation_ends_every_earlier_entry_with_its_words() {
    let old = |id: &str, sequence: u64, agent: &str, restriction: bool| {
        legacy::entry(
            json!({"id":id,"restriction":restriction,"quote":"You may push.","message":format!("m{sequence}"),
            "sequence":sequence,"agent":agent,"time":"t"}),
        )
    };
    let mut ledger = Ledger::default();
    for (n, entry) in [
        old("a", 1, "root", false),
        old("b", 2, "child", false),
        old("c", 3, "child", true),
        old("d", 4, "other", true),
    ]
    .into_iter()
    .enumerate()
    {
        let message = format!("m{}", n + 1);
        ledger.said(&words("x", n as u64 + 1));
        let read = LedgerChange::Read {
            message,
            entries: vec![entry],
        };
        ledger.apply(&read, (n as u64 + 1, "old"), "old");
    }
    let revoke = |id: &str, restriction: bool, agent: &str| -> LedgerChange {
        serde_json::from_value(json!({"type":"revoked","id":id,"restriction":restriction,"quote":"You may push.","agent":agent})).unwrap()
    };
    // A permission ends for every agent; a restriction for the agent it was said to.
    ledger.apply(&revoke("a", false, "root"), (10, "old"), "old");
    ledger.apply(&revoke("c", true, "child"), (11, "old"), "old");
    let left: Vec<&str> = ledger.live().map(|e| e.id.as_str()).collect();
    assert_eq!(left, ["d"]);
}
#[test]
fn a_used_one_time_permission_stays_marked_after_pruning() {
    let mut ledger = Ledger::default();
    let mut entry = rule(Kind::Permission, "push now", 1);
    entry.once = true;
    let id = entry.id.clone();
    write(&mut ledger, 1, vec![Step::Add { entry }]);
    let used = LedgerChange::Used {
        ids: vec![id],
        agent: "root".into(),
        tool: "shell".into(),
    };
    ledger.apply(&used, (2, "s"), "s");
    for i in 0..ENDED_KEPT as u64 + 5 {
        let id = add(&mut ledger, Kind::Restriction, "x", 3 + 2 * i);
        ledger.apply(&revoke(&id), (4 + 2 * i, "s"), "s");
    }
    assert!(!ledger.entries.iter().any(|e| e.once));
    assert_eq!(ledger.shown("m1"), Shown::Once { used: true });
}
#[test]
fn an_elevated_rule_that_lifts_keeps_its_session_copy() {
    let mut ledger = Ledger::default();
    let mut entry = rule(Kind::Permission, "push to dev", 1);
    let lifted = Lifted {
        id: "g".into(),
        level: Level::Global,
        summary: "never push".into(),
        typed: None,
    };
    let lift = request(Action::Lift, &entry, vec![lifted]);
    let elevate = request(Action::Elevate, &entry, vec![]);
    entry.awaiting = Some(lift.id.clone());
    let steps = vec![
        Step::Add { entry },
        Step::Request {
            request: lift.clone(),
        },
        Step::Request {
            request: elevate.clone(),
        },
    ];
    write(&mut ledger, 1, steps);
    ledger.apply(&resolved(&lift, true), (2, "s"), "s");
    ledger.apply(&resolved(&elevate, true), (3, "s"), "s");
    // The stored copy holds without the lift; this session keeps its own.
    let entry = &ledger.entries[0];
    assert!(entry.allows());
    assert_eq!(entry.lifts, ["g"]);
}
fn stored_levels(entries: Vec<LedgerEntry>) -> Levels {
    Levels {
        project: Stored {
            entries,
            error: None,
        },
        global: Stored::default(),
    }
}
/// A session rule from message m1 kept at the project level as `p`.
fn kept(lifting: bool) -> (Ledger, LedgerEntry) {
    let mut ledger = Ledger::default();
    let mut entry = rule(Kind::Permission, "push to dev", 1);
    if lifting {
        entry.lifts = vec!["g".into()];
    }
    let elevate = request(Action::Elevate, &entry, vec![]);
    let steps = vec![
        Step::Add { entry },
        Step::Request {
            request: elevate.clone(),
        },
    ];
    write(&mut ledger, 1, steps);
    let mut stored = rule(Kind::Permission, "push to dev", 1);
    stored.level = Level::Project;
    stored.id = "kept".into();
    ledger.set_levels(stored_levels(vec![stored.clone()]));
    ledger.apply(&resolved(&elevate, true), (2, "s"), "s");
    assert_eq!(ledger.entries[0].kept.as_deref(), Some("kept"));
    (ledger, stored)
}
#[test]
fn a_kept_rule_that_ends_or_is_pruned_away_withdraws_its_message() {
    for pruned in [false, true] {
        let (mut ledger, mut stored) = kept(false);
        assert_eq!(ledger.shown("m1"), Shown::Whole);
        stored.ended = Some(REVOKED.into());
        let entries = if pruned { vec![] } else { vec![stored] };
        assert!(ledger.set_levels(stored_levels(entries)).is_some());
        assert_eq!(ledger.shown("m1"), Shown::Withdrawn, "{pruned}");
    }
}
#[test]
fn a_session_copy_that_lifts_ends_with_its_kept_rule() {
    let (mut ledger, mut stored) = kept(true);
    assert!(ledger.entries[0].allows());
    stored.ended = Some(REVOKED.into());
    ledger.set_levels(stored_levels(vec![stored]));
    assert!(!ledger.entries[0].allows());
    assert_eq!(ledger.shown("m1"), Shown::Withdrawn);
    // Not while a level cannot be read: then nothing of it is known.
    let (mut ledger, _) = kept(true);
    let broken = Levels {
        project: Stored {
            entries: vec![],
            error: Some("corrupt".into()),
        },
        global: Stored::default(),
    };
    ledger.set_levels(broken);
    assert!(ledger.entries[0].allows());
}
#[test]
fn a_lift_approved_in_another_session_does_not_hold_in_a_fork() {
    let mut ledger = Ledger::default();
    let mut entry = rule(Kind::Permission, "push to dev", 1);
    let lifted = Lifted {
        id: "g".into(),
        level: Level::Global,
        summary: "never push".into(),
        typed: None,
    };
    let lift = request(Action::Lift, &entry, vec![lifted]);
    entry.awaiting = Some(lift.id.clone());
    let steps = vec![
        Step::Add { entry },
        Step::Request {
            request: lift.clone(),
        },
    ];
    write(&mut ledger, 1, steps);
    // Recorded in the session the fork copied.
    ledger.apply(&resolved(&lift, true), (2, "original"), "fork");
    assert!(!ledger.entries[0].allows());
    assert!(ledger.entries[0].lifts.is_empty());
}
#[test]
fn a_one_time_permission_ends_when_the_user_writes_again() {
    let mut ledger = Ledger::default();
    let mut entry = rule(Kind::Permission, "push now", 1);
    entry.once = true;
    write(&mut ledger, 1, vec![Step::Add { entry }]);
    let mut other = rule(Kind::Permission, "deploy now", 2);
    other.once = true;
    other.source.agent = "child".into();
    write(&mut ledger, 2, vec![Step::Add { entry: other }]);
    write(&mut ledger, 3, vec![]);
    let ended: Vec<_> = ledger.entries.iter().map(|e| e.live()).collect();
    // Said to root, which spoke again; the child's stays.
    assert_eq!(ended, [false, true]);
    assert_eq!(ledger.shown("m1"), Shown::Withdrawn);
}
#[test]
fn an_old_unusable_one_time_passage_allows_nothing_and_stays_marked() {
    let mut ledger = Ledger::default();
    ledger.said(&words("x", 1));
    let entry = legacy::entry(
        json!({"id":"o","restriction":false,"quote":"Push now.","dropped":"for one time",
        "once":false,"message":"m1","sequence":1,"agent":"root","time":"t"}),
    );
    let read = LedgerChange::Read {
        message: "m1".into(),
        entries: vec![entry],
    };
    ledger.apply(&read, (1, "old"), "old");
    assert_eq!(ledger.shown("m1"), Shown::Once { used: false });
    assert_eq!(ledger.once_for("root").count(), 0);
    assert!(ledger.standing().is_empty());
}
#[test]
fn an_old_revocation_also_ends_unread_messages_with_its_words() {
    let mut ledger = Ledger::default();
    for sequence in [1, 2] {
        ledger.said(&words("x", sequence));
        let unread: LedgerChange = serde_json::from_value(json!({"type":"unread","entry":{"id":format!("u{sequence}"),
            "restriction":true,"unread":"why","quote":"stop","message":format!("m{sequence}"),"sequence":sequence,
            "agent":"root","time":"t"}})).unwrap();
        ledger.apply(&unread, (sequence, "old"), "old");
    }
    let revoked: LedgerChange = serde_json::from_value(
        json!({"type":"revoked","id":"u2","restriction":true,"quote":"stop","agent":"root"}),
    )
    .unwrap();
    ledger.apply(&revoked, (3, "old"), "old");
    assert!(ledger.live().next().is_none());
}
#[test]
fn a_kept_rule_withdraws_its_message_even_after_both_histories_are_pruned() {
    let (mut ledger, _) = kept(false);
    // Enough ends to prune the session copy.
    for i in 0..ENDED_KEPT as u64 + 5 {
        let id = add(&mut ledger, Kind::Restriction, "x", 10 + 2 * i);
        ledger.apply(&revoke(&id), (11 + 2 * i, "s"), "s");
    }
    assert!(!ledger.entries.iter().any(|e| e.kept.is_some()));
    // The stored copy was revoked elsewhere and pruned from its file too.
    assert!(ledger.set_levels(stored_levels(vec![])).is_some());
    assert_eq!(ledger.shown("m1"), Shown::Withdrawn);
}
#[test]
fn a_one_time_permission_waiting_for_a_lift_ends_too_when_the_user_writes_again() {
    let mut ledger = Ledger::default();
    let mut entry = rule(Kind::Permission, "push now", 1);
    entry.once = true;
    let lift = request(Action::Lift, &entry, vec![]);
    entry.awaiting = Some(lift.id.clone());
    write(
        &mut ledger,
        1,
        vec![Step::Add { entry }, Step::Request { request: lift }],
    );
    write(&mut ledger, 2, vec![]);
    assert!(!ledger.entries[0].live());
    assert_eq!(ledger.requests().count(), 0);
}
#[test]
fn withdrawn_messages_are_handed_out_once() {
    let mut ledger = Ledger::default();
    let id = add(&mut ledger, Kind::Permission, "push", 1);
    ledger.apply(&revoke(&id), (2, "s"), "s");
    let mut gone = vec![];
    ledger.forget_withdrawn(|messages| gone = messages.to_vec());
    assert!(gone.contains(&("s".to_owned(), "m1".to_owned())));
    ledger.forget_withdrawn(|_| panic!("handed out twice"));
}
#[test]
fn a_withdrawn_stored_message_is_never_read_by_a_review() {
    let mut ledger = Ledger::default();
    let mut stored = rule(Kind::Restriction, "never deploy", 1);
    stored.level = Level::Global;
    stored.source.typed = Some("you may push, but never deploy".into());
    ledger.set_levels(stored_levels(vec![stored.clone()]));
    assert!(ledger.stored_words("s", "m1").is_some());
    stored.source.withdrawn = true;
    ledger.set_levels(stored_levels(vec![stored]));
    assert_eq!(ledger.stored_words("s", "m1"), None);
}
#[test]
fn an_old_revocation_of_a_message_kept_whole_ends_its_passages() {
    let mut ledger = Ledger::default();
    let old = |id: &str, sequence: u64, quote: &str, unread: bool| {
        let mut json = json!({"id":id,"restriction":true,"quote":quote,"message":format!("m{sequence}"),
            "sequence":sequence,"agent":"root","time":"t"});
        if unread {
            json["unread"] = json!("why");
        }
        legacy::entry(json)
    };
    ledger.said(&words("x", 1));
    let read = LedgerChange::Read {
        message: "m1".into(),
        entries: vec![old("q", 1, "Never push.", false)],
    };
    ledger.apply(&read, (1, "old"), "old");
    ledger.said(&words("x", 2));
    let unread = LedgerChange::Unread {
        entry: old("u", 2, "Never push.\n\nNever deploy.", true),
    };
    ledger.apply(&unread, (2, "old"), "old");
    let revoked: LedgerChange =
        serde_json::from_value(json!({"type":"revoked","id":"u","restriction":true,
        "quote":"Never push.\n\nNever deploy.","agent":"root"}))
        .unwrap();
    ledger.apply(&revoked, (3, "old"), "old");
    assert!(ledger.live().next().is_none());
}
#[test]
fn words_withdrawn_in_another_session_count_for_nothing_here() {
    let mut ledger = Ledger::default();
    let mut stored = rule(Kind::Restriction, "never deploy", 1);
    stored.level = Level::Project;
    stored.source.withdrawn = true;
    ledger.set_levels(stored_levels(vec![stored]));
    // Live, but a sibling rule from the same message was revoked elsewhere.
    assert_eq!(ledger.shown("m1"), Shown::Withdrawn);
    assert!(ledger.stored_withdrawn("s", "m1"));
    assert_eq!(ledger.stored_words("s", "m1"), None);
}
#[test]
fn old_passages_are_split_as_the_old_reader_split_them() {
    let text = format!(
        "Never push.\r\n  \r\nNever deploy.\n\n{}",
        "word ".repeat(200)
    );
    let parts = legacy::passages(&text);
    assert_eq!(&parts[..2], ["Never push.", "Never deploy."]);
    assert!(parts.len() > 3);
    assert!(parts.iter().all(|p| p.chars().count() <= 800));
}
#[test]
fn withdrawals_that_could_not_be_forgotten_are_handed_out_again() {
    let mut ledger = Ledger::default();
    let id = add(&mut ledger, Kind::Permission, "push", 1);
    ledger.apply(&revoke(&id), (2, "s"), "s");
    let mut gone = vec![];
    ledger.forget_withdrawn(|messages| gone = messages.to_vec());
    ledger.withdrawn_again(gone.clone());
    let mut again = vec![];
    ledger.forget_withdrawn(|messages| again = messages.to_vec());
    assert_eq!(gone, again);
}
#[test]
fn a_message_kept_whole_for_coverage_allows_nothing_by_itself() {
    let mut ledger = Ledger::default();
    let said = words("you may push to dev once", 1);
    let entry = LedgerEntry::verbatim(
        &said,
        "s",
        Origin::Coverage {
            reason: "timed out".into(),
        },
    );
    write(&mut ledger, 1, vec![Step::Add { entry }]);
    assert_eq!(ledger.shown("m1"), Shown::KeptWhole);
}
#[test]
fn an_update_of_a_one_time_permission_survives_the_expiry_its_message_brings() {
    let mut ledger = Ledger::default();
    let mut old = rule(Kind::Permission, "push to main once", 1);
    old.once = true;
    let id = old.id.clone();
    write(&mut ledger, 1, vec![Step::Add { entry: old }]);
    let mut new = rule(Kind::Permission, "push to dev once", 2);
    new.once = true;
    new.updated_from = Some(id.clone());
    write(&mut ledger, 2, vec![Step::Update { id, entry: new }]);
    let live: Vec<_> = ledger.live().map(|e| e.summary.as_str()).collect();
    assert_eq!(live, ["push to dev once"]);
    assert_eq!(ledger.once_for("root").count(), 1);
}
