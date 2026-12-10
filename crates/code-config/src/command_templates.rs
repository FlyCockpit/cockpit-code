//! What a command's templates pass to its helper, by the engine's grammar:
//! argv elements take `{name}` and whole-argument `{name?body}` (the only
//! conditional); stdin and env values take `{name}` only.
use super::ResolvedCommand;

/// The request values an ephemeral compaction fork needs the helper to act
/// on, which are also the protocol features it declares for them.
pub const FORK_FEATURES: [&str; 2] = ["toolChoice", "ephemeral"];

/// `(name, body)` when an argv element is a conditional argument, which the
/// engine drops whole when `name`'s value is empty.
pub fn conditional_argument(template: &str) -> Option<(&str, &str)> {
    let (name, body) = template
        .strip_prefix('{')?
        .strip_suffix('}')?
        .split_once('?')?;
    (name.bytes())
        .all(|b| b.is_ascii_alphanumeric() || b == b'_')
        .then_some((name, body))
}

/// Whether one template tells the helper `name`'s value.
fn passes(template: &str, name: &str, argv: bool) -> bool {
    let value = format!("{{{name}}}");
    match conditional_argument(template).filter(|_| argv) {
        // `{ephemeral}` is empty except in a fork, so the body's presence
        // tells; `{toolChoice}` is never empty, so the body must carry it.
        Some((condition, body)) => {
            condition == name && !body.is_empty() && (body.contains(&value) || name == "ephemeral")
        }
        None => template.contains(&value),
    }
}

impl ResolvedCommand {
    /// Whether the helper takes ephemeral compaction forks: it declares every
    /// fork feature and its templates pass each value, so it cannot miss one.
    pub fn takes_ephemeral_forks(&self) -> bool {
        FORK_FEATURES
            .iter()
            .all(|f| self.features.iter().any(|d| d == f))
            && self.missing_fork_values().is_empty()
    }
    /// Fork features whose value no argv, stdin or env template passes.
    pub fn missing_fork_values(&self) -> Vec<&'static str> {
        FORK_FEATURES
            .into_iter()
            .filter(|name| {
                !(self.argv.iter().any(|t| passes(t, name, true))
                    || (self.stdin.iter().chain(self.env.values())).any(|t| passes(t, name, false)))
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_what_the_engine_expands_counts_as_passed() {
        for (template, argv, name, passed) in [
            ("{ephemeral}", true, "ephemeral", true),
            ("--fork={ephemeral}", true, "ephemeral", true),
            ("{ephemeral?--ephemeral}", true, "ephemeral", true),
            (
                "{toolChoice?--tool-choice={toolChoice}}",
                true,
                "toolChoice",
                true,
            ),
            ("--tool-choice={toolChoice}", false, "toolChoice", true),
            // Present, but the helper could not tell.
            ("{ephemeral?}", true, "ephemeral", false),
            ("{toolChoice?--no-tools}", true, "toolChoice", false),
            // Dropped whenever another value is empty.
            (
                "{reasoningEffort?--x={ephemeral}}",
                true,
                "ephemeral",
                false,
            ),
            // Conditionals expand in argv only.
            ("{ephemeral?--ephemeral}", false, "ephemeral", false),
            ("x {ephemeral?--ephemeral}", true, "ephemeral", false),
        ] {
            assert_eq!(passes(template, name, argv), passed, "{template} {argv}");
        }
        assert_eq!(conditional_argument("{a?b}"), Some(("a", "b")));
        assert_eq!(conditional_argument("{a-b?c}"), None);
        assert_eq!(conditional_argument("{a}"), None);
    }
}
