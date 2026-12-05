//! Tool text of an agent's system prompt, rendered from the tools it actually has.
//!
//! Handwritten guidance marks the tools a line depends on: a line starting with
//! `[task,message]` appears only for an agent that has both tools. Only root has
//! `decisions`, so that tool also marks guidance for root alone. Code spans in
//! guidance use canonical tool names and are shown with the configured ones.
use crate::tool_definition::{Names, ToolDefinition, current_role};
use regex::Regex;
use serde_json::Value;
use std::sync::LazyLock;

const GUIDANCE: &str = include_str!("builtin/tools.md");
/// Longest one-line summary of a script-only tool, in characters.
const SUMMARY: usize = 160;

/// One agent's tools, read from its frozen surface.
pub(crate) struct AgentTools<'a> {
    pub native: &'a [ToolDefinition],
    /// Every callable tool; the ones that are not native need `script`.
    pub catalog: &'a [ToolDefinition],
    pub names: Names,
    /// False at the depth cap, where `task` stays advertised but is refused.
    pub delegates: bool,
}
impl AgentTools<'_> {
    /// Role text, the generated tool section, then the shared tool guidance.
    pub fn instructions(&self, role: &str) -> String {
        let role = current_role(role);
        [
            self.guidance(&role),
            self.section(),
            self.guidance(GUIDANCE),
        ]
        .iter()
        .map(|part| part.trim())
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join("\n\n")
            + "\n"
    }
    /// Engine-owned text without the lines whose tools this agent lacks.
    pub fn guidance(&self, text: &str) -> String {
        static SPAN: LazyLock<Regex> = LazyLock::new(|| Regex::new("`[^`]*`").unwrap());
        let mut out: Vec<&str> = Vec::new();
        for line in text.lines() {
            let (needs, line) = needs(line);
            if !needs.iter().all(|tool| self.has(tool)) {
                continue;
            }
            // A paragraph whose lines were all dropped leaves no gap.
            if !line.is_empty() || out.last().is_some_and(|last| !last.is_empty()) {
                out.push(line);
            }
        }
        SPAN.replace_all(&out.join("\n"), |span: &regex::Captures<'_>| {
            self.names.rewrite(&span[0])
        })
        .into_owned()
    }
    fn has(&self, canonical: &str) -> bool {
        self.native()
            .chain(self.scripted())
            .any(|tool| self.names.canonical(&tool.name) == canonical)
    }
    fn native(&self) -> impl Iterator<Item = &ToolDefinition> {
        self.native.iter().filter(|tool| self.usable(tool))
    }
    fn scripted(&self) -> impl Iterator<Item = &ToolDefinition> {
        let script = self.script().is_some();
        self.catalog.iter().filter(move |tool| {
            script
                && self.usable(tool)
                && !self.native.iter().any(|n| n.name == tool.name)
                // Follows frontend availability: a notice says when mode restricts wait.
                && !tool.is_user_action()
        })
    }
    fn usable(&self, tool: &ToolDefinition) -> bool {
        self.delegates || self.names.canonical(&tool.name) != "task"
    }
    fn script(&self) -> Option<&str> {
        self.native
            .iter()
            .map(|tool| tool.name.as_str())
            .find(|name| self.names.canonical(name) == "script")
    }
    fn section(&self) -> String {
        if self.native.is_empty() {
            return String::new();
        }
        let native = self
            .native()
            .map(|tool| tool.name.as_str())
            .collect::<Vec<_>>()
            .join(", ");
        let mut out = format!("Native tools: {native}. ");
        match self.script() {
            Some(script) => out.push_str(&format!("Everything else, including MCP tools, is reached through `{script}`: `tools.list()` lists every callable tool, `tools.search(query=...)` finds tools and `tools.describe(name=...)` returns one schema.\n")),
            None => out.push_str("No other tools are available.\n"),
        }
        if !self.delegates {
            out.push_str("Subagent depth is exhausted: you cannot launch children.\n");
        }
        out.push_str("\nNative signatures (? marks an optional argument; a dotted call names the tool and its action):\n");
        for tool in self.native() {
            out.push_str(&format!("- {}\n", signature(tool)));
        }
        let scripted = self.scripted().collect::<Vec<_>>();
        if !scripted.is_empty() {
            out.push_str("\nScript-only signatures:\n");
            for tool in scripted {
                out.push_str(&format!("- {}: {}\n", signature(tool), summary(tool)));
            }
        }
        out
    }
}
/// The tools a guidance line depends on, and its text.
fn needs(line: &str) -> (Vec<&str>, &str) {
    match line.strip_prefix('[').and_then(|l| l.split_once("] ")) {
        Some((needs, text)) => (needs.split(',').collect(), text),
        None => (vec![], line),
    }
}
/// `name(required, optional?)`: array and object shapes, enum values, no scalar types.
fn signature(tool: &ToolDefinition) -> String {
    let required = tool.schema["required"].as_array();
    let is_required = |name: &str| required.is_some_and(|r| r.iter().any(|v| v == name));
    let mut properties = tool.schema["properties"]
        .as_object()
        .into_iter()
        .flatten()
        .collect::<Vec<_>>();
    // Stable: the schema's own order within each group.
    properties.sort_by_key(|(name, _)| !is_required(name));
    let arguments = properties
        .into_iter()
        .map(|(name, schema)| {
            let optional = if is_required(name) { "" } else { "?" };
            format!("{name}{optional}{}", shape(schema))
        })
        .collect::<Vec<_>>();
    format!("{}({})", tool.name, arguments.join(", "))
}
fn shape(schema: &Value) -> String {
    let values = schema["enum"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect::<Vec<_>>();
    if !values.is_empty() {
        return format!(": {}", values.join("|"));
    }
    match schema["type"].as_str() {
        Some("array") => ": [...]".into(),
        Some("object") => ": {...}".into(),
        _ => String::new(),
    }
}
/// The description's first sentence, on one line and clipped.
fn summary(tool: &ToolDefinition) -> String {
    let line = tool.description.lines().next().unwrap_or("");
    let sentence = line
        .split_once(". ")
        .map_or(line, |(first, _)| first)
        .trim_end_matches('.');
    if sentence.chars().count() <= SUMMARY {
        return format!("{sentence}.");
    }
    let clipped = sentence.chars().take(SUMMARY - 1).collect::<String>();
    format!("{}…", clipped.trim_end())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tool_names::Overrides;
    use crate::tool_profiles::{Available, surface};
    use code_config::tools::Profile;
    use std::collections::BTreeSet;

    /// Tools outside the definitions that every `script` can call, with their arguments.
    const HOST: &[(&str, &[&str])] = &[
        ("tools.list", &[]),
        ("tools.search", &["query", "limit"]),
        ("tools.describe", &["name"]),
        ("skills.search", &["query"]),
        ("skills.read", &["name"]),
        ("mcp.<server>.<tool>", &[]),
    ];
    /// Words in code spans that are argument values, not names.
    const LITERALS: &[&str] = &["True", "False"];

    struct Agent {
        native: Vec<ToolDefinition>,
        catalog: Vec<ToolDefinition>,
        names: Names,
        delegates: bool,
        label: String,
    }
    impl Agent {
        fn tools(&self) -> AgentTools<'_> {
            AgentTools {
                native: &self.native,
                catalog: &self.catalog,
                names: self.names.clone(),
                delegates: self.delegates,
            }
        }
        fn find(&self, name: &str) -> Option<&ToolDefinition> {
            self.catalog.iter().find(|d| d.name == name)
        }
    }
    fn overrides() -> Vec<(&'static str, Overrides)> {
        let all = crate::tool_defaults::definitions();
        let renamed = all
            .iter()
            .map(|d| {
                (
                    d.name.clone(),
                    serde_json::json!({"name": format!("my_{}", d.name)}),
                )
            })
            .collect::<serde_json::Map<_, _>>();
        let mut sets = vec![
            ("none", serde_json::json!({})),
            ("renamed", Value::Object(renamed)),
        ];
        let off = |names: &[&str]| {
            Value::Object(
                names
                    .iter()
                    .map(|n| (n.to_string(), serde_json::json!({"enabled": false})))
                    .collect(),
            )
        };
        sets.push(("no script", off(&["script"])));
        sets.push(("no jobs or shell", off(&["jobs", "shell"])));
        sets.push(("no task or criteria", off(&["task", "criteria"])));
        sets.push((
            "reading only",
            off(&[
                "write", "edit", "shell", "question", "message", "answer", "escalate", "models",
                "history", "code", "graph", "lsp", "compact", "report", "skill", "glob",
            ]),
        ));
        sets.into_iter()
            .map(|(label, value)| (label, serde_json::from_value(value).unwrap()))
            .collect()
    }
    fn agents() -> Vec<Agent> {
        let mut out = vec![];
        for profile in [Profile::Full, Profile::Core] {
            for (flat, child, remaining_depth) in [
                (false, false, None),
                (false, false, Some(2)),
                (false, false, Some(0)),
                (false, true, None),
                (false, true, Some(1)),
                (false, true, Some(0)),
                (true, false, Some(1)),
                (true, true, Some(0)),
            ] {
                for extras in [false, true] {
                    for (label, overrides) in overrides() {
                        let available = Available {
                            lsp: extras,
                            terminal: extras,
                            generate: extras,
                            web_search: extras,
                            remaining_depth,
                            child,
                        };
                        let (native, catalog) = surface(
                            available.definitions(),
                            &overrides,
                            profile,
                            flat.then_some(child),
                        )
                        .unwrap();
                        out.push(Agent {
                            native,
                            catalog,
                            names: crate::tool_names::names(&overrides),
                            delegates: remaining_depth != Some(0),
                            label: format!(
                                "{profile:?} flat={flat} child={child} depth={remaining_depth:?} extras={extras} {label}"
                            ),
                        });
                    }
                }
            }
        }
        out
    }
    static KEY: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?:^|, )([A-Za-z_]+)\??(?:=|: |$|, )").unwrap());
    static NESTED: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r#"\{[^}]*\}|\[[^\]]*\]|"[^"]*""#).unwrap());
    static SHAPE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r": [^,]*").unwrap());
    static SPAN: LazyLock<Regex> = LazyLock::new(|| Regex::new("`([^`]+)`").unwrap());
    /// A tool named in running text must be in a code span, where it is checked and renamed.
    static MENTION: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?i)\b(?:use|call|via|through|with) ([a-z_]+)(?:[^-a-z_]|$)|\b([a-z_]+)[.(]\w")
            .unwrap()
    });
    /// Every argument name a schema accepts, at any depth, and its enum values.
    fn vocabulary(schema: &Value, out: &mut BTreeSet<String>) {
        match schema {
            Value::Object(map) => {
                for (key, value) in map {
                    if key == "properties" {
                        out.extend(value.as_object().unwrap().keys().cloned());
                    }
                    if key == "enum" {
                        out.extend(
                            value
                                .as_array()
                                .unwrap()
                                .iter()
                                .filter_map(|v| v.as_str().map(String::from)),
                        );
                    }
                    vocabulary(value, out);
                }
            }
            Value::Array(items) => items.iter().for_each(|v| vocabulary(v, out)),
            _ => {}
        }
    }
    /// The problem with a code span or signature, if it does not fit the agent's tools.
    fn check_code(agent: &Agent, code: &str) -> Result<(), String> {
        let (path, args) = match code.split_once('(') {
            Some((path, args)) => (path, args.strip_suffix(')').ok_or("unclosed call")?),
            None => (code, ""),
        };
        // Every key must be found, so a `: ` enum list or nested shape is dropped first.
        let flat_args = NESTED.replace_all(args, "_").into_owned();
        let flat_args = SHAPE.replace_all(&flat_args, "=_").into_owned();
        let named = flat_args
            .split(", ")
            .filter(|a| !a.is_empty() && *a != "...")
            .map(|a| {
                KEY.captures(a)
                    .map(|c| c[1].to_string())
                    .ok_or_else(|| format!("cannot read argument {a:?} in {code:?}"))
            })
            .collect::<Result<Vec<_>, _>>()?;
        if let Some((_, allowed)) = HOST.iter().find(|(name, _)| *name == path) {
            return match named.iter().find(|k| !allowed.contains(&k.as_str())) {
                Some(key) => Err(format!("{path} has no argument {key}")),
                None if agent.tools().script().is_none() => Err(format!("{path} needs script")),
                None => Ok(()),
            };
        }
        let (name, action) = match path.split_once('.') {
            Some((name, action)) => (name, Some(action)),
            None => (path, None),
        };
        if let Some(tool) = agent.find(name) {
            if !agent.tools().usable(tool)
                || (agent.tools().script().is_none()
                    && !agent.native.iter().any(|n| n.name == tool.name))
            {
                return Err(format!("{name} cannot be called"));
            }
            let properties = tool.schema["properties"].as_object().unwrap();
            if let Some(key) = named.iter().find(|k| !properties.contains_key(*k)) {
                return Err(format!("{name} has no argument {key}"));
            }
            if let Some(action) = action
                && !properties["action"]["enum"]
                    .as_array()
                    .is_some_and(|a| a.iter().any(|v| v == action))
            {
                return Err(format!("{name} has no action {action}"));
            }
            return Ok(());
        }
        let tools = crate::tool_defaults::definitions();
        if tools.iter().any(|d| d.name == name) {
            return Err(format!("missing tool {name}"));
        }
        // Not a tool: an argument or value of some tool the agent has.
        let mut known = BTreeSet::new();
        for tool in agent.catalog.iter().filter(|t| agent.tools().usable(t)) {
            vocabulary(&tool.schema, &mut known);
        }
        let word = code
            .split_once('=')
            .map_or(code, |(key, _)| key)
            .trim_matches('"');
        if known.contains(word) || LITERALS.contains(&word) {
            return Ok(());
        }
        Err(format!("unknown name {code:?}"))
    }
    /// Problems in one rendered prompt text.
    fn check(agent: &Agent, text: &str) -> Vec<String> {
        let mut problems = vec![];
        let canonical = crate::tool_defaults::definitions()
            .into_iter()
            .map(|d| d.name)
            .collect::<BTreeSet<_>>();
        let mut signatures = false;
        for line in text.lines() {
            if let Some(list) = line.strip_prefix("Native tools: ") {
                for name in list.split_once(". ").unwrap().0.split(", ") {
                    if let Err(e) = check_code(agent, name) {
                        problems.push(e);
                    }
                }
            }
            if line.contains("signatures") && line.ends_with(':') {
                signatures = true;
                continue;
            }
            if signatures && line.starts_with("- ") {
                let end = line.find(')').unwrap() + 1;
                if let Err(e) = check_code(agent, &line[2..end]) {
                    problems.push(e);
                }
                // A summary quotes the tool's own description: it may name other
                // tools in prose, but not ones this agent lacks.
                for c in MENTION.captures_iter(&line[end..]) {
                    let word = c.get(1).or(c.get(2)).unwrap().as_str();
                    if canonical.contains(word)
                        && !agent.tools().has(word)
                        && !line[..end].contains(word)
                    {
                        problems.push(format!("summary names missing tool {word}: {line}"));
                    }
                }
                continue;
            }
            signatures &= line.is_empty();
            for c in SPAN.captures_iter(line) {
                if let Err(e) = check_code(agent, &c[1]) {
                    problems.push(format!("{e} in {line:?}"));
                }
            }
            let prose = SPAN.replace_all(line, "`");
            for c in MENTION.captures_iter(&prose) {
                let word = c.get(1).or(c.get(2)).unwrap().as_str().to_lowercase();
                if canonical.contains(&word) {
                    problems.push(format!("bare tool name {word} in {line:?}"));
                }
            }
        }
        problems
    }

    #[test]
    fn prompts_name_only_tools_and_arguments_the_agent_has() {
        let mut problems = std::collections::BTreeMap::new();
        for agent in agents() {
            for role in [
                crate::BUILD_PROMPT,
                crate::PLAN_PROMPT,
                crate::EXPLORE_PROMPT,
            ] {
                let text = agent.tools().instructions(role);
                assert_eq!(text, agent.tools().instructions(role));
                let loading = agent.tools().guidance(crate::context::SKILL_LOADING);
                for problem in check(&agent, &format!("{text}\n{loading}")) {
                    problems.entry(problem).or_insert(agent.label.clone());
                }
            }
        }
        assert!(
            problems.is_empty(),
            "{} problems, first: {:#?}",
            problems.len(),
            problems.iter().take(20).collect::<Vec<_>>()
        );
    }

    #[test]
    fn the_checker_sees_wrong_tools_and_arguments() {
        let agent = agents().swap_remove(0);
        for (text, wrong) in [
            ("Use `report(partial=True)`.", true),
            ("`question(text=...)`", true),
            ("`criteria.invent(id=...)`", true),
            ("`no_such_tool`", true),
            ("Ask a child via task first.", true),
            ("`question(questions=[...], wait=\"blocking\")`", false),
            ("`criteria.met(id=..., evidence=...)`", false),
        ] {
            assert_eq!(!check(&agent, text).is_empty(), wrong, "{text}");
        }
    }

    #[test]
    fn a_missing_tool_is_not_excused_by_an_argument_of_the_same_name() {
        // `script` has an argument named `code`.
        let mut agents = agents().into_iter();
        let agent = agents.find(|a| a.label.ends_with("reading only")).unwrap();
        assert!(agent.find("code").is_none() && agent.find("script").is_some());
        assert!(!check(&agent, "Use `code` for definitions.").is_empty());
    }

    #[test]
    fn the_section_lists_native_and_script_only_tools() {
        for agent in agents() {
            let text = agent.tools().instructions("ROLE");
            assert_eq!(text.matches("Native tools: ").count(), 1);
            let native = text
                .lines()
                .find(|l| l.starts_with("Native tools: "))
                .unwrap();
            let asks = agent.tools().has("question");
            let question = agent.names.configured("question");
            assert_eq!(
                text.contains(&format!(
                    "- {question}(questions: [...], wait?: blocking|whenever)"
                )),
                asks,
                "{}",
                agent.label
            );
            assert!(!text.contains("- compact(") || agent.tools().has("compact"));
            let script = agent.tools().script().is_some();
            assert_eq!(native.contains("`tools.list()`"), script, "{}", agent.label);
            assert_eq!(
                native.contains("No other tools"),
                !script,
                "{}",
                agent.label
            );
            let listed = text.lines().filter(|l| l.starts_with("- ")).count();
            let callable = agent.tools().native().count() + agent.tools().scripted().count();
            assert_eq!(listed, callable, "{}", agent.label);
        }
    }

    #[test]
    fn only_root_is_told_to_end_its_turn_after_starting_background_work() {
        for agent in agents() {
            let text = agent.tools().instructions(crate::BUILD_PROMPT);
            let tools = agent.tools();
            let root =
                agent.label.contains("child=false") && tools.has("jobs") && tools.has("decisions");
            assert_eq!(
                text.contains("rely on the completion notice"),
                root,
                "{}",
                agent.label
            );
        }
    }

    #[test]
    fn a_model_without_tools_gets_no_tool_text() {
        let text = AgentTools {
            native: &[],
            catalog: &[],
            names: Names::default(),
            delegates: true,
        }
        .instructions(crate::EXPLORE_PROMPT);
        assert!(
            !text.contains('`') && !text.contains("Native tools"),
            "{text}"
        );
    }
}
