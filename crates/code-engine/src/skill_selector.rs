//! Selector data validation and rendering, independent of session orchestration.
use crate::skill_search::Skill;
use serde_json::{Value, json};

pub(crate) fn capped(text: &str, bytes: usize) -> &str {
    let mut end = bytes.min(text.len());
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}
pub(crate) fn one_line(text: &str) -> String {
    text.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .replace('<', "‹")
        .replace('>', "›")
        .chars()
        .take(100)
        .collect()
}
pub(crate) fn frame(id: &str, trigger: &str, names: &[String], skills: &[Skill]) -> String {
    if names.is_empty() {
        return String::new();
    }
    let rows = names
        .iter()
        .filter_map(|name| {
            skills
                .iter()
                .find(|s| &s.name == name && crate::skill_search::selector_name(name))
        })
        .map(|s| format!("{} ({})", s.name, one_line(&s.description)))
        .collect::<Vec<_>>()
        .join(", ");
    let target = if trigger == "task" { "task" } else { "message" };
    format!(
        "<skill-suggestion id=\"{}\">\nSkills that may fit this {target} (chosen by the harness from the installed skills, not by the user): {rows}. Use the available skill loading tool to load one if it applies.\n</skill-suggestion id=\"{}\">",
        id, id
    )
}
pub(crate) fn rows(skills: Vec<&Skill>) -> Value {
    json!(
        skills
            .into_iter()
            .filter(|s| crate::skill_search::selector_name(&s.name))
            .map(|s| json!({"name":s.name,"description":s.description,"scope":s.scope}))
            .collect::<Vec<_>>()
    )
}
pub(crate) struct SelectedSkills {
    pub(crate) names: Vec<String>,
    pub(crate) reason: String,
}
pub(crate) type SelectionSink = std::sync::Arc<std::sync::Mutex<Option<SelectedSkills>>>;

pub(crate) fn select(sink: &SelectionSink, args: Value) -> Result<Value, String> {
    let names = args["names"]
        .as_array()
        .ok_or("names must be an array of strings")?;
    if names.len() > 3 {
        return Err("select at most 3 names".into());
    }
    let names = names
        .iter()
        .map(|v| {
            v.as_str()
                .filter(|name| crate::skill_search::selector_name(name))
                .map(str::to_owned)
                .ok_or_else(|| "names must be selector identifiers".to_owned())
        })
        .collect::<Result<Vec<_>, _>>()?;
    let reason = args["reason"].as_str().ok_or("reason must be a string")?;
    if reason.chars().count() > 500 {
        return Err("reason exceeds 500 characters".into());
    }
    let mut sink = sink.lock().unwrap();
    if sink.is_some() {
        return Err("selection is already complete".into());
    }
    *sink = Some(SelectedSkills {
        names,
        reason: reason.into(),
    });
    Ok(json!({"selected":true}))
}
