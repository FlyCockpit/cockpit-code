//! `/ledger` and the approval ledger's confirmation requests, as an ACP client
//! sees them.
use serde_json::{Value, json};

/// `/ledger`: the approval ledger of every level with the requests waiting for
/// the user, or `revoke <id>`, which ends a rule of any level.
pub(crate) fn command(
    session: &code_engine::Session,
    command: &str,
) -> Result<Value, code_engine::schema::EngineError> {
    let mut words = command.split_whitespace();
    match (words.next(), words.next(), words.next()) {
        (None | Some("list"), None, _) => {}
        (Some("revoke"), Some(id), None) => session.revoke_approval(id)?,
        _ => {
            return Err(code_engine::schema::EngineError::bad(
                "use /ledger list | revoke <id>",
            ));
        }
    }
    Ok(json!({
        "entries": session.approval_ledger(),
        "requests": session.pending_ledger_requests(),
        "error": session.approval_ledger_error(),
    }))
}
/// What a confirmation request of the approval ledger asks, in a few words.
pub(crate) fn request_title(request: &code_engine::LedgerRequest) -> String {
    let level = request.level.name();
    match request.action {
        code_engine::LedgerAction::Elevate => format!("Keep this rule for every {level} session?"),
        code_engine::LedgerAction::Lift => "Lift a standing restriction for this session?".into(),
        code_engine::LedgerAction::Update => format!("Change this {level} rule?"),
        code_engine::LedgerAction::Remove => format!("Remove this {level} restriction?"),
    }
}
/// What a confirmation request shows: the rule, what it changes or lifts, and the
/// user's own words.
pub(crate) fn request_text(request: &code_engine::LedgerRequest) -> String {
    let kind = match request.kind {
        code_engine::LedgerKind::Permission => "Permission",
        code_engine::LedgerKind::Restriction => "Restriction",
    };
    let mut text = format!("{kind} ({}): {}\n", request.level.name(), request.summary);
    if let Some(old) = &request.old_summary {
        text.push_str(&format!("Now: {old}\n"));
    }
    for lifted in &request.lifts {
        text.push_str(&format!(
            "Lifts the {} restriction: {}\n",
            lifted.level.name(),
            lifted.summary
        ));
        if let Some(typed) = &lifted.typed {
            text.push_str(&format!("  set where you wrote: {typed}\n"));
        }
    }
    for stays in &request.stays {
        text.push_str(&format!(
            "This rule does not lift the {} restriction: {} (it stays in force)\n",
            stays.level.name(),
            stays.summary
        ));
    }
    text.push_str(&format!("\nYou wrote: {}", request.typed));
    text
}
/// `/ledger`'s answer as text.
pub(crate) fn text(value: &Value) -> String {
    let mut text = String::new();
    if let Some(error) = value["error"].as_str() {
        text.push_str(&format!("⚠ {error}\n\n"));
    }
    for level in ["session", "project", "global"] {
        let entries = value["entries"].as_array().into_iter().flatten();
        let live: Vec<&Value> = entries
            .filter(|e| e["level"] == level && e["ended"].is_null())
            .collect();
        text.push_str(&format!("{level}:\n"));
        if live.is_empty() {
            text.push_str("  (none)\n");
        }
        for e in live {
            let waits = if e["awaiting"].is_null() {
                ""
            } else {
                " (waits for your confirmation)"
            };
            text.push_str(&format!(
                "  {} {}: {}{waits}\n",
                e["id"].as_str().unwrap_or_default(),
                e["kind"].as_str().unwrap_or_default(),
                e["summary"].as_str().unwrap_or_default()
            ));
        }
    }
    text
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_request_shows_the_restriction_it_lifts_and_the_users_words() {
        let request: code_engine::LedgerRequest = serde_json::from_value(json!({
            "id":"r", "action":"lift", "level":"session", "kind":"permission",
            "summary":"push to main", "entry":"e", "typed":"you may push to main today",
            "lifts":[{"id":"g", "level":"global", "summary":"never push to main", "typed":"never push to main"}],
            "source":{"session":"s", "message":"m", "sequence":1, "agent":"root", "time":"t"}
        }))
        .unwrap();
        assert_eq!(
            request_title(&request),
            "Lift a standing restriction for this session?"
        );
        let text = request_text(&request);
        for part in [
            "Permission (session): push to main",
            "Lifts the global restriction: never push to main",
            "set where you wrote: never push to main",
            "You wrote: you may push to main today",
        ] {
            assert!(text.contains(part), "{part}: {text}");
        }
    }
    #[test]
    fn the_ledger_lists_live_rules_by_level_and_its_error() {
        let rule = |level: &str, kind: &str, summary: &str, ended: Option<&str>| json!({"id":summary, "level":level, "kind":kind, "summary":summary, "ended":ended});
        let value = json!({"entries":[
            rule("session", "permission", "push to dev", None),
            rule("session", "restriction", "old", Some("revoked by the user")),
            rule("global", "restriction", "never deploy", None),
        ], "error":"the project approval ledger /x is corrupt"});
        let shown = text(&value);
        assert!(shown.starts_with("⚠ the project approval ledger /x is corrupt"));
        assert!(shown.contains("session:\n  push to dev permission: push to dev\n"));
        assert!(shown.contains("project:\n  (none)\n"));
        assert!(shown.contains("global:\n  never deploy restriction: never deploy\n"));
        assert!(!shown.contains("old"));
    }
}
