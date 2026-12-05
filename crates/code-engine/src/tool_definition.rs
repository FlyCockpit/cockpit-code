//! A tool as a model sees it, and the names tools are shown under.
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{collections::BTreeMap, sync::LazyLock};

/// The name the `shell` tool had in sessions started before it was renamed.
pub(crate) const HISTORIC_SHELL: &str = "bash";
/// The current name of a tool named in a session's journal, for display.
pub fn current(name: &str) -> &str {
    match name {
        HISTORIC_SHELL => "shell",
        name => name,
    }
}
/// Built-in role text from a session's journal, with the current tool names.
pub(crate) fn current_role(text: &str) -> String {
    text.replace(&format!("[{HISTORIC_SHELL}]"), "[shell]")
        .replace(&format!("`{HISTORIC_SHELL}`"), "`shell`")
}
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ToolDefinition {
    pub name: String,
    pub description: String,
    pub schema: Value,
}
#[derive(Clone, Default)]
pub(crate) struct Names {
    pub names: BTreeMap<String, String>,
}
impl ToolDefinition {
    /// The user terminal, whatever its configured name.
    pub fn is_user_terminal(&self) -> bool {
        self.schema["x-cockpit-user-terminal"] == true
    }
    /// The user-run Monty script tool, whatever its configured name.
    pub fn is_user_script(&self) -> bool {
        self.schema["x-cockpit-user-script"] == true
    }
    /// The agent-facing user-queue management tool, whatever its configured name.
    pub fn is_user_queue(&self) -> bool {
        self.schema["x-cockpit-user-queue"] == true
    }
    /// Any tool in the user-run action family (absent without an interactive frontend).
    pub fn is_user_action(&self) -> bool {
        self.is_user_terminal() || self.is_user_script() || self.is_user_queue()
    }
}
impl Names {
    pub fn configured<'a>(&'a self, canonical: &'a str) -> &'a str {
        self.names
            .get(canonical)
            .map(String::as_str)
            .unwrap_or(canonical)
    }
    pub fn canonical<'a>(&'a self, name: &'a str) -> &'a str {
        self.names
            .iter()
            .find_map(|(c, n)| (n == name).then_some(c.as_str()))
            .unwrap_or(name)
    }
    /// Engine-owned prose only. Never pass file/tool/user content here.
    pub fn rewrite(&self, text: &str) -> String {
        static IDENT: LazyLock<regex::Regex> =
            LazyLock::new(|| regex::Regex::new(r"\b[A-Za-z_][A-Za-z_0-9]*\b").unwrap());
        // With no renames every identifier maps to itself.
        if self.names.is_empty() {
            return text.to_owned();
        }
        IDENT
            .replace_all(text, |c: &regex::Captures<'_>| {
                let span = c.get(0).unwrap();
                let prefix = &text[..span.start()];
                let suffix = text[span.end()..].trim_start();
                let mut quote = None;
                let mut previous = None;
                let mut escaped = false;
                for ch in prefix.chars() {
                    if escaped {
                        escaped = false;
                        previous = Some(ch);
                        continue;
                    }
                    if ch == '\\' {
                        escaped = true;
                        previous = Some(ch);
                        continue;
                    }
                    if let Some(q) = quote {
                        if ch == q {
                            quote = None;
                        }
                    } else if matches!(ch, '\'' | '"')
                        && !(ch == '\'' && previous.is_some_and(char::is_alphanumeric))
                    {
                        quote = Some(ch);
                    }
                    previous = Some(ch);
                }
                // "shell" is also a plain word: only code names the tool.
                let code =
                    prefix.matches('`').count() % 2 == 1 || text[span.end()..].starts_with('(');
                // Method/action names, argument keys and literal values are fixed schema.
                if quote.is_some()
                    || prefix.ends_with(['/', '.'])
                    || suffix.starts_with(['=', ':'])
                    || (&c[0] == "shell" && !code)
                {
                    c[0].to_owned()
                } else {
                    self.configured(&c[0]).to_owned()
                }
            })
            .into_owned()
    }
}
