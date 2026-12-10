//! Panels and controls: `/agents` with ask status,
//! finalize (and its live progress) and stop, the agent strip's actions,
//! `/decisions` and `/subagents`.
use super::{App, DialogPurpose, EditTarget, EditorReq, Overlay};
use crate::agents::Tree;
use crate::agentsview::{AgentRow, AgentsAction, AgentsView};
use crate::decisionsview::{DecisionsAction, DecisionsView};
use crate::dialog::{Body, Dialog, DialogOption};
use crate::engine::{AgentDone, Review, agent_filters};
use crate::heartbeatview::{HeartbeatAction, HeartbeatView};
use crate::queueview::{QueueAction, QueueView};
use crate::scriptview::{PromptAction, ScriptAction, ScriptView};
use crate::transcript::{Card, CardPart, Level, Tone};
use crate::wrap::truncate;
use serde_json::Value;

/// A dialog opened from a panel; the panel comes back after it.
pub(super) enum PanelDialog {
    AgentAsk(String),
    AgentStop(String),
    AgentFinalize(String),
    LedgerRevoke(String),
    DecisionChange(String),
    DecisionDiscuss(String),
    QueueEdit(String, u64),
    QueueReject(String),
    Subagents,
}

const STATUS_QUESTION: &str = "What is your current status? What is done, what are you doing now, what is left, and are you blocked on anything?";

/// Live wrap-up progress of one `agents finalize` request.
pub(super) struct Finalizing {
    /// Who asked (its transcript holds the row).
    caller: String,
    target: String,
    /// Deepest first, as the engine orders them.
    agents: Vec<String>,
    wrapping: Vec<String>,
    done: Vec<String>,
}

impl Finalizing {
    fn new(caller: &str, target: &str, agents: &[String]) -> Self {
        Self {
            caller: caller.to_string(),
            target: target.to_string(),
            agents: agents.to_vec(),
            wrapping: vec![],
            done: vec![],
        }
    }

    /// `agent` is part of this request and has not reported yet.
    fn pending(&self, agent: &str) -> bool {
        self.agents.iter().any(|a| a == agent) && !self.done.iter().any(|a| a == agent)
    }

    /// `agent` started its final turn, or (`finished`) reported. False
    /// when it is not part of this request.
    fn advance(&mut self, agent: &str, finished: bool) -> bool {
        if !self.agents.iter().any(|a| a == agent) {
            return false;
        }
        if !self.wrapping.iter().any(|a| a == agent) {
            self.wrapping.push(agent.to_string());
        }
        if finished && !self.done.iter().any(|a| a == agent) {
            self.done.push(agent.to_string());
        }
        true
    }

    /// The finalize progress row: who is wrapping up, bottom-up.
    fn card(&self, tree: &Tree, live: bool) -> Card {
        let n = self.agents.len();
        let done = self.done.len();
        let wrapping: Vec<String> = self
            .wrapping
            .iter()
            .filter(|a| !self.done.contains(a))
            .map(|a| tree.label(a))
            .collect();
        let head = if !live {
            format!(
                "finalize {} · {n} agent{} wrap up, deepest first",
                tree.label(&self.target),
                if n == 1 { "" } else { "s" }
            )
        } else if done >= n && n == 1 {
            format!(
                "finalized {} · its final report is in",
                tree.label(&self.target)
            )
        } else if done >= n && n > 0 {
            format!("finalized {} · all {n} reported", tree.label(&self.target))
        } else if wrapping.is_empty() {
            format!(
                "finalizing {} · {done}/{n} reported · waiting for in-flight calls",
                tree.label(&self.target)
            )
        } else {
            format!(
                "finalizing {} · {done}/{n} reported · wrapping up: {}",
                tree.label(&self.target),
                wrapping.join(", ")
            )
        };
        let mut md = String::from(
            "Each agent finishes its current call, then gets one last turn with tools disabled to write its report; parents go after all their children reported.\n\n",
        );
        for a in &self.agents {
            let state = if self.done.contains(a) {
                "✓ reported"
            } else if self.wrapping.contains(a) {
                "◇ final turn"
            } else if live {
                "◌ waiting"
            } else {
                "·"
            };
            md.push_str(&format!("- {state} · **{}**\n", tree.label(a)));
        }
        Card {
            key: format!("finalize:{}", self.target),
            icon: if live && done >= n && n > 0 {
                "✓"
            } else {
                "◇"
            }
            .into(),
            tone: if live && done >= n && n > 0 {
                Tone::Ok
            } else {
                Tone::Warn
            },
            head,
            body: vec![CardPart::Md(md)],
        }
    }
}

/// The row of a finalize request without live progress (replay).
pub(super) fn finalize_plan_card(tree: &Tree, target: &str, agents: &[String]) -> Card {
    Finalizing::new("", target, agents).card(tree, false)
}

impl App {
    // ---- /agents --------------------------------------------------------

    pub(super) fn open_agents(&mut self, select: Option<&str>) {
        let (flat, _) = self.engine.subagents();
        let mut v = AgentsView::new(flat);
        self.fill_agents(&mut v);
        if let Some(id) = select {
            v.select(id);
        }
        self.overlay = Overlay::Agents(Box::new(v));
    }

    fn agent_row(&self, v: &Value) -> AgentRow {
        let s = |k: &str| v[k].as_str().unwrap_or_default().to_string();
        let id = s("agentId");
        let label = self.tree.label(&id);
        let last = v["lastAction"]
            .as_str()
            .or(v["lastTool"].as_str())
            .unwrap_or_default()
            .to_string();
        let cwd = self.engine.cwd().to_path_buf();
        let name = |x: &str| {
            let p = std::path::Path::new(x);
            if p == cwd {
                "the whole project".to_string()
            } else {
                crate::wrap::rel_path(p)
            }
        };
        let paths = match &v["scope"] {
            Value::Object(o) => o.get("paths").and_then(Value::as_array).cloned(),
            Value::Array(p) => Some(p.clone()),
            _ => None,
        };
        let scope = paths
            .map(|p| {
                p.iter()
                    .filter_map(Value::as_str)
                    .map(name)
                    .collect::<Vec<_>>()
                    .join(", ")
            })
            .unwrap_or_default();
        let is_external_harness = v["isExternalHarness"].as_bool().unwrap_or_else(|| {
            v["model"]
                .as_str()
                .is_some_and(|m| code_config::parse_harness_model_id(m).is_some())
        });
        let usage_reported = v["usageReported"].as_bool().unwrap_or(!is_external_harness);
        let tokens_reported = v["tokenReportedCalls"]
            .as_u64()
            .map(|n| n > 0)
            .unwrap_or(usage_reported);
        let known_cost_calls = v["knownCostCalls"].as_u64();
        let cost = if is_external_harness && !usage_reported {
            "usage not reported by harness".into()
        } else {
            match (v["costUsd"].as_f64(), v["unknownCostCalls"].as_u64()) {
                (Some(c), Some(u)) => {
                    let known = known_cost_calls.unwrap_or_else(|| u64::from(c > 0.0));
                    if is_external_harness && known == 0 && u > 0 {
                        "cost not reported".into()
                    } else {
                        crate::engine::fmt_cost(c, known, u)
                    }
                }
                (Some(c), None) => format!("${c:.2}"),
                _ => "—".into(),
            }
        };
        let draining = v["draining"].as_bool().unwrap_or(false);
        let last = if draining {
            if last.is_empty() {
                "draining (disabled)".into()
            } else {
                format!("{last} · draining (disabled)")
            }
        } else {
            last
        };
        AgentRow {
            label: if id == "root" { "root".into() } else { label },
            title: s("title"),
            parent: v["parentId"].as_str().map(str::to_string),
            state: s("state"),
            model: self.model_label(v["model"].as_str()),
            elapsed: v["elapsed"].as_u64().unwrap_or(0),
            tokens: v["tokens"].as_u64().unwrap_or(0),
            cost,
            is_external_harness,
            usage_reported,
            tokens_reported,
            last,
            descendants: v["descendants"].as_u64().unwrap_or(0),
            scope,
            context: s("context"),
            last_text: crate::markdown::plain(&s("lastText")),
            finalizing: self.finalizing.iter().any(|f| f.pending(&id)),
            depth: 0,
            order: if id == "root" {
                0
            } else {
                self.tree.index(&id).map_or(usize::MAX, |i| i + 1)
            },
            id,
        }
    }

    fn fill_agents(&self, v: &mut AgentsView) {
        let all = self
            .engine
            .agent_rows(agent_filters(None, None, None, None, ""));
        let models: Vec<String> = all
            .as_ref()
            .map(|rows| {
                rows.iter()
                    .filter_map(|r| r["model"].as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default();
        v.models_seen(models);
        let (state, context, subtree, model, query) = v.filters();
        let rows = self
            .engine
            .agent_rows(agent_filters(state, context, subtree, model, query))
            .unwrap_or_default();
        let rows = rows.iter().map(|r| self.agent_row(r)).collect();
        v.set_rows(rows);
    }

    /// Re-read open panels (live rows, ledger changes).
    pub(super) fn refresh_panels(&mut self) {
        let mut overlay = std::mem::replace(&mut self.overlay, Overlay::None);
        match &mut overlay {
            Overlay::Agents(v) => self.fill_agents(v),
            Overlay::Ledger(v) => v.set(
                self.engine.approval_ledger(),
                self.engine.approval_ledger_files(),
                self.engine.approval_ledger_error(),
                self.decision_labels(),
            ),
            Overlay::Decisions(d) => d.set(self.engine.decisions(), self.decision_labels()),
            Overlay::Queue(q) => q.set(self.engine.user_queue(), self.engine.user_inbox()),
            Overlay::Heartbeats(h) => h.set(self.engine.heartbeats()),
            Overlay::UserScript(v) => {
                if let Some(updated) = self
                    .engine
                    .user_queue()
                    .into_iter()
                    .find(|i| i.id == v.item.id)
                {
                    let in_flight = self.pending_script_edits.contains_key(&updated.id);
                    v.update(updated, in_flight);
                }
            }
            _ => {}
        }
        if matches!(self.overlay, Overlay::None) {
            self.overlay = overlay;
        }
        self.decision_count = self.engine.decision_open_count();
        self.queue_waiting = self.engine.waiting_user_queue_count();
        self.inbox_unread = self.engine.unread_user_inbox_count();
        self.heartbeat_active = self.engine.active_heartbeat_count();
    }

    pub(super) fn agents_action(&mut self, action: AgentsAction) {
        match action {
            AgentsAction::None => {}
            AgentsAction::Close => self.overlay = Overlay::None,
            AgentsAction::Refresh => self.refresh_panels(),
            AgentsAction::Open(id) => {
                self.overlay = Overlay::None;
                self.open_view(&id);
            }
            AgentsAction::Ask(id) => self.ask_dialog(&id),
            AgentsAction::Finalize(id) => self.finalize_dialog(&id),
            AgentsAction::Stop(id) => self.stop_dialog(&id),
        }
    }

    /// Open a panel dialog; the current overlay comes back after it.
    fn panel_dialog(&mut self, dialog: Dialog, p: PanelDialog) {
        let prev = std::mem::replace(
            &mut self.overlay,
            Overlay::Dialog(Box::new(dialog), DialogPurpose::Panel(p)),
        );
        if !matches!(prev, Overlay::None) {
            self.overlay_back = Some(prev);
        }
    }

    pub(super) fn restore_back(&mut self) {
        if matches!(self.overlay, Overlay::None)
            && let Some(o) = self.overlay_back.take()
        {
            self.overlay = o;
            self.refresh_panels();
        }
        self.show_next_script_prompt();
    }

    pub(super) fn ask_dialog(&mut self, id: &str) {
        if id == "root" {
            return self.hint("ask status works on subagents");
        }
        let label = self.tree.label(id);
        let dialog = Dialog::new(
            format!("Ask {label} for its status"),
            Body::Markdown(format!(
                "A **read-only fork** of {label}'s context answers; {label} itself is not interrupted or told. The answer shows here and as a row in root's transcript."
            )),
            vec![
                DialogOption::new("ask", "Ask")
                    .key('a')
                    .guarded()
                    .describe("send the question below"),
                DialogOption::new("cancel", "Cancel"),
            ],
        )
        .with_text("question")
        .prefill(STATUS_QUESTION)
        .text_option("ask", true);
        self.panel_dialog(dialog, PanelDialog::AgentAsk(id.to_string()));
    }

    pub(super) fn stop_dialog(&mut self, id: &str) {
        if id == "root" {
            return self.hint(format!("{} cancels root's turn", self.stop_key()));
        }
        let label = self.tree.label(id);
        let below = self
            .tree
            .agents
            .iter()
            .filter(|a| a.view.id != id && self.tree.in_subtree(&a.view.id, id))
            .count();
        let dialog = Dialog::new(
            format!("Stop {label}'s branch"),
            Body::Markdown(format!(
                "Stops **{label}**{} now: running calls are cancelled. Its parent gets a partial-progress report built from the journal. The reason is recorded in `/decisions`.\n\nTo let it finish its current call and write a proper report instead, use **finalize**.",
                if below > 0 {
                    format!(" and its {below} descendant{}", if below == 1 { "" } else { "s" })
                } else {
                    String::new()
                }
            )),
            vec![
                DialogOption::new("cancel", "Keep it running"),
                DialogOption::new("stop", "Stop the branch")
                    .key('s')
                    .guarded()
                    .describe("type the reason below (required)"),
            ],
        )
        .with_text("reason (required)")
        .needs_text(&["stop"]);
        // The reason is required: the field has focus, Enter stops.
        let dialog = dialog.text_option("stop", true);
        self.panel_dialog(dialog, PanelDialog::AgentStop(id.to_string()));
    }

    pub(super) fn finalize_dialog(&mut self, id: &str) {
        if self.engine.subagents().0 {
            return self.hint("flat mode has no finalize · stop ends a child");
        }
        let label = self.tree.label(id);
        let dialog = Dialog::new(
            format!("Finalize {label}"),
            Body::Markdown(format!(
                "Wraps up **{label}** and its subtree gracefully, bottom-up: the deepest agents finish their current call, then get one last turn with tools disabled to write their report; each parent goes after all its children reported, up to {label}. Progress shows as a row."
            )),
            vec![
                DialogOption::new("cancel", "Keep it running"),
                DialogOption::new("finalize", "Finalize").key('f').guarded(),
            ],
        );
        self.panel_dialog(dialog, PanelDialog::AgentFinalize(id.to_string()));
    }

    /// A finished ask or stop.
    pub(super) fn poll_agent_done(&mut self) -> bool {
        let mut changed = false;
        while let Ok(done) = self.agent_done.1.try_recv() {
            changed = true;
            match done {
                AgentDone::Asked {
                    id,
                    question,
                    result,
                } => {
                    if let Overlay::Agents(v) = &mut self.overlay {
                        v.answered(id, question, result);
                    } else if let Err(e) = result {
                        self.hint(format!("ask {}: {e}", self.tree.label(&id)));
                    } else {
                        self.hint(format!(
                            "{} answered · the row in root's transcript has it",
                            self.tree.label(&id)
                        ));
                    }
                }
                AgentDone::Stopped { id, result } => match result {
                    Ok(()) => self.hint(format!("stopped {}", self.tree.label(&id))),
                    Err(e) => self.hint(format!("stop {}: {e}", self.tree.label(&id))),
                },
            }
            self.refresh_panels();
        }
        changed
    }

    /// An agent strip action chip: ask status, stop branch, finalize,
    /// or the agent in `/agents`.
    pub(super) fn strip_act(&mut self, id: &str, act: crate::ui::StripAct) {
        use crate::ui::StripAct;
        match act {
            StripAct::Ask => self.ask_dialog(id),
            StripAct::Stop => self.stop_dialog(id),
            StripAct::Finalize => self.finalize_dialog(id),
            StripAct::Agents => self.open_agents(Some(id)),
        }
    }

    /// A finalize request started: track its progress and return its row.
    pub(super) fn finalize_started(
        &mut self,
        caller: &str,
        target: &str,
        agents: &[String],
    ) -> Card {
        let f = Finalizing::new(caller, target, agents);
        let card = f.card(&self.tree, true);
        self.finalizing.retain(|x| x.target != target);
        self.finalizing.push(f);
        card
    }

    /// `agent` started its final turn or (`finished`) reported: the
    /// updated progress rows, with the caller whose transcript holds each.
    pub(super) fn finalize_progress(&mut self, agent: &str, finished: bool) -> Vec<(String, Card)> {
        let mut updates = vec![];
        for f in &mut self.finalizing {
            if f.advance(agent, finished) {
                updates.push((f.caller.clone(), f.card(&self.tree, true)));
            }
        }
        updates
    }

    // ---- /decisions -----------------------------------------------------

    /// Agent ids (canonical and `role-first8`) with their display labels,
    /// for the deciding agent and ids quoted in a record's text.
    fn decision_labels(&self) -> Vec<(String, String)> {
        let mut v = vec![];
        for a in &self.tree.agents {
            let id = a.view.id.clone();
            let mut it = id.splitn(2, '-');
            let (role, rest) = (it.next().unwrap_or_default(), it.next().unwrap_or_default());
            v.push((id.clone(), a.label.clone()));
            v.push((
                format!("{role}-{}", rest.chars().take(8).collect::<String>()),
                a.label.clone(),
            ));
        }
        v
    }

    pub(super) fn open_ledger(&mut self) {
        let v = crate::ledgerview::LedgerView::new(
            self.engine.approval_ledger(),
            self.engine.approval_ledger_files(),
            self.engine.approval_ledger_error(),
            self.decision_labels(),
        );
        self.overlay = Overlay::Ledger(Box::new(v));
    }
    pub(super) fn ledger_action(&mut self, action: crate::ledgerview::LedgerAction) {
        match action {
            crate::ledgerview::LedgerAction::None => {}
            crate::ledgerview::LedgerAction::Close => self.overlay = Overlay::None,
            crate::ledgerview::LedgerAction::Revoke(id) => {
                let dialog = Dialog::new("Revoke this rule?", Body::Markdown("It stops counting from the next safety review. To bring it back, say it again.".into()), vec![DialogOption::new("revoke", "Revoke").key('r'), DialogOption::new("cancel", "Cancel").key('c')]).select("cancel");
                self.panel_dialog(dialog, PanelDialog::LedgerRevoke(id));
            }
        }
    }

    pub(super) fn open_decisions(&mut self) {
        let v = DecisionsView::new(self.engine.decisions(), self.decision_labels());
        self.overlay = Overlay::Decisions(Box::new(v));
    }

    pub(super) fn decisions_action(&mut self, action: DecisionsAction) {
        match action {
            DecisionsAction::None => {}
            DecisionsAction::Close => self.overlay = Overlay::None,
            DecisionsAction::Keep(id) => {
                match self.engine.review_decision(&id, Review::Keep) {
                    Ok(_) => self.hint("kept · the decision is closed"),
                    Err(e) => self.hint(e),
                }
                self.refresh_panels();
            }
            DecisionsAction::Change(id) => {
                let Some(d) = self.engine.decisions().into_iter().find(|d| d.id == id) else {
                    return;
                };
                let who = self.tree.label(&d.agent);
                let dialog = Dialog::new(
                    format!("Change: {}", truncate(&d.question, 60)),
                    Body::Markdown(format!(
                        "**{who}** chose: {}\n\nWrite what to do instead. It is sent to **{who}** as steering{}; the record closes as *changed* and keeps the original choice.",
                        d.choice,
                        if d.agent == "root" {
                            " (queued for root's next turn)"
                        } else {
                            " (a finished agent resumes for it)"
                        }
                    )),
                    vec![
                        DialogOption::new("send", "Send the change").key('s').guarded(),
                        DialogOption::new("cancel", "Cancel"),
                    ],
                )
                .with_text("what to do instead")
                .needs_text(&["send"])
                .text_option("send", true);
                self.panel_dialog(dialog, PanelDialog::DecisionChange(id));
            }
            DecisionsAction::Discuss(id) => {
                let Some(d) = self.engine.decisions().into_iter().find(|d| d.id == id) else {
                    return;
                };
                let who = self.tree.label(&d.agent);
                let dialog = Dialog::new(
                    format!("Discuss with {who}"),
                    Body::Markdown(format!(
                        "Opens a private, read-only side chat with **{who}** about this decision. {who} itself is not interrupted. The record stays open as *discussing*."
                    )),
                    vec![
                        DialogOption::new("discuss", "Discuss").key('d').guarded(),
                        DialogOption::new("cancel", "Cancel"),
                    ],
                )
                .with_text("your question (optional)")
                .text_option("discuss", true);
                self.panel_dialog(dialog, PanelDialog::DecisionDiscuss(id));
            }
        }
    }

    pub(super) fn open_queue(&mut self) {
        let v = QueueView::new(self.engine.user_queue(), self.engine.user_inbox());
        self.overlay = Overlay::Queue(Box::new(v));
    }

    pub(super) fn open_heartbeats(&mut self) {
        let v = HeartbeatView::new(self.engine.heartbeats());
        self.overlay = Overlay::Heartbeats(Box::new(v));
    }

    pub(super) fn heartbeat_action(&mut self, action: HeartbeatAction) {
        match action {
            HeartbeatAction::None => {}
            HeartbeatAction::Close => self.overlay = Overlay::None,
            HeartbeatAction::Cancel(id) => match self.engine.cancel_heartbeat(&id) {
                Ok(_) => {
                    self.hint("heartbeat cancelled");
                    self.refresh_panels();
                }
                Err(e) => self.hint(e),
            },
        }
    }

    pub(super) fn queue_action(&mut self, action: QueueAction) {
        match action {
            QueueAction::None => {}
            QueueAction::Close => self.overlay = Overlay::None,
            QueueAction::Open(id) => {
                let is_script = self.engine.user_queue().into_iter().any(|i| {
                    i.id == id
                        && matches!(
                            i.kind,
                            code_engine::schema::UserActionKind::UserScript { .. }
                        )
                });
                if is_script {
                    match self.engine.user_queue_open_script(&id) {
                        Ok(item) => {
                            let in_flight = self.pending_script_edits.contains_key(&item.id);
                            self.overlay =
                                Overlay::UserScript(Box::new(ScriptView::new(item, in_flight)));
                            self.hint("reviewing user script…");
                        }
                        Err(e) => self.hint(e),
                    }
                } else {
                    self.engine
                        .spawn_user_queue_open(id, self.async_errors.0.clone());
                    self.overlay = Overlay::None;
                    self.hint("opening queued item…");
                }
            }
            QueueAction::Edit(id) => {
                let Some(item) = self.engine.user_queue().into_iter().find(|i| i.id == id) else {
                    return;
                };
                if matches!(
                    item.kind,
                    code_engine::schema::UserActionKind::UserScript { .. }
                ) {
                    // Multiline scripts MUST open in ScriptView's multiline editor rather than
                    // the single-line Dialog (which flattens newlines into spaces).
                    match self.engine.user_queue_open_script(&id) {
                        Ok(opened) => {
                            let in_flight = self.pending_script_edits.contains_key(&opened.id);
                            self.overlay = Overlay::UserScript(Box::new(ScriptView::new_editing(
                                opened, in_flight,
                            )));
                            self.hint("editing user script (Ctrl+S to save & re-review)…");
                        }
                        Err(e) => self.hint(e),
                    }
                    return;
                }
                let initial = match &item.kind {
                    code_engine::schema::UserActionKind::Terminal { command, .. } => {
                        command.clone().unwrap_or_default()
                    }
                    code_engine::schema::UserActionKind::UserScript { code, .. } => code.clone(),
                };
                let clean_prompt: String = item
                    .prompt
                    .chars()
                    .filter_map(|c| match c {
                        '\n' | '\r' | '\t' => Some(' '),
                        c if c.is_control() => None,
                        c => Some(c),
                    })
                    .collect();
                let mut dialog = Dialog::new(
                    format!("Edit queued item: {}", truncate(&clean_prompt, 50)),
                    Body::Markdown(
                        "Editing runs a fresh safety review before the item can be run.".into(),
                    ),
                    vec![
                        DialogOption::new("save", "Save & re-review")
                            .key('s')
                            .guarded(),
                        DialogOption::new("cancel", "Cancel"),
                    ],
                )
                .with_text("command or script")
                .needs_text(&["save"])
                .text_option("save", true);
                dialog.paste(&initial);
                self.panel_dialog(dialog, PanelDialog::QueueEdit(id, item.revision));
            }
            QueueAction::Reject(id) => {
                let dialog = Dialog::new(
                    "Reject queued item",
                    Body::Markdown(
                        "Reject this queued item and report back to the asking agent (or inbox)."
                            .into(),
                    ),
                    vec![
                        DialogOption::new("reject", "Reject").key('r').guarded(),
                        DialogOption::new("cancel", "Cancel"),
                    ],
                )
                .with_text("optional note for the agent")
                .text_option("reject", true);
                self.panel_dialog(dialog, PanelDialog::QueueReject(id));
            }
            QueueAction::DowngradeShare(id) => {
                match self.engine.user_queue_make_private(&id) {
                    Ok(()) => self.hint("sharing set to status only"),
                    Err(e) => self.hint(e),
                }
                self.refresh_panels();
            }
            QueueAction::MarkInboxRead(id) => {
                match self.engine.mark_user_inbox_read(&id) {
                    Ok(()) => self.hint("inbox item marked read"),
                    Err(e) => self.hint(e),
                }
                self.refresh_panels();
            }
        }
    }

    pub(super) fn begin_script_edit(&mut self, id: String, text: String, expected_rev: u64) {
        if self.pending_script_edits.contains_key(&id) {
            self.hint("already reviewing an edit for this item…");
            return;
        }
        self.next_script_edit_op = self.next_script_edit_op.wrapping_add(1);
        let op_id = self.next_script_edit_op;
        self.pending_script_edits
            .entry(id.clone())
            .or_default()
            .insert(op_id);
        self.engine.spawn_user_queue_edit(
            id,
            op_id,
            text,
            Some(expected_rev),
            self.script_edit_done.0.clone(),
        );
        self.refresh_panels();
    }

    pub(super) fn script_action(&mut self, action: ScriptAction) {
        match action {
            ScriptAction::None => {}
            ScriptAction::Close => self.overlay = Overlay::None,
            ScriptAction::Run(id, rev) => {
                self.engine
                    .spawn_user_script_run(id, Some(rev), None, self.async_errors.0.clone());
                self.hint("running user script…");
            }
            ScriptAction::SaveInline(id, text, rev) => {
                self.begin_script_edit(id, text, rev);
                self.hint("saving edited script & running fresh safety review…");
            }
            ScriptAction::ExternalEdit(id, text, rev) => {
                self.editor = Some(EditorReq {
                    text,
                    target: EditTarget::QueueScript(id, rev),
                });
            }
            ScriptAction::DowngradeShare(id) => {
                match self.engine.user_queue_make_private(&id) {
                    Ok(()) => self.hint("sharing set to status only"),
                    Err(e) => self.hint(e),
                }
                self.refresh_panels();
            }
            ScriptAction::Reject(id) => {
                self.queue_action(QueueAction::Reject(id));
            }
            ScriptAction::CancelRun(id) => match self.engine.user_script_cancel(&id) {
                Ok(()) => self.hint("cancelling user script…"),
                Err(e) => self.hint(e),
            },
        }
    }

    pub(super) fn enqueue_script_prompt(
        &mut self,
        request: code_engine::schema::UserScriptPromptRequest,
    ) {
        // Suspend transcript search whenever a script prompt arrives so pasted secrets
        // can never enter an unmasked search bar.
        self.search = None;
        let dup_active = matches!(&self.overlay, Overlay::ScriptPrompt(v) if v.request.item_id == request.item_id && v.request.prompt_id == request.prompt_id);
        let dup_queued = self
            .script_prompts
            .iter()
            .any(|p| p.item_id == request.item_id && p.prompt_id == request.prompt_id);
        if dup_active || dup_queued {
            return;
        }
        // Never overwrite an active ScriptPrompt, blocking Dialog, or live terminal focus;
        // queue FIFO instead and surface when the user leaves that context.
        if self.term_typing()
            || matches!(
                self.overlay,
                Overlay::ScriptPrompt(_) | Overlay::Dialog(..) | Overlay::Questions(_)
            )
        {
            self.script_prompts.push_back(request);
            return;
        }
        let prev = std::mem::replace(&mut self.overlay, Overlay::None);
        if matches!(prev, Overlay::UserScript(_) | Overlay::Queue(_)) {
            self.overlay_back = Some(prev);
        }
        self.overlay =
            Overlay::ScriptPrompt(Box::new(crate::scriptview::ScriptPromptView::new(request)));
    }

    pub(super) fn close_script_prompt(&mut self, item_id: &str, prompt_id: &str) {
        self.script_prompts
            .retain(|p| !(p.item_id == item_id && p.prompt_id == prompt_id));
        if let Overlay::ScriptPrompt(v) = &self.overlay
            && v.request.item_id == item_id
            && v.request.prompt_id == prompt_id
        {
            self.overlay = self.overlay_back.take().unwrap_or(Overlay::None);
            self.show_next_script_prompt();
        }
        self.refresh_panels();
    }

    pub(super) fn show_next_script_prompt(&mut self) {
        if self.term_typing()
            || matches!(
                self.overlay,
                Overlay::ScriptPrompt(_) | Overlay::Dialog(..) | Overlay::Questions(_)
            )
        {
            return;
        }
        // Reconcile against engine's live active prompts in case any arrived while busy.
        for active in self.engine.active_user_script_prompts() {
            if !self
                .script_prompts
                .iter()
                .any(|p| p.item_id == active.item_id && p.prompt_id == active.prompt_id)
            {
                self.script_prompts.push_back(active);
            }
        }
        let active_now = self.engine.active_user_script_prompts();
        while let Some(next) = self.script_prompts.pop_front() {
            if active_now
                .iter()
                .any(|a| a.item_id == next.item_id && a.prompt_id == next.prompt_id)
            {
                self.search = None;
                let prev = std::mem::replace(&mut self.overlay, Overlay::None);
                if matches!(prev, Overlay::UserScript(_) | Overlay::Queue(_)) {
                    self.overlay_back = Some(prev);
                }
                self.overlay =
                    Overlay::ScriptPrompt(Box::new(crate::scriptview::ScriptPromptView::new(next)));
                break;
            }
        }
    }

    pub(super) fn script_prompt_action(&mut self, action: PromptAction) {
        match action {
            PromptAction::None => {}
            PromptAction::Submit {
                item_id,
                prompt_id,
                answer,
            } => match self.engine.user_script_answer(&item_id, &prompt_id, answer) {
                Ok(()) => {
                    self.overlay = self.overlay_back.take().unwrap_or(Overlay::None);
                    self.show_next_script_prompt();
                    self.refresh_panels();
                }
                Err(e) => self.hint(e),
            },
        }
    }

    // ---- /subagents ----------------------------------------------

    /// The session header names the mode: keep it true after a change.
    fn mode_changed(&mut self, flat: bool) {
        let (from, to) = if flat {
            ("tree subagents", "flat subagents")
        } else {
            ("flat subagents", "tree subagents")
        };
        self.transcript
            .retext_notices(" subagents · /help for keys", from, to);
        self.transcript.notice(
            Level::Info,
            format!(
                "subagents: {} for this session",
                if flat { "flat" } else { "tree" }
            ),
        );
    }

    pub(super) fn subagents_command(&mut self, arg: &str) {
        let (flat, locked) = self.engine.subagents();
        let default_flat = self.engine.subagents_default();
        let name = |f: bool| if f { "flat" } else { "tree" };
        if !arg.is_empty() {
            let want = match arg {
                "flat" | "1" | "1-layer" => true,
                "tree" => false,
                _ => return self.hint("/subagents tree | flat"),
            };
            if locked && want != flat {
                return self.hint(format!(
                    "subagents are {} for this session (fixed at the first message) · /new starts a session where you can choose",
                    name(flat)
                ));
            }
            match self.engine.set_subagents(want) {
                Ok(()) => self.mode_changed(want),
                Err(e) => self.hint(e),
            }
            return;
        }
        let explain = "**Tree** (default): children can start their own children; you get partial reports, growth notices, finalize and `maxDescendants`.\n\n**Flat** (one layer): only root starts children, children cannot start subagents; several `task` calls in one turn run in parallel and the turn waits for all of them. Children's questions come straight to you.";
        if locked {
            let dialog = Dialog::new(
                "Subagents",
                Body::Markdown(format!(
                    "This session uses **{}** subagents. The mode is fixed once the first message is sent: the tools sent to the model are frozen for the session (prompt cache), so it cannot change now. `/new` starts a session where you can choose; the default for new sessions is **{}** (config `subagents`).\n\n{explain}",
                    name(flat),
                    name(default_flat)
                )),
                vec![DialogOption::new("ok", "OK")],
            );
            self.overlay = Overlay::Dialog(Box::new(dialog), DialogPurpose::Viewer);
            return;
        }
        let dialog = Dialog::new(
            "Subagents for this session",
            Body::Markdown(format!(
                "Choose before the first message; it is fixed after that. Config default: **{}**.\n\n{explain}",
                name(default_flat)
            )),
            vec![
                DialogOption::new("tree", if flat { "Tree" } else { "Tree · current" })
                    .key('t')
                    .describe("children may start children"),
                DialogOption::new("flat", if flat { "Flat · current" } else { "Flat" })
                    .key('f')
                    .describe("one layer under root"),
            ],
        )
        .select(name(flat));
        self.panel_dialog(dialog, PanelDialog::Subagents);
    }

    pub(super) fn panel_dialog_chosen(&mut self, p: PanelDialog, id: &str, text: Option<String>) {
        match p {
            PanelDialog::LedgerRevoke(rule) if id == "revoke" => {
                match self.engine.revoke_rule(&rule) {
                    Ok(()) => self.hint("revoked"),
                    Err(e) => self.hint(e),
                }
            }
            PanelDialog::AgentAsk(agent) if id == "ask" => {
                let q = text.unwrap_or_else(|| STATUS_QUESTION.into());
                self.engine.ask_agent(&agent, &q, self.agent_done.0.clone());
                if let Some(Overlay::Agents(v)) = &mut self.overlay_back {
                    v.asking(&agent);
                }
                self.hint(format!("asking {}…", self.tree.label(&agent)));
            }
            PanelDialog::AgentStop(agent) if id == "stop" => {
                let reason = text.unwrap_or_default();
                self.engine
                    .stop_agent(&agent, &reason, self.agent_done.0.clone());
                self.hint(format!("stopping {}…", self.tree.label(&agent)));
            }
            PanelDialog::AgentFinalize(agent) if id == "finalize" => {
                match self.engine.finalize_agent(&agent) {
                    Ok(list) => self.hint(format!(
                        "finalizing {} · {} agent{} wrap up, deepest first",
                        self.tree.label(&agent),
                        list.len(),
                        if list.len() == 1 { "" } else { "s" }
                    )),
                    Err(e) => self.hint(e),
                }
            }
            PanelDialog::DecisionChange(did) if id == "send" => {
                let steering = text.unwrap_or_default();
                match self.engine.review_decision(&did, Review::Change(steering)) {
                    Ok(_) => self.hint("changed · steering sent to the deciding agent"),
                    Err(e) => self.hint(e),
                }
            }
            PanelDialog::DecisionDiscuss(did) if id == "discuss" => {
                match self.engine.review_decision(&did, Review::Discuss(text)) {
                    Ok(Some(fork)) => {
                        let agent = self
                            .engine
                            .decisions()
                            .into_iter()
                            .find(|d| d.id == did)
                            .map(|d| d.agent)
                            .unwrap_or_else(|| "root".into());
                        let mut chat =
                            crate::forkchat::ForkChat::side_chat(self.tree.label(&agent));
                        let opened = Ok(fork);
                        let earlier = self.earlier_snapshots(&opened);
                        chat.connect(opened, earlier);
                        self.overlay_back = None;
                        self.overlay = Overlay::ForkChat(Box::new(chat));
                        return;
                    }
                    Ok(None) => {}
                    Err(e) => self.hint(e),
                }
            }
            PanelDialog::QueueEdit(qid, expected_rev) if id == "save" => {
                if let Some(new_text) = text {
                    self.begin_script_edit(qid, new_text, expected_rev);
                    self.hint("reviewing edited item…");
                }
            }
            PanelDialog::QueueReject(qid) if id == "reject" => {
                self.engine.spawn_user_queue_reject(
                    qid,
                    text.filter(|s| !s.trim().is_empty()),
                    self.async_errors.0.clone(),
                );
                self.hint("rejected queued item");
            }
            PanelDialog::Subagents => {
                let want = id == "flat";
                match self.engine.set_subagents(want) {
                    Ok(()) => self.mode_changed(want),
                    Err(e) => self.hint(e),
                }
            }
            _ => {}
        }
        self.restore_back();
    }
}
