use super::*;
use crate::approval_ledger::{Kind, Origin};
use serde_json::json;

#[test]
fn a_removal_that_cannot_be_made_keeps_the_words() {
    let words = UserWords {
        message: "m2".into(),
        sequence: 2,
        agent: "root".into(),
        time: "t".into(),
        text: "stop pushing to main for good".into(),
    };
    let mut stored = LedgerEntry::new(
        Level::Project,
        Kind::Permission,
        "push to main",
        Source::of(&words, "s"),
    );
    stored.id = "p".into();
    let mut writing = Writing::new(&words, "s", vec![stored.clone()]);
    let proposals = writing
        .propose(&json!({"changes":[{"op":"remove","id":"p","reason":"for good"}]}).to_string())
        .unwrap();
    writing = writing.proposed(Some(proposals));
    let checked = writing
        .verified(&json!({"changes":[],"coverage":{"complete":true}}).to_string())
        .unwrap();
    let change = writing.settle(Ok(&checked), &[stored], |_, _| Err("disk full".into()));
    let LedgerChange::Written { steps, .. } = change else {
        unreachable!()
    };
    assert!(matches!(&steps[0], Step::Dropped { reason, .. } if reason == "disk full"));
    assert!(steps.iter().any(|s| matches!(s, Step::Add { entry } if matches!(entry.origin, Origin::Coverage { .. }) && entry.summary == words.text)));
}
#[test]
fn rules_that_changed_while_the_message_was_checked_keep_the_words() {
    let words = UserWords {
        message: "m2".into(),
        sequence: 2,
        agent: "root".into(),
        time: "t".into(),
        text: "never deploy".into(),
    };
    let covering = LedgerEntry::new(
        Level::Global,
        Kind::Restriction,
        "never deploy",
        Source::of(&words, "s"),
    );
    let writing = Writing::new(&words, "s", vec![covering]).proposed(Some(vec![]));
    let checked = writing
        .verified(&json!({"changes":[],"coverage":{"complete":true}}).to_string())
        .unwrap();
    // Another session removed the restriction that covered the words.
    let change = writing.settle(Ok(&checked), &[], |_, _| Ok(()));
    let LedgerChange::Written { steps, .. } = change else {
        unreachable!()
    };
    assert!(
        matches!(&steps[..], [Step::Add { entry }] if matches!(entry.origin, Origin::Coverage { .. }))
    );
}
#[test]
fn nothing_the_verifier_accepted_is_taken_if_the_rules_changed_meanwhile() {
    let words = UserWords {
        message: "m2".into(),
        sequence: 2,
        agent: "root".into(),
        time: "t".into(),
        text: "always push to main in this repo".into(),
    };
    let writing = Writing::new(&words, "s", vec![]);
    let answer = json!({"changes":[{"op":"add","kind":"permission","summary":"push to main","elevate":"project"}]});
    let proposals = writing.propose(&answer.to_string()).unwrap();
    let writing = writing.proposed(Some(proposals));
    let checked = writing
        .verified(&json!({"changes":[{"n":1,"verdict":"accept","lifts":[]}],"coverage":{"complete":true}}).to_string())
        .unwrap();
    // Another session kept a restriction at that level meanwhile.
    let restriction = LedgerEntry::new(
        Level::Project,
        Kind::Restriction,
        "never push to main",
        Source::of(&words, "b"),
    );
    let change = writing.settle(Ok(&checked), &[restriction], |_, _| Ok(()));
    let LedgerChange::Written { steps, .. } = change else {
        unreachable!()
    };
    assert!(!steps.iter().any(|s| matches!(s, Step::Request { .. })));
    assert!(matches!(&steps[0], Step::Dropped { .. }));
    assert!(steps.iter().any(
        |s| matches!(s, Step::Add { entry } if matches!(entry.origin, Origin::Coverage { .. }))
    ));
}
