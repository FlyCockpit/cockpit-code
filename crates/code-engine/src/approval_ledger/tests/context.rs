use super::*;
use crate::approval_ledger::{LedgerChange, Levels, Source, Step, session::Ledger, store::Stored};
use crate::user_words::UserWords;

fn rule(level: Level, kind: Kind, summary: &str, sequence: u64) -> LedgerEntry {
    let source = Source {
        session: "s".into(),
        message: format!("m{sequence}"),
        sequence,
        agent: "root".into(),
        time: "t".into(),
        typed: None,
        withdrawn: false,
    };
    LedgerEntry::new(level, kind, summary, source)
}
fn written(ledger: &mut Ledger, entry: LedgerEntry) {
    let words = UserWords {
        message: entry.source.message.clone(),
        sequence: entry.source.sequence,
        agent: "root".into(),
        time: "t".into(),
        text: "x".into(),
    };
    ledger.said(&words);
    let change = LedgerChange::Written {
        message: words.message,
        steps: vec![Step::Add { entry }],
    };
    ledger.apply(&change, (100, "s"), "s");
}
fn stored(entries: Vec<LedgerEntry>) -> Stored {
    Stored {
        entries,
        error: None,
    }
}
#[test]
fn a_review_sees_each_level_by_kind() {
    let mut ledger = Ledger::default();
    written(
        &mut ledger,
        rule(Level::Session, Kind::Permission, "push to dev", 1),
    );
    // A permission the writer labeled a restriction is shown as one: it can only forbid.
    written(
        &mut ledger,
        rule(Level::Session, Kind::Restriction, "you may deploy", 2),
    );
    let mut waiting = rule(Level::Session, Kind::Permission, "push to main", 3);
    waiting.awaiting = Some("r".into());
    written(&mut ledger, waiting);
    let mut lifting = rule(Level::Session, Kind::Permission, "tag releases", 4);
    lifting.lifts = vec!["g".into()];
    written(&mut ledger, lifting);
    let mut once = rule(Level::Session, Kind::Permission, "read a.csv now", 5);
    once.once = true;
    written(&mut ledger, once.clone());
    let mut global = rule(Level::Global, Kind::Restriction, "never tag", 6);
    global.id = "g".into();
    ledger.set_levels(Levels {
        project: stored(vec![rule(Level::Project, Kind::Permission, "run make", 7)]),
        global: stored(vec![global]),
    });
    let shown = ledger.context("root", &[&once]).unwrap();
    let summaries = |level: &str, kind: &str| -> Vec<String> {
        let entries = shown[level][kind].as_array().unwrap();
        entries
            .iter()
            .map(|e| e["summary"].as_str().unwrap().into())
            .collect()
    };
    assert_eq!(
        summaries("sessionLedger", "permissions"),
        ["push to dev", "tag releases"]
    );
    assert_eq!(
        summaries("sessionLedger", "restrictions"),
        ["you may deploy"]
    );
    assert_eq!(summaries("projectLedger", "permissions"), ["run make"]);
    assert_eq!(summaries("globalLedger", "restrictions"), ["never tag"]);
    let tag = &shown["sessionLedger"]["permissions"][1];
    assert_eq!(tag["lifts"], json!(["g"]));
    assert_eq!(tag["to"], "root");
    assert_eq!(tag["level"], "session");
    assert_eq!(tag["source"]["message"], "m4");
    assert!(shown["projectLedger"]["permissions"][0].get("to").is_none());
    assert_eq!(shown["oneTimePermissions"][0]["summary"], "read a.csv now");
    // A review may read only the messages these entries link to.
    let linked = links(&shown);
    assert!(linked.contains(&("s".to_owned(), "m4".to_owned())));
    assert!(linked.contains(&("s".to_owned(), "m7".to_owned())));
    assert!(!linked.contains(&("s".to_owned(), "m3".to_owned())));
}
#[test]
fn a_review_fails_rather_than_go_without_a_level_or_a_restriction() {
    let mut ledger = Ledger::default();
    ledger.set_levels(Levels {
        project: Stored {
            entries: vec![],
            error: Some("the project approval ledger /x is corrupt".into()),
        },
        global: Stored::default(),
    });
    let error = ledger.context("root", &[]).unwrap_err().to_string();
    assert!(error.contains("is corrupt"), "{error}");
    let mut ledger = Ledger::default();
    written(
        &mut ledger,
        rule(
            Level::Session,
            Kind::Restriction,
            &"n".repeat(RESTRICTIONS / 2),
            1,
        ),
    );
    ledger.set_levels(Levels {
        project: Stored::default(),
        global: stored(vec![rule(
            Level::Global,
            Kind::Restriction,
            &"n".repeat(RESTRICTIONS / 2 + 1),
            2,
        )]),
    });
    assert!(ledger.context("root", &[]).is_err());
}
#[test]
fn ended_permissions_are_reminded_of_until_one_allows_the_same() {
    let mut ledger = Ledger::default();
    let first = rule(Level::Session, Kind::Permission, "push", 1);
    written(&mut ledger, first.clone());
    let revoke = LedgerChange::Revoke {
        entry: Box::new(first),
    };
    ledger.apply(&revoke, (2, "s"), "s");
    let shown = ledger.context("root", &[]).unwrap();
    assert_eq!(shown["endedPermissions"], json!(["push"]));
    written(
        &mut ledger,
        rule(Level::Session, Kind::Permission, "push", 3),
    );
    let shown = ledger.context("root", &[]).unwrap();
    assert_eq!(shown["endedPermissions"], json!([]));
}
#[test]
fn a_one_time_permission_shows_its_link_and_what_it_lifts() {
    let mut ledger = Ledger::default();
    let mut once = rule(Level::Session, Kind::Permission, "push once", 1);
    once.once = true;
    once.lifts = vec!["g".into()];
    written(&mut ledger, once.clone());
    let shown = ledger.context("root", &[&once]).unwrap();
    let entry = &shown["oneTimePermissions"][0];
    assert_eq!(entry["lifts"], json!(["g"]));
    assert_eq!(entry["source"]["message"], "m1");
    assert!(links(&shown).contains(&("s".to_owned(), "m1".to_owned())));
}
#[test]
fn a_review_sees_when_each_rule_was_made() {
    let mut ledger = Ledger::default();
    let entry = rule(Level::Session, Kind::Permission, "push", 1);
    let created = entry.created.clone();
    written(&mut ledger, entry);
    let shown = ledger.context("root", &[]).unwrap();
    assert_eq!(
        shown["sessionLedger"]["permissions"][0]["created"],
        json!(created)
    );
}
