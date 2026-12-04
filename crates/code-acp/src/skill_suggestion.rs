use serde_json::json;

pub(crate) fn update(
    suggestion: &code_engine::schema::SkillSuggestion,
) -> Option<serde_json::Value> {
    let text = if !suggestion.names.is_empty() {
        format!("Suggested skills: {}", suggestion.names.join(", "))
    } else if let Some(error) = &suggestion.error {
        if error.starts_with("timed out") || error == "selector failed: timeout" {
            "skill selection timed out".to_string()
        } else {
            format!(
                "skill selection failed: {}",
                error
                    .strip_prefix("selector failed: ")
                    .unwrap_or(error)
                    .lines()
                    .next()
                    .unwrap_or("")
            )
        }
    } else {
        return None;
    };
    let mut metadata = serde_json::to_value(suggestion).expect("serializable suggestion");
    metadata.as_object_mut().unwrap().remove("reason");
    Some(
        json!({"sessionUpdate":"agent_message_chunk","content":crate::mapping::text_block(&format!("{text}\n")),"_meta":{"cockpit-code":{"skillSuggestion":metadata}}}),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn skill_suggestion_update_includes_metadata_and_no_reason_in_text() {
        let mut suggestion: code_engine::schema::SkillSuggestion = serde_json::from_value(json!({
            "id":"s", "agentId":"root", "message":"m", "trigger":"user", "model":"p/m",
            "names":["a", "b"], "reason":"private reason", "durationMs":1,
            "error":null, "created":"now", "frame":"frame", "dropped":[]
        }))
        .unwrap();
        let rendered = update(&suggestion).unwrap();
        assert_eq!(rendered["content"]["text"], "Suggested skills: a, b\n");
        assert!(
            rendered["_meta"]["cockpit-code"]["skillSuggestion"]
                .get("reason")
                .is_none()
        );
        assert_eq!(
            rendered["_meta"]["cockpit-code"]["skillSuggestion"]["durationMs"],
            1
        );
        suggestion.error = Some("invalid selection: dropped bad".into());
        assert_eq!(
            update(&suggestion).unwrap()["content"]["text"],
            "Suggested skills: a, b\n"
        );
        suggestion.names.clear();
        suggestion.error = None;
        assert!(update(&suggestion).is_none());
        suggestion.error = Some("selector failed: timeout".into());
        assert_eq!(
            update(&suggestion).unwrap()["content"]["text"],
            "skill selection timed out\n"
        );
        suggestion.error = Some("selector failed: invalid tool use".into());
        assert_eq!(
            update(&suggestion).unwrap()["content"]["text"],
            "skill selection failed: invalid tool use\n"
        );
        suggestion.error = Some("bad\nmore".into());
        assert_eq!(
            update(&suggestion).unwrap()["content"]["text"],
            "skill selection failed: bad\n"
        );
    }
}
