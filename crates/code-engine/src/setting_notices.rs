//! Settings notices: agents hear about a setting only when its effective value
//! differs from the one they know, once per key at the next model boundary.
use crate::{State, schema::*, sessions::SessionSettings};
use code_config::ConfigStore;
use serde_json::{Value, json};

fn model<'a>(settings: &'a SessionSettings, store: &'a ConfigStore) -> Option<&'a str> {
    let exclusive = settings.exclusive.as_ref();
    exclusive
        .map(|ex| ex.model.as_str())
        .or(settings.model.as_deref())
        .or(store.config().default_model.as_deref())
}
/// The effort a request to `model` uses; as requested if the model is unknown.
fn effort(store: &ConfigStore, model: Option<&str>, requested: Option<&str>) -> Value {
    json!(
        model
            .and_then(|id| store.model(id))
            .and_then(|(_, config)| config.reasoning.resolve(requested).ok())
            .unwrap_or_else(|| requested.map(str::to_owned))
    )
}
/// A setting as agents see it: defaults from the configuration applied.
fn effective(settings: &SessionSettings, store: &ConfigStore, key: &str) -> Option<Value> {
    Some(match key {
        "mode" => json!(settings.mode.unwrap_or(store.config().permissions.mode)),
        "model" => json!(model(settings, store)),
        "effort" => effort(store, model(settings, store), settings.effort.as_deref()),
        "safetyModel" => json!(crate::exclusive::safety(settings)),
        "mcps" => json!(crate::exclusive::enabled_mcps(settings, store)),
        key => serde_json::to_value(settings).ok()?.get(key)?.clone(),
    })
}
/// The value agents know before a change. The effort of a model still being
/// discovered is kept as requested, to be resolved when it is compared.
pub(crate) fn known(settings: &SessionSettings, store: &ConfigStore, key: &str) -> Option<Value> {
    let model = model(settings, store);
    if key == "effort" && model.is_some_and(|id| store.model(id).is_none()) {
        return Some(json!({"model":model, "requested":settings.effort}));
    }
    effective(settings, store, key)
}
/// The new effective value, unless it is the one an agent knows.
fn changed(
    settings: &SessionSettings,
    store: &ConfigStore,
    key: &str,
    known: &Value,
) -> Option<Value> {
    // Compared once the model is discovered: its default is not known before.
    if key == "effort"
        && model(settings, store).is_some_and(|id| crate::discovery::pending_model(store, id))
    {
        return None;
    }
    let value = effective(settings, store, key)?;
    let unchanged = if key == "effort" && known.is_object() {
        value == effort(store, known["model"].as_str(), known["requested"].as_str())
    } else {
        value == *known
    };
    (!unchanged).then_some(value)
}
impl State {
    /// Deliver this agent's merged settings notices.
    pub(crate) fn deliver_settings(&self) -> Result<(), EngineError> {
        let store = self.control.config.lock().unwrap().clone();
        let notices = self
            .control
            .journal
            .lock()
            .unwrap()
            .setting_notices(&self.agent_id, |settings, key, known| {
                changed(settings, &store, key, known)
            });
        for (key, value) in notices {
            let text = match key.as_str() {
                "mcps" if !self.has_tool("script") => {
                    format!("MCP enabled servers changed to {value}.")
                }
                "mcps" => format!(
                    "MCP enabled servers changed to {value}. MCP tools are available only through script as mcp.<server>.<tool>; use tools.search(query) or tools.describe(name)."
                ),
                key => format!("Session setting {key} changed to {value}"),
            };
            // Append first: a crash can repeat a notice but cannot lose it.
            self.control
                .commit(&self.agent_id, HistoryEvent::SystemReminder { text })?;
            self.control
                .commit(&self.agent_id, HistoryEvent::SettingNoticed { key, value })?;
        }
        self.deliver_terminal()
    }
    /// The frozen catalog keeps user actions; say when blocking wait changes with mode.
    fn deliver_terminal(&self) -> Result<(), EngineError> {
        const KEY: &str = "terminal";
        // Tools not frozen yet, or not restored yet after a resume, come first.
        if self.context_state.frozen.is_none() || !self.offers_user_action() {
            return Ok(());
        }
        let native = self.native_user_terminal();
        if !native && !self.has_tool("script") {
            return Ok(());
        }
        let current = json!(self.control.terminal_availability_notice());
        let known = {
            let journal = self.control.journal.lock().unwrap();
            crate::user_terminal::normalize_terminal_notice(
                journal.setting_known(&self.agent_id, KEY),
                native,
            )
        };
        if current == known {
            return Ok(());
        }
        let (subject_cap, subject_low, verb_allow, verb_remain, verb_be) =
            if self.offers_user_script() {
                (
                    "User terminal and user script tools",
                    "user terminal and user script tools",
                    "allow",
                    "remain",
                    "are",
                )
            } else {
                ("User terminal", "user terminal", "allows", "remains", "is")
            };
        let text = match current.as_str() {
            Some("full") if native => {
                format!("{subject_cap} {verb_allow} blocking and non-blocking wait again: the session is no longer unattended.")
            }
            Some("full") => self.tool_names().rewrite(&format!(
                "{subject_cap} {verb_be} available through script; `tools.describe(name='terminal')` returns the schema."
            )),
            Some("whenever_only") => {
                format!("The session is now unattended: {subject_low} {verb_remain} available with wait: \"whenever\" only (a blocking request is treated as whenever). Queued items wait for the user.")
            }
            _ if native => {
                // The boundary refuses such a session.
                return Ok(());
            }
            _ => {
                format!("{subject_cap} {verb_be} disabled: there is no interactive terminal frontend. Calls will be refused.")
            }
        };
        self.control
            .commit(&self.agent_id, HistoryEvent::SystemReminder { text })?;
        self.control.commit(
            &self.agent_id,
            HistoryEvent::SettingNoticed {
                key: KEY.into(),
                value: current,
            },
        )?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Session, SessionOptions, sessions::AgentRecord};
    use code_config::PermissionMode;
    use std::collections::BTreeSet;

    fn store() -> (tempfile::TempDir, ConfigStore) {
        let (temp, store) = crate::test_support::store(json!({"defaultModel":"p/m"}));
        let providers = store.directories().config.join("providers");
        std::fs::create_dir_all(&providers).unwrap();
        std::fs::write(
            providers.join("p.json"),
            json!({"type":"command", "command":{"argv":["unused-provider"]},
                "models":{"m":{"capabilities":{"output":["text"]},
                    "reasoning":{"efforts":["low","medium","high"],"default":"medium"}}}})
            .to_string(),
        )
        .unwrap();
        std::fs::create_dir_all(store.directories().config.join("mcps")).unwrap();
        std::fs::write(
            store.directories().config.join("mcps/off.json"),
            json!({"transport":"stdio","command":"unused-mcp"}).to_string(),
        )
        .unwrap();
        let store = ConfigStore::load(store.directories()).unwrap();
        (temp, store)
    }
    /// What `agent` is told at its next model boundary.
    async fn told(session: &Session, agent: &str) -> Vec<String> {
        let notices = |session: &Session| {
            session.control.journal.lock().unwrap().histories[agent]
                .iter()
                .filter_map(|event| match event {
                    HistoryEvent::SystemReminder { text } => {
                        Some(crate::injection::body(text).unwrap_or(text).to_owned())
                    }
                    _ => None,
                })
                .collect::<Vec<_>>()
        };
        let before = notices(session).len();
        let mut state = session.state.lock().await;
        state.agent_id = agent.into();
        state.drain_mailbox().unwrap();
        state.agent_id = "root".into();
        drop(state);
        notices(session).split_off(before)
    }
    fn set_effort(session: &Session, value: Option<&str>) {
        session.set_effort(value.map(str::to_owned)).unwrap();
    }
    fn child(session: &Session, id: &str, active: bool) {
        let mut journal = session.control.journal.lock().unwrap();
        journal
            .register(AgentRecord {
                agent_id: id.into(),
                parent_id: Some("root".into()),
                agent: "build".into(),
                model: None,
                status: "running".into(),
                created_at: crate::sessions::now(),
                stable_prompt: String::new(),
            })
            .unwrap();
        if active {
            journal
                .append(
                    id,
                    HistoryEvent::User {
                        text: "work".into(),
                        attachments: vec![],
                    },
                )
                .unwrap();
        }
    }

    #[tokio::test]
    async fn only_effective_changes_are_told_once_with_the_final_value() {
        let (temp, store) = store();
        let session = Session::create(store, temp.path().to_owned(), Default::default()).unwrap();
        // Unset and its configured default are the same effort.
        set_effort(&session, Some("medium"));
        assert!(told(&session, "root").await.is_empty());
        set_effort(&session, Some("high"));
        set_effort(&session, None);
        assert!(told(&session, "root").await.is_empty());
        set_effort(&session, Some("high"));
        set_effort(&session, Some("low"));
        let low = ["Session setting effort changed to \"low\""];
        assert_eq!(told(&session, "root").await, low);
        assert!(told(&session, "root").await.is_empty());
        set_effort(&session, Some("high"));
        set_effort(&session, Some("low"));
        assert!(told(&session, "root").await.is_empty());
        // Naming the default model explicitly changes nothing but the effort.
        session.set_model("p/m").unwrap();
        assert_eq!(
            told(&session, "root").await,
            ["Session setting effort changed to \"medium\""]
        );
        session.set_mcps(BTreeSet::from(["off".into()])).unwrap();
        session.set_mcps(BTreeSet::new()).unwrap();
        assert!(told(&session, "root").await.is_empty());
        session.set_mcps(BTreeSet::from(["off".into()])).unwrap();
        let mcps = told(&session, "root").await;
        assert!(
            mcps.len() == 1 && mcps[0].starts_with("MCP enabled servers changed to [\"off\"]."),
            "{mcps:?}"
        );
        session.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn each_active_agent_is_told_shared_settings_only() {
        let (temp, store) = store();
        let session = Session::create(store, temp.path().to_owned(), Default::default()).unwrap();
        child(&session, "active", true);
        child(&session, "new", false);
        set_effort(&session, Some("high"));
        session.set_mode(PermissionMode::Auto).unwrap();
        session.set_mode(PermissionMode::Yolo).unwrap();
        let mode = "Session setting mode changed to \"yolo\"";
        assert_eq!(told(&session, "active").await, [mode]);
        // It starts from the current value.
        assert!(told(&session, "new").await.is_empty());
        assert_eq!(
            told(&session, "root").await,
            ["Session setting effort changed to \"high\"", mode]
        );
        // Known values are per agent: only the one told in between hears more.
        session.set_mode(PermissionMode::Auto).unwrap();
        assert_eq!(told(&session, "active").await.len(), 1);
        session.set_mode(PermissionMode::Yolo).unwrap();
        assert_eq!(told(&session, "active").await, [mode]);
        assert!(told(&session, "root").await.is_empty());
        session.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn a_changed_default_mode_is_told_once() {
        let (temp, store) = store();
        let file = store.directories().config.join("config.json");
        let default = |mode: &str| {
            let config = json!({"defaultModel":"p/m", "permissions":{"mode":mode}});
            std::fs::write(&file, config.to_string()).unwrap();
        };
        let session =
            Session::create(store.clone(), temp.path().to_owned(), Default::default()).unwrap();
        let id = session.id();
        child(&session, "active", true);
        let reload = |session: &Session, mode: &str| {
            default(mode);
            session.reload_configuration().unwrap();
        };
        reload(&session, "auto");
        reload(&session, "manual");
        assert!(told(&session, "root").await.is_empty());
        reload(&session, "yolo");
        let notice = "Session setting mode changed to \"yolo\"";
        for agent in ["root", "active"] {
            assert_eq!(told(&session, agent).await, [notice]);
            assert!(told(&session, agent).await.is_empty());
        }
        assert!(session.settings().mode.is_none());
        // With a mode of its own, the default does not matter to the session.
        session.set_mode(PermissionMode::Yolo).unwrap();
        reload(&session, "auto");
        assert!(told(&session, "root").await.is_empty());
        assert_eq!(session.control.mode(), PermissionMode::Yolo);
        session.shutdown().await.unwrap();
        let session = Session::resume(store, &id, SessionOptions::default()).unwrap();
        assert!(told(&session, "active").await.is_empty());
        session.shutdown().await.unwrap();
    }

    #[test]
    fn an_undiscovered_models_effort_is_compared_once_discovered() {
        let (_dir, store) = store();
        let provider = store.directories().config.join("providers/p.json");
        let model = json!({"type":"command",
            "command":{"argv":["unused-provider"], "discover":{"argv":["unused-models"]}}});
        std::fs::write(&provider, model.to_string()).unwrap();
        let pending = ConfigStore::load(store.directories()).unwrap();
        assert!(crate::discovery::pending_model(&pending, "p/m"));
        let mut settings = SessionSettings::default();
        let before = known(&settings, &pending, "effort").unwrap();
        for (requested, notice) in [
            (None, None),
            (Some("medium"), None),
            (Some("high"), Some(json!("high"))),
        ] {
            settings.effort = requested.map(str::to_owned);
            assert_eq!(changed(&settings, &pending, "effort", &before), None);
            assert_eq!(changed(&settings, &store, "effort", &before), notice);
        }
        // From a discovered model to one still pending: nothing to tell yet.
        settings.effort = None;
        let medium = json!("medium");
        assert_eq!(changed(&settings, &pending, "effort", &medium), None);
        assert_eq!(changed(&settings, &store, "effort", &medium), None);
    }

    #[tokio::test]
    async fn a_null_known_value_survives_replay() {
        let (temp, store) = store();
        let provider = store.directories().config.join("providers/p.json");
        let model = json!({"type":"command", "command":{"argv":["unused-provider"]},
            "models":{"m":{"capabilities":{"output":["text"]},
                "reasoning":{"efforts":["low","medium","high"]}}}});
        std::fs::write(provider, model.to_string()).unwrap();
        let store = ConfigStore::load(store.directories()).unwrap();
        for (undone, notices) in [(false, 1), (true, 0)] {
            let session =
                Session::create(store.clone(), temp.path().to_owned(), Default::default()).unwrap();
            let id = session.id();
            set_effort(&session, Some("medium"));
            if undone {
                set_effort(&session, None);
            }
            session.shutdown().await.unwrap();
            let session = Session::resume(store.clone(), &id, SessionOptions::default()).unwrap();
            assert_eq!(told(&session, "root").await.len(), notices);
            session.shutdown().await.unwrap();
        }
    }

    #[tokio::test]
    async fn rotating_the_context_tells_no_one_again() {
        let (temp, store) = store();
        let session = Session::create(store, temp.path().to_owned(), Default::default()).unwrap();
        session.set_mode(PermissionMode::Yolo).unwrap();
        assert_eq!(told(&session, "root").await.len(), 1);
        child(&session, "later", true);
        {
            let mut journal = session.control.journal.lock().unwrap();
            let kept = journal.histories["root"].clone();
            journal.rotate("root", kept).unwrap();
        }
        assert!(told(&session, "later").await.is_empty());
        assert!(told(&session, "root").await.is_empty());
        session.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn resume_delivers_a_pending_change_once() {
        let (temp, store) = store();
        let session =
            Session::create(store.clone(), temp.path().to_owned(), Default::default()).unwrap();
        let id = session.id();
        child(&session, "active", true);
        child(&session, "new", false);
        set_effort(&session, Some("low"));
        assert_eq!(told(&session, "root").await.len(), 1);
        session.set_mode(PermissionMode::Yolo).unwrap();
        session.shutdown().await.unwrap();
        for (root, active) in [(1, 1), (0, 0)] {
            let session = Session::resume(store.clone(), &id, SessionOptions::default()).unwrap();
            assert_eq!(told(&session, "root").await.len(), root);
            assert_eq!(told(&session, "active").await.len(), active);
            assert!(told(&session, "new").await.is_empty());
            session.shutdown().await.unwrap();
        }
    }
}
