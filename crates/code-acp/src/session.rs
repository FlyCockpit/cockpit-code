//! One ACP session: an engine `Session`, its prompt queue, deferred settings
//! and the event loop that turns engine events into `session/update`s,
//! permission requests and question forms.

use crate::mapping::{self, clip, text_block, text_content};
use crate::rpc::{Out, RpcError, conforms};
use crate::view::View;
use code_config::{ConfigStore, Modality, PermissionMode};
use code_engine::Session;
use code_engine::schema::{
    ApprovalDecision, ApprovalRequest, EngineEvent, HistoryEvent, QuestionRecord, QuestionSpec,
};
use serde_json::{Value, json};
use std::collections::{HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use tokio::sync::mpsc;

#[derive(Clone, Copy, Default)]
pub struct ClientCaps {
    /// `clientCapabilities.elicitation.form`: structured question forms.
    pub elicitation_form: bool,
}

#[derive(Clone)]
pub enum Action {
    Send(String, Vec<code_engine::schema::Attachment>),
    Compact(Option<String>),
    Prune,
    Guidance,
    Decisions(String),
    Ledger(String),
    Subagents(String),
    Goal(String),
}

/// Settings chosen before the first prompt. Applying them would create the
/// session on disk, so they wait for the first prompt.
#[derive(Default)]
struct Pending {
    mode: Option<PermissionMode>,
    model: Option<String>,
    effort: Option<Option<String>>,
    safety: Option<String>,
}

/// A permission request in flight. Dropping it ends the wait.
struct Asking {
    call_id: String,
    synthetic: bool,
    _wait: tokio::sync::oneshot::Sender<()>,
}

#[derive(Default)]
struct State {
    inflight: Option<Value>,
    queue: VecDeque<(Value, Action)>,
    /// Mid-turn prompts held by the engine queue: (queue id, request).
    engine_queued: Vec<(u64, Value)>,
    /// Prompts the engine delivered into the running turn (steer,
    /// interrupt): answered when that turn ends.
    attached: Vec<Value>,
    cancel_requested: bool,
    last_error: Option<String>,
    materialized: bool,
    pending: Pending,
    asked: HashSet<String>,
    /// Real tool calls whose ACP permission request is still unresolved.
    approving: HashSet<String>,
    /// Approvals the client is being asked for, by approval id.
    asking: std::collections::HashMap<String, Asking>,
    /// Calls from `approving` that reached a terminal status before their
    /// approval callback ran. Both sets are updated, and terminal updates are
    /// published, under this lock, so an approval never overwrites a terminal
    /// status; entries are removed when the approval resolves.
    terminal_calls: HashSet<String>,
}

pub struct AcpSession {
    /// The id the client uses. After a `session/load` fork it names the source
    /// session while `session` is the fork.
    pub acp_id: String,
    session: Session,
    pub store: ConfigStore,
    pub out: Arc<Out>,
    caps: ClientCaps,
    state: Mutex<State>,
    /// Ends the event loop after `session/close`.
    stop: tokio::sync::Notify,
}

use crate::mapping::stop_reason;
pub use crate::mapping::{MODES, mode_id, parse_mode};

impl AcpSession {
    /// Wrap an opened session and start its event loop. `materialized` is
    /// false for a fresh `session/new` session that has nothing on disk yet.
    pub fn start(
        acp_id: String,
        session: Session,
        store: ConfigStore,
        out: Arc<Out>,
        caps: ClientCaps,
        materialized: bool,
        initial_mode: Option<PermissionMode>,
    ) -> Arc<Self> {
        let rx = session.subscribe();
        let health = session.clone();
        tokio::spawn(async move {
            health.mcp_health_check().await;
        });
        let this = Arc::new(Self {
            acp_id,
            session,
            store,
            out,
            caps,
            stop: tokio::sync::Notify::new(),
            state: Mutex::new(State {
                materialized,
                ..Default::default()
            }),
        });
        if let Some(mode) = initial_mode {
            let _ = this.set_mode(mode);
        }
        tokio::spawn(this.clone().events(rx));
        this
    }

    fn decisions_command(&self, command: &str) -> Result<Value, code_engine::schema::EngineError> {
        let mut words = command
            .splitn(3, char::is_whitespace)
            .filter(|s| !s.is_empty());
        let action = words.next().unwrap_or("list");
        if action == "list" {
            return self
                .session
                .search_decisions(json!({"status":"open","limit":100}));
        }
        if action == "search" {
            return self.session.search_decisions(json!({"action":"search","query":command.strip_prefix("search").unwrap_or("").trim(),"status":"any","limit":100}));
        }
        let id = words
            .next()
            .ok_or_else(|| code_engine::schema::EngineError::bad("decision id required"))?;
        let text = words
            .next()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let review = match action {
            "keep" => code_engine::DecisionReview::Keep,
            "change" => code_engine::DecisionReview::Change {
                steering: text.ok_or_else(|| {
                    code_engine::schema::EngineError::bad("change requires steering")
                })?,
            },
            "discuss" => code_engine::DecisionReview::Discuss { question: text },
            _ => {
                return Err(code_engine::schema::EngineError::bad(
                    "use /decisions list|search|keep|change|discuss",
                ));
            }
        };
        let fork_id = self.session.review_decision(id, review)?;
        Ok(json!({"id":id,"forkId":fork_id,"openCount":self.session.decision_open_count()}))
    }

    // ---- prompts ---------------------------------------------------------

    /// Start a prompt. A prompt that arrives mid-turn goes to the engine
    /// queue with config `queueDefault`: next turn (steer while foreground
    /// tasks run), steer or interrupt.
    /// It is answered when the turn that consumed it ends. Compactions,
    /// prompts behind other local ones and prompts after a cancel wait
    /// locally for the turn to end.
    pub fn prompt(self: &Arc<Self>, id: Value, action: Action) {
        if let Action::Subagents(command) = &action {
            let result = if command.is_empty() {
                Ok(())
            } else {
                self.set_config("subagents", command)
            };
            match result {
                Ok(()) => {
                    self.announce_settings();
                    self.message(&format!(
                        "Subagents: {}{}\n",
                        if self.session.subagents() == code_engine::SubagentMode::Flat {
                            "flat"
                        } else {
                            "tree"
                        },
                        if self.session.subagents_locked() {
                            " (fixed for this session)"
                        } else {
                            " (change before the first message)"
                        }
                    ));
                    self.out.respond(&id, json!({"stopReason":"end_turn"}));
                }
                Err(error) => self.out.fail(&id, error),
            }
            return;
        }
        if let Action::Ledger(command) = &action {
            match crate::ledger::command(&self.session, command) {
                Ok(value) => {
                    self.message(&crate::ledger::text(&value));
                    self.out.respond(&id, json!({"stopReason":"end_turn","_meta":{"cockpit-code":{"approvalLedger":value}}}));
                }
                Err(e) => self.out.fail(&id, RpcError::params(e.message)),
            }
            return;
        }
        if let Action::Decisions(command) = &action {
            match self.decisions_command(command) {
                Ok(value) => {
                    self.message(&serde_json::to_string_pretty(&value).unwrap());
                    self.out.respond(&id,json!({"stopReason":"end_turn","_meta":{"cockpit-code":{"openDecisions":self.session.open_decisions(),"decisionOpenCount":self.session.decision_open_count()}}}));
                }
                Err(e) => self.out.fail(&id, RpcError::params(e.message)),
            }
            return;
        }
        if matches!(action, Action::Guidance) {
            self.message(&self.session.guidance_report());
            self.out.respond(&id, json!({"stopReason":"end_turn"}));
            return;
        }
        if let Action::Goal(command) = &action {
            let handled = match command.as_str() {
                "pause" => Some(self.session.goal_pause()),
                "clear" => Some(self.session.goal_clear()),
                "" | "status" => {
                    self.message(
                        &serde_json::to_string_pretty(&self.session.goal_status()).unwrap(),
                    );
                    Some(Ok(()))
                }
                _ => None,
            };
            if let Some(result) = handled {
                match result {
                    Ok(()) => self.out.respond(&id, json!({"stopReason":"end_turn"})),
                    Err(e) => self.out.fail(&id, RpcError::internal(e.message)),
                };
                return;
            }
        }
        let mut st = self.state.lock().unwrap();
        if st.inflight.is_some() || self.session.is_active() {
            if let Action::Send(text, attachments) = &action
                && st.queue.is_empty()
                && !st.cancel_requested
                && st.materialized
            {
                let class = self
                    .session
                    .queue_class("root", self.store.config().queue_default);
                if let Ok(qid) = self.session.queue_message_with_attachments(
                    "root",
                    text.clone(),
                    attachments.clone(),
                    class,
                ) {
                    st.engine_queued.push((qid, id));
                    return;
                }
            }
            st.queue.push_back((id, action));
            return;
        }
        self.start_locked(&mut st, id, action);
        drop(st);
        self.announce_settings();
    }

    fn start_locked(&self, st: &mut State, id: Value, action: Action) {
        if !st.materialized {
            st.materialized = true;
            let pending = std::mem::take(&mut st.pending);
            let applied = [
                pending.model.map(|m| self.session.set_model(m)),
                pending.effort.map(|e| self.session.set_effort(e)),
                pending.safety.map(|s| self.session.set_safety_model(s)),
                pending.mode.map(|m| self.session.set_mode(m)),
            ];
            for e in applied.into_iter().flatten().filter_map(Result::err) {
                self.message(&format!("⚠ setting not applied: {}\n\n", e.message));
            }
        }
        let mut rx = match action.clone() {
            Action::Send(text, attachments) => {
                self.session.send_with_attachments(text, attachments)
            }
            Action::Compact(focus) => self.session.compact(focus),
            Action::Decisions(_) => unreachable!("local decisions command handled before queuing"),
            Action::Ledger(_) => unreachable!("local ledger command handled before queuing"),
            Action::Subagents(_) => unreachable!("local subagents command handled before queuing"),
            Action::Guidance => {
                self.message(&self.session.guidance_report());
                self.out.respond(&id, json!({"stopReason":"end_turn"}));
                return;
            }
            Action::Prune => {
                match self.session.prune_preview() {
                    Ok(report) => self.message(&format!("{}\n", report.confirmation)),
                    Err(e) => {
                        self.out.fail(&id, RpcError::internal(e.message));
                        return;
                    }
                }
                self.session.prune()
            }
            Action::Goal(command) => {
                let result = if command == "resume" {
                    self.session.goal_resume()
                } else {
                    self.session.goal_start(command)
                };
                match result {
                    Ok(rx) => rx,
                    Err(e) => {
                        self.out.fail(&id, RpcError::internal(e.message));
                        return;
                    }
                }
            }
        };
        // A competing turn (an engine-started answer turn) is refused
        // synchronously; such a prompt waits for that turn to end.
        if let Ok(EngineEvent::Error { error }) = rx.try_recv() {
            if error.message.contains("already active") {
                st.queue.push_front((id, action));
                return;
            }
            self.out.fail(&id, RpcError::internal(error.message));
            return;
        }
        st.inflight = Some(id);
        st.cancel_requested = false;
        st.last_error = None;
        // Dropping the per-action receiver would cancel the turn.
        tokio::spawn(async move { while rx.recv().await.is_some() {} });
    }

    /// Stop forwarding engine events (the session was closed).
    pub fn stop(&self) {
        self.stop.notify_one();
    }

    pub fn cancel(&self) {
        self.cancel_pending(true);
    }
    /// Stops the engine session tree and releases its lock.
    pub async fn shutdown(&self) -> Result<(), code_engine::schema::EngineError> {
        self.session.shutdown().await
    }

    /// Replays the stored transcript to the client as `session/update`s.
    pub fn replay(&self) {
        crate::replay::replay(&self.out, &self.acp_id, &self.session);
    }

    /// `_meta` of an open result: the engine session behind `acp_id`, and
    /// the source when it is a fork.
    pub fn system_prompt(&self) -> Option<code_engine::context::ClientPrompt> {
        self.session.system_prompt()
    }

    pub fn open_meta(&self) -> Value {
        let engine_id = self.session.id();
        json!({"cockpitCode": {
            "engineSessionId": engine_id,
            "forkedFrom": (engine_id != self.acp_id).then_some(&self.acp_id),
        }})
    }

    /// The skills available as slash commands.
    pub fn skills(
        &self,
    ) -> Result<Vec<code_engine::context::Skill>, code_engine::schema::EngineError> {
        self.session.skills()
    }

    /// The message a `/name args` prompt (`command` without the slash) sends
    /// when `name` is a skill, always for an explicit `skill:` prefix; None
    /// when it is not a skill.
    pub fn skill_prompt(
        &self,
        command: &str,
    ) -> Result<Option<String>, code_engine::schema::EngineError> {
        let (name, args) = command
            .split_once(char::is_whitespace)
            .unwrap_or((command, ""));
        let explicit = name.starts_with("skill:");
        let skill_name = name.strip_prefix("skill:").unwrap_or(name);
        if explicit
            || self
                .session
                .skills()?
                .iter()
                .any(|skill| skill.name == skill_name)
        {
            self.session
                .skill_message(skill_name, args.trim())
                .map(Some)
        } else {
            Ok(None)
        }
    }

    /// Imports prompt content bytes as an attachment of this session.
    pub fn attach(
        &self,
        name: &str,
        mime_type: &str,
        bytes: &[u8],
    ) -> Result<code_engine::schema::Attachment, code_engine::schema::EngineError> {
        self.session.attach_bytes(name, mime_type, bytes)
    }

    pub(crate) fn prepare_close(&self) {
        self.cancel_pending(self.session.is_active());
    }
    fn cancel_pending(&self, suspend_mail: bool) {
        let mut st = self.state.lock().unwrap();
        st.cancel_requested = st.inflight.is_some();
        for (id, _) in st.queue.drain(..) {
            self.out.respond(&id, json!({"stopReason": "cancelled"}));
        }
        // Undelivered queued prompts are withdrawn; delivered ones end with
        // the cancelled turn.
        for (qid, id) in std::mem::take(&mut st.engine_queued) {
            let _ = self.session.unqueue(qid);
            self.out.respond(&id, json!({"stopReason": "cancelled"}));
        }
        drop(st);
        if suspend_mail {
            self.session.cancel();
        }
    }

    /// The engine delivered queued input: a mid-turn prompt now
    /// belongs to the running turn, or starts the engine's next turn.
    fn delivered(&self, queue_id: u64) {
        let mut st = self.state.lock().unwrap();
        let Some(i) = st.engine_queued.iter().position(|(q, _)| *q == queue_id) else {
            return;
        };
        let (_, id) = st.engine_queued.remove(i);
        if st.inflight.is_none() {
            st.inflight = Some(id);
            st.cancel_requested = false;
            st.last_error = None;
        } else {
            st.attached.push(id);
        }
    }

    fn turn_ended(&self, engine_reason: &str) {
        let open_decisions = self.session.open_decisions();
        if !open_decisions.is_empty() {
            let rows = open_decisions
                .iter()
                .map(|r| {
                    format!(
                        "- {} [{}] {} → {} ({})",
                        r.id, r.deciding_agent, r.question, r.choice, r.reason
                    )
                })
                .collect::<Vec<_>>()
                .join("\n");
            self.message(&format!(
                "\nOpen decisions ({}):\n{rows}\n",
                open_decisions.len()
            ));
        }
        let mut st = self.state.lock().unwrap();
        let attached = std::mem::take(&mut st.attached);
        if let Some(id) = st.inflight.take() {
            let error = (engine_reason == "error" && !st.cancel_requested)
                .then(|| st.last_error.take().unwrap_or_else(|| "turn failed".into()));
            for id in std::iter::once(id).chain(attached) {
                if st.cancel_requested {
                    self.out.respond(&id, json!({"stopReason": "cancelled"}));
                } else if let Some(message) = &error {
                    self.out.fail(&id, RpcError::internal(message.clone()));
                } else {
                    self.out
                        .respond(&id, json!({"stopReason": stop_reason(engine_reason),"_meta":{"cockpit-code":{"openDecisions":open_decisions,"decisionOpenCount":open_decisions.len()}}}));
                }
            }
            st.cancel_requested = false;
        }
        if !self.session.is_active()
            && let Some((id, action)) = st.queue.pop_front()
        {
            self.start_locked(&mut st, id, action);
        }
    }

    // ---- settings ----------------------------------------------------------

    pub fn mode(&self) -> PermissionMode {
        let st = self.state.lock().unwrap();
        st.pending
            .mode
            .or(self.session.settings().mode)
            .unwrap_or(self.store.config().permissions.mode)
    }

    pub fn set_mode(&self, mode: PermissionMode) -> Result<(), RpcError> {
        if let Some(ex) = self.session.exclusive()
            && ex.safety_model().is_none()
            && matches!(mode, PermissionMode::Auto | PermissionMode::Unattended)
        {
            return Err(RpcError::params(format!(
                "{} needs a safety model, and this session is exclusive without one: manual and yolo only",
                mode_id(mode)
            )));
        }
        let mut st = self.state.lock().unwrap();
        if st.materialized {
            drop(st);
            self.session
                .set_mode(mode)
                .map_err(|e| RpcError::params(e.message))
        } else {
            st.pending.mode = Some(mode);
            Ok(())
        }
    }

    pub fn model(&self) -> Option<String> {
        let st = self.state.lock().unwrap();
        st.pending
            .model
            .clone()
            .or(self.session.settings().model)
            .or_else(|| self.store.config().default_model.clone())
    }

    fn effort(&self) -> Option<String> {
        let st = self.state.lock().unwrap();
        match &st.pending.effort {
            Some(e) => e.clone(),
            None => self.session.settings().effort,
        }
    }

    fn safety(&self) -> Option<String> {
        let st = self.state.lock().unwrap();
        st.pending
            .safety
            .clone()
            .or_else(|| self.session.safety_model())
    }

    /// Chat-capable models of enabled providers (`provider/model`, label).
    fn models(&self) -> Vec<(String, String)> {
        let exclusive = self.session.exclusive().map(|e| e.model);
        let mut out = vec![];
        for (pid, provider, mid, m) in self.session.configuration().models() {
            if !provider.enabled {
                continue;
            }
            let id = format!("{pid}/{mid}");
            let text =
                m.capabilities.output.is_empty() || m.capabilities.output.contains(&Modality::Text);
            if !text || exclusive.as_ref().is_some_and(|e| e != &id) {
                continue;
            }
            let label = format!(
                "{} · {}",
                provider.label.clone().unwrap_or_else(|| pid.clone()),
                m.label.clone().unwrap_or_else(|| mid.clone())
            );
            out.push((id, label));
        }
        if exclusive.is_none() {
            let cfg = self.session.configuration();
            for (id, harness, info) in self.session.harness_models() {
                if cfg.provider(&harness).is_some() {
                    continue;
                }
                let label = format!("{harness} (harness) · {}", info.name);
                out.push((id, label));
            }
        }
        out
    }

    fn safety_models(&self) -> Vec<(String, String)> {
        let cfg = self.session.configuration();
        match self.session.exclusive() {
            Some(ex) => match ex.safety_model() {
                Some(sm) => crate::mapping::native_safety_models(&cfg, Some(sm)),
                None => Vec::new(),
            },
            None => crate::mapping::native_safety_models(&cfg, None),
        }
    }

    fn efforts(&self, model: Option<&str>) -> Vec<String> {
        let Some(id) = model else {
            return Vec::new();
        };
        let cfg = self.session.configuration();
        if let Some((_, m)) = cfg.model(id) {
            return m.reasoning.efforts.clone();
        }
        self.session
            .harness_models()
            .into_iter()
            .find(|(hid, _, _)| hid == id)
            .map(|(_, _, info)| info.efforts)
            .unwrap_or_default()
    }

    /// ACP session modes: the four permission modes.
    pub fn modes(&self) -> Value {
        json!({
            "currentModeId": mode_id(self.mode()),
            "availableModes": MODES.iter().map(|(_, id, name, desc)| json!({
                "id": id, "name": name, "description": desc,
            })).collect::<Vec<_>>(),
        })
    }

    /// ACP session config options: mode, model, reasoning effort and the
    /// session's safety model.
    pub fn config_options(&self) -> Value {
        let models = self.models();
        let model = self.model();
        let select = |id: &str,
                      name: &str,
                      desc: &str,
                      category: Option<&str>,
                      current: &str,
                      options: Vec<Value>| {
            let mut v = json!({
                "id": id, "name": name, "description": desc, "type": "select",
                "currentValue": current, "options": options,
            });
            if let Some(c) = category {
                v["category"] = json!(c);
            }
            v
        };
        let model_options = |extra: Option<(&str, &str)>| {
            let mut v: Vec<Value> = extra
                .map(|(id, name)| json!({"value": id, "name": name}))
                .into_iter()
                .collect();
            v.extend(
                models
                    .iter()
                    .map(|(id, name)| json!({"value": id, "name": name})),
            );
            v
        };
        let mut options = vec![select(
            "mode",
            "Permissions",
            "Who approves tool calls; applies to every agent in the tree",
            Some("mode"),
            mode_id(self.mode()),
            MODES
                .iter()
                .map(|(_, id, name, desc)| json!({"value": id, "name": name, "description": desc}))
                .collect(),
        )];
        let current = self.session.subagents();
        let modes = if self.session.subagents_locked() {
            vec![current]
        } else {
            vec![
                code_engine::SubagentMode::Tree,
                code_engine::SubagentMode::Flat,
            ]
        };
        options.push(select(
            "subagents",
            "Subagents",
            "Tree or flat; fixed after the first message",
            None,
            if current == code_engine::SubagentMode::Flat {
                "flat"
            } else {
                "tree"
            },
            modes
                .into_iter()
                .map(|mode| {
                    if mode == code_engine::SubagentMode::Flat {
                        json!({"value":"flat","name":"Flat (one layer)"})
                    } else {
                        json!({"value":"tree","name":"Tree"})
                    }
                })
                .collect(),
        ));
        let current_model = model.clone().unwrap_or_default();
        let listed = models.iter().any(|(id, _)| *id == current_model);
        options.push(select(
            "model",
            "Model",
            "Model for the root agent's next turn",
            Some("model"),
            &current_model,
            model_options((!listed).then_some((current_model.as_str(), "(not configured)"))),
        ));
        let efforts = self.efforts(model.as_deref());
        if !efforts.is_empty() {
            let mut opts = vec![json!({"value": "default", "name": "Default"})];
            opts.extend(efforts.iter().map(|e| json!({"value": e, "name": e})));
            options.push(select(
                "effort",
                "Reasoning effort",
                "Reasoning effort for the active model",
                Some("thought_level"),
                self.effort().as_deref().unwrap_or("default"),
                opts,
            ));
        }
        let safety = self.safety().unwrap_or_default();
        let safety_models = self.safety_models();
        let unlisted = (!safety_models.iter().any(|(id, _)| *id == safety)).then_some((
            safety.as_str(),
            if safety.is_empty() {
                "(none)"
            } else {
                "(not available)"
            },
        ));
        let safety_opts: Vec<Value> = unlisted
            .into_iter()
            .map(|(v, n)| json!({"value": v, "name": n}))
            .chain(
                safety_models
                    .iter()
                    .map(|(id, name)| json!({"value": id, "name": name})),
            )
            .collect();
        options.push(select(
            "safety_model",
            "Safety model",
            "Reviews tool calls in auto and unattended modes, for the whole tree",
            None,
            &safety,
            safety_opts,
        ));
        Value::Array(options)
    }

    pub async fn set_config_ready(&self, id: &str, value: &str) -> Result<(), RpcError> {
        if matches!(id, "model" | "safety_model") {
            self.session
                .await_model(value)
                .await
                .map_err(|e| RpcError::params(e.message))?;
        }
        self.set_config(id, value)
    }

    pub fn set_config(&self, id: &str, value: &str) -> Result<(), RpcError> {
        if id == "subagents" {
            let mode = match value {
                "tree" => code_engine::SubagentMode::Tree,
                "flat" => code_engine::SubagentMode::Flat,
                _ => return Err(RpcError::params("subagents must be tree or flat")),
            };
            return self
                .session
                .set_subagents(mode)
                .map_err(|e| RpcError::params(e.message));
        }
        let materialized = self.state.lock().unwrap().materialized;
        let known_model = |v: &str| self.models().iter().any(|(id, _)| id == v);
        let known_safety = |v: &str| self.safety_models().iter().any(|(id, _)| id == v);
        match id {
            "mode" => {
                let mode = parse_mode(value).ok_or_else(|| RpcError::params("unknown mode"))?;
                return self.set_mode(mode);
            }
            "model" if !known_model(value) => {
                return Err(RpcError::params(format!("unknown model {value}")));
            }
            "safety_model" if !known_safety(value) => {
                return Err(RpcError::params(format!("unknown safety model {value}")));
            }
            "effort"
                if value != "default"
                    && !self
                        .efforts(self.model().as_deref())
                        .iter()
                        .any(|e| e == value) =>
            {
                return Err(RpcError::params(format!("unknown effort {value}")));
            }
            "model" | "safety_model" | "effort" => {}
            _ => return Err(RpcError::params(format!("unknown config option {id}"))),
        }
        let effort = (value != "default").then(|| value.to_string());
        if !materialized {
            let mut st = self.state.lock().unwrap();
            match id {
                "model" => {
                    st.pending.model = Some(value.into());
                    st.pending.effort = Some(None);
                }
                "effort" => st.pending.effort = Some(effort),
                _ => st.pending.safety = Some(value.into()),
            }
            return Ok(());
        }
        match id {
            "model" => self.session.set_model(value),
            "effort" => self.session.set_effort(effort),
            _ => self.session.set_safety_model(value),
        }
        .map_err(|e| RpcError::params(e.message))
    }

    pub fn announce_settings(&self) {
        self.out.update(
            &self.acp_id,
            json!({"sessionUpdate": "current_mode_update", "currentModeId": mode_id(self.mode())}),
        );
        self.out.update(
            &self.acp_id,
            json!({"sessionUpdate": "config_option_update", "configOptions": self.config_options()}),
        );
    }

    fn message(&self, text: &str) {
        self.out.update(
            &self.acp_id,
            json!({"sessionUpdate": "agent_message_chunk", "content": text_block(text)}),
        );
    }

    /// Ask the user every pending question addressed to them (after load).
    pub fn restore_questions(self: &Arc<Self>) {
        self.plan(&View::default());
        for request in self.session.pending_scope_requests() {
            self.event(
                &mut View::default(),
                &self.session.cwd(),
                EngineEvent::ScopeRequestUpdate { request },
            );
        }
        for request in self.session.pending_reviewer_guidance() {
            self.event(
                &mut View::default(),
                &self.session.cwd(),
                EngineEvent::ReviewerGuidanceTrustRequest { request },
            );
        }
        for request in self.session.pending_ledger_requests() {
            self.event(
                &mut View::default(),
                &self.session.cwd(),
                EngineEvent::LedgerRequest { request },
            );
        }
        for event in self.session.goal_requests() {
            match event {
                EngineEvent::GoalDraft { contract } => {
                    self.goal_elicit("draft", json!({"contract":contract}), None)
                }
                EngineEvent::RoadblockRequest {
                    agent_id,
                    roadblock,
                } => self.goal_elicit(
                    "roadblock",
                    json!({"agentId":agent_id,"roadblock":roadblock}),
                    Some(roadblock.id.clone()),
                ),
                EngineEvent::ProposalRequest { agent_id, proposal } => self.goal_elicit(
                    "proposal",
                    json!({"agentId":agent_id,"proposal":proposal}),
                    Some(proposal.id.clone()),
                ),
                _ => {}
            }
        }
        for q in self.session.pending_questions() {
            if q.recipient.is_none() {
                self.ask(q, None);
            }
        }
    }

    // ---- approvals and questions ------------------------------------------

    fn approve(self: &Arc<Self>, req: ApprovalRequest, call: Option<String>, cwd: PathBuf) {
        let content = mapping::approval_content(&req, &cwd);
        let synthetic = call.is_none();
        let call_id = call.unwrap_or_else(|| req.call_id.clone());
        if !synthetic {
            let mut state = self.state.lock().unwrap();
            state.terminal_calls.remove(&call_id);
            state.approving.insert(call_id.clone());
        }
        if synthetic {
            self.out.update(
                &self.acp_id,
                json!({
                    "sessionUpdate": "tool_call", "toolCallId": call_id,
                    "title": format!("{} · {}", req.breadcrumb, mapping::tool_title(&req.tool, &req.requested, Some(&cwd))),
                    "kind": mapping::tool_kind(&req.tool), "status": "pending",
                    "rawInput": req.requested, "content": content,
                    "locations": mapping::locations(&req.tool, &req.requested, &cwd),
                }),
            );
        }
        let params = json!({
            "sessionId": self.acp_id,
            "toolCall": {"toolCallId": call_id, "status": "pending", "content": content,
                "_meta": {"cockpit-code": {"callId": req.call_id, "parentCallId": req.parent_call_id}}},
            "options": mapping::approval_options(&req),
        });
        conforms::<agent_client_protocol_schema::v1::RequestPermissionRequest>(
            "session/request_permission",
            &params,
        );
        let (wait, mut decided) = tokio::sync::oneshot::channel();
        self.state.lock().unwrap().asking.insert(
            req.id.clone(),
            Asking {
                call_id: call_id.clone(),
                synthetic,
                _wait: wait,
            },
        );
        let this = self.clone();
        tokio::spawn(async move {
            let reply = tokio::select! {
                reply = this.out.request("session/request_permission", params) => reply,
                _ = &mut decided => return,
            };
            if this.state.lock().unwrap().asking.remove(&req.id).is_none() {
                return;
            }
            let decision = match reply {
                Ok(result) if mapping::manual_approvals(&result) => {
                    // Before the engine asks for the call again, on the same card.
                    this.approval_status(&call_id, synthetic, true);
                    match this.set_mode(PermissionMode::Manual) {
                        Ok(()) => return this.announce_settings(),
                        Err(e) => ApprovalDecision::Deny {
                            feedback: e.message,
                        },
                    }
                }
                Ok(result) => mapping::approval_decision(&result),
                Err(e) => ApprovalDecision::Deny {
                    feedback: format!("user unavailable: {}", e.message),
                },
            };
            this.resolve_approval(&req, decision, synthetic, &call_id);
        });
    }

    /// The engine decided an approval the client was still being asked for, or
    /// (`again`) decides its call again: the question is over, nothing failed.
    fn retire_approval(&self, id: &str, again: bool) {
        let asking = self.state.lock().unwrap().asking.remove(id);
        if let Some(asking) = asking {
            self.approval_status(&asking.call_id, asking.synthetic, again);
        }
    }

    fn resolve_approval(
        &self,
        req: &ApprovalRequest,
        decision: ApprovalDecision,
        synthetic: bool,
        call_id: &str,
    ) {
        let allowed = !matches!(decision, ApprovalDecision::Deny { .. });
        let again = matches!(decision, ApprovalDecision::Retry);
        if again {
            // The engine may ask for the call again, on the same card.
            self.approval_status(call_id, synthetic, true);
        }
        if let Err(e) = self.session.respond_approval(&req.id, decision) {
            eprintln!("acp: approval {}: {}", req.id, e.message);
            if synthetic {
                self.approval_status(call_id, true, false);
            } else {
                let mut state = self.state.lock().unwrap();
                state.approving.remove(call_id);
                state.terminal_calls.remove(call_id);
            }
            return;
        }
        if !again {
            self.approval_status(call_id, synthetic, allowed);
        }
    }

    fn approval_status(&self, call_id: &str, synthetic: bool, allowed: bool) {
        let mut state = self.state.lock().unwrap();
        // Hold the same lock as ToolEnd through publication: an approval must
        // never overwrite a terminal update from a fast tool.
        let ended = !synthetic && state.terminal_calls.remove(call_id);
        if !synthetic {
            state.approving.remove(call_id);
        }
        if synthetic || (allowed && !ended) {
            self.out.update(
                &self.acp_id,
                json!({"sessionUpdate": "tool_call_update", "toolCallId": call_id,
                    "status": if !allowed { "failed" } else if synthetic { "completed" } else { "in_progress" }}),
            );
        }
    }

    fn ask(self: &Arc<Self>, q: QuestionRecord, call: Option<String>) {
        if !self.state.lock().unwrap().asked.insert(q.id.clone()) {
            return;
        }
        let this = self.clone();
        tokio::spawn(async move {
            let id = q.id.clone();
            this.ask_now(q, call).await;
            this.state.lock().unwrap().asked.remove(&id);
        });
    }

    async fn ask_now(&self, q: QuestionRecord, call: Option<String>) {
        let specs = &q.questions;
        let mut header = format!("{} asks", q.breadcrumb);
        if let Some(note) = &q.note {
            header.push_str(&format!(" (escalated: {note})"));
        }
        let mut answers = None;
        if self.caps.elicitation_form {
            let mut params = json!({
                "mode": "form", "sessionId": self.acp_id,
                "message": format!("{header}:\n{}", specs.iter().map(|s| s.text.as_str()).collect::<Vec<_>>().join("\n")),
                "requestedSchema": mapping::elicitation_schema(specs),
            });
            if let Some(call) = &call {
                params["toolCallId"] = json!(call);
            }
            conforms::<agent_client_protocol_schema::v1::CreateElicitationRequest>(
                "elicitation/create",
                &params,
            );
            match self.out.request("elicitation/create", params).await {
                Ok(r) => match r["action"].as_str() {
                    Some("accept") => {
                        answers = Some(mapping::elicitation_answers(specs, &r["content"]))
                    }
                    Some("decline") => {
                        answers = Some(mapping::elicitation_answers(specs, &json!({})))
                    }
                    // Cancelled: the question stays pending in the engine.
                    _ => return,
                },
                Err(e) if e.code == crate::rpc::METHOD_NOT_FOUND => {}
                Err(_) => return,
            }
        }
        let answers = match answers {
            Some(a) => a,
            None => {
                let mut out = vec![];
                for (i, spec) in specs.iter().enumerate() {
                    match self.ask_with_permission(&q, &header, i, spec).await {
                        Some(a) => out.push(a),
                        None => return,
                    }
                }
                out
            }
        };
        let result = self.session.answer_questions(&q.id, answers);
        if let Err(e) = result {
            eprintln!("acp: question {}: {}", q.id, e.message);
        }
    }

    /// Fallback without form elicitation: a permission prompt per choice or
    /// boolean question; free text gets `user unavailable` plus a visible
    /// message so the user can reply in their next prompt.
    async fn ask_with_permission(
        &self,
        q: &QuestionRecord,
        header: &str,
        i: usize,
        spec: &QuestionSpec,
    ) -> Option<code_engine::schema::QuestionAnswer> {
        let Some(options) = mapping::question_options(spec) else {
            self.message(&format!(
                "\n\n> **{header}:** {}\n>\n> _This client cannot collect free-text answers, so the agent was told you are unavailable. Reply in your next message to answer._\n\n",
                spec.text.replace('\n', "\n> ")
            ));
            return Some(mapping::unavailable(spec));
        };
        let call_id = format!("question-{}-{i}", q.id);
        let mut body = spec.text.clone();
        if spec.multi_select {
            body.push_str("\n\n_(multiple choices allowed; this client can pick one)_");
        }
        self.out.update(
            &self.acp_id,
            json!({
                "sessionUpdate": "tool_call", "toolCallId": call_id,
                "title": format!("{header}: {}", clip(spec.text.lines().next().unwrap_or(""), 100)),
                "kind": "think", "status": "pending", "content": [text_content(&body)],
            }),
        );
        let params = json!({
            "sessionId": self.acp_id,
            "toolCall": {"toolCallId": call_id},
            "options": options,
        });
        let result = self
            .out
            .request("session/request_permission", params)
            .await
            .ok()?;
        let answer = mapping::question_option_answer(spec, &result);
        self.out.update(
            &self.acp_id,
            json!({
                "sessionUpdate": "tool_call_update", "toolCallId": call_id,
                "status": if answer.is_some() { "completed" } else { "failed" },
                "content": [text_content(&format!("{body}\n\n**Answer:** {}", answer.as_ref().map(mapping::answer_summary).unwrap_or_else(|| "cancelled".into())))],
            }),
        );
        answer
    }

    // ---- engine events -----------------------------------------------------

    async fn events(self: Arc<Self>, mut rx: mpsc::UnboundedReceiver<EngineEvent>) {
        let mut view = View::default();
        let cwd = self.session.cwd();
        let mut idle_timer = tokio::time::interval(std::time::Duration::from_secs(1));
        loop {
            // Approval and review events are emitted directly while ToolStart
            // is relayed, so a root approval can arrive before its call: it
            // waits briefly for the call, then gets a call of its own.
            let deadline = view.deferred_deadline();
            let event = tokio::select! {
                e = rx.recv() => e,
                _ = idle_timer.tick() => {
                    let st = self.state.lock().unwrap();
                    let busy = st.inflight.is_some() || !st.queue.is_empty() || !st.engine_queued.is_empty();
                    if let Some(mut events) = self.session.idle_tick(busy) {
                        tokio::spawn(async move { while events.recv().await.is_some() {} });
                    }
                    continue;
                }
                _ = self.stop.notified() => break,
                _ = tokio::time::sleep_until(deadline.unwrap_or_else(tokio::time::Instant::now)), if deadline.is_some() => {
                    for request in view.take_deferred() {
                        self.approve(request, None, cwd.clone());
                    }
                    continue;
                }
            };
            let Some(event) = event else { break };
            self.event(&mut view, &cwd, event);
        }
    }

    fn event(self: &Arc<Self>, v: &mut View, cwd: &Path, event: EngineEvent) {
        let sid = self.acp_id.as_str();
        let out = &self.out;
        match event {
            EngineEvent::ForkChat {
                fork_id,
                asker,
                kind,
                text,
                tool_call,
                tool_result,
                ..
            } => {
                let display = if kind == "assistant" {
                    format!("\nDiscussion ({}):\n{text}\n", asker)
                } else if kind == "error" {
                    format!("Discussion error: {text}\n")
                } else {
                    format!("[Discussion {kind}]\n")
                };
                out.update(sid,json!({"sessionUpdate":"agent_message_chunk","content":text_block(&display),"_meta":{"cockpit-code":{"forkChat":{"forkId":fork_id,"asker":asker,"kind":kind,"toolCall":tool_call,"toolResult":tool_result}}}}));
            }
            EngineEvent::DecisionUpdated { record, open_count } => {
                out.update(sid,json!({"sessionUpdate":"agent_message_chunk","content":text_block(&format!("Decision {}: {} → {} ({} open)\n",record.id,record.question,record.choice,open_count)),"_meta":{"cockpit-code":{"decision":record,"decisionOpenCount":open_count}}}));
            }
            EngineEvent::SkillSuggested { suggestion } => {
                if let Some(update) = crate::skill_suggestion::update(&suggestion) {
                    out.update(sid, update);
                }
            }
            EngineEvent::GuidanceSelected { selection } => {
                out.update(sid,json!({"sessionUpdate":"agent_message_chunk","content":text_block(&format!("Guidance {}: {}",selection.ids.join(", "),selection.reason)),"_meta":{"cockpit-code":{"guidanceSelection":selection}}}));
            }
            EngineEvent::SubscriptionNotice {
                agent_id,
                changes,
                overflow,
            } => {
                out.update(sid,json!({"sessionUpdate":"agent_message_chunk","content":text_block(&format!("Subscribed paths changed for {agent_id}: {}",changes.iter().map(|c|c.path.display().to_string()).collect::<Vec<_>>().join(", "))),"_meta":{"cockpit-code":{"subscriptionNotice":{"agentId":agent_id,"changes":changes,"overflow":overflow}}}}));
            }
            EngineEvent::ScopeRequestUpdate { request } => {
                out.update(sid,json!({"sessionUpdate":"tool_call","toolCallId":format!("scope-{}",request.id),"title":format!("Write scope: {} → {}",request.requester,request.owner),"kind":"other","status":match request.status.as_str() {"pending"|"applying"=>"pending","applied"|"granted"=>"completed",_=>"failed"},"rawInput":request,"_meta":{"cockpit-code":{"scopeRequest":true}}}));
                if request.status == "pending"
                    && let Some(why) = request.escalation.clone()
                    && self
                        .state
                        .lock()
                        .unwrap()
                        .asked
                        .insert(format!("scope-{}", request.id))
                {
                    let this = self.clone();
                    tokio::spawn(async move {
                        let params = json!({"sessionId":this.acp_id,"toolCall":{"toolCallId":format!("scope-{}",request.id),"title":format!("Scope decision: {}",request.path.display()),"status":"pending","rawInput":request,"content":[text_content(&format!("Owner {} asks you to decide: {why}",request.owner))]},"options":[{"optionId":"apply","name":"Apply change","kind":"allow_once"},{"optionId":"grant","name":"Grant changed directory","kind":"allow_always"},{"optionId":"reject","name":"Reject change","kind":"reject_once"}]});
                        if let Ok(result) =
                            this.out.request("session/request_permission", params).await
                        {
                            use code_engine::scopes::ScopeDecision;
                            let decision = match result["outcome"]["optionId"].as_str() {
                                Some("apply") => ScopeDecision::Apply,
                                Some("grant") => ScopeDecision::Grant { scope: vec![] },
                                Some("reject") => ScopeDecision::Reject {
                                    reason: "User rejected the escalated scope request".into(),
                                },
                                _ => return, // cancelled defers the request
                            };
                            if let Err(error) = this
                                .session
                                .resolve_scope_request(&request.id, decision)
                                .await
                            {
                                this.message(&error.message);
                            }
                        }
                    });
                }
            }
            EngineEvent::LedgerRequest { request } => {
                let this = self.clone();
                tokio::spawn(async move {
                    let params = json!({"sessionId":this.acp_id,"toolCall":{"toolCallId":request.id,"title":crate::ledger::request_title(&request),"_meta":{"cockpit-code":{"ledgerRequest":request}},"status":"pending","content":[text_content(&crate::ledger::request_text(&request))]},"options":[{"optionId":"approve","name":"Approve","kind":"allow_once"},{"optionId":"decline","name":"Decline","kind":"reject_once"}]});
                    let result = this.out.request("session/request_permission", params).await;
                    let approve = result
                        .as_ref()
                        .is_ok_and(|r| r["outcome"]["optionId"] == "approve");
                    if let Err(error) = this.session.resolve_ledger_request(&request.id, approve) {
                        this.message(&format!("\n_Approval ledger: {}_\n", error.message));
                    }
                });
            }
            EngineEvent::LedgerChanged { error: Some(error) } => {
                self.message(&format!("\n⚠ {error}\n"))
            }
            EngineEvent::ReviewerGuidanceTrustRequest { request } => {
                let this = self.clone();
                tokio::spawn(async move {
                    let content = if request.tampered {
                        format!(
                            "An unapproved command changed reviewer guidance. The engine restored the approved state. {}\n\n{}",
                            if request.deleted {
                                "Approve to delete the guidance file."
                            } else {
                                "Approve to install this exact proposed content:"
                            },
                            request.content
                        )
                    } else {
                        request.content.clone()
                    };
                    let params = json!({"sessionId":this.acp_id,"toolCall":{"toolCallId":request.id,"title":format!("Trust {} guidance {}", if request.library {"project library"} else {"reviewer"}, request.path.display()),"_meta":{"cockpit-code":{"guidanceTrust":{"library":request.library,"path":request.path,"sha256":request.sha256,"tampered":request.tampered,"deleted":request.deleted}}},"status":"pending","content":[text_content(&content)]},"options":[{"optionId":"trust","name":if request.deleted {"Approve deletion"} else {"Trust this exact content"},"kind":"allow_once"},{"optionId":"ignore","name":"Keep approved state","kind":"reject_once"}]});
                    let result = this.out.request("session/request_permission", params).await;
                    let trust = result
                        .as_ref()
                        .is_ok_and(|r| r["outcome"]["optionId"] == "trust");
                    if let Err(error) = this.session.resolve_reviewer_guidance(&request.id, trust) {
                        this.message(&error.message);
                        let _ = this.session.resolve_reviewer_guidance(&request.id, false);
                    }
                });
            }
            EngineEvent::Pruned { report } => self.message(&format!(
                "\n_Saved about {} tokens ({} prompts, {} outputs)._\n",
                report.tokens_saved, report.delegations, report.tool_outputs
            )),
            EngineEvent::Reconnecting { .. } => self.message("\n_[reconnecting…]_\n"),
            EngineEvent::ModelSwitched { from, to, reason } => {
                self.message(&format!("\n_Model fallback: {from} → {to} ({reason})_\n"))
            }
            EngineEvent::RootCompactionSuggested { used, window, .. } => self.message(&format!(
                "Root context at {}% — consider /compact at a good stopping point.",
                used.saturating_mul(100) / window.max(1)
            )),
            EngineEvent::IdleCompacted => self.message("\n\n_[compacted while idle]_\n\n"),
            EngineEvent::DiscoveryUpdated { errors } => self.message(&if errors.is_empty() {
                "Discovery refreshed.".into()
            } else {
                format!("Discovery refreshed: {}", errors.join("; "))
            }),
            EngineEvent::GoalUpdate { state } => {
                if v.goal_phase_changed(&state.disposition, &state.phase) {
                    self.plan(v);
                }
            }
            EngineEvent::GoalDraft { contract } => {
                self.goal_elicit("draft", json!({"contract":contract}), None)
            }
            EngineEvent::RoadblockRequest {
                agent_id,
                roadblock,
            } => self.goal_elicit(
                "roadblock",
                json!({"agentId":agent_id,"roadblock":roadblock}),
                Some(roadblock.id.clone()),
            ),
            EngineEvent::ProposalRequest { agent_id, proposal } => self.goal_elicit(
                "proposal",
                json!({"agentId":agent_id,"proposal":proposal}),
                Some(proposal.id.clone()),
            ),
            EngineEvent::Text { delta } => out.update(
                sid,
                json!({"sessionUpdate": "agent_message_chunk", "content": text_block(&delta)}),
            ),
            EngineEvent::Reasoning { delta } => out.update(
                sid,
                json!({"sessionUpdate": "agent_thought_chunk", "content": text_block(&delta)}),
            ),
            EngineEvent::ToolStart { call } => {
                let old = (call.name == "write")
                    .then(|| {
                        call.arguments["path"]
                            .as_str()
                            .map(|p| mapping::abs(cwd, p))
                    })
                    .flatten()
                    .filter(|p| std::fs::metadata(p).is_ok_and(|m| m.len() < 256 * 1024))
                    .and_then(|p| std::fs::read_to_string(p).ok());
                let base = mapping::start_content(&call.name, &call.arguments, cwd, old);
                out.update(
                    sid,
                    json!({
                        "sessionUpdate": "tool_call", "toolCallId": call.id,
                        "title": mapping::tool_title(&call.name, &call.arguments, Some(cwd)),
                        "kind": mapping::tool_kind_with_args(&call.name,&call.arguments), "status": "in_progress",
                        "content": base, "rawInput": call.arguments,
                        "locations": mapping::locations(&call.name, &call.arguments, cwd),
                    }),
                );
                for request in v.tool_started(out, sid, &call.id, base) {
                    self.approve(request, Some(call.id.clone()), cwd.to_path_buf());
                }
            }
            EngineEvent::ToolEnd {
                id,
                name,
                output,
                is_error,
                details,
            } => {
                let mut state = self.state.lock().unwrap();
                if state.approving.contains(&id) {
                    state.terminal_calls.insert(id.clone());
                }
                // A finished child's report replaces its progress lines.
                let Some(content) = v.finished(
                    &id,
                    mapping::end_text(&name, &output, is_error),
                    name == "task",
                ) else {
                    return;
                };
                let mut update = json!({
                    "sessionUpdate": "tool_call_update", "toolCallId": id,
                    "status": if is_error { "failed" } else { "completed" },
                    "content": content,
                    "rawOutput": {"output": clip(&output, 16 * 1024), "isError": is_error, "details": details},
                });
                if !details.edits.is_empty() {
                    update["locations"] = json!(mapping::edit_locations(&details));
                }
                out.update(sid, update);
            }
            EngineEvent::SafetyReview {
                call_id,
                model,
                phase,
                verdict,
                reason,
                elapsed_ms,
                ..
            } => {
                let note = if phase == "discovering" {
                    format!("Discovering safety model… ({model})")
                } else if phase == "queued" {
                    format!("Reviewing with {model}: queued…")
                } else if phase == "started" {
                    format!("Reviewing with {model}…")
                } else if verdict.as_deref() == Some("timeout") {
                    format!("Safety review ({model}): {}", reason.unwrap_or_default())
                } else {
                    format!(
                        "Safety review ({model}): {} {}{}",
                        verdict.as_deref().unwrap_or("error"),
                        reason.as_deref().unwrap_or(""),
                        elapsed_ms
                            .map(|ms| format!(" (reviewed in {:.1}s)", ms as f64 / 1000.0))
                            .unwrap_or_default()
                    )
                };
                v.review(out, sid, call_id, note);
            }
            EngineEvent::ScriptCall {
                call,
                parent_call_id,
                job_id,
                result,
                agent_id,
                args_summary,
                ..
            } if agent_id == "root" => {
                if let Some(result) = result {
                    // Same ordering rule as ToolEnd: a script sub-call can carry
                    // its own approval.
                    let mut state = self.state.lock().unwrap();
                    if state.approving.contains(&call.id) {
                        state.terminal_calls.insert(call.id.clone());
                    }
                    if let Some(content) = v.finished(
                        &call.id,
                        mapping::end_text(&call.name, &result.output, result.is_error),
                        false,
                    ) {
                        out.update(
                            sid,
                            json!({"sessionUpdate":"tool_call_update", "toolCallId":call.id,
                            "status":if result.is_error {"failed"} else {"completed"},
                            "content":content, "rawOutput":result,
                            "locations":mapping::edit_locations(&result.details)}),
                        );
                    }
                    if let Some(parent) = parent_call_id {
                        v.note(
                            out,
                            sid,
                            &parent,
                            format!(
                                "{} {}({})",
                                if result.is_error { "✗" } else { "✓" },
                                call.name,
                                clip(&args_summary, 120)
                            ),
                        );
                    }
                } else {
                    let base = mapping::start_content(&call.name, &call.arguments, cwd, None);
                    out.update(sid,json!({"sessionUpdate":"tool_call", "toolCallId":call.id,
                        "title":mapping::tool_title(&call.name,&call.arguments,Some(cwd)),
                        "kind":mapping::tool_kind_with_args(&call.name,&call.arguments),"status":"in_progress", "content":base,
                        "rawInput":call.arguments,"locations":mapping::locations(&call.name,&call.arguments,cwd),
                        "_meta":{"cockpit-code":{"parentCallId":parent_call_id,"jobId":job_id}}}));
                    v.script_call_started(call.id, base);
                }
            }
            EngineEvent::Committed { envelope } => match envelope.event {
                HistoryEvent::Goal { .. } if envelope.agent_id == "root" => self.plan(v),
                HistoryEvent::Approval { id, verdict, .. } => {
                    v.undefer(&id);
                    self.retire_approval(&id, verdict.as_deref() == Some("retry"));
                }
                HistoryEvent::Compaction { summary } if envelope.agent_id == "root" => {
                    self.message(&format!("\n\n_Context compacted._\n\n{summary}\n\n"))
                }
                _ => {}
            },
            EngineEvent::Context { meter } => {
                if let Some(size) = meter.window {
                    let totals = self.session.totals();
                    let mut update =
                        json!({"sessionUpdate": "usage_update", "used": meter.used, "size": size});
                    if totals.known_cost_calls > 0 {
                        update["cost"] =
                            json!({"amount": totals.known_cost_usd, "currency": "USD"});
                    }
                    out.update(sid, update);
                }
            }
            EngineEvent::TitleChanged { title, .. } => out.update(
                sid,
                json!({"sessionUpdate": "session_info_update", "title": title}),
            ),
            EngineEvent::ApprovalRequest { request } => {
                let call = (request.agent_id == "root")
                    .then(|| request.call_id.clone())
                    .filter(|id| v.has_call(id));
                if call.is_none() && request.agent_id == "root" && request.parent_call_id.is_none()
                {
                    v.defer(request);
                } else {
                    self.approve(request, call, cwd.to_path_buf());
                }
            }
            EngineEvent::Question { question } => {
                if question.recipient.is_none() && question.answer.is_none() {
                    let call = (question.asker == "root")
                        .then(|| question.call_id.clone())
                        .flatten()
                        .filter(|c| v.has_call(c));
                    self.ask(question, call);
                }
            }
            EngineEvent::SessionClaimed { message, .. } => {
                self.message(&format!("\n\n⚠ {message}\n\n"))
            }
            EngineEvent::QueuedMessageDelivered { message } if message.agent == "root" => {
                self.delivered(message.id)
            }
            EngineEvent::PartialCompletion { native_reason, .. }
                if native_reason == "interrupted" =>
            {
                self.message("\n\n_[interrupted; the partial reply above is kept]_\n\n")
            }
            EngineEvent::MovedToBackground { reason, job_id, .. } => self.message(&format!(
                "\n\n_[moved to background ({reason}) as job {job_id}]_\n\n"
            )),
            EngineEvent::PartialCompletion { status, .. } => self.message(&format!(
                "\n\n_[incomplete reply discarded: {}]_\n\n",
                status.as_str()
            )),
            EngineEvent::StreamReset { .. } => {
                self.message("\n\n_[retrying; the partial reply above was discarded]_\n\n")
            }
            EngineEvent::Error { error } => {
                let mut st = self.state.lock().unwrap();
                if st.inflight.is_some() {
                    st.last_error = Some(error.message);
                } else {
                    drop(st);
                    self.message(&format!("\n\n⚠ {}\n\n", error.message));
                }
            }
            EngineEvent::TurnEnd { stop_reason } => self.turn_ended(&stop_reason),
            EngineEvent::AgentMessage { from, to, text, .. } if to == "root" && from != "jobs" => {
                let line = format!("{from} → root: {}", clip(&text, 200));
                v.agent_note(out, sid, &from, line);
            }
            EngineEvent::Job { job } if job.owner == "root" && !job.running() => {
                self.message(&format!(
                    "\n\n_[background {} {} {}]_\n\n",
                    job.kind, job.id, job.status
                ))
            }
            other => v.child(out, sid, None, other),
        }
    }

    /// ACP plan entries mirror the root contract, including verification labels.
    fn plan(&self, _v: &View) {
        let contract = self.session.contract("root");
        let mut entries = Vec::new();
        let running = self
            .session
            .goal_status()
            .is_some_and(|g| g.disposition == "running" && g.phase != "drafting");
        let mut active = false;
        for (kind, list) in [
            "Acceptance",
            "Findings",
            "Rejection",
            "Non-goal",
            "Scope",
            "Step",
        ]
        .into_iter()
        .zip(contract.lists())
        {
            for c in list {
                let status = match c.status.as_str() {
                    "met" | "withdrawn" => "completed",
                    "hit" => "in_progress",
                    _ if running && !active && matches!(kind, "Acceptance" | "Findings") => {
                        active = true;
                        "in_progress"
                    }
                    _ => "pending",
                };
                entries.push(json!({"content":format!("{kind}: {} [{}; {}]",c.text,c.status,c.verification),"priority":if kind=="Step" {"medium"} else {"high"},"status":status}));
            }
        }
        self.out.update(
            &self.acp_id,
            json!({"sessionUpdate":"plan","entries":entries}),
        );
    }
    fn goal_elicit(self: &Arc<Self>, kind: &str, data: Value, record_id: Option<String>) {
        let kind = kind.to_owned();
        let goal_id = self.session.goal_status().map(|goal| goal.id);
        let options = match kind.as_str() {
            "draft" => {
                json!([{"optionId":"approve","name":"Approve this contract and run","kind":"allow_once"},{"optionId":"cancel","name":"Cancel draft","kind":"reject_once"}])
            }
            "roadblock" => {
                json!([{"optionId":"pivot","name":"Pivot: revisit the approach within the approved criteria","kind":"allow_once"},{"optionId":"stop","name":"Stop at this roadblock","kind":"reject_once"},{"optionId":"override","name":"Override: accept this recorded roadblock as a known risk","kind":"allow_once"}])
            }
            _ => {
                json!([{"optionId":"accept","name":"Accept the proposed criterion change","kind":"allow_once"},{"optionId":"reject","name":"Reject; keep the approved criterion","kind":"reject_once"}])
            }
        };
        let params = json!({"sessionId":self.acp_id,"toolCall":{"toolCallId":format!("goal-{}",record_id.as_deref().unwrap_or("draft")),"title":format!("Goal {kind}"),"status":"pending","content":[text_content(&serde_json::to_string_pretty(&data).unwrap())]},"options":options});
        conforms::<agent_client_protocol_schema::v1::RequestPermissionRequest>(
            "session/request_permission",
            &params,
        );
        let this = self.clone();
        tokio::spawn(async move {
            let result = this.out.request("session/request_permission", params).await;
            let selected = result
                .as_ref()
                .ok()
                .and_then(|r| r["outcome"]["optionId"].as_str())
                .unwrap_or(if kind == "draft" {
                    "cancel"
                } else if kind == "roadblock" {
                    "stop"
                } else {
                    "reject"
                })
                .to_owned();
            // GoalDraft/RoadblockRequest precede TurnEnd; resolution starts only once idle.
            if kind != "proposal" {
                while this.session.is_active() {
                    tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                }
            }
            if kind == "draft"
                && !matches_goal_draft(goal_id.as_deref(), this.session.goal_status().as_ref())
            {
                return;
            }
            let result = match kind.as_str() {
                "draft" if selected == "approve" => this
                    .session
                    .goal_approve(serde_json::from_value(data["contract"].clone()).unwrap())
                    .map(Some),
                "draft" => this.session.goal_cancel_draft().map(|()| None),
                "roadblock" => {
                    let note=match selected.as_str() {"override"=>Some(format!("Owner selected ACP override: accept roadblock {} as a known risk.",record_id.as_deref().unwrap_or(""))),"pivot"=>Some("Owner selected ACP pivot: revisit the approach within the approved criteria; ask for specific amendments if required.".into()),_=>None};
                    this.session.resolve_roadblock(
                        record_id.as_deref().unwrap(),
                        &selected,
                        note,
                        false,
                        None,
                    )
                }
                _ => this
                    .session
                    .resolve_proposal(
                        data["agentId"].as_str().unwrap(),
                        record_id.as_deref().unwrap(),
                        &selected,
                        None,
                    )
                    .map(|()| None),
            };
            match result {
                Ok(Some(mut rx)) => while rx.recv().await.is_some() {},
                Ok(None) => {}
                Err(e) => this.message(&format!("Goal decision failed: {}", e.message)),
            }
        });
    }
}

/// A dialog may outlive /goal clear, approval, or a replacement goal.
fn matches_goal_draft(goal_id: Option<&str>, current: Option<&code_engine::GoalRun>) -> bool {
    current.is_some_and(|goal| {
        Some(goal.id.as_str()) == goal_id && goal.phase == "draft" && goal.disposition == "paused"
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn goal_draft() -> code_engine::GoalRun {
        serde_json::from_value(json!({
            "id":"original", "contract":code_engine::goal::GoalContract::default(),
            "disposition":"paused", "phase":"draft", "pauseReason":"approval",
            "policy":code_config::GoalConfig::default(), "model":"test/model", "effort":null,
            "modelConfig":{}, "turns":0, "tokens":0,
            "costUsd":0.0, "activeSeconds":0.0, "noProgressTurns":0, "reviewRounds":0,
            "gapFingerprint":null, "repeatedGapRounds":0, "usageResumes":0,
            "gaps":[], "nextStep":null, "history":[], "baselineTokens":0, "baselineUsd":0.0,
            "unknownCostCalls":0, "baselineUnknownCostCalls":0,
            "caching":code_config::PromptCaching::default()
        }))
        .unwrap()
    }

    #[test]
    fn goal_dialog_only_resolves_the_same_pending_draft() {
        let mut goal = goal_draft();
        assert!(matches_goal_draft(Some("original"), Some(&goal)));
        assert!(!matches_goal_draft(None, Some(&goal)));
        assert!(!matches_goal_draft(Some("original"), None));
        goal.id = "replacement".into();
        assert!(!matches_goal_draft(Some("original"), Some(&goal)));
        goal.id = "original".into();
        goal.disposition = "cleared".into();
        assert!(!matches_goal_draft(Some("original"), Some(&goal)));
        goal.disposition = "running".into();
        goal.phase = "executing".into();
        assert!(!matches_goal_draft(Some("original"), Some(&goal)));
        goal.disposition = "paused".into();
        assert!(!matches_goal_draft(Some("original"), Some(&goal)));
    }

    struct TestDir(PathBuf);
    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn approval_session(
        command: bool,
    ) -> (TestDir, Arc<AcpSession>, mpsc::UnboundedReceiver<String>) {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let root = TestDir(std::env::temp_dir().join(format!(
            "code-acp-approval-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        )));
        let config = root.0.join("config");
        std::fs::create_dir_all(&config).unwrap();
        std::fs::write(
            config.join("config.json"),
            r#"{"skills":{"suggest":false}}"#,
        )
        .unwrap();
        if command {
            std::fs::create_dir(config.join("providers")).unwrap();
            std::fs::write(config.join("providers/p.json"), json!({
                "type":"command", "command":{
                    "argv":["sh", "-c", r#"printf '%s\n' '{"type":"tool_call","id":"call","name":"shell","arguments":{"command":"true"}}' '{"type":"done","stopReason":"tool_use"}'"#],
                    "output":"jsonl",
                },
                "models":{"m":{"capabilities":{"output":["text"],"tools":true}}},
            }).to_string()).unwrap();
        }
        let store = ConfigStore::load(code_config::Directories {
            config,
            data: root.0.join("data"),
            cache: root.0.join("cache"),
        })
        .unwrap();
        let session = Session::create(
            store.clone(),
            root.0.clone(),
            code_engine::SessionOptions {
                model: command.then(|| "p/m".into()),
                ..Default::default()
            },
        )
        .unwrap();
        session.set_mode(PermissionMode::Manual).unwrap();
        let (tx, frames) = mpsc::unbounded_channel();
        let acp = Arc::new(AcpSession {
            acp_id: session.id(),
            session,
            store,
            out: Arc::new(Out::new(tx)),
            caps: ClientCaps::default(),
            state: Mutex::new(State::default()),
            stop: tokio::sync::Notify::new(),
        });
        (root, acp, frames)
    }

    fn start_call(acp: &Arc<AcpSession>, view: &mut View, cwd: &Path) {
        acp.event(
            view,
            cwd,
            EngineEvent::ToolStart {
                call: serde_json::from_value(
                    json!({"id":"call","name":"shell","arguments":{},"complete":true}),
                )
                .unwrap(),
            },
        );
    }

    fn end_call(acp: &Arc<AcpSession>, view: &mut View, cwd: &Path, is_error: bool) {
        acp.event(
            view,
            cwd,
            EngineEvent::ToolEnd {
                id: "call".into(),
                name: "shell".into(),
                output: "done".into(),
                is_error,
                details: Default::default(),
            },
        );
    }

    fn next_status(frames: &mut mpsc::UnboundedReceiver<String>) -> String {
        let frame: Value = serde_json::from_str(&frames.try_recv().unwrap()).unwrap();
        frame["params"]["update"]["status"].as_str().unwrap().into()
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn successful_approval_resumes_only_before_tool_end() {
        for end_first in [false, true] {
            for is_error in [false, true] {
                let (root, acp, mut frames) = approval_session(true);
                let mut events = acp.session.send("run true");
                let req = tokio::time::timeout(std::time::Duration::from_secs(10), async {
                    while let Some(event) = events.recv().await {
                        if let EngineEvent::ApprovalRequest { request } = event {
                            return request;
                        }
                    }
                    panic!("turn ended without an approval");
                })
                .await
                .expect("approval was not requested");
                let mut view = View::default();
                start_call(&acp, &mut view, &root.0);
                assert_eq!(next_status(&mut frames), "in_progress");
                // What `approve` records when it sends the permission request.
                acp.state.lock().unwrap().approving.insert("call".into());
                if end_first {
                    end_call(&acp, &mut view, &root.0, is_error);
                }
                acp.resolve_approval(&req, ApprovalDecision::Once, false, "call");
                {
                    // Resolution forgets the call, so the sets stay bounded.
                    let state = acp.state.lock().unwrap();
                    assert!(state.approving.is_empty() && state.terminal_calls.is_empty());
                }
                assert!(
                    acp.session
                        .respond_approval(&req.id, ApprovalDecision::Once)
                        .is_err()
                );
                if !end_first {
                    assert_eq!(next_status(&mut frames), "in_progress");
                    end_call(&acp, &mut view, &root.0, is_error);
                }
                assert_eq!(
                    next_status(&mut frames),
                    if is_error { "failed" } else { "completed" }
                );
                assert!(frames.try_recv().is_err());
                // Calls without a pending approval are never recorded.
                assert!(acp.state.lock().unwrap().terminal_calls.is_empty());
                // Backends may reuse ids in a later turn.
                start_call(&acp, &mut view, &root.0);
                assert_eq!(next_status(&mut frames), "in_progress");
                acp.approval_status("call", false, true);
                assert_eq!(next_status(&mut frames), "in_progress");
                acp.session.shutdown().await.unwrap();
            }
        }
    }

    #[tokio::test]
    async fn retired_approval_fails_only_synthetic_cards() {
        let (_root, acp, mut frames) = approval_session(false);
        let req: ApprovalRequest = serde_json::from_value(json!({
            "id":"retired", "callId":"call", "agentId":"root", "breadcrumb":"root",
            "tool":"shell", "requested":{}, "resolved":{}, "reason":"approval"
        }))
        .unwrap();
        for synthetic in [false, true] {
            for decision in [
                ApprovalDecision::Once,
                ApprovalDecision::Retry,
                ApprovalDecision::Deny {
                    feedback: "no".into(),
                },
            ] {
                let again = matches!(decision, ApprovalDecision::Retry);
                if !synthetic {
                    acp.state.lock().unwrap().approving.insert("call".into());
                }
                acp.resolve_approval(&req, decision, synthetic, "call");
                if again {
                    // The question was over before the engine refused.
                    let shown = if synthetic {
                        "completed"
                    } else {
                        "in_progress"
                    };
                    assert_eq!(next_status(&mut frames), shown);
                }
                if synthetic {
                    assert_eq!(next_status(&mut frames), "failed");
                }
                assert!(frames.try_recv().is_err());
                assert!(acp.state.lock().unwrap().approving.is_empty());
            }
        }
        acp.session.shutdown().await.unwrap();
    }

    #[test]
    fn an_unavailable_safety_model_offers_retry_and_manual() {
        let options = |unavailable: bool| {
            let req: ApprovalRequest = serde_json::from_value(json!({
                "id":"a", "callId":"call", "agentId":"root", "breadcrumb":"root", "tool":"shell",
                "requested":{}, "resolved":{}, "reason":"no model",
                "safetyUnavailable":unavailable
            }))
            .unwrap();
            mapping::approval_options(&req)
        };
        assert_eq!(options(false).len(), 2);
        let offered = options(true);
        let chosen =
            |i: usize| json!({"outcome":{"outcome":"selected", "optionId":offered[i]["optionId"]}});
        assert_eq!(offered[1]["optionId"], mapping::DENY);
        assert!(matches!(
            mapping::approval_decision(&chosen(2)),
            ApprovalDecision::Retry
        ));
        assert!(mapping::manual_approvals(&chosen(3)));
        assert!(!mapping::manual_approvals(&chosen(2)));
        // Neither allows anything.
        assert!(offered[2..].iter().all(|o| o["kind"] == "reject_once"));
    }

    #[tokio::test]
    async fn an_approval_the_engine_decided_stops_asking_the_client() {
        let (root, acp, mut frames) = approval_session(false);
        let cwd = root.0.clone();
        let mut view = View::default();
        let req: ApprovalRequest = serde_json::from_value(json!({
            "id":"a", "callId":"call", "agentId":"child", "breadcrumb":"child",
            "tool":"shell", "requested":{}, "resolved":{}, "reason":"approval"
        }))
        .unwrap();
        acp.event(
            &mut view,
            &cwd,
            EngineEvent::ApprovalRequest { request: req },
        );
        assert_eq!(next_status(&mut frames), "pending");
        tokio::task::yield_now().await;
        assert!(frames.try_recv().unwrap().contains("request_permission"));
        acp.retire_approval("a", false);
        assert_eq!(next_status(&mut frames), "failed");
        tokio::task::yield_now().await;
        assert_eq!(acp.out.waiting(), 0);
        acp.session.shutdown().await.unwrap();
    }

    #[test]
    fn question_forms_keep_structured_ids_and_answer_types() {
        let q: QuestionRecord = serde_json::from_value(json!({
            "id":"set", "asker":"root", "recipient":null, "breadcrumb":"root", "text":"summary", "answer":null, "note":null,
            "questions":[{"id":"where", "text":"Where?", "kind":"text"},
                {"id":"proceed", "text":"Proceed?", "kind":"boolean"}]
        })).unwrap();
        let schema = mapping::elicitation_schema(&q.questions);
        assert_eq!(schema["properties"]["where"]["type"], "string");
        let answers =
            mapping::elicitation_answers(&q.questions, &json!({"where":"Here", "proceed":true}));
        assert_eq!(answers[0].id, "where");
        assert_eq!(answers[0].text.as_deref(), Some("Here"));
        assert_eq!(answers[1].boolean, Some(true));
        assert!(
            mapping::elicitation_answers(&q.questions, &json!({}))
                .iter()
                .all(|a| a.skipped)
        );
    }
}
