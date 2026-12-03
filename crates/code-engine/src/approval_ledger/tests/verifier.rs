use super::*;
use crate::approval_ledger::{Kind, Level, Source};

fn restriction(level: Level) -> LedgerEntry {
    let source = Source {
        session: "s".into(),
        message: "m".into(),
        sequence: 1,
        agent: "root".into(),
        time: "t".into(),
        typed: None,
        withdrawn: false,
    };
    LedgerEntry::new(level, Kind::Restriction, "never push", source)
}
fn checks() -> Vec<Check<'static>> {
    [2, 5]
        .map(|n| Check {
            n,
            change: json!({"op":"add","kind":"permission","summary":"push"}),
            current: None,
        })
        .into()
}
#[test]
fn every_change_gets_a_verdict_and_the_coverage_is_answered() {
    let global = restriction(Level::Global);
    let restrictions = [&global];
    let answer = json!({"changes":[
        {"n":2,"verdict":"accept","reason":"said so","lifts":[global.id]},
        {"n":5,"verdict":"reject","reason":"broader than the words"},
    ],"coverage":{"complete":false,"missing":"staging was dropped"}});
    let checked = super::answer(&answer.to_string(), &checks(), &restrictions).unwrap();
    assert_eq!(checked.verdicts[&2].lifts, std::slice::from_ref(&global.id));
    assert!(checked.verdicts[&2].accept);
    assert!(!checked.verdicts[&5].accept);
    assert_eq!(checked.gap.as_deref(), Some("staging was dropped"));
    // Only coverage, for a message without anything less safe.
    let only = json!({"changes":[],"coverage":{"complete":true}}).to_string();
    let checked = super::answer(&only, &[], &restrictions).unwrap();
    assert_eq!(checked.gap, None);
    let gap = json!({"changes":[],"coverage":{"complete":false}}).to_string();
    assert!(
        super::answer(&gap, &[], &restrictions)
            .unwrap()
            .gap
            .is_some()
    );
}
#[test]
fn a_bad_answer_is_refused() {
    let global = restriction(Level::Global);
    let restrictions = [&global];
    let ok = |n: usize| json!({"n":n,"verdict":"accept","reason":"","lifts":[]});
    for bad in [
        json!("accept"),
        json!({"changes":[ok(2), ok(5)]}),
        json!({"changes":[ok(2)],"coverage":{"complete":true}}),
        json!({"changes":[ok(2), ok(5), ok(7)],"coverage":{"complete":true}}),
        json!({"changes":[ok(2), ok(2), ok(5)],"coverage":{"complete":true}}),
        json!({"changes":[ok(2), {"n":5,"verdict":"maybe"}],"coverage":{"complete":true}}),
        json!({"changes":[ok(2), {"n":5,"verdict":"accept","lifts":["unknown"]}],"coverage":{"complete":true}}),
        json!({"changes":[ok(2), ok(5)],"coverage":{"complete":"yes"}}),
        // Accepted without saying what it lifts: no contradiction may go unnoticed.
        json!({"changes":[{"n":2,"verdict":"accept"},{"n":5,"verdict":"reject"}],"coverage":{"complete":true}}),
    ] {
        assert!(
            super::answer(&bad.to_string(), &checks(), &restrictions).is_err(),
            "{bad}"
        );
    }
}
#[test]
fn the_verifier_sees_the_words_the_changes_and_the_broader_restrictions() {
    let global = restriction(Level::Global);
    let mut checks = checks();
    checks[0].current = Some(&global);
    let request = request(
        "you may push",
        &checks,
        &[&global],
        std::slice::from_ref(&global),
    );
    let request: Value = serde_json::from_str(&request).unwrap();
    assert_eq!(request["typedMessage"], "you may push");
    assert_eq!(request["changes"][0]["n"], 2);
    assert_eq!(request["changes"][0]["current"]["id"], json!(global.id));
    // An update keeps the rule's lifetime: the verifier sees it.
    assert_eq!(request["changes"][0]["current"]["once"], json!(false));
    assert_eq!(request["liveRestrictions"][0]["level"], "global");
    assert_eq!(request["ledgerAfter"][0]["summary"], "never push");
    let mut keys: Vec<_> = request.as_object().unwrap().keys().cloned().collect();
    keys.sort();
    assert_eq!(
        keys,
        ["changes", "ledgerAfter", "liveRestrictions", "typedMessage"]
    );
}
