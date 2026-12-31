//! What identifies a prepared operation, and what the reviewer is shown of it.
use super::PreparedOperation;
use serde_json::json;

/// Identifies everything an operation executes. Only the arguments as first
/// requested are left out: the canonical call is what runs.
pub(super) fn operation_key(op: &PreparedOperation) -> String {
    use sha2::{Digest, Sha256};
    let mut value = serde_json::to_value(op).unwrap();
    strip_description(&mut value);
    value.as_object_mut().unwrap().remove("requested");
    let key = json!([value, op.expected_digest()]);
    crate::hex::hex(&Sha256::digest(key.to_string().as_bytes()))
}

/// The agent's plain-words summary of a call is display-only: it never
/// identifies what runs, so rewording it keeps the operation, grant and review
/// identity of the same command. Only `shell` and `script` have one: in any
/// other tool, such as an MCP one, `description` is real content.
fn strip_description(value: &mut serde_json::Value) {
    if !matches!(value["call"]["name"].as_str(), Some("shell" | "script")) {
        return;
    }
    for field in ["call", "requested"] {
        if let Some(arguments) = value
            .get_mut(field)
            .and_then(|call| call.get_mut("arguments"))
            .and_then(|arguments| arguments.as_object_mut())
        {
            arguments.remove("description");
        }
    }
}

/// What the reviewer of a later call sees of `call`, which runs first.
pub(super) fn reviewer_call(call: &crate::schema::ToolCall) -> serde_json::Value {
    let mut value = json!({"call": call});
    strip_description(&mut value);
    value["call"].take()
}

/// What the reviewer sees of the operation: the op as prepared, minus the
/// agent's own display summary, which must never colour the verdict.
pub(super) fn reviewer_action(op: &PreparedOperation) -> serde_json::Value {
    let mut action = serde_json::to_value(op).unwrap();
    strip_description(&mut action);
    action
}
