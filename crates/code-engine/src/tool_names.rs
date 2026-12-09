//! Frozen display definitions route to canonical implementations at dispatch.
use crate::tool_definition::HISTORIC_SHELL;
pub(crate) use crate::tool_definition::Names;
pub use crate::tool_definition::current;
use crate::{
    Control, State,
    schema::{EngineError, HistoryEvent},
    tools::ToolDefinition,
};
use code_config::{ConfigStore, tools::ToolOverride};
use std::collections::{BTreeMap, BTreeSet};
pub(crate) type Overrides = BTreeMap<String, ToolOverride>;
/// Overrides from a session's journal by current tool name. `offered`: their
/// surface had the shell tool under its historic name, which it keeps unless it
/// was configured, so its prompt bytes stay the same.
pub(crate) fn current_overrides(mut overrides: Overrides, offered: bool) -> Overrides {
    if overrides.contains_key("shell") {
        return overrides;
    }
    let mut shell = match overrides.remove(HISTORIC_SHELL) {
        Some(shell) => shell,
        None if offered => ToolOverride::default(),
        None => return overrides,
    };
    if shell.name.as_deref().is_none_or(|n| n == HISTORIC_SHELL) {
        shell.name = offered.then(|| HISTORIC_SHELL.to_owned());
    }
    overrides.insert("shell".into(), shell);
    overrides
}
/// Whether `tools`, shown under `overrides`, have the shell tool under its
/// historic canonical name.
pub(crate) fn historic<'a>(
    overrides: &Overrides,
    mut tools: impl Iterator<Item = &'a ToolDefinition>,
) -> bool {
    let names = names(overrides);
    tools.any(|tool| names.canonical(&tool.name) == HISTORIC_SHELL)
}
/// See [`crate::context::FrozenContext::refuse_shadowed`]: only possible in a
/// session from before the shell tool was renamed.
pub(crate) fn refuse_shadowed(snapshots: &BTreeMap<String, Overrides>) -> Result<(), EngineError> {
    match snapshots
        .values()
        .flatten()
        .find(|(key, o)| current(key) != "shell" && o.name.as_deref() == Some("shell"))
    {
        Some((key, _)) => Err(EngineError::bad(format!(
            "this session shows its {key} tool as shell, which is now another tool's name; start a new session"
        ))),
        None => Ok(()),
    }
}
/// Live overrides never use a historic name.
pub(crate) fn refuse_historic(snapshots: &BTreeMap<String, Overrides>) -> Result<(), EngineError> {
    match snapshots.values().find(|o| o.contains_key(HISTORIC_SHELL)) {
        Some(overrides) => apply(vec![], overrides).map(drop),
        None => Ok(()),
    }
}
pub(crate) fn snapshots(snapshot: &ConfigStore) -> BTreeMap<String, Overrides> {
    let mut out: BTreeMap<_, _> = snapshot
        .models()
        .map(|(p, _, m, _)| {
            let id = format!("{p}/{m}");
            let overrides = snapshot.tool_overrides(&id);
            (id, overrides)
        })
        .collect();
    out.insert(String::new(), snapshot.tool_overrides(""));
    for (provider, _) in snapshot.providers() {
        out.insert(
            format!("{provider}/"),
            snapshot.tool_overrides(&format!("{provider}/")),
        );
    }
    out
}
pub(crate) fn frozen(snapshots: &BTreeMap<String, Overrides>, id: &str) -> Overrides {
    snapshots
        .get(id)
        .or_else(|| {
            id.split_once('/')
                .and_then(|(p, _)| snapshots.get(&format!("{p}/")))
        })
        .or_else(|| snapshots.get(""))
        .cloned()
        .unwrap_or_default()
}
pub(crate) fn names(overrides: &Overrides) -> Names {
    Names {
        names: overrides
            .iter()
            .filter_map(|(c, o)| o.name.as_ref().map(|n| (c.clone(), n.clone())))
            .collect(),
    }
}
pub(crate) fn apply(
    mut defs: Vec<ToolDefinition>,
    overrides: &Overrides,
) -> Result<Vec<ToolDefinition>, EngineError> {
    let names = names(overrides);
    let canonical = crate::tool_defaults::definitions()
        .into_iter()
        .map(|d| d.name)
        .collect::<BTreeSet<_>>();
    let mut seen = BTreeSet::new();
    for (key, o) in overrides {
        if !canonical.contains(key) {
            let hint = match current(key) {
                name if name != key => format!("; the tool is now named {name}"),
                _ => String::new(),
            };
            return Err(EngineError::bad(format!(
                "unknown tool override {key}{hint}"
            )));
        }
        let name = o.name.as_deref().unwrap_or(key);
        if [
            "False", "None", "True", "and", "as", "assert", "async", "await", "break", "class",
            "continue", "def", "del", "elif", "else", "except", "finally", "for", "from", "global",
            "if", "import", "in", "is", "lambda", "nonlocal", "not", "or", "pass", "raise",
            "return", "try", "while", "with", "yield", "tools", "skills", "mcp", "store", "load",
        ]
        .contains(&name)
            || name.is_empty()
            || name.len() > 64
            || !name
                .bytes()
                .enumerate()
                .all(|(i, c)| c == b'_' || c.is_ascii_alphabetic() || (i > 0 && c.is_ascii_digit()))
            || (name != key && canonical.contains(name))
            // Shown calls of that name are shell calls.
            || (name == HISTORIC_SHELL && key != "shell")
            || !seen.insert(name)
        {
            return Err(EngineError::bad(format!(
                "invalid or colliding tool name {name}"
            )));
        }
    }
    // Also catch collisions with tools having no explicit override.
    let mut offered = BTreeSet::new();
    for d in &mut defs {
        let canonical = d.name.clone();
        if let Some(o) = overrides.get(&canonical) {
            if let Some(properties) = d.schema["properties"].as_object_mut() {
                for (name, p) in &o.parameters {
                    let prop = properties.get_mut(name).ok_or_else(|| {
                        EngineError::bad(format!("unknown parameter {canonical}.{name}"))
                    })?;
                    if let Some(text) = &p.description {
                        prop["description"] = serde_json::json!(text);
                    }
                }
            }
            d.description = o
                .description
                .clone()
                .unwrap_or_else(|| names.rewrite(&d.description));
        } else {
            d.description = names.rewrite(&d.description);
        }
        d.name = names.configured(&canonical).to_owned();
        if !offered.insert(d.name.clone()) {
            return Err(EngineError::bad("tool name collision"));
        }
    }
    defs.retain(|d| {
        overrides
            .get(names.canonical(&d.name))
            .is_none_or(|o| o.enabled != Some(false))
    });
    Ok(defs)
}
impl State {
    pub(crate) fn tool_overrides(&self) -> Overrides {
        let id = self.model().map(|m| m.id()).unwrap_or_default();
        self.context_state
            .frozen
            .as_ref()
            .map(|c| c.overrides(&id))
            .unwrap_or_else(|| self.store.tool_overrides(&id))
    }
    pub(crate) fn tool_names(&self) -> Names {
        names(&self.tool_overrides())
    }
}
impl Control {
    pub(crate) fn tool_names(&self, agent: &str) -> Names {
        let config = self.config.lock().unwrap().clone();
        let j = self.journal.lock().unwrap();
        let id = if agent == "root" {
            j.settings
                .model
                .as_deref()
                .or(config.config().default_model.as_deref())
        } else {
            j.agents.get(agent).and_then(|a| a.model.as_deref())
        }
        .unwrap_or("");
        let actual = j
            .requests
            .get(agent)
            .filter(|_| j.activities.contains_key(agent))
            .and_then(|p| {
                let body: serde_json::Value = serde_json::from_slice(&p.request.body).ok()?;
                Some(format!("{}/{}", p.provider_id, body["model"].as_str()?))
            });
        let id = actual.as_deref().unwrap_or(id);
        let context = j.histories.get(agent).and_then(|h| {
            h.iter().find_map(|e| {
                if let HistoryEvent::PromptContext { context } = e {
                    Some(context)
                } else {
                    None
                }
            })
        });
        if let Some(context) = context {
            return names(&context.overrides(id));
        }
        names(&config.tool_overrides(id))
    }
}
pub fn warnings(snapshot: &ConfigStore, id: &str) -> Vec<String> {
    let overrides = snapshot.tool_overrides(id);
    let mut out = vec![];
    for core in ["read", "edit", "write", "shell"] {
        if overrides
            .get(core)
            .is_some_and(|o| o.enabled == Some(false))
        {
            out.push(format!(
                "{id}: core tool {} is disabled",
                names(&overrides).configured(core)
            ));
        }
    }
    if let Err(error) = apply(crate::tool_defaults::definitions(), &overrides) {
        out.push(format!("{id}: {}", error.message));
    }
    out
}

/// Invalid emitted names must never poison the next provider request. Keep the
/// canonical journal unchanged so the failed result can explain the real name.
pub(crate) fn sanitize_history(
    history: &[crate::schema::HistoryEvent],
) -> Vec<crate::schema::HistoryEvent> {
    use crate::schema::HistoryEvent;
    fn safe(name: &str) -> String {
        if !name.is_empty()
            && name.len() <= 64
            && name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
        {
            return name.into();
        }
        format!(
            "invalid_tool_{}",
            &crate::context::digest(name.as_bytes())[..16]
        )
    }
    let mut out = history.to_vec();
    for event in &mut out {
        match event {
            HistoryEvent::Assistant {
                tool_calls, replay, ..
            } => {
                for call in tool_calls {
                    call.name = safe(&call.name);
                }
                if let Some(replay) = replay {
                    for item in &mut replay.items {
                        if matches!(item["type"].as_str(), Some("tool_use" | "function_call"))
                            && let Some(name) = item["name"].as_str()
                        {
                            item["name"] = serde_json::json!(safe(name));
                        }
                    }
                }
            }
            HistoryEvent::ToolCall { call }
            | HistoryEvent::CallUpdate { call, .. }
            | HistoryEvent::ScriptCall { call, .. } => call.name = safe(&call.name),
            HistoryEvent::ToolResult { name, .. } => *name = safe(name),
            _ => {}
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retired_search_override_is_an_unknown_tool() {
        let temp = tempfile::tempdir().unwrap();
        std::fs::write(temp.path().join("tools.json"), r#"{"search":{}}"#).unwrap();
        let store = ConfigStore::load(code_config::Directories {
            config: temp.path().into(),
            data: temp.path().join("data"),
            cache: temp.path().join("cache"),
        })
        .unwrap();
        let overrides = store.tool_overrides("");
        assert!(overrides.contains_key("search"));
        let error = apply(crate::tool_defaults::definitions(), &overrides).unwrap_err();
        assert_eq!(error.message, "unknown tool override search");
    }

    #[test]
    fn current_intel_overrides_rename_and_disable_tools() {
        let overrides: Overrides = serde_json::from_value(serde_json::json!({
            "code":{"name":"syntax"}, "graph":{"enabled":false}
        }))
        .unwrap();
        let defs = apply(crate::intel::definitions(), &overrides).unwrap();
        assert!(defs.iter().any(|d| d.name == "syntax"));
        assert!(
            !defs
                .iter()
                .any(|d| d.name == "code" || d.name == "graph" || d.name == "search")
        );
        assert_eq!(names(&overrides).canonical("syntax"), "code");
    }

    /// Answers "go" with the shell command in `command`, called by the name in
    /// `as`, and keeps the tools and the messages it was given.
    #[cfg(unix)]
    const ADAPTER: &str = r#"cp "$1" "$3/tools"; cp "$2" "$3/messages"; case "$4" in go*) printf '%s\n' "{\"type\":\"tool_call\",\"id\":\"c$$\",\"name\":\"$(cat "$3/as")\",\"arguments\":{\"command\":\"$(cat "$3/command")\"}}" '{"type":"done","stopReason":"tool_use"}';; *) printf '%s\n' '{"type":"text","delta":"done"}' '{"type":"done","stopReason":"end_turn"}';; esac"#;

    #[cfg(unix)]
    #[tokio::test]
    async fn a_session_from_before_the_rename_keeps_the_name_and_the_gate() {
        use crate::{EngineEvent, Session};
        use serde_json::{Value, json};
        let (temp, store) = crate::test_support::store(json!({
            "defaultModel":"p/m", "permissions":{"mode":"unattended"}}));
        let root = temp.path().to_owned();
        let config = store.directories().config;
        std::fs::create_dir_all(config.join("providers")).unwrap();
        let provider = json!({"type":"command", "command":{
            "argv":["sh", "-c", ADAPTER, "adapter", "{toolsFile}", "{messagesFile}", root, "{message}"],
            "output":"jsonl"},
            "models":{"m":{"capabilities":{"input":["text"],"output":["text"],"tools":true}}}});
        std::fs::write(config.join("providers/p.json"), provider.to_string()).unwrap();
        let store = ConfigStore::load(store.directories()).unwrap();
        let turn = async |session: &Session, name: &str, command: &str| {
            std::fs::write(root.join("as"), name).unwrap();
            std::fs::write(root.join("command"), command).unwrap();
            let mut turn = session.send("go");
            while !matches!(turn.recv().await, Some(EngineEvent::TurnEnd { .. }) | None) {}
            let tools: Value =
                serde_json::from_slice(&std::fs::read(root.join("tools")).unwrap()).unwrap();
            let tools = tools.as_array().unwrap().clone();
            let names: Vec<_> = tools.iter().map(|t| t["name"].clone()).collect();
            let result = session.control.journal.lock().unwrap().histories["root"]
                .iter()
                .rev()
                .find_map(|event| match event {
                    HistoryEvent::ToolResult {
                        output, is_error, ..
                    } => Some((*is_error, output.clone())),
                    _ => None,
                })
                .unwrap();
            (names, result)
        };
        let session = Session::create(store.clone(), root.clone(), Default::default()).unwrap();
        session.rename("t").unwrap();
        let id = session.id();
        let (names, (is_error, output)) = turn(&session, "shell", "pwd").await;
        assert!(!is_error, "{output}");
        assert!(names.contains(&json!("shell")) && !names.contains(&json!("bash")));
        // A new session does not know the old name, whoever asks for it.
        let (_, (is_error, _)) = turn(&session, "bash", "pwd").await;
        assert!(is_error);
        session.shutdown().await.unwrap();

        // What the session would look like had it been written before the rename.
        let contexts = store.directories().data.join("sessions").join(&id);
        for entry in std::fs::read_dir(contexts.join("agents/root/contexts")).unwrap() {
            let path = entry.unwrap().path();
            let text = std::fs::read_to_string(&path).unwrap();
            let text = text
                .replace(r#""name":"shell""#, r#""name":"bash""#)
                .replace(r#"\"name\":\"shell\""#, r#"\"name\":\"bash\""#);
            std::fs::write(path, text).unwrap();
        }
        let session = Session::resume(store.clone(), &id, Default::default()).unwrap();
        let (names, (is_error, output)) = turn(&session, "bash", "pwd").await;
        assert!(!is_error, "{output}");
        assert!(names.contains(&json!("bash")) && !names.contains(&json!("shell")));
        let messages = std::fs::read_to_string(root.join("messages")).unwrap();
        assert!(!messages.contains(r#""name":"shell""#), "{messages}");
        // Its calls meet the same gate: a write needs the safety model.
        let (_, (is_error, output)) = turn(&session, "bash", "touch made").await;
        assert!(is_error && output.contains("safety model"), "{output}");
        assert!(!root.join("made").exists());
        session.shutdown().await.unwrap();

        // Live configuration gets no alias: neither on nor off by its old name.
        for tools in [
            json!({"bash":{"enabled":false}}),
            json!({"bash":{"enabled":false}, "shell":{"enabled":true}}),
        ] {
            std::fs::write(config.join("tools.json"), tools.to_string()).unwrap();
            let store = ConfigStore::load(store.directories()).unwrap();
            let session = Session::create(store, root.clone(), Default::default()).unwrap();
            for _ in 0..2 {
                let error = session.state.lock().await.freeze_context().unwrap_err();
                assert!(error.message.ends_with("now named shell"), "{error}");
            }
            session.shutdown().await.unwrap();
        }
    }

    #[test]
    fn only_a_surface_offered_the_old_name_keeps_it() {
        use serde_json::json;
        let definition = |name: &&str| ToolDefinition {
            name: name.to_string(),
            description: String::new(),
            schema: json!({}),
        };
        let overrides = |value| serde_json::from_value::<Overrides>(value).unwrap();
        let shown = |before, offered: &[&str]| {
            let before = overrides(before);
            let offered: Vec<_> = offered.iter().map(definition).collect();
            let historic = historic(&before, offered.iter());
            let names = names(&current_overrides(before, historic));
            assert_eq!(names.canonical(names.configured("shell")), "shell");
            names.configured("shell").to_owned()
        };
        assert_eq!(shown(json!({}), &["read", "bash"]), "bash");
        assert_eq!(shown(json!({"bash":{}}), &["bash"]), "bash");
        assert_eq!(shown(json!({"bash":{"name":"bash"}}), &["bash"]), "bash");
        assert_eq!(shown(json!({"bash":{"name":"run"}}), &["run"]), "run");
        assert_eq!(shown(json!({"bash":{"name":"run"}}), &[]), "run");
        // Another tool had the name that is now canonical.
        let collides = || json!({"grep":{"name":"shell"}});
        assert_eq!(shown(collides(), &["shell", "bash"]), "bash");
        assert_eq!(shown(json!({"bash":{"name":"shell"}}), &["shell"]), "shell");
        for snapshot in [
            collides(),
            json!({"bash":{"name":"shell"}}),
            json!({"shell":{"name":"bash"}}),
            json!({}),
        ] {
            let refused = snapshot == collides();
            let snapshots = BTreeMap::from([(String::new(), overrides(snapshot))]);
            assert_eq!(refuse_shadowed(&snapshots).is_err(), refused);
        }
        // A fresh surface of the same session, and new sessions.
        assert_eq!(shown(json!({"bash":{"name":"bash"}}), &[]), "shell");
        assert_eq!(shown(json!({}), &["shell"]), "shell");
        assert_eq!(shown(json!({"shell":{"name":"bash"}}), &["bash"]), "bash");
        let renamed = overrides(json!({"grep":{"name":"bash"}}));
        assert!(!historic(&renamed, [definition(&"bash")].iter()));
        assert!(apply(vec![], &renamed).is_err());
        assert!(apply(vec![], &overrides(json!({"shell":{"name":"bash"}}))).is_ok());
        let disabled = current_overrides(overrides(json!({"bash":{"enabled":false}})), false);
        assert_eq!(disabled["shell"].enabled, Some(false));
        // Both names only come from live configuration, which is refused.
        let live = json!({"bash":{"enabled":false}, "shell":{"enabled":true}});
        assert!(current_overrides(overrides(live), false).contains_key("bash"));
        let error = apply(
            crate::tool_defaults::definitions(),
            &overrides(json!({"bash":{"enabled":false}})),
        )
        .unwrap_err();
        assert_eq!(
            error.message,
            "unknown tool override bash; the tool is now named shell"
        );
    }

    #[test]
    fn the_word_shell_is_rewritten_only_where_code_names_the_tool() {
        let overrides: Overrides =
            serde_json::from_value(serde_json::json!({"shell":{"name":"run"}})).unwrap();
        let names = names(&overrides);
        for (text, expected) in [
            ("Fresh shell per call", "Fresh shell per call"),
            ("use `shell` (curl)", "use `run` (curl)"),
            ("`shell` starts a shell", "`run` starts a shell"),
            ("such as shell(command=...)", "such as run(command=...)"),
        ] {
            assert_eq!(names.rewrite(text), expected);
        }
    }

    /// A check that matches the old tool name would never fire. The program, the
    /// shell value and the language `bash` are counted, or have files of their own.
    #[test]
    fn no_source_uses_the_old_tool_name() {
        const ABOUT_SHELLS: [&str; 11] = [
            "code-engine/src/intel/lang.rs",
            "code-engine/src/permissions/classify",
            "code-engine/src/permissions/credential_stores/tests.rs",
            "code-engine/src/permissions/referenced",
            "code-engine/src/permissions/tests.rs",
            "code-engine/src/tool_defaults.rs",
            "code-engine/src/tool_definition.rs",
            "code-engine/src/tool_names.rs",
            "code-engine/src/tools/shells.rs",
            "code-engine/src/user_terminal",
            "code-tui/src/highlight.rs",
        ];
        const USES: [(&str, usize); 9] = [
            ("code-acp/src/mapping.rs", 1),                         // old calls
            ("code-engine/skills/cockpit-code-config/SKILL.md", 1), // shell value
            ("code-engine/src/goal_controller.rs", 1),              // default shell
            ("code-engine/src/guidance_selector.rs", 1),            // file type
            ("code-engine/src/permissions/credential_stores/mod.rs", 2), // shells a command runs
            ("code-engine/src/permissions/mod.rs", 2),              // grant key
            ("code-engine/src/tools/mod.rs", 1),                    // default shell
            ("code-tui/src/app.rs", 1),                             // highlighting
            ("code-tui/src/transcript/calls.rs", 2),                // highlighting, old calls
        ];
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .unwrap();
        let mut found = std::collections::BTreeMap::new();
        for entry in ignore::Walk::new(root).flatten() {
            let path = entry.path();
            let name = path
                .strip_prefix(root)
                .unwrap()
                .to_string_lossy()
                .replace(std::path::MAIN_SEPARATOR, "/");
            if !(name.ends_with(".rs") || name.ends_with(".md"))
                || ABOUT_SHELLS.iter().any(|about| name.starts_with(about))
            {
                continue;
            }
            let text = std::fs::read_to_string(path).unwrap();
            let forms = [
                "\"bash\"",
                "\\\"bash\\\"",
                "`bash`",
                "[bash",
                ",bash]",
                "bash(",
            ];
            let uses: usize = forms.map(|form| text.matches(form).count()).iter().sum();
            if uses > 0 {
                found.insert(name, uses);
            }
        }
        let expected = USES.map(|(name, uses)| (name.to_owned(), uses));
        assert_eq!(found, expected.into());
    }
}
