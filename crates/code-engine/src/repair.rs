//! Small canonical-schema repair pipeline adapted from FlyCockpit's Cockpit.
//! Repairs schema-declared shape; filesystem normalization stays in the shared resolver.
use crate::{schema::ToolCall, tools::ToolDefinition, wire_schema};
use serde_json::{Value, json};

pub fn repair(call: &mut ToolCall, definitions: &[ToolDefinition]) -> Result<(), String> {
    let normalized = call
        .name
        .trim()
        .trim_matches(['\'', '"', '<', '>'])
        .rsplit('.')
        .next()
        .unwrap_or("")
        .to_ascii_lowercase();
    if definitions.iter().any(|d| d.name == normalized) {
        call.name = normalized;
    }
    let definition = definitions
        .iter()
        .find(|d| d.name == call.name)
        .ok_or_else(|| {
            format!(
                "unknown tool {}. Use an available tool: {}",
                call.name,
                definitions
                    .iter()
                    .map(|d| d.name.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            )
        })?;
    let schema = &definition.schema;
    if let Value::String(s) = &call.arguments
        && let Ok(v @ Value::Object(_)) = serde_json::from_str(s)
    {
        call.arguments = v;
    }
    call.arguments = wire_schema::strip_wire_nulls(schema, call.arguments.clone());
    let args = call
        .arguments
        .as_object_mut()
        .ok_or("arguments must be an object")?;
    // Aliases belong to canonical schemas, so renamed tools behave identically.
    if let Some(properties) = schema["properties"].as_object() {
        for (key, prop) in properties {
            let present: Vec<_> = prop["x-cockpit-aliases"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .filter(|alias| args.contains_key(*alias))
                .collect();
            if args.contains_key(key) {
                for alias in present {
                    if args.get(alias) == args.get(key) {
                        args.remove(alias);
                    }
                }
            } else if present.len() == 1 {
                let value = args.remove(present[0]).unwrap();
                args.insert(key.clone(), value);
            }
        }
    }
    if let Some(properties) = schema["properties"].as_object() {
        for (key, prop) in properties {
            let Some(value) = args.get_mut(key) else {
                continue;
            };
            match prop["type"].as_str().unwrap_or("") {
                "integer" | "number" => {
                    if let Some(s) = value.as_str()
                        && let Ok(parsed @ Value::Number(_)) =
                            serde_json::from_str::<Value>(s.trim())
                    {
                        *value = parsed;
                    }
                }
                "array" => {
                    if let Some(s) = value.as_str() {
                        *value = serde_json::from_str::<Value>(s)
                            .ok()
                            .filter(Value::is_array)
                            .unwrap_or_else(|| json!([s]));
                    }
                }
                _ => {}
            }
        }
    }
    validate_value(&call.arguments, schema, "arguments", true)
}
/// Responses in a row that call only tools the model was not given.
#[derive(Default)]
pub struct UnknownTools(u32);
impl UnknownTools {
    const LIMIT: u32 = 3;
    /// Why the turn ends with the response of these `calls`, if it does.
    pub fn check(
        &mut self,
        calls: &[ToolCall],
        known: impl Fn(&ToolCall) -> bool,
    ) -> Option<String> {
        let last = match calls.last() {
            Some(last) if !calls.iter().any(known) => last,
            _ => {
                self.0 = 0;
                return None;
            }
        };
        self.0 += 1;
        (self.0 >= Self::LIMIT).then(|| {
            format!(
                "turn ended: {} responses in a row called only unknown tools (last: {})",
                self.0, last.name
            )
        })
    }
}
/// What becomes of one call of a response.
pub enum Checked {
    /// A tool the model was not given: [`UnknownTools`] counts those.
    Unknown,
    /// The provider did not close it: its arguments may be cut short.
    Unclosed,
    /// Arguments the tool rejects, and why.
    Invalid(String),
    /// It would run.
    Runs,
}
/// For each tool, the responses it was called with invalid arguments in, since the
/// last response that ran a call or had none.
#[derive(Default)]
pub struct InvalidArguments(std::collections::BTreeMap<String, u32>);
impl InvalidArguments {
    const LIMIT: u32 = 3;
    /// Why the turn ends with the response of these `calls`, if it does.
    pub fn check(
        &mut self,
        calls: &[ToolCall],
        checked: impl Fn(&ToolCall) -> Checked,
    ) -> Option<String> {
        let checked: Vec<_> = calls
            .iter()
            .map(|c| (c.name.as_str(), checked(c)))
            .collect();
        if calls.is_empty() || checked.iter().any(|(_, c)| matches!(c, Checked::Runs)) {
            self.clear();
            return None;
        }
        // Each tool counts once per response, with its last reason.
        let mut rejected = std::collections::BTreeMap::new();
        for (tool, c) in &checked {
            if let Checked::Invalid(why) = c {
                rejected.insert(*tool, why.as_str());
            }
        }
        let mut ended = None;
        for (tool, why) in rejected {
            let count = self.0.entry(tool.into()).or_default();
            *count += 1;
            if *count >= Self::LIMIT && ended.is_none() {
                ended = Some(format!(
                    "turn ended: {count} responses that ran nothing called {tool} with invalid arguments (last: {why})"
                ));
            }
        }
        ended
    }
    /// A response without calls: the count starts again.
    pub fn clear(&mut self) {
        self.0.clear();
    }
}
pub(crate) fn validate(value: &Value, schema: &Value, path: &str) -> Result<(), String> {
    // External MCP schemas may use a dialect beyond the built-in schema subset.
    validate_value(value, schema, path, false)
}

fn validate_value(
    value: &Value,
    schema: &Value,
    path: &str,
    canonical: bool,
) -> Result<(), String> {
    let kind = schema["type"].as_str().unwrap_or("");
    let valid = match kind {
        "object" => value.is_object(),
        "array" => value.is_array(),
        "string" => value.is_string(),
        "integer" => value.is_u64() || value.is_i64(),
        "number" => value.is_number(),
        "boolean" => value.is_boolean(),
        "null" if canonical => value.is_null(),
        _ => true,
    };
    if !valid {
        return Err(format!("{path} must be {kind}"));
    }
    if canonical
        && let Some(variants) = schema["anyOf"].as_array()
        && !variants
            .iter()
            .any(|variant| validate_value(value, variant, path, canonical).is_ok())
    {
        return Err(format!("{path} does not match any allowed schema"));
    }
    if let Some(values) = schema["enum"].as_array()
        && !values.contains(value)
    {
        let values: Vec<_> = values.iter().map(Value::to_string).collect();
        return Err(format!("{path} must be one of {}", values.join(", ")));
    }
    if let Some(n) = value.as_f64()
        && (schema["minimum"].as_f64().is_some_and(|min| n < min)
            || schema["maximum"].as_f64().is_some_and(|max| n > max))
    {
        return Err(format!("{path} is outside the allowed range"));
    }
    if let Some(map) = value.as_object() {
        if let Some(required) = schema["required"].as_array() {
            for key in required.iter().filter_map(Value::as_str) {
                if !map.contains_key(key) {
                    return Err(format!("missing {path}.{key}"));
                }
            }
        }
        for (key, value) in map {
            match schema["properties"].get(key) {
                Some(s) => validate_value(value, s, &format!("{path}.{key}"), canonical)?,
                None if schema["additionalProperties"] == false => {
                    return Err(format!("unknown argument {path}.{key}"));
                }
                _ => {}
            }
        }
    }
    if let Some(array) = value.as_array()
        && let Some(items) = schema.get("items")
    {
        for value in array {
            validate_value(value, items, path, canonical)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn responses_that_call_one_tool_with_invalid_arguments_end_the_turn() {
        let call = |name: &str, n: u64| ToolCall {
            id: "c".into(),
            name: name.into(),
            arguments: serde_json::json!({ "n": n }),
            complete: n != 7,
        };
        // A known tool takes n = 0 only; `bogus` is no tool; n = 7 is not closed (its
        // arguments are no help either way).
        let checked = |c: &ToolCall| match (c.name.as_str(), c.arguments["n"].as_u64()) {
            ("bogus", _) => Checked::Unknown,
            _ if !c.complete => Checked::Unclosed,
            (_, Some(0)) => Checked::Runs,
            (_, n) => Checked::Invalid(format!("bad n {n:?}")),
        };
        let ended = |tool: &str, n: u64| {
            format!(
                "turn ended: 3 responses that ran nothing called {tool} with invalid arguments (last: bad n Some({n}))"
            )
        };
        let mut guard = InvalidArguments::default();
        let mut check = |calls: &[ToolCall]| guard.check(calls, checked);
        // Only a call that runs, or a response without calls, starts the count again.
        for reset in [
            vec![],
            vec![call("write", 0)],
            vec![call("read", 0), call("read", 9)],
        ] {
            assert_eq!(check(&[call("read", 1)]), None);
            assert_eq!(check(&[call("read", 2), call("bogus", 2)]), None);
            assert_eq!(check(&reset), None);
        }
        // Unknown tools and calls that were not closed change nothing.
        assert_eq!(check(&[call("read", 1)]), None);
        assert_eq!(check(&[call("bogus", 1)]), None);
        assert_eq!(check(&[call("read", 2), call("write", 7)]), None);
        assert_eq!(
            check(&[call("bogus", 3), call("read", 3)]).as_deref(),
            Some(ended("read", 3).as_str())
        );
        // Other tools between them do not hide one that keeps failing.
        let mut guard = InvalidArguments::default();
        let mut check = |calls: &[ToolCall]| guard.check(calls, checked);
        assert_eq!(check(&[call("read", 1), call("write", 1)]), None);
        assert_eq!(check(&[call("read", 2), call("shell", 2)]), None);
        assert_eq!(
            check(&[call("write", 3), call("read", 3)]).as_deref(),
            Some(ended("read", 3).as_str())
        );
    }
    #[test]
    fn a_response_without_calls_or_with_a_known_one_starts_the_count_again() {
        let call = |name: &str| ToolCall {
            id: "c".into(),
            name: name.into(),
            arguments: serde_json::json!({}),
            complete: true,
        };
        for other in [vec![], vec![call("bogus"), call("read")]] {
            let mut guard = UnknownTools::default();
            let mut check = |calls: &[ToolCall]| guard.check(calls, |c| c.name == "read");
            let unknown = [call("bogus")];
            for _ in 0..2 {
                assert_eq!(check(&unknown), None);
                assert_eq!(check(&unknown), None);
                assert_eq!(check(&other), None);
            }
            assert_eq!(check(&unknown), None);
            assert_eq!(check(&unknown), None);
            assert!(check(&unknown).is_some());
        }
    }

    #[test]
    fn the_plain_words_description_arg_is_accepted_where_offered() {
        let defs = crate::tool_defaults::definitions();
        assert!(defs.iter().any(|d| d.name == "shell"));
        assert!(defs.iter().any(|d| d.name == "script"));
        for (name, arguments) in [
            (
                "shell",
                serde_json::json!({"command": "ls", "description": "list files here"}),
            ),
            (
                "script",
                serde_json::json!({"code": "print(1)", "description": "run a quick check"}),
            ),
            ("shell", serde_json::json!({"command": "ls"})),
        ] {
            let mut call = ToolCall {
                id: "c1".into(),
                name: name.into(),
                arguments,
                complete: true,
            };
            assert!(repair(&mut call, &defs).is_ok(), "{name}");
        }
    }
}
