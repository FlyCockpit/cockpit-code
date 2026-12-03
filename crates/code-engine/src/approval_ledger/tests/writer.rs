use super::*;
use crate::approval_ledger::Source;

fn existing(level: Level, kind: Kind, once: bool) -> LedgerEntry {
    let source = Source {
        session: "s".into(),
        message: "m".into(),
        sequence: 1,
        agent: "root".into(),
        time: "t".into(),
        typed: None,
        withdrawn: false,
    };
    LedgerEntry {
        once,
        ..LedgerEntry::new(level, kind, "rule", source)
    }
}
#[test]
fn every_kind_of_change_is_taken() {
    let session = existing(Level::Session, Kind::Permission, false);
    let project = existing(Level::Project, Kind::Restriction, false);
    let live = [&session, &project];
    let answer = json!({"changes":[
        {"op":"add","kind":"permission","summary":"push to dev","once":false,"elevate":null},
        {"op":"add","kind":"restriction","summary":" never force-push ","elevate":"global"},
        {"op":"add","kind":"permission","summary":"read a.csv now","once":true},
        {"op":"update","id":session.id,"summary":"push to dev and main","elevate":"project"},
        {"op":"remove","id":project.id,"reason":"the user lifted it for good"},
    ]});
    // Fenced as models often do.
    let fenced = format!("```json\n{answer}\n```");
    let proposals = super::answer(&fenced, &live).unwrap();
    assert_eq!(
        proposals,
        [
            Proposal::Add {
                kind: Kind::Permission,
                summary: "push to dev".into(),
                once: false,
                elevate: None
            },
            Proposal::Add {
                kind: Kind::Restriction,
                summary: "never force-push".into(),
                once: false,
                elevate: Some(Level::Global)
            },
            Proposal::Add {
                kind: Kind::Permission,
                summary: "read a.csv now".into(),
                once: true,
                elevate: None
            },
            Proposal::Update {
                id: session.id.clone(),
                summary: "push to dev and main".into(),
                elevate: Some(Level::Project)
            },
            Proposal::Remove {
                id: project.id.clone(),
                reason: "the user lifted it for good".into()
            },
        ]
    );
    assert_eq!(super::answer(r#"{"changes":[]}"#, &live).unwrap(), []);
}
#[test]
fn a_bad_answer_is_refused() {
    let session = existing(Level::Session, Kind::Permission, false);
    let once = existing(Level::Session, Kind::Permission, true);
    let project = existing(Level::Project, Kind::Permission, false);
    let live = [&session, &once, &project];
    let long = "x".repeat(SUMMARY + 1);
    for bad in [
        "no".to_owned(),
        "{}".into(),
        json!({"changes":[{"op":"add","kind":"wish","summary":"x"}]}).to_string(),
        json!({"changes":[{"op":"add","kind":"permission","summary":long}]}).to_string(),
        json!({"changes":[{"op":"add","kind":"permission","summary":"  "}]}).to_string(),
        json!({"changes":[{"op":"update","id":"nope","summary":"x"}]}).to_string(),
        json!({"changes":[{"op":"remove","id":"nope"}]}).to_string(),
        json!({"changes":[{"op":"add","kind":"permission","summary":"x","once":true,"elevate":"project"}]}).to_string(),
        json!({"changes":[{"op":"add","kind":"restriction","summary":"x","once":true}]}).to_string(),
        json!({"changes":[{"op":"add","kind":"permission","summary":"x","elevate":"session"}]}).to_string(),
        json!({"changes":[{"op":"update","id":project.id,"summary":"x","elevate":"global"}]}).to_string(),
        json!({"changes":[{"op":"update","id":once.id,"summary":"x","elevate":"project"}]}).to_string(),
        json!({"changes":[{"op":"remove","id":session.id},{"op":"update","id":session.id,"summary":"x"}]}).to_string(),
        json!({"changes":[{"op":"flip","id":session.id}]}).to_string(),
    ] {
        assert!(super::answer(&bad, &live).is_err(), "{bad}");
    }
    // The summary's cap counts characters.
    let wide = "é".repeat(SUMMARY);
    let fine = json!({"changes":[{"op":"add","kind":"restriction","summary":wide}]}).to_string();
    assert!(super::answer(&fine, &live).is_ok());
}
#[test]
fn the_writer_sees_the_typed_words_and_the_rules_only() {
    let session = existing(Level::Session, Kind::Permission, false);
    let global = existing(Level::Global, Kind::Restriction, false);
    let request = request("never push", "m1", "root", "t", &[&session, &global]);
    let request: Value = serde_json::from_str(&request).unwrap();
    assert_eq!(request["typedMessage"], "never push");
    assert_eq!(request["message"]["id"], "m1");
    assert_eq!(request["ledgers"]["session"][0]["id"], json!(session.id));
    assert_eq!(request["ledgers"]["global"][0]["kind"], "restriction");
    assert_eq!(request["ledgers"]["project"], json!([]));
    let mut keys: Vec<_> = request.as_object().unwrap().keys().cloned().collect();
    keys.sort();
    assert_eq!(keys, ["ledgers", "message", "typedMessage"]);
}
