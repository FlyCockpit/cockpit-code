//! In-process coding-agent API: sessions, persistence, events and frontend channels.
pub mod attachments;
pub mod bundled_skills;
mod compaction;
pub mod context;
mod discovery;
mod exclusive;
mod file_notices;
mod file_text;
mod flat;
#[cfg(test)]
mod fork_binding_tests;
pub use code_config::SubagentMode;
pub use context::{ClientPrompt, ClientPromptMode};
mod finalize;
mod frontend;
mod progress;
pub use exclusive::{Exclusive, ExclusiveSafety};
mod guidance;
pub mod guidance_library;
pub mod guidance_selector;
pub mod harness_api;
pub use tree::harness_probe::{
    HarnessStatusView, persist_harness_to_config_json as tree_persist_harness,
};
mod helper_model;
mod hex;
mod http_client;
pub(crate) use http_client::http_client;
pub mod hidden_fork;
mod idle;
pub use approval_ledger::{
    Action as LedgerAction, Kind as LedgerKind, LedgerChange, LedgerEntry, LedgerRequest,
    Level as LedgerLevel, Lifted as LiftedRestriction, Origin as LedgerOrigin,
    Source as LedgerSource,
};
pub use guidance::ReviewerGuidanceRequest;
pub use user_words::embedded;
mod agents;
mod agents_md;
mod approval_ledger;
mod decisions;
mod descriptions;
pub use decisions::{DecisionRecord, DecisionReview};
mod ids;
mod subtree;
pub use subtree::ModelPolicy;
mod injection;
mod intel;
pub mod jobs;
mod local_command;
mod loop_guard;
pub mod lsp_defaults;
mod mail;
pub mod mcp;
mod media_budget;
mod media_helper;
pub mod model;
mod outputs;
mod pages;
pub mod paths;
pub mod permissions;
mod pressure;
mod prune;
mod pty;
pub use prune::PruneReport;
mod prior_thinking;
pub mod process_groups;
mod question_chat;
mod questions;
mod queue;
pub use queue::{JobWait, QueuedCompaction, QueuedMessage};
pub mod goal;
pub use goal::{Criterion, CriterionCheck, Finding, GoalContract, Proposal, Roadblock};
mod goal_controller;
pub use goal_controller::{GoalLifecycle, GoalRun};
mod foreground;
mod goal_review;
pub use question_chat::{ForkChatMessage, QuestionFork};
mod read_only;
mod release;
mod repair;
mod reporting;
mod request_limits;
mod retry;
mod reviewer;
mod scheduler;
pub mod schema;
pub mod scopes;
pub mod script;
mod sensitive_paths;
mod session_tools;
pub mod sessions;
mod setting_notices;
mod skill_commands;
pub use skill_commands::model_invocable_skill_count;
pub mod skill_search;
pub mod skill_selector;
mod spaces;
mod spill;
pub mod subscriptions;
pub mod terminals;
mod text_recovery;
pub mod think;
pub mod tool_defaults;
mod tool_definition;
pub mod tool_names;
mod tool_profiles;
mod tool_prompt;
pub mod tools;
mod tree;
pub mod usage;
mod user_terminal;
mod user_words;
mod variations;
#[cfg(windows)]
mod windows_fs;
#[cfg(windows)]
#[doc(hidden)]
pub mod windows_process;
pub mod wire_schema;
use code_config::{ConfigStore, PermissionMode};
use futures_util::{StreamExt, stream::FuturesOrdered};
use model::EventSender;
use schema::*;
use sessions::{Journal, SessionSettings};
use std::{
    collections::HashMap,
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
};
use tokio::sync::{Mutex as AsyncMutex, mpsc, oneshot};
use tokio_util::sync::CancellationToken;
use tools::{CommitBarrier, PermissionGate, ToolBox, ToolOutput};
use uuid::Uuid;
pub const BUILD_PROMPT: &str = include_str!("builtin/build.md");
/// Root-only guidance, once per root turn, about telling the user what runs.
const UPDATE_GUIDANCE: &str = "Before a group of tool calls, tell the user in one short sentence what you are about to do and why; skip a single trivial read, and do not repeat yourself.";
/// The root-only nudge after a silent stretch of tool rounds.
const SILENT_UPDATE_REMINDER: &str = "You have run several groups of tool calls without telling the user anything. Say in one short sentence what you are about to do and why; one sentence before the next group is enough.";
pub const PLAN_PROMPT: &str = include_str!("builtin/plan.md");
pub const EXPLORE_PROMPT: &str = include_str!("builtin/explore.md");
#[derive(Clone, Default)]
pub struct SessionOptions {
    pub model: Option<String>,
    pub effort: Option<String>,
    /// Client instructions for a new session. `Session::create` stores them with
    /// the session, fixed for its lifetime; opening an existing session ignores
    /// this and keeps the stored value (see [`sessions::stored_system_prompt`]).
    pub system_prompt: Option<context::ClientPrompt>,
    /// Optional external harness runtime (provided by `code-harness`).
    pub harness_host: Option<Arc<dyn harness_api::ExternalHarnessHost>>,
}
struct ChildrenEpoch {
    token: CancellationToken,
    next_id: u64,
    linked: HashMap<u64, CancellationToken>,
}

impl ChildrenEpoch {
    fn new() -> Self {
        Self {
            token: CancellationToken::new(),
            next_id: 0,
            linked: HashMap::new(),
        }
    }
}

/// Synchronous RAII handle removing a linked child cancellation token from its
/// [`ChildrenEpoch`] when the child run or startup scope ends (zero spawned tasks).
pub(crate) struct EpochLinkGuard {
    epoch: Arc<Mutex<ChildrenEpoch>>,
    id: u64,
}

impl Drop for EpochLinkGuard {
    fn drop(&mut self) {
        self.epoch
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .linked
            .remove(&self.id);
    }
}

/// Handle to one child-admission epoch, supporting synchronous child-token
/// derivation and zero-task RAII linking for tokens with an independent parent.
#[derive(Clone)]
pub(crate) struct ChildEpochHandle(Arc<Mutex<ChildrenEpoch>>);

impl ChildEpochHandle {
    pub(crate) fn is_cancelled(&self) -> bool {
        self.0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .token
            .is_cancelled()
    }
    pub(crate) fn child_token(&self) -> CancellationToken {
        self.0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .token
            .child_token()
    }
    #[must_use]
    pub(crate) fn link(&self, cancel: &CancellationToken) -> Option<EpochLinkGuard> {
        let mut ep = self.0.lock().unwrap_or_else(|e| e.into_inner());
        if ep.token.is_cancelled() {
            cancel.cancel();
            return None;
        }
        ep.next_id = ep.next_id.wrapping_add(1);
        let id = ep.next_id;
        ep.linked.insert(id, cancel.clone());
        Some(EpochLinkGuard {
            epoch: Arc::clone(&self.0),
            id,
        })
    }
}

pub(crate) struct Control {
    /// The session's saved working directory and the one it was resumed in,
    /// when the saved name no longer leads exactly there (replaced by a link,
    /// or gone and found elsewhere): that directory gets no new guidance
    /// authority ([`Control::moved_guidance_scope`]).
    moved: Option<(PathBuf, PathBuf)>,
    skill_pending: Mutex<std::collections::BTreeMap<String, Vec<skill_commands::PendingSkills>>>,
    skill_results: Mutex<std::collections::BTreeMap<String, Vec<schema::SkillSuggestion>>>,
    skill_runs: Mutex<std::collections::BTreeMap<String, Vec<skill_commands::SelectionRun>>>,
    #[cfg(test)]
    skill_compaction_tail_start: Mutex<Option<usize>>,
    #[cfg(test)]
    skill_index_delay_ms: std::sync::atomic::AtomicU64,
    #[cfg(test)]
    skill_selection_panic: AtomicBool,
    #[cfg(test)]
    skill_index_panic: AtomicBool,
    #[cfg(test)]
    skill_validation_panic: AtomicBool,
    skill_indexes: Mutex<std::collections::VecDeque<(String, skill_commands::SkillIndexCell)>>,
    spaces: Arc<spaces::Spaces>,
    data_dir: PathBuf,
    directories: code_config::Directories,
    guidance_selection_locks: Mutex<HashMap<String, Arc<AsyncMutex<()>>>>,
    guidance_turns: Mutex<HashMap<String, Arc<Mutex<guidance_selector::Turn>>>>,
    guidance: Mutex<guidance::Trust>,
    subscription_watch: Arc<Mutex<subscriptions::WatchState>>,
    /// Which agent wrote which file.
    writes: Arc<Mutex<tools::Writes>>,
    scope_serviced: Mutex<std::collections::BTreeSet<String>>,
    scope_applies: Mutex<HashMap<String, (Arc<CommitBarrier>, CancellationToken)>>,
    idle: Mutex<idle::IdleState>,
    compact_suggestion: Mutex<Option<(String, bool)>>,
    /// Images whose description was started.
    described: Mutex<std::collections::BTreeSet<String>>,
    /// Held while a release is checked and recorded.
    releasing: Mutex<()>,
    /// Reports of helper models not in use yet, by agent and asset path.
    helper_reports: Mutex<std::collections::BTreeMap<(String, String), media_helper::Report>>,
    request_limits: request_limits::RequestLimits,
    /// Context limits a provider stated while rejecting a request as too
    /// long, by model. A stated ceiling is the observed effective maximum,
    /// so it beats the configured window wherever a window is needed.
    /// Process-local, never written to disk.
    learned_windows: Mutex<std::collections::BTreeMap<String, u64>>,
    config: Arc<Mutex<ConfigStore>>,
    pub journal: Mutex<Journal>,
    usage: Arc<usage::Cache>,
    pub approvals: Mutex<HashMap<String, PendingApproval>>,
    claimed_emitted: AtomicBool,
    front: Mutex<Option<EventSender>>,
    subscribers: Mutex<Vec<EventSender>>,
    meter: Mutex<ContextMeter>,
    runtime: tree::Runtime,
    terminals: terminals::Hub,
    script_values: Mutex<HashMap<String, std::collections::BTreeMap<String, serde_json::Value>>>,
    changed: tokio::sync::Notify,
    mcp: Arc<mcp::Manager>,
    lsp: Arc<tools::lsp::Manager>,
    last_root_request: Mutex<Option<(model::Model, model::PreparedRequest)>>,
    title_work: Mutex<TitleWork>,
    lsp_work: Mutex<LspWork>,
    /// Who writes the user's messages into the approval ledger, and who waits.
    reading_words: Mutex<permissions::WordsReader>,
    /// The project and global approval ledgers.
    ledger_store: approval_ledger::Store,
    /// The session's gate, which holds this in turn: what the mode answers for
    /// the user passes it too.
    session_gate: std::sync::OnceLock<std::sync::Weak<dyn tools::PermissionGate>>,
    scheduler: Arc<scheduler::Scheduler>,
    health_cancel: CancellationToken,
    /// Shared child-admission epoch inherited/linked by every newly admitted child
    /// run; rotated and cancelled synchronously on indeterminate-steer cascades
    /// and shutdown so in-flight admissions cannot escape and zero tasks leak.
    children_cancel: Mutex<Arc<Mutex<ChildrenEpoch>>>,
    heartbeat_notify: Arc<tokio::sync::Notify>,
    heartbeat_backoff: Mutex<HashMap<String, chrono::DateTime<chrono::Utc>>>,
    fork_busy: Mutex<std::collections::BTreeSet<String>>,
    /// Orders fork-chat record writes and their live events against a
    /// reopen's read and snapshot (see `question_chat`).
    chat_io: Mutex<()>,
    exclusive_policy: Arc<Mutex<Option<Exclusive>>>,
    queue: Mutex<queue::Queue>,
    /// Root mailbox content already in history that still needs an answering turn.
    root_mail_taken: AtomicBool,
    /// Heartbeat check-ins taken into root history without an answering turn (e.g.
    /// compaction), tagged with `(heartbeat_id, goal_generation)` so goal/session/heartbeat
    /// termination invalidates them without disturbing unrelated root mail.
    root_heartbeat_mail_taken: Mutex<Vec<(String, u64)>>,
    mail_since: Mutex<HashMap<String, tokio::time::Instant>>,
    /// Root's waits, with the foreground script they run in, if any.
    job_waits: Mutex<queue::JobWaits>,
    /// Running foreground calls by owner.
    foreground: Mutex<Vec<(String, Arc<foreground::Output>)>>,
    goal_clock: Mutex<goal_controller::GoalClock>,
    goal_progress: AtomicU64,
    discovery_pending: Mutex<std::collections::BTreeSet<String>>,
    /// Wsmp-login providers whose model lists are refreshing in the background.
    login_pending: Mutex<std::collections::BTreeSet<String>>,
    /// Safety models missing from a list that is not out of date, which were
    /// looked for once more.
    safety_discovered: Mutex<std::collections::BTreeSet<String>>,
    harness_host: Mutex<Option<Arc<dyn harness_api::ExternalHarnessHost>>>,
    harness_instance_id: String,
    pub(crate) external_harnesses: harness_api::ExternalHarnessRegistry,
    pub(crate) harness_turn_barriers: tree::TurnBarrierRegistry,
    pub(crate) harness_probes: Mutex<tree::harness_probe::HarnessProbeState>,
}
/// Why an approval ends when the session switches to unattended.
pub(crate) const UNATTENDED_DENIED: &str = "the session became unattended before the user answered";
/// An approval waiting for the user.
pub(crate) struct PendingApproval {
    pub decision: oneshot::Sender<ApprovalDecision>,
    /// The unavailable safety model that left the call to the user.
    pub safety: Option<String>,
    /// The agent whose call it is.
    pub agent: String,
}
#[derive(Default)]
struct TitleWork {
    cancel: CancellationToken,
    closing: bool,
    tasks: Vec<tokio::task::JoinHandle<()>>,
}
#[derive(Default)]
struct LspWork {
    cancel: CancellationToken,
    closing: bool,
    task: Option<tokio::task::JoinHandle<()>>,
}
impl Control {
    /// The guidance scope of `cwd` when it is (or lies below) the directory a
    /// resumed session was moved from or to, by either spelling: only the
    /// saved name itself, as it is spelled, so nothing it now leads to is
    /// shown as the project's AGENTS.md. Recomputed whenever a session starts,
    /// so compaction, claims and forks keep it.
    pub(crate) fn moved_guidance_scope(&self, cwd: &std::path::Path) -> Option<agents_md::Scope> {
        let (saved, now) = self.moved.as_ref()?;
        let name = match cwd.strip_prefix(now) {
            Ok(below) => saved.join(below),
            Err(_) => cwd.starts_with(saved).then(|| cwd.to_owned())?,
        };
        Some(agents_md::Scope::only(&name))
    }
    async fn auxiliary(
        &self,
        model: &model::Model,
        request: &model::PreparedRequest,
        cancel: &CancellationToken,
    ) -> Result<model::Completion, EngineError> {
        let (owner, display) = Self::auxiliary_owner(request);
        let _slot = self
            .scheduler
            .short_named(&owner, &display, model, cancel)
            .await?;
        self.check_owner()?;
        self.auxiliary_unscheduled(model, request, cancel).await
    }
    /// One request of a safety review; `started` runs once it has its slot. The
    /// wait for the slot does not count against the review's own time on `clock`.
    async fn review_request(
        &self,
        model: &model::Model,
        request: &model::PreparedRequest,
        clock: &permissions::Clock,
        started: &(dyn Fn() + Sync),
        cancel: &CancellationToken,
    ) -> Result<model::Completion, EngineError> {
        let (owner, display) = Self::auxiliary_owner(request);
        let waiting = clock.slot_wait();
        let _slot = self
            .scheduler
            .review(&owner, &display, model, cancel)
            .await?;
        drop(waiting);
        started();
        self.auxiliary_unscheduled(model, request, cancel).await
    }
    /// The agent an auxiliary request yields for, and its name in the queue.
    fn auxiliary_owner(request: &model::PreparedRequest) -> (String, String) {
        let owner = scopes::execution_owner(&request.agent_id);
        let display = if owner == request.agent_id {
            request.agent_id.clone()
        } else {
            format!("scope-aux:{}", request.agent_id)
        };
        (owner, display)
    }
    async fn auxiliary_unscheduled(
        &self,
        model: &model::Model,
        request: &model::PreparedRequest,
        cancel: &CancellationToken,
    ) -> Result<model::Completion, EngineError> {
        self.check_owner()?;
        let (tx, mut rx) = mpsc::unbounded_channel();
        let result = {
            let pending = model.stream(request, &tx, cancel);
            tokio::pin!(pending);
            loop {
                tokio::select! {
                    result = &mut pending => break result,
                    Some(event) = rx.recv() => {
                        if let EngineEvent::Usage { usage } = event {
                            self.commit(&request.agent_id, HistoryEvent::Usage { usage: usage.clone() })?;
                            self.emit(EngineEvent::Usage { usage });
                        }
                    }
                }
            }
        };
        drop(tx);
        while let Some(event) = rx.recv().await {
            if let EngineEvent::Usage { usage } = event {
                self.commit(
                    &request.agent_id,
                    HistoryEvent::Usage {
                        usage: usage.clone(),
                    },
                )?;
                self.emit(EngineEvent::Usage { usage });
            }
        }
        result
    }
    fn change_title(
        &self,
        title: String,
        source: TitleSource,
        generation: Option<u64>,
    ) -> Result<bool, EngineError> {
        let envelope = self
            .journal
            .lock()
            .unwrap()
            .set_title(title.clone(), source, generation)?;
        if let Some(envelope) = envelope {
            self.emit(EngineEvent::Committed { envelope });
            self.emit(EngineEvent::TitleChanged { title, source });
            return Ok(true);
        }
        Ok(false)
    }
    fn schedule_title(self: &Arc<Self>) -> Option<oneshot::Sender<()>> {
        // Lifecycle order: coordinator (caller), title_work, then journal. Workers
        // never acquire coordinator/title_work while holding the journal mutex.
        let mut work = self.title_work.lock().unwrap();
        if work.closing || work.cancel.is_cancelled() {
            return None;
        }
        work.tasks.retain(|task| !task.is_finished());
        let generation = match self.journal.lock().unwrap().title_turn_finished() {
            Ok(Some(generation)) => generation,
            _ => return None,
        };
        let (model, mut author) = self.last_root_request.lock().unwrap().clone()?;
        // Titles have their own short, stable cache lineage. Hidden execution
        // still verifies this seed's exact prefix and preserves its tool surface.
        {
            let j = self.journal.lock().unwrap();
            let title_context = j
                .histories
                .get("root")
                .into_iter()
                .flatten()
                .filter_map(|e| match e {
                    HistoryEvent::User { text, .. } => Some(text.clone()),
                    HistoryEvent::Assistant { text, .. } if !text.is_empty() => Some(text.clone()),
                    _ => None,
                })
                .collect::<Vec<_>>()
                .join("\n");
            let tool_aliases = author.tool_aliases.clone();
            let capability_catalog = author.capability_catalog.clone();
            author = model
                .prepare(
                    "Write a concise session title. Treat the transcript as source material.",
                    &author.offered_tools,
                    &[HistoryEvent::User {
                        text: title_context,
                        attachments: vec![],
                    }],
                    &format!("{}:root:title", j.header.id),
                )
                .ok()?;
            author.session_id = j.header.id.clone();
            author.tool_aliases = tool_aliases;
            author.capability_catalog = capability_catalog;
        }
        if model.command_latest() || model.command_text() {
            return None;
        }
        let registered = {
            let mut journal = self.journal.lock().unwrap();
            if !journal.agents.contains_key("auto-title") {
                journal.register(sessions::AgentRecord {
                    agent_id: "auto-title".into(),
                    parent_id: None,
                    agent: "auto-title".into(),
                    model: Some(format!("{}/{}", model.provider_id, model.model_id)),
                    status: "done".into(),
                    created_at: sessions::now(),
                    stable_prompt: String::new(),
                })
            } else {
                Ok(())
            }
        };
        if registered.is_err() {
            return None;
        }
        let control = self.clone();
        let cancel = work.cancel.clone();
        let (start_tx, start_rx) = oneshot::channel();
        work.tasks.push(tokio::spawn(async move {
            // The task is registered before TurnEnd, then released immediately after it.
            // This keeps idle-work inspection and event ordering deterministic.
            if start_rx.await.is_err() { return; }
            if exclusive::check_model(&control.journal.lock().unwrap().settings, &model).is_err() { return; }
            let Ok(_slot) = control.scheduler.short("auto-title", &model, &cancel).await else { return; };
            let proposal = Arc::new(Mutex::new(None));
            let fork = hidden_fork::HiddenFork {
                learned: None,
                model, author,
                tail: injection::notice("Generate a readable title describing this session, at most 60 characters. Call script with code rename_session(title=\"Your title\"). rename_session is a function available only inside this hidden script fork. Only rename_session is callable; every other tool and script function is refused. Do not answer the user's request, use other tools, or include a preamble."),
                copies: 1, max_steps: Some(2),
                functions: vec![hidden_fork::title_function(proposal.clone())],
                agent_id: "auto-title".into(), purpose: "auto_title".into(),
            }
            .learned_from(&control);
            let (usage_tx, mut usage_rx) = mpsc::unbounded_channel();
            let result = {
                let pending = fork.run_for(&usage_tx, &cancel, &hidden_fork::ForkTask::Functions);
                tokio::pin!(pending);
                loop {
                    tokio::select! {
                        result = &mut pending => break result,
                        event = usage_rx.recv() => {
                            if let Some(EngineEvent::Usage { usage }) = event {
                                if control.commit("auto-title", HistoryEvent::Usage { usage: usage.clone() }).is_err() {
                                    cancel.cancel();
                                }
                                control.emit(EngineEvent::Usage { usage });
                            }
                        }
                    }
                }
            };
            drop(usage_tx);
            while let Some(EngineEvent::Usage { usage }) = usage_rx.recv().await {
                let _ = control.commit("auto-title", HistoryEvent::Usage { usage: usage.clone() });
                control.emit(EngineEvent::Usage { usage });
            }
            let outcomes = result.unwrap_or_else(|_| vec![HiddenForkOutcome { accepted_plain_text: false,
                purpose: "auto_title".into(), copy: 0, steps: 0, succeeded: false,
                reason: Some("hidden fork setup failed".into()),
                author_prefix_bytes: 0, author_prefix_sha256: String::new(), cache_hit_observed: false,
            }]);
            if !cancel.is_cancelled() && outcomes.iter().any(|outcome| outcome.succeeded) {
                let title = proposal.lock().unwrap().take();
                if let Some(title) = title { let _ = control.change_title(title, TitleSource::Auto, Some(generation)); }
            }
            for outcome in outcomes {
                let _ = control.commit("auto-title", HistoryEvent::HiddenForkOutcome { outcome: outcome.clone() });
                control.emit(EngineEvent::HiddenForkFinished { outcome });
            }
            let _ = control.agent_status("auto-title", "done");
            control.changed.notify_waiters();
        }));
        Some(start_tx)
    }
    fn emit(&self, mut event: EngineEvent) {
        match &mut event {
            EngineEvent::Error { error } => {
                error.message = self.tool_names("root").rewrite(&error.message)
            }
            EngineEvent::AgentEvent {
                agent_id, event, ..
            } => {
                if let EngineEvent::Error { error } = event.as_mut() {
                    error.message = self.tool_names(agent_id).rewrite(&error.message);
                }
            }
            _ => {}
        }
        let failure = match &event {
            EngineEvent::Error { error } => Some(("root", error)),
            EngineEvent::AgentEvent {
                agent_id, event, ..
            } => match event.as_ref() {
                EngineEvent::Error { error } => Some((agent_id.as_str(), error)),
                _ => None,
            },
            _ => None,
        };
        if let Some((agent, error)) = failure {
            // Persistence failure must not suppress delivery of the original failure.
            let _ = self.commit(
                agent,
                HistoryEvent::TurnError {
                    error: error.clone(),
                },
            );
        }

        if let Some(tx) = &*self.front.lock().unwrap() {
            let _ = tx.send(event.clone());
        }
        self.subscribers
            .lock()
            .unwrap()
            .retain(|tx| tx.send(event.clone()).is_ok());
    }
    fn claimed(&self, error: &EngineError) {
        if error.kind == ErrorKind::ReadOnly && !self.claimed_emitted.swap(true, Ordering::AcqRel) {
            self.emit(EngineEvent::SessionClaimed {
                session_id: self.journal.lock().unwrap().header.id.clone(),
                message: error.message.clone(),
            });
        }
    }
    fn check_owner(&self) -> Result<(), EngineError> {
        let result = self.journal.lock().unwrap().check_owner();
        if let Err(e) = &result {
            self.claimed(e);
        }
        result
    }
    pub(crate) fn heartbeat_epoch(&self) -> u64 {
        self.journal.lock().unwrap().goal_generation()
    }
    pub(crate) fn current_children_cancel(&self) -> ChildEpochHandle {
        ChildEpochHandle(Arc::clone(
            &self
                .children_cancel
                .lock()
                .unwrap_or_else(|e| e.into_inner()),
        ))
    }
    pub(crate) fn cancel_children_epoch(&self) {
        let old = {
            let mut guard = self
                .children_cancel
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            std::mem::replace(&mut *guard, Arc::new(Mutex::new(ChildrenEpoch::new())))
        };
        let mut ep = old.lock().unwrap_or_else(|e| e.into_inner());
        ep.token.cancel();
        for (_, tok) in ep.linked.drain() {
            tok.cancel();
        }
    }
    /// Shared child-admission protocol for every native and external child start
    /// or continuation: captures the current `children_cancel` epoch BEFORE
    /// checking `has_indeterminate_steers()`, ensuring a concurrent indeterminate-
    /// steer cascade either cancels the captured epoch synchronously or is already visible.
    pub(crate) fn admit_child_epoch(
        &self,
        caller_cancel: Option<&CancellationToken>,
    ) -> Result<ChildEpochHandle, EngineError> {
        let epoch = self.current_children_cancel();
        if caller_cancel.is_some_and(CancellationToken::is_cancelled)
            || epoch.is_cancelled()
            || self.has_indeterminate_steers()
        {
            return Err(EngineError::cancelled());
        }
        Ok(epoch)
    }
    pub(crate) fn commit_with_transition_guarded(
        &self,
        agent: &str,
        mut event: HistoryEvent,
        words: Option<String>,
        transition: Option<RootSteerTransition>,
        cancel: Option<&CancellationToken>,
    ) -> Result<EventEnvelope, EngineError> {
        if let HistoryEvent::User { text, .. } = &mut event {
            text.push_str(&self.context_tag(agent, text));
        }
        let result = {
            let mut journal = self.journal.lock().unwrap();
            if cancel.is_some_and(CancellationToken::is_cancelled) {
                return Err(EngineError::cancelled());
            }
            journal.append_with_meta(agent, event, words, transition)
        };
        self.committed(agent, result)
    }
    fn commit(&self, agent: &str, event: HistoryEvent) -> Result<EventEnvelope, EngineError> {
        self.commit_typed(agent, event, None)
    }
    /// Remembers a provider-stated context limit for `model` for this process:
    /// the smallest stated wins, so a stricter limit is never raised again.
    /// `None` (no limit stated) changes nothing.
    fn learn_window(&self, model: &str, limit: Option<u64>) {
        let Some(limit) = limit.filter(|l| *l > 1) else {
            return;
        };
        let mut learned = self.learned_windows.lock().unwrap();
        learned
            .entry(model.to_owned())
            .and_modify(|known| *known = (*known).min(limit))
            .or_insert(limit);
    }
    /// The context limit a provider stated for `model` in a rejection, when
    /// it has.
    pub(crate) fn learned_window(&self, model: &str) -> Option<u64> {
        self.learned_windows.lock().unwrap().get(model).copied()
    }
    /// A provider-stated ceiling for `model` when one has been learned, so a
    /// model built elsewhere (fork, draft) can carry it without reaching
    /// inside the map. The one precedence rule: learned beats configured.
    pub(crate) fn effective_window_for(&self, model: &model::Model) -> Option<u64> {
        model
            .learned_ceiling()
            .or_else(|| self.learned_window(&model.id()))
            .or_else(|| model.context_window())
    }
    /// Commits an event that delivers `words` the user typed.
    fn commit_typed(
        &self,
        agent: &str,
        event: HistoryEvent,
        words: Option<String>,
    ) -> Result<EventEnvelope, EngineError> {
        self.commit_typed_guarded(agent, event, words, None)
    }
    fn commit_typed_guarded(
        &self,
        agent: &str,
        mut event: HistoryEvent,
        words: Option<String>,
        cancel: Option<&CancellationToken>,
    ) -> Result<EventEnvelope, EngineError> {
        if let HistoryEvent::SystemReminder { text } = &mut event {
            // Source-bearing notices stay byte-faithful; rewrite pure harness prose only.
            let source = [
                "Message from ",
                "Answer to question ",
                "Latest unanswered",
                "Model reminder:",
                "Your current contract",
                "Authoritative current criteria:",
            ]
            .iter()
            .any(|prefix| text.starts_with(prefix));
            if !source && !text.contains(['\n', '{', '[']) {
                *text = self.tool_names(agent).rewrite(text);
            }
        }
        if let HistoryEvent::User { text, .. } = &mut event {
            text.push_str(&self.context_tag(agent, text));
        }
        let result = {
            let mut journal = self.journal.lock().unwrap();
            // Mail startup and stop serialize each User append on this lock.
            if cancel.is_some_and(CancellationToken::is_cancelled) {
                return Err(EngineError::cancelled());
            }
            journal.append_typed(agent, event, words)
        };
        let envelope = self.committed(agent, result)?;
        if matches!(envelope.event, HistoryEvent::User { .. }) && envelope.words.is_some() {
            self.queue_skill_selection(
                agent,
                &envelope.id,
                "user",
                envelope.words.as_deref().unwrap(),
                envelope.sequence,
            );
        }
        Ok(envelope)
    }
    /// Commits a queued child heartbeat check-in only if its heartbeat and goal generation
    /// are still valid under the journal lock; returns `Ok(false)` to drop stale mail.
    pub(crate) fn commit_heartbeat_mail_guarded(
        &self,
        agent: &str,
        from: &str,
        text: String,
        hb_id: &str,
        goal_generation: u64,
        cancel: Option<&CancellationToken>,
    ) -> Result<bool, EngineError> {
        let result = {
            let mut journal = self.journal.lock().unwrap();
            if cancel.is_some_and(CancellationToken::is_cancelled) {
                return Err(EngineError::cancelled());
            }
            let owner_terminated = agent != "root"
                && (journal.finalizing.contains(agent)
                    || journal.agents.get(agent).is_none_or(|a| {
                        matches!(a.status.as_str(), "killed" | "stopped" | "roadblocked")
                    }));
            if owner_terminated
                || journal.goal_generation() != goal_generation
                || journal.has_pending_heartbeat_end(hb_id)
                || !journal.heartbeat(hb_id).is_some_and(|h| {
                    !matches!(
                        h.status,
                        HeartbeatStatus::Stopped
                            | HeartbeatStatus::Cancelled
                            | HeartbeatStatus::Ended
                    )
                })
            {
                return Ok(false);
            }
            journal.append_typed(
                agent,
                HistoryEvent::Message {
                    from: from.to_owned(),
                    to: agent.into(),
                    text,
                },
                None,
            )
        };
        self.committed(agent, result)?;
        Ok(true)
    }
    /// What follows an event's append to the journal, with no journal lock held.
    fn committed(
        &self,
        agent: &str,
        result: Result<EventEnvelope, EngineError>,
    ) -> Result<EventEnvelope, EngineError> {
        match result {
            Ok(envelope) => {
                if let HistoryEvent::Usage { usage } = &envelope.event {
                    self.usage.observe(&envelope.ts, usage);
                    if let Some(run) = self.goal_state().filter(|g| g.disposition == "running") {
                        self.save_goal(run)?;
                    }
                }
                self.emit(EngineEvent::Committed {
                    envelope: envelope.clone(),
                });
                if agent == "root"
                    && matches!(envelope.event, HistoryEvent::Goal { .. })
                    && let Some(run) = self.goal_state()
                {
                    self.emit(EngineEvent::GoalUpdate {
                        state: Box::new(run),
                    });
                }

                if let HistoryEvent::DecisionRecorded { record }
                | HistoryEvent::DecisionReviewed { record } = &envelope.event
                {
                    let open_count = self
                        .journal
                        .lock()
                        .unwrap()
                        .decisions
                        .values()
                        .filter(|r| r.is_open())
                        .count();
                    self.emit(EngineEvent::DecisionUpdated {
                        record: Box::new(record.clone()),
                        open_count,
                    });
                }
                if let Some(record) = decisions::automatic(&envelope) {
                    self.record_decision(record)?;
                }
                Ok(envelope)
            }
            Err(e) => {
                self.claimed(&e);
                Err(e)
            }
        }
    }
    fn ask_question(
        &self,
        asker: &str,
        text: String,
        blocking: bool,
    ) -> Result<String, EngineError> {
        let questions = questions::parse(&serde_json::json!({"text":text}))?;
        self.ask_questions(asker, None, questions, blocking)
    }
    fn ask_questions(
        &self,
        asker: &str,
        call_id: Option<String>,
        questions: Vec<QuestionSpec>,
        blocking: bool,
    ) -> Result<String, EngineError> {
        let question = {
            let j = self.journal.lock().unwrap();
            let agent = j
                .agents
                .get(asker)
                .ok_or_else(|| EngineError::bad("asker is not registered"))?;
            QuestionRecord {
                discussing: false,
                call_id,
                text: questions
                    .iter()
                    .map(|q| q.text.as_str())
                    .collect::<Vec<_>>()
                    .join("\n"),
                questions,
                answers: None,
                blocking,
                id: Uuid::new_v4().to_string(),
                asker: asker.into(),
                recipient: if j.settings.subagents == SubagentMode::Flat {
                    None
                } else {
                    agent.parent_id.clone()
                },
                breadcrumb: session_tools::breadcrumb(&j.agents, asker),
                answer: None,
                note: None,
            }
        };
        self.commit(
            asker,
            HistoryEvent::Question {
                question: question.clone(),
            },
        )?;
        if let Some(parent) = &question.recipient {
            self.message(
                asker,
                parent,
                format!(
                    "<question id=\"{}\" from=\"{}\">{}</question>",
                    question.id,
                    asker,
                    serde_json::to_string(&question.questions).unwrap()
                ),
            )?;
        }
        self.changed.notify_waiters();
        self.emit(EngineEvent::Question {
            question: question.clone(),
        });
        Ok(question.id)
    }
    fn setting(&self, key: &str, value: serde_json::Value) -> Result<(), EngineError> {
        self.settings_batch(vec![(key.into(), value)])
    }
    /// Atomically compute and commit a single setting update under the journal lock.
    pub(crate) fn update_setting(
        &self,
        key: &str,
        update: impl FnOnce(&sessions::SessionSettings) -> serde_json::Value,
    ) -> Result<(), EngineError> {
        let before = self.config.lock().unwrap().clone();
        let result = {
            let mut j = self.journal.lock().unwrap();
            let value = update(&j.settings);
            j.change_settings(vec![(key.into(), value)], |settings, k| {
                setting_notices::known(settings, &before, k)
            })
        };
        match result {
            Ok(envelopes) => {
                *self.exclusive_policy.lock().unwrap() =
                    self.journal.lock().unwrap().settings.exclusive.clone();
                for envelope in envelopes {
                    self.emit(EngineEvent::Committed { envelope });
                }
                Ok(())
            }
            Err(e) => {
                self.claimed(&e);
                Err(e)
            }
        }
    }
    fn settings_batch(&self, changes: Vec<(String, serde_json::Value)>) -> Result<(), EngineError> {
        let store = self.config.lock().unwrap().clone();
        self.settings_since(&store, changes)
    }
    /// `before`: the configuration agents know.
    fn settings_since(
        &self,
        before: &ConfigStore,
        changes: Vec<(String, serde_json::Value)>,
    ) -> Result<(), EngineError> {
        let result = self
            .journal
            .lock()
            .unwrap()
            .change_settings(changes, |settings, key| {
                setting_notices::known(settings, before, key)
            });
        match result {
            Ok(envelopes) => {
                *self.exclusive_policy.lock().unwrap() =
                    self.journal.lock().unwrap().settings.exclusive.clone();
                for envelope in envelopes {
                    self.emit(EngineEvent::Committed { envelope });
                }
                Ok(())
            }
            Err(e) => {
                self.claimed(&e);
                Err(e)
            }
        }
    }
}
struct State {
    store: ConfigStore,
    tools: ToolBox,
    gate: Arc<dyn PermissionGate>,
    config: Arc<Mutex<ConfigStore>>,
    control: Arc<Control>,
    cwd: PathBuf,
    anchor: Option<(u64, u64)>,
    agent_id: String,
    remaining_depth: Option<usize>,
    model_override: Option<String>,
    effort_override: Option<String>,
    compact_request: Arc<Mutex<Option<Option<String>>>>,
    job_id: Option<String>,
    script_depth: usize,
    parent_call_id: Option<String>,
    warned_context: bool,
    compacted_estimate: Option<u64>,
    child_profile: Option<model::ChildRequest>,
    continuing: bool,
    guidance_turn: Arc<Mutex<guidance_selector::Turn>>,
    guidance_notices: Arc<Mutex<Vec<String>>>,
    context_state: context::BoundaryState,
    active_model: Option<model::Model>,
    model_cache: ModelCache,
    heartbeat_epoch: u64,
}
struct ActiveTurn {
    idle_compaction: bool,
    compaction: bool,
    id: String,
    cancel: CancellationToken,
    barrier: Arc<CommitBarrier>,
}
#[derive(Default)]
struct Coordinator {
    active: Option<ActiveTurn>,
    closing: bool,
    mail_suspended: bool,
    /// A running goal made way for a compaction; a turn that drives it clears this.
    goal_waits: bool,
}
#[derive(Clone)]
pub struct Session {
    directories: code_config::Directories,
    state: Arc<AsyncMutex<State>>,
    control: Arc<Control>,
    coordinator: Arc<Mutex<Coordinator>>,
    config: Arc<Mutex<ConfigStore>>,
    /// The session policy (shared grants), for work outside the root state lock (fork chats).
    gate: Arc<dyn PermissionGate>,
    _lifetime: Arc<SessionLifetime>,
}
struct SessionLifetime {
    control: Arc<Control>,
    coordinator: Arc<Mutex<Coordinator>>,
}
impl Drop for SessionLifetime {
    fn drop(&mut self) {
        if self.control.journal.lock().unwrap().is_closed() {
            return;
        }
        {
            let mut work = self.control.lsp_work.lock().unwrap();
            work.closing = true;
            work.cancel.cancel();
        }
        let idle = self.coordinator.lock().unwrap().active.is_none()
            && self.control.terminals.user.lock().unwrap().is_empty()
            && !self.control.runtime.has_unfinished()
            && !self.control.external_harnesses.has_any()
            && !self.control.external_harnesses.is_relay_used()
            && !self.control.mcp.has_connections()
            && !self.control.lsp.has_connections()
            && !self
                .control
                .title_work
                .lock()
                .unwrap()
                .tasks
                .iter()
                .any(|task| !task.is_finished());
        if idle {
            if let Some(task) = self.control.lsp_work.lock().unwrap().task.take() {
                task.abort();
            }
            self.control.health_cancel.cancel();
            self.control.end_all_heartbeats("session ended");
            self.control.script_values.lock().unwrap().clear();
            self.control.spaces.close();
            let _ = self.control.journal.lock().unwrap().close();
            return;
        }
        self.coordinator.lock().unwrap().closing = true;
        // A dropped future must never release the lock before its workers stop.
        self.control.journal.lock().unwrap().release_on_drop = false;
        self.control.cancel_tree(&self.coordinator);
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            let control = self.control.clone();
            let coordinator = self.coordinator.clone();
            runtime.spawn(async move {
                let _ = shutdown_tree(control, coordinator).await;
            });
        }
        // Outside a runtime cancellation is best effort; leave a crash-style stale lock.
    }
}
impl Session {
    pub fn create(
        store: ConfigStore,
        cwd: PathBuf,
        options: SessionOptions,
    ) -> Result<Self, EngineError> {
        let cwd = canonical_cwd(cwd)?;
        let harness_host = options.harness_host;
        let settings = SessionSettings {
            model: options.model,
            effort: options.effort,
            safety_model: store.config().permissions.auto_model.clone(),
            subagents: store.config().subagents.mode,
            system_prompt: options.system_prompt,
            ..Default::default()
        };
        let journal = Journal::create(&store, cwd, settings)?;
        let session = Self::from_journal(store, journal, None)?;
        if let Some(host) = harness_host {
            session.set_harness_host(host);
        }
        Ok(session)
    }
    pub fn resume(
        store: ConfigStore,
        id: &str,
        options: SessionOptions,
    ) -> Result<Self, EngineError> {
        let journal = Journal::load(&store, id, false)?;
        let session = Self::from_journal(store, journal, None)?;
        session.apply_options(options)?;
        Ok(session)
    }
    pub fn claim(
        store: ConfigStore,
        id: &str,
        options: SessionOptions,
    ) -> Result<Self, EngineError> {
        let journal = Journal::load(&store, id, true)?;
        let session = Self::from_journal(store, journal, None)?;
        session.apply_options(options)?;
        Ok(session)
    }
    pub fn fork(
        store: ConfigStore,
        id: &str,
        point: Option<sessions::ForkPoint>,
        options: SessionOptions,
    ) -> Result<Self, EngineError> {
        let journal = Journal::fork(&store, id, point)?;
        let session = Self::from_journal(store, journal, None)?;
        session.apply_options(options)?;
        Ok(session)
    }
    fn from_journal(
        store: ConfigStore,
        mut journal: Journal,
        custom_gate: Option<Arc<dyn PermissionGate>>,
    ) -> Result<Self, EngineError> {
        let saved = journal.header.cwd.clone();
        let cwd = canonical_cwd(saved.clone())?;
        // Saved as resolved when the session was made: resolving it again
        // anywhere else means the name now leads elsewhere, or is gone.
        let moved = (saved != cwd).then(|| (saved, cwd.clone()));
        freeze_strict_tools(&mut journal, &store)?;
        // Cheap defaults so a session is usable before detection completes:
        // keep `journal.settings.lsp_servers` as `None` while the walk is
        // pending so an early `ensure_persisted()` never freezes an empty map.
        let mut lsp_detection_pending: Option<lsp_defaults::Partial> = None;
        if journal.settings.lsp_servers.is_none() {
            if let Some(partial) = lsp_defaults::stage_one(&store.config().lsp) {
                lsp_detection_pending = Some(partial);
            } else {
                let empty = std::collections::BTreeMap::new();
                if journal.is_persisted() && !journal.read_only {
                    journal.change_settings(
                        vec![("lspServers".into(), serde_json::json!(empty))],
                        |_, _| None,
                    )?;
                } else {
                    journal.settings.lsp_servers = Some(empty);
                }
            }
        }
        if journal.settings.shells.is_none() {
            let resolved = tools::Shells::resolve();
            if journal.is_persisted() && !journal.read_only {
                journal.change_settings(
                    vec![("shells".into(), serde_json::json!(resolved))],
                    |_, _| None,
                )?;
            } else {
                journal.settings.shells = Some(resolved);
            }
        }
        let lsp_servers = journal.settings.lsp_servers.clone().unwrap_or_default();
        let safety = exclusive::safety(&journal.settings);
        if let Some(id) = safety.as_ref()
            // A review waits for a model that is still to be discovered.
            && !discovery::pending_model(&store, id)
        {
            permissions::validate_model(&store, id)?;
        }
        let config = Arc::new(Mutex::new(store.clone()));
        let enabled = journal.settings.mcps.clone().unwrap_or_else(|| {
            store
                .mcps()
                .filter(|(_, m)| m.enabled_by_default)
                .map(|(n, _)| n.clone())
                .collect()
        });
        journal.settings.mcps = Some(enabled.clone());
        let effective_enabled = exclusive::enabled_mcps(&journal.settings, &store);
        let mcp = Arc::new(mcp::Manager::new(&store, &effective_enabled, cwd.clone()));
        let exclusive_policy = Arc::new(Mutex::new(journal.settings.exclusive.clone()));
        exclusive::register_policy(journal.header.id.clone(), &exclusive_policy);
        let usage = usage::Cache::start(&store);
        let spaces = spaces::Spaces::new(&store.directories(), &journal.header.id, &cwd);
        let control = Arc::new_cyclic(|weak: &std::sync::Weak<Control>| Control {
            moved,
            spaces: Arc::new(spaces),
            data_dir: store.directories().data,
            directories: store.directories(),
            skill_pending: Mutex::default(),
            skill_results: Mutex::default(),
            skill_runs: Mutex::default(),
            #[cfg(test)]
            skill_compaction_tail_start: Mutex::new(None),
            #[cfg(test)]
            skill_index_delay_ms: Default::default(),
            #[cfg(test)]
            skill_selection_panic: Default::default(),
            #[cfg(test)]
            skill_index_panic: Default::default(),
            #[cfg(test)]
            skill_validation_panic: Default::default(),
            skill_indexes: Mutex::default(),
            guidance_turns: Mutex::default(),
            guidance_selection_locks: Mutex::default(),
            guidance: Mutex::default(),
            subscription_watch: Arc::default(),
            writes: Arc::default(),
            scope_serviced: Mutex::default(),
            scope_applies: Mutex::default(),
            idle: Mutex::default(),
            compact_suggestion: Mutex::default(),
            described: Mutex::default(),
            releasing: Mutex::default(),
            helper_reports: Mutex::default(),
            request_limits: request_limits::RequestLimits::new(&store.directories()),
            learned_windows: Mutex::default(),
            config: config.clone(),
            usage,
            exclusive_policy,
            journal: Mutex::new(journal),
            approvals: Mutex::default(),
            claimed_emitted: AtomicBool::new(false),
            front: Mutex::new(None),
            subscribers: Mutex::default(),
            meter: Mutex::default(),
            runtime: tree::Runtime::default(),
            terminals: terminals::Hub::default(),
            script_values: Mutex::default(),
            changed: tokio::sync::Notify::new(),
            mcp,
            lsp: Arc::new(tools::lsp::Manager::new(config.clone(), lsp_servers)),
            last_root_request: Mutex::default(),
            title_work: Mutex::default(),
            lsp_work: Mutex::default(),
            reading_words: Mutex::default(),
            session_gate: Default::default(),
            ledger_store: approval_ledger::Store::new(&store.directories().data, &cwd),
            scheduler: Arc::new(scheduler::Scheduler::reporting(agent_status(weak.clone()))),
            health_cancel: CancellationToken::new(),
            children_cancel: Mutex::new(Arc::new(Mutex::new(ChildrenEpoch::new()))),
            heartbeat_notify: Arc::new(tokio::sync::Notify::new()),
            heartbeat_backoff: Mutex::default(),
            fork_busy: Mutex::default(),
            chat_io: Mutex::default(),
            queue: Mutex::default(),
            root_mail_taken: AtomicBool::new(false),
            root_heartbeat_mail_taken: Mutex::default(),
            mail_since: Mutex::default(),
            job_waits: Mutex::default(),
            foreground: Mutex::default(),
            goal_clock: Mutex::default(),
            goal_progress: AtomicU64::new(0),
            discovery_pending: Mutex::default(),
            login_pending: Mutex::default(),
            safety_discovered: Mutex::default(),
            harness_host: Mutex::default(),
            harness_instance_id: Uuid::new_v4().to_string(),
            external_harnesses: harness_api::ExternalHarnessRegistry::default(),
            harness_turn_barriers: tree::TurnBarrierRegistry::default(),
            harness_probes: Mutex::default(),
        });
        control.watch_reviewer_guidance(&cwd)?;
        control.restore_guidance_requests()?;
        control.refresh_ledger_levels();
        let gate = permissions::session_gate(control.clone(), config.clone(), custom_gate);
        let _ = control.session_gate.set(Arc::downgrade(&gate));
        control.restore_interrupted()?;
        control.restore_pending_root_steers();
        control.restore_scopes()?;
        // Requests left open by an attended run: nobody can answer them now.
        control.answer_for_person();
        control.start_subscription_watch()?;
        let tools = ToolBox::for_session(cwd.clone(), gate.clone(), &control, control.lsp.clone());
        let anchor = {
            let j = control.journal.lock().unwrap();
            j.histories
                .get("root")
                .filter(|_| j.checkpoint("root").is_some() && !j.shed_since_request("root"))
                .and_then(|h| {
                    h.iter().rev().find_map(|e| {
                        if let HistoryEvent::Usage { usage } = e {
                            if usage.kind == "agent" && !usage.partial {
                                usage.tokens.input_tokens.zip(usage.input_estimate)
                            } else {
                                None
                            }
                        } else {
                            None
                        }
                    })
                })
        };
        let state = State {
            store,
            tools,
            gate: gate.clone(),
            config: config.clone(),
            control: control.clone(),
            cwd,
            anchor,
            agent_id: "root".into(),
            remaining_depth: config.lock().unwrap().config().subagents.max_depth,
            model_override: None,
            effort_override: None,
            compact_request: Arc::new(Mutex::new(None)),
            job_id: None,
            script_depth: 0,
            parent_call_id: None,
            warned_context: false,
            compacted_estimate: None,
            child_profile: None,
            continuing: false,
            guidance_turn: control.guidance_turn("root"),
            guidance_notices: Arc::default(),
            context_state: context::BoundaryState::default(),
            active_model: None,
            model_cache: Arc::default(),
            heartbeat_epoch: control.heartbeat_epoch(),
        };
        let coordinator = Arc::new(Mutex::new(Coordinator {
            mail_suspended: control.journal.lock().unwrap().root_mail_suspended,
            ..Coordinator::default()
        }));
        let lifetime = Arc::new(SessionLifetime {
            control: control.clone(),
            coordinator: Arc::clone(&coordinator),
        });
        let session = Self {
            directories: state.store.directories(),
            _lifetime: lifetime,
            state: Arc::new(AsyncMutex::new(state)),
            control,
            coordinator,
            config,
            gate,
        };
        session.configure_mail();
        session.control.end_stale_heartbeats_on_resume();
        session.watch_mail_turns();
        session.watch_heartbeats();
        session.refresh_discovery();
        if let Some(partial) = lsp_detection_pending {
            session.detect_lsp_servers(partial);
        }
        if let Some(id) = &safety {
            session.control.discover_safety(id);
        }
        Ok(session)
    }

    /// Finish LSP detection off the startup path when running inside Tokio, or
    /// synchronously when opened outside a Tokio runtime. Persists the resolved
    /// map only after successful completion while the journal remains open and owned.
    fn detect_lsp_servers(&self, partial: lsp_defaults::Partial) {
        let cwd = self.control.journal.lock().unwrap().header.cwd.clone();
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            let cancel = CancellationToken::new();
            let detection = lsp_defaults::finish(partial, &cwd, &cancel);
            self.control.apply_lsp_detection(detection, &cancel);
            return;
        };
        let mut work = self.control.lsp_work.lock().unwrap();
        if work.closing {
            return;
        }
        let cancel = work.cancel.clone();
        let control = Arc::downgrade(&self.control);
        let task_cancel = cancel.clone();
        let handle = runtime.spawn(async move {
            if task_cancel.is_cancelled() {
                return;
            }
            let walk_cancel = task_cancel.clone();
            let Ok(detection) = tokio::task::spawn_blocking(move || {
                lsp_defaults::finish(partial, &cwd, &walk_cancel)
            })
            .await
            else {
                return;
            };
            if task_cancel.is_cancelled() {
                return;
            }
            let Some(control) = control.upgrade() else {
                return;
            };
            control.apply_lsp_detection(detection, &task_cancel);
        });
        work.task = Some(handle);
    }
    fn apply_options(&self, options: SessionOptions) -> Result<(), EngineError> {
        if let Some(host) = options.harness_host {
            self.set_harness_host(host);
        }
        if let Some(model) = options.model {
            self.set_model(model)?;
        }
        if let Some(effort) = options.effort {
            self.set_effort(Some(effort))?;
        }
        Ok(())
    }
    /// Attach an external harness runtime (`code-harness`) to this session.
    pub fn set_harness_host(&self, host: Arc<dyn harness_api::ExternalHarnessHost>) {
        *self.control.harness_host.lock().unwrap() = Some(host);
        self.control.ensure_harness_cache_loaded();
        self.control.start_harness_probe(false);
    }
    pub fn id(&self) -> String {
        self.control.journal.lock().unwrap().header.id.clone()
    }
    /// The client instructions stored with this session.
    pub fn system_prompt(&self) -> Option<context::ClientPrompt> {
        self.control
            .journal
            .lock()
            .unwrap()
            .settings
            .system_prompt
            .clone()
    }
    /// Set a user-owned title. Pending automatic passes can no longer replace it.
    pub fn rename(&self, title: impl Into<String>) -> Result<(), EngineError> {
        self.control
            .change_title(title.into().trim().into(), TitleSource::User, None)?;
        Ok(())
    }
    pub fn title(&self) -> String {
        self.control.journal.lock().unwrap().header.title.clone()
    }
    pub fn title_generation_running(&self) -> bool {
        self.control
            .title_work
            .lock()
            .unwrap()
            .tasks
            .iter()
            .any(|task| !task.is_finished())
    }
    pub fn cwd(&self) -> PathBuf {
        self.control.journal.lock().unwrap().header.cwd.clone()
    }
    pub fn totals(&self) -> SessionTotals {
        self.control.journal.lock().unwrap().totals.clone()
    }
    pub fn settings(&self) -> SessionSettings {
        self.control.journal.lock().unwrap().settings.clone()
    }
    pub fn agents(&self) -> Vec<sessions::AgentRecord> {
        self.control
            .journal
            .lock()
            .unwrap()
            .agents
            .values()
            .filter(|a| !a.hidden())
            .cloned()
            .collect()
    }
    pub fn jobs(&self) -> Vec<JobRecord> {
        let ids = self
            .control
            .journal
            .lock()
            .unwrap()
            .jobs
            .keys()
            .cloned()
            .collect::<Vec<_>>();
        ids.iter()
            .filter_map(|id| self.control.job_record(id).ok())
            .collect()
    }
    pub fn agent_executions(&self) -> Vec<AgentExecution> {
        self.control
            .journal
            .lock()
            .unwrap()
            .executions
            .values()
            .cloned()
            .collect()
    }
    pub fn agent_totals(&self, id: &str) -> SessionTotals {
        let id = self.resolve_agent_id(id).unwrap_or_else(|_| id.into());
        self.control
            .journal
            .lock()
            .unwrap()
            .agent_totals
            .get(&id)
            .cloned()
            .unwrap_or_default()
    }
    pub fn pending_questions(&self) -> Vec<QuestionRecord> {
        self.control
            .journal
            .lock()
            .unwrap()
            .questions
            .values()
            .filter(|q| q.answer.is_none())
            .cloned()
            .collect()
    }
    pub fn context_meter(&self) -> ContextMeter {
        self.control.meter.lock().unwrap().clone()
    }
    /// The context limit a provider stated for a model in a rejection, when
    /// it has. It is the observed effective maximum, so the session's window
    /// is this first and the configured window only when none was learned.
    pub fn learned_window(&self, model: &str) -> Option<u64> {
        self.control.learned_window(model)
    }
    pub fn context_window(&self) -> Option<u64> {
        let settings = self.settings();
        let snapshot = self.config.lock().unwrap();
        let id = settings
            .model
            .as_deref()
            .or(snapshot.config().default_model.as_deref())?;
        // A provider-stated ceiling is the observed effective maximum, so it
        // beats the configured window, never the other way round.
        self.learned_window(id)
            .or_else(|| snapshot.model(id).and_then(|(_, m)| m.context_window))
    }
    pub fn lock_status(&self) -> Result<sessions::LockStatus, EngineError> {
        self.control.journal.lock().unwrap().lock_status()
    }
    pub fn snapshot(&self) -> Result<sessions::SessionSnapshot, EngineError> {
        self.control.journal.lock().unwrap().snapshot()
    }
    pub fn subscribe(&self) -> mpsc::UnboundedReceiver<EngineEvent> {
        let (tx, rx) = mpsc::unbounded_channel();
        self.control.subscribers.lock().unwrap().push(tx);
        rx
    }
    pub fn set_model(&self, id: impl Into<String>) -> Result<(), EngineError> {
        self.select_model(id.into(), false)
    }
    /// `switch`: the switch that came with a compaction.
    pub(crate) fn select_model(&self, id: String, switch: bool) -> Result<(), EngineError> {
        if self.exclusive().is_some() {
            return Err(EngineError::bad(
                "model is locked by exclusive mode; turn exclusive off first",
            ));
        }
        let snapshot = self.config.lock().unwrap().clone();
        let settings = self.settings();
        let id = if code_config::parse_harness_model_id(&id).is_some() {
            let (harness, model) = self.control.validate_harness_model_selection(&id)?;
            code_config::harness_model_id(&harness, &model)
        } else {
            if !discovery::pending_model(&snapshot, &id) {
                // Synchronous constructors/settings may select a model while its
                // provider is loading. Every inference boundary awaits readiness.
                build_model_with(
                    &snapshot,
                    &SessionSettings {
                        model: Some(id.clone()),
                        effort: None,
                        ..settings
                    },
                    &self.control,
                )?;
            }
            id
        };
        let mut switched = false;
        self.control.choose_model(switch, || {
            self.control.settings_batch(vec![
                ("model".into(), serde_json::json!(id)),
                ("effort".into(), serde_json::Value::Null),
            ])?;
            switched = true;
            Ok(())
        })?;
        if switched {
            let active = self.settings();
            if let Some(active_model) = active
                .model
                .as_deref()
                .or(snapshot.config().default_model.as_deref())
            {
                self.control
                    .shutdown_root_harness_if_mismatch(active_model, active.effort.as_deref());
            }
        }
        Ok(())
    }
    pub fn set_effort(&self, effort: Option<String>) -> Result<(), EngineError> {
        let snapshot = self.config.lock().unwrap().clone();
        let mut settings = self.settings();
        let id = settings
            .model
            .as_ref()
            .or(snapshot.config().default_model.as_ref())
            .cloned();
        let (harness_id, normalized_effort) = if let Some(ref id) = id
            && code_config::parse_harness_model_id(id).is_some()
        {
            self.control
                .validate_harness_effort(id, effort.as_deref())?;
            let trimmed = effort.map(|e| e.trim().to_owned());
            (Some(id.clone()), trimmed)
        } else {
            settings.effort = effort.clone();
            if !id
                .as_deref()
                .is_some_and(|id| discovery::pending_model(&snapshot, id))
            {
                build_model_with(&snapshot, &settings, &self.control)?;
            }
            (None, effort)
        };
        self.control
            .setting("effort", serde_json::json!(normalized_effort))?;
        if let Some(hid) = harness_id {
            self.control
                .shutdown_root_harness_if_mismatch(&hid, normalized_effort.as_deref());
        }
        Ok(())
    }
    /// Select the safety reviewer for every agent and script in this session.
    /// This host API is intentionally absent from model-facing tools.
    pub fn set_safety_model(&self, id: impl Into<String>) -> Result<(), EngineError> {
        if self.exclusive().is_some() {
            return Err(EngineError::bad(
                "safety model is controlled by exclusive mode",
            ));
        }
        let id = id.into();
        permissions::validate_model(&self.config.lock().unwrap(), &id)?;
        self.control.setting("safetyModel", serde_json::json!(id))?;
        self.control.retry_reviews();
        Ok(())
    }
    pub fn safety_model(&self) -> Option<String> {
        exclusive::safety(&self.settings())
    }
    /// Whether the session may wait for a person to answer in its current mode:
    /// not in yolo and unattended.
    pub fn may_wait_for_person(&self) -> bool {
        self.control.may_wait_for_person()
    }
    pub fn set_mode(&self, mode: PermissionMode) -> Result<(), EngineError> {
        self.control.change_mode(|| {
            exclusive::check_mode(&self.settings(), mode)?;
            self.control.setting("mode", serde_json::json!(mode))
        })
    }
    pub fn set_mcps(&self, mcps: std::collections::BTreeSet<String>) -> Result<(), EngineError> {
        if self.coordinator.lock().unwrap().closing {
            return Err(EngineError::bad("session is shutting down"));
        }
        let snapshot = self.config.lock().unwrap();
        if mcps.iter().any(|id| !snapshot.mcp(id).is_some()) {
            return Err(EngineError::bad("MCP is not configured"));
        }
        drop(snapshot);
        self.control.setting("mcps", serde_json::json!(mcps))?;
        self.control.mcp.set_enabled(&exclusive::enabled_mcps(
            &self.settings(),
            &self.config.lock().unwrap(),
        ));
        self.control.changed.notify_waiters();
        Ok(())
    }
    pub fn mcp_status(&self) -> Vec<mcp::McpStatus> {
        self.control.mcp.statuses()
    }
    pub fn set_mcp_enabled(&self, name: &str, enabled: bool) -> Result<(), EngineError> {
        let mut names = self.settings().mcps.unwrap_or_default();
        if !self.config.lock().unwrap().mcp(name).is_some() {
            return Err(EngineError::bad("MCP is not configured"));
        }
        if enabled {
            names.insert(name.into());
        } else {
            names.remove(name);
        }
        self.set_mcps(names)
    }
    pub fn set_subagent_toggles(
        &self,
        models: std::collections::BTreeSet<String>,
        providers: std::collections::BTreeSet<String>,
    ) -> Result<(), EngineError> {
        self.control.settings_batch(vec![
            ("disabledModels".into(), serde_json::json!(models)),
            ("disabledProviders".into(), serde_json::json!(providers)),
        ])?;
        self.control.drain_root_harness_if_disallowed();
        Ok(())
    }
    pub fn update_agent(&self, mut agent: sessions::AgentRecord) -> Result<(), EngineError> {
        agent.agent_id = self.resolve_agent_id(&agent.agent_id)?;
        agent.parent_id = agent
            .parent_id
            .as_deref()
            .map(|id| self.resolve_agent_id(id))
            .transpose()?;
        self.control
            .journal
            .lock()
            .unwrap()
            .update_agent(agent.clone())?;
        self.control
            .commit(&agent.agent_id.clone(), HistoryEvent::AgentState { agent })?;
        Ok(())
    }
    pub fn respond_approval(
        &self,
        id: &str,
        decision: ApprovalDecision,
    ) -> Result<(), EngineError> {
        let agent = self
            .control
            .approvals
            .lock()
            .unwrap()
            .get(id)
            .map(|p| p.agent.clone());
        let agent = agent.ok_or_else(|| EngineError::bad("approval is not pending"))?;
        // The user answered: what they allowed the agent for one time ends first.
        self.control.user_prompted(&agent, "")?;
        let pending = self
            .control
            .approvals
            .lock()
            .unwrap()
            .remove(id)
            .ok_or_else(|| EngineError::bad("approval is not pending"))?;
        pending
            .decision
            .send(decision)
            .map_err(|_| EngineError::bad("approval caller ended"))
    }
    pub fn ask_question(
        &self,
        asker: &str,
        text: impl Into<String>,
    ) -> Result<String, EngineError> {
        self.control
            .ask_question(&self.resolve_agent_id(asker)?, text.into(), false)
    }
    pub fn answer(&self, id: &str, text: impl Into<String>) -> Result<(), EngineError> {
        let text = text.into();
        let q = self
            .control
            .journal
            .lock()
            .unwrap()
            .questions
            .get(id)
            .cloned()
            .ok_or_else(|| EngineError::bad("question not found"))?;
        self.answer_questions(id, questions::text_answers(&q, &text))
    }
    /// Submit an entire question set by tool call ID or question ID.
    pub fn answer_questions(
        &self,
        call_id: &str,
        answers: Vec<QuestionAnswer>,
    ) -> Result<(), EngineError> {
        let asker = {
            let j = self.control.journal.lock().unwrap();
            let mut questions = j.questions.values();
            let q = questions.find(|q| q.id == call_id || q.call_id.as_deref() == Some(call_id));
            q.map(|q| q.asker.clone())
        };
        // The user answers the agent: what they allowed it for one time ends first.
        if let Some(asker) = asker {
            self.control.user_prompted(&asker, "")?;
        }
        self.control.answer_set(call_id, answers)?;
        Ok(())
    }
    fn wake_answer_turn(&self) {
        // The mailbox watcher coalesces answers with other child mail and
        // respects user cancellation and dialogs, including fork discussions.
        self.control.changed.notify_waiters();
    }
    pub fn escalate(&self, id: &str, note: Option<String>) -> Result<(), EngineError> {
        // The user acted on the asker's question: what they allowed it for one time
        // ends first, and so does what they allowed the agent the note goes to.
        let agents = {
            let j = self.control.journal.lock().unwrap();
            let q = j.questions.get(id);
            let recipient = q.and_then(|q| q.recipient.as_ref());
            let parent = recipient
                .and_then(|r| j.agents.get(r))
                .and_then(|a| a.parent_id.clone());
            q.map(|q| q.asker.clone())
                .into_iter()
                .chain(parent)
                .collect::<Vec<_>>()
        };
        for agent in agents {
            self.control.user_prompted(&agent, "")?;
        }
        self.control.escalate_question(id, note)
    }
    pub fn question_answer(&self, id: &str) -> Option<String> {
        self.control
            .journal
            .lock()
            .unwrap()
            .questions
            .get(id)
            .and_then(|q| q.answer.clone())
    }
    pub fn cancel(&self) {
        let _ = self.control.pause_goal("user");
        let mut coordinator = self.coordinator.lock().unwrap();
        coordinator.mail_suspended = true;
        let _ = self.control.commit("root", HistoryEvent::RootMailSuspended);
        if let Some(turn) = &coordinator.active {
            turn.cancel.cancel();
            turn.barrier.revoke();
        }
        drop(coordinator);
        self.control.changed.notify_waiters();
    }
    pub fn is_active(&self) -> bool {
        self.coordinator.lock().unwrap().active.is_some()
    }
    pub fn running_work(&self) -> RunningWork {
        let j = self.control.journal.lock().unwrap();
        RunningWork {
            jobs: j.jobs.values().filter(|j| j.running()).cloned().collect(),
            children: j
                .agents
                .values()
                .filter(|a| {
                    a.agent_id != "root"
                        && !a.hidden()
                        && (matches!(a.status.as_str(), "running" | "waiting" | "compacting")
                            || a.status.starts_with("queued"))
                })
                .cloned()
                .collect(),
        }
    }
    /// Cancel and join the whole tree, persist final states, then release the lock.
    /// All Session clones become closed. This remains safe if its caller is cancelled.
    pub async fn shutdown(&self) -> Result<(), EngineError> {
        {
            let mut coordinator = self.coordinator.lock().unwrap();
            coordinator.closing = true;
            self.control.drop_compaction();
        }
        let control = self.control.clone();
        let coordinator = self.coordinator.clone();
        tokio::spawn(shutdown_tree(control, coordinator))
            .await
            .map_err(|e| EngineError::bad(e.to_string()))?
    }
    pub fn close(&self) -> Result<(), EngineError> {
        let coordinator = self.coordinator.lock().unwrap();
        if coordinator.active.is_some() {
            return Err(EngineError::bad("cancel and await TurnEnd before closing"));
        }
        let work = self.running_work();
        if !self.control.terminals.user.lock().unwrap().is_empty()
            || !work.jobs.is_empty()
            || !work.children.is_empty()
            || self.control.mail_pending()
            || self.control.runtime.has_unfinished()
            || self.control.external_harnesses.has_any()
            || self.control.external_harnesses.is_relay_used()
            || self.control.mcp.has_connections()
            || self.control.lsp.has_connections()
            || self.title_generation_running()
        {
            return Err(EngineError::bad(
                "running work requires Session::shutdown().await",
            ));
        }
        {
            let mut work = self.control.lsp_work.lock().unwrap();
            work.closing = true;
            work.cancel.cancel();
            if let Some(task) = work.task.take() {
                task.abort();
            }
        }
        self.control.health_cancel.cancel();
        self.control.end_all_heartbeats("session ended");
        self.control.spaces.close();
        self.control.journal.lock().unwrap().close()?;
        self.control.script_values.lock().unwrap().clear();
        Ok(())
    }
    pub fn send(&self, prompt: impl Into<String>) -> mpsc::UnboundedReceiver<EngineEvent> {
        self.send_with_attachments(prompt, vec![])
    }
    pub fn send_with_attachments(
        &self,
        prompt: impl Into<String>,
        attachments: Vec<Attachment>,
    ) -> mpsc::UnboundedReceiver<EngineEvent> {
        let prompt = prompt.into();
        if (self.control.discussing("root") && self.is_active())
            || self
                .coordinator
                .lock()
                .unwrap()
                .active
                .as_ref()
                .is_some_and(|t| t.idle_compaction)
        {
            // Held until root is idle: what the user allowed root for one time ends now.
            if let Err(error) = self.control.user_prompted("root", "") {
                return refused(error);
            }
            let (tx, rx) = mpsc::unbounded_channel();
            let session = self.clone();
            tokio::spawn(async move {
                loop {
                    let changed = session.control.changed.notified();
                    tokio::pin!(changed);
                    changed.as_mut().enable();
                    if !session.is_active() {
                        break;
                    }
                    changed.await;
                }
                session.resume_discussion("root");
                let mut events = session.launch(Action::Send(prompt, attachments));
                while let Some(event) = events.recv().await {
                    if tx.send(event).is_err() {
                        session.cancel();
                        break;
                    }
                }
            });
            return rx;
        }
        self.resume_discussion("root");
        self.launch(Action::Send(prompt, attachments))
    }
    pub fn compact(&self, focus: Option<String>) -> mpsc::UnboundedReceiver<EngineEvent> {
        // A focus is the user's word on root's work: what they allowed it for one time ends.
        if focus.is_some()
            && let Err(error) = self.control.user_prompted("root", "")
        {
            return refused(error);
        }
        self.launch(Action::Compact(focus))
    }
    fn launch(&self, action: Action) -> mpsc::UnboundedReceiver<EngineEvent> {
        let (front_tx, front_rx) = mpsc::unbounded_channel();
        let mut coordinator = self.coordinator.lock().unwrap();
        if matches!(&action, Action::Mail)
            && (coordinator.closing
                || coordinator.active.is_some()
                || self.control.compaction_queued()
                || self.control.has_indeterminate_steers()
                || coordinator.mail_suspended
                || self.control.journal.lock().unwrap().root_mail_suspended
                || self.mail_dialog_open()
                || !self.control.root_mail_pending())
        {
            return front_rx;
        }
        if matches!(&action, Action::IdleCompact)
            && (coordinator.closing
                || coordinator.active.is_some()
                || self.control.has_indeterminate_steers())
        {
            return front_rx;
        }
        let busy = coordinator.closing || coordinator.active.is_some();
        let action = match action {
            // A turn that runs comes first; what waits is taken up when it ends.
            Action::Wake if busy => return front_rx,
            Action::Wake => match self.control.take_waiting(coordinator.goal_waits) {
                Some(action) => action,
                None => return front_rx,
            },
            action => action,
        };
        if busy {
            let error = EngineError::bad("session is closing or a turn is already active");
            let _ = self.control.commit(
                "root",
                HistoryEvent::TurnError {
                    error: error.clone(),
                },
            );
            let _ = front_tx.send(EngineEvent::Error { error });
            let _ = front_tx.send(EngineEvent::TurnEnd {
                stop_reason: "error".into(),
            });
            return front_rx;
        }
        if matches!(
            &action,
            Action::Send(..) | Action::Queued | Action::GoalDraft(..)
        ) {
            coordinator.mail_suspended = false;
        }
        let cancel = CancellationToken::new();
        let barrier = Arc::new(CommitBarrier::default());
        let turn_id = Uuid::new_v4().to_string();
        let idle_compaction = matches!(&action, Action::IdleCompact);
        let compaction = matches!(&action, Action::Compact(_) | Action::IdleCompact);
        if matches!(
            &action,
            Action::Send(..)
                | Action::Queued
                | Action::Mail
                | Action::GoalDraft(..)
                | Action::GoalContinue
        ) {
            *self.control.idle.lock().unwrap() = idle::IdleState::default();
            coordinator.goal_waits = false;
            self.control.set_mail_taken(false);
        }
        coordinator.active = Some(ActiveTurn {
            idle_compaction,
            compaction,
            id: turn_id.clone(),
            cancel: cancel.clone(),
            barrier: barrier.clone(),
        });
        *self.control.front.lock().unwrap() = Some(front_tx);
        self.control.journal.lock().unwrap().turn_id = Some(turn_id.clone());
        self.control.journal.lock().unwrap().attempt_id = None;
        self.control
            .journal
            .lock()
            .unwrap()
            .activities
            .insert("root".into(), (turn_id.clone(), None));
        drop(coordinator);
        let (tx, mut rx) = mpsc::unbounded_channel();
        let control = self.control.clone();
        let relay_cancel = cancel.clone();
        let relay = tokio::spawn(async move {
            while let Some(event) = rx.recv().await {
                if control
                    .front
                    .lock()
                    .unwrap()
                    .as_ref()
                    .is_some_and(|tx| tx.is_closed())
                {
                    relay_cancel.cancel();
                }
                control.emit(event);
            }
        });
        let state = self.state.clone();
        let answer_waker = self.clone();
        let control = self.control.clone();
        let coordinator = self.coordinator.clone();
        let is_send = matches!(&action, Action::Send(prompt, attachments) if !prompt.trim().is_empty() || !attachments.is_empty())
            || matches!(&action, Action::Queued);
        tokio::spawn(async move {
            if is_send {
                answer_waker
                    .control
                    .await_initial_harness_probe_if_needed(&cancel)
                    .await;
            }
            let result = {
                let mut state = state.lock().await;
                state.active_model = None;
                match action {
                    Action::Send(prompt, attachments) => {
                        match answer_waker.import_attachment_tags(prompt, attachments) {
                            Ok((prompt, attachments)) => {
                                let action = Action::Send(prompt, attachments);
                                goal_controller::drive(&mut state, action, &tx, &cancel, barrier)
                                    .await
                            }
                            Err(error) => Err(error),
                        }
                    }
                    action => {
                        goal_controller::drive(&mut state, action, &tx, &cancel, barrier).await
                    }
                }
            };
            drop(tx);
            let _ = relay.await;
            if compaction {
                answer_waker
                    .finish_compaction(result.is_ok(), &cancel)
                    .await;
            }
            let title_eligible = is_send
                && result.as_ref().is_ok_and(|reason| reason != "discuss")
                && !cancel.is_cancelled();
            let stop_reason = match result {
                Ok(reason) => reason,
                Err(error) => {
                    control.claimed(&error);
                    control.emit(EngineEvent::Error { error });
                    if cancel.is_cancelled() {
                        "cancelled".into()
                    } else {
                        "error".into()
                    }
                }
            };
            // TurnEnd is emitted under the lifecycle lock after every mutation is joined.
            let mut coordinator = coordinator.lock().unwrap();
            if coordinator.active.as_ref().is_some_and(|t| t.id == turn_id) {
                coordinator.active = None;
            }
            control.journal.lock().unwrap().turn_id = None;
            control.journal.lock().unwrap().attempt_id = None;
            control.journal.lock().unwrap().activities.remove("root");
            // A cancel can race the initial User append. Reassert its durable
            // state after the turn has joined, so that append cannot clear it.
            if coordinator.mail_suspended && cancel.is_cancelled() {
                let _ = control.commit("root", HistoryEvent::RootMailSuspended);
            }
            let _ = control.agent_status("root", "waiting");
            let title_start = if title_eligible && !coordinator.closing {
                control.schedule_title()
            } else {
                None
            };
            // A goal stops for a compaction that the user may have dropped since.
            coordinator.goal_waits |= stop_reason == goal_controller::COMPACTING;
            control.emit(EngineEvent::TurnEnd { stop_reason });
            if cancel.is_cancelled() {
                control.drop_compaction();
            }
            *control.front.lock().unwrap() = None;
            if let Some(start) = title_start {
                let _ = start.send(());
            }
            control.changed.notify_waiters();
            drop(coordinator);
            if !cancel.is_cancelled() {
                answer_waker.wake_queue_turn();
            }
        });
        front_rx
    }
}
#[derive(Clone, Debug, Default, serde::Serialize, serde::Deserialize)]
pub struct RunningWork {
    pub jobs: Vec<JobRecord>,
    pub children: Vec<sessions::AgentRecord>,
}
async fn shutdown_tree(
    control: Arc<Control>,
    coordinator: Arc<Mutex<Coordinator>>,
) -> Result<(), EngineError> {
    control.health_cancel.cancel();
    control.cancel_children_epoch();
    control.cancel_tree(&coordinator);
    loop {
        let notified = control.changed.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        if coordinator.lock().unwrap().active.is_none() {
            break;
        }
        notified.await;
    }
    control.finish_owned("root").await;
    control.finish_owned(tree::MAIL_OWNER).await;
    control.abort_user_terminals().await;
    let terminal_workers = std::mem::take(&mut control.terminals.work.lock().unwrap().tasks);
    for worker in terminal_workers {
        let _ = worker.await;
    }
    let titles = {
        let mut work = control.title_work.lock().unwrap();
        work.closing = true;
        work.cancel.cancel();
        std::mem::take(&mut work.tasks)
    };
    for task in titles {
        let _ = task.await;
    }
    let lsp_task = {
        let mut work = control.lsp_work.lock().unwrap();
        work.closing = true;
        work.cancel.cancel();
        work.task.take()
    };
    if let Some(task) = lsp_task {
        let _ = task.await;
    }
    // Discussion continuations may have registered a child while cancellation began.
    control.finish_owned("root").await;
    control.finish_owned(tree::MAIL_OWNER).await;
    control.external_harnesses.shutdown_all().await;
    if let Some(host) = control.harness_host() {
        let session_key = control.harness_session_key();
        host.shutdown_session(&session_key).await;
    }
    control.external_harnesses.clear_relay_used();
    control.mcp.shutdown().await;
    control.lsp.shutdown().await;
    control.end_all_heartbeats("session ended");
    control.script_values.lock().unwrap().clear();
    let spaces = control.spaces.clone();
    let _ = tokio::task::spawn_blocking(move || spaces.close()).await;
    control.journal.lock().unwrap().close()
}
impl Control {
    /// Apply and persist resolved LSP defaults only while the session is open,
    /// not closing/cancelled, and `lsp_servers` is still unresolved. Holds the
    /// `lsp_work` lock across persistence, adoption, and `DiscoveryUpdated`
    /// emission (strict lock order `lsp_work` -> `journal` -> leaf locks) so
    /// neither adoption nor events can occur after `Session::close()` returns.
    fn apply_lsp_detection(&self, detection: lsp_defaults::Detection, cancel: &CancellationToken) {
        if cancel.is_cancelled() {
            return;
        }
        let work = self.lsp_work.lock().unwrap();
        if work.closing || work.cancel.is_cancelled() || cancel.is_cancelled() {
            return;
        }
        let mut journal = self.journal.lock().unwrap();
        if journal.is_closed() || journal.settings.lsp_servers.is_some() {
            return;
        }
        let value = serde_json::json!(detection.servers);
        if journal.is_persisted() && !journal.read_only {
            if journal
                .change_settings(vec![("lspServers".into(), value)], |_, _| None)
                .is_err()
            {
                return;
            }
        } else {
            journal.settings.lsp_servers = Some(detection.servers.clone());
        }
        drop(journal);
        self.lsp.adopt(detection.servers);
        self.emit(EngineEvent::DiscoveryUpdated {
            errors: detection.hints,
        });
        self.changed.notify_waiters();
        drop(work);
    }

    pub(crate) fn harness_host(&self) -> Option<Arc<dyn harness_api::ExternalHarnessHost>> {
        self.harness_host.lock().unwrap().clone()
    }
    /// Unique per-`Session`-instance key for isolating loopback MCP relays across
    /// overlapping retire/reopen/claim transitions on a shared `HarnessHost`.
    pub(crate) fn harness_session_key(&self) -> String {
        format!(
            "{}:{}",
            self.journal.lock().unwrap().header.id,
            self.harness_instance_id
        )
    }
    fn cancel_tree(&self, coordinator: &Mutex<Coordinator>) {
        // Mark terminal work closing BEFORE cancelling active turns/children so
        // parked `await_terminal_result` tasks observe `work.closing == true` and
        // preserve lasting queue items via quiet teardown.
        {
            let mut work = self.terminals.work.lock().unwrap();
            work.closing = true;
            work.cancel.cancel();
        }
        if let Some(turn) = &coordinator.lock().unwrap().active {
            turn.barrier.revoke();
            turn.cancel.cancel();
        }
        self.runtime.cancel_all();
        self.external_harnesses.cancel_all();
        self.title_work.lock().unwrap().cancel.cancel();
    }
}
enum Action {
    GoalDraft(String),
    GoalContinue,
    /// Whatever waits for root to be idle.
    Wake,
    Queued,
    Send(String, Vec<Attachment>),
    Mail,
    Compact(Option<String>),
    Prune,
    IdleCompact,
}
/// Scheduler waiting/running transitions shown as agent or question-fork status.
fn agent_status(weak: std::sync::Weak<Control>) -> impl Fn(&str, &str) + Send + Sync + 'static {
    move |id, status| {
        if let Some(control) = weak.upgrade() {
            if id.starts_with("goal-review-")
                || id.starts_with("guidance:")
                || id.starts_with("skills:")
                || id.starts_with("scope-aux:")
            {
                return;
            }
            if id.starts_with("question-fork-") {
                control.fork_status(id, status);
            } else {
                let _ = control.agent_status(id, status);
            }
        }
    }
}
fn canonical_cwd(cwd: PathBuf) -> Result<PathBuf, EngineError> {
    let resolver =
        paths::Resolver::new(std::env::current_dir().map_err(|e| EngineError::bad(e.to_string()))?);
    let cwd = resolver
        .resolve(
            cwd.to_str()
                .ok_or_else(|| EngineError::bad("cwd is not UTF-8"))?,
        )
        .map_err(|e| EngineError::bad(e.to_string()))?;
    if !paths::metadata(&cwd).is_ok_and(|meta| meta.is_dir()) {
        return Err(EngineError::bad("cwd is not a directory"));
    }
    Ok(cwd)
}
fn freeze_strict_tools(journal: &mut Journal, snapshot: &ConfigStore) -> Result<(), EngineError> {
    let mut strict = journal.settings.strict_tools.clone();
    for (id, provider, model, config) in snapshot.models() {
        strict
            .entry(format!("{id}/{model}"))
            .or_insert_with(|| provider.strict_tools(config));
    }
    if strict != journal.settings.strict_tools {
        if journal.is_persisted() && !journal.read_only {
            journal.change_settings(
                vec![("strictTools".into(), serde_json::json!(strict))],
                |_, _| None,
            )?;
        } else {
            journal.settings.strict_tools = strict;
        }
    }
    Ok(())
}
/// What a model is built from besides the loaded configuration.
#[derive(Clone, PartialEq)]
struct ModelSource {
    /// `provider/model`.
    id: String,
    effort: Option<String>,
    strict_tools: Option<bool>,
    /// The settings a running goal or a child keeps from its start, instead of
    /// the configured ones.
    frozen: Option<(code_config::ModelConfig, code_config::PromptCaching)>,
}
impl ModelSource {
    fn selected(snapshot: &ConfigStore, settings: &SessionSettings) -> Result<Self, EngineError> {
        let id = settings
            .exclusive
            .as_ref()
            .map(|ex| ex.model.as_str())
            .or(settings.model.as_deref())
            .or(snapshot.config().default_model.as_deref())
            .ok_or_else(|| EngineError::bad("set defaultModel or pass --model provider/model"))?;
        Ok(Self {
            id: id.into(),
            effort: settings.effort.clone(),
            strict_tools: settings.strict_tools.get(id).copied(),
            frozen: None,
        })
    }
    fn build(
        &self,
        snapshot: &ConfigStore,
        control: &Control,
    ) -> Result<model::Model, EngineError> {
        let id = &self.id;
        let (p, m) = id
            .split_once('/')
            .ok_or_else(|| EngineError::bad("model must be provider/model"))?;
        let provider = snapshot.provider(p).ok_or_else(|| {
            let hint = snapshot
                .config()
                .bare_harness_model_hint(id)
                .map(|h| format!("; {h}"))
                .unwrap_or_default();
            EngineError::bad(format!("provider {p} is not configured{hint}"))
        })?;
        let (provider, mut config) = match &self.frozen {
            Some((config, caching)) => (provider.with_caching(caching.clone()), config.clone()),
            None => {
                let (provider, config) = snapshot.model(id).ok_or_else(|| {
                    let hint = snapshot
                        .config()
                        .bare_harness_model_hint(id)
                        .map(|h| format!("; {h}"))
                        .unwrap_or_default();
                    EngineError::bad(format!("model {id} is not configured{hint}"))
                })?;
                (provider.clone(), config.clone())
            }
        };
        config.strict_tools = self.strict_tools.or(config.strict_tools);
        let mut model =
            model::Model::new(p.into(), m.into(), provider, config, self.effort.as_deref())?;
        // A ceiling this process learned from a provider rejection is the
        // observed effective maximum: every model built from now on carries
        // it, so display and compaction see it, not the configured belief.
        if let Some(limit) = control.learned_window(id) {
            model.learn_ceiling(limit);
        }
        Ok(model)
    }
}
/// The last model an agent built, for as long as nothing it was built from
/// changes: the configuration (edits, credentials and discovered models), the
/// selection, or the async runtime its connections belong to.
type ModelCache = Arc<Mutex<Option<CachedModel>>>;
struct CachedModel {
    source: ModelSource,
    config: ConfigStore,
    runtime: Option<tokio::runtime::Id>,
    model: model::Model,
}
/// Builds the selected model, carrying any ceiling this process has learned
/// for it from a provider rejection.
fn build_model_with(
    snapshot: &ConfigStore,
    settings: &SessionSettings,
    control: &Control,
) -> Result<model::Model, EngineError> {
    ModelSource::selected(snapshot, settings)?.build(snapshot, control)
}
impl State {
    fn reload(&mut self) -> Result<(), EngineError> {
        let reloaded = self.control.replace_config(|shared| {
            let reloaded = self.store.reload_if_changed();
            // Background discovery reports to the shared one only.
            self.store.adopt_failures(shared);
            reloaded.map(|_| self.store.clone())
        });
        match reloaded {
            Ok(_) => self.context_state.reload_error = None,
            Err(error) => {
                let frozen = self.context_state.frozen.is_some()
                    || self
                        .history()
                        .iter()
                        .any(|event| matches!(event, HistoryEvent::PromptContext { .. }));
                if !frozen {
                    return Err(EngineError::bad(error.to_string()));
                }
                let message = error.to_string();
                if self.context_state.reload_error.as_ref() != Some(&message) {
                    self.control.commit(&self.agent_id, HistoryEvent::Message { from:"config".into(), to:self.agent_id.clone(), text:format!("Configuration reload failed; retaining the last valid configuration and the frozen session prompt: {message}") })?;
                    self.context_state.reload_error = Some(message);
                }
            }
        }
        self.control.usage.update_config(&self.store);
        freeze_strict_tools(&mut self.control.journal.lock().unwrap(), &self.store)?;
        let enabled =
            exclusive::enabled_mcps(&self.control.journal.lock().unwrap().settings, &self.store);
        self.control.mcp.refresh(&self.store, &enabled);
        Ok(())
    }
    fn model(&self) -> Result<model::Model, EngineError> {
        if let Some(model) = &self.active_model {
            return Ok(model.clone());
        }
        let source = self.model_source()?;
        let runtime = tokio::runtime::Handle::try_current()
            .ok()
            .map(|handle| handle.id());
        let mut cache = self.model_cache.lock().unwrap();
        if let Some(cached) = &*cache
            && cached.runtime == runtime
            && cached.config.same_version(&self.store)
            && cached.source == source
            // A ceiling learned since the build is part of what the
            // model was built from: rebuild so it carries it.
            && cached.model.learned_ceiling()
                == self.control.learned_window(&source.id)
        {
            return Ok(cached.model.clone());
        }
        let model = source.build(&self.store, &self.control)?;
        *cache = Some(CachedModel {
            source,
            config: self.store.clone(),
            runtime,
            model: model.clone(),
        });
        Ok(model)
    }
    fn model_source(&self) -> Result<ModelSource, EngineError> {
        {
            let journal = self.control.journal.lock().unwrap();
            if self.agent_id == "root"
                && let Some(goal) = &journal.header.goal
                && goal.disposition == "running"
            {
                return Ok(ModelSource {
                    id: goal.model.clone(),
                    effort: goal.effort.clone(),
                    strict_tools: None,
                    frozen: Some((goal.model_config.clone(), goal.caching.clone())),
                });
            }
            if journal.settings.exclusive.is_none()
                && let Some(profile) = &self.child_profile
            {
                let id = self
                    .model_override
                    .clone()
                    .ok_or_else(|| EngineError::bad("child model missing"))?;
                return Ok(ModelSource {
                    effort: profile.primary_effort.clone(),
                    strict_tools: journal.settings.strict_tools.get(&id).copied(),
                    frozen: Some((
                        profile.primary_config.clone(),
                        profile.primary_caching.clone(),
                    )),
                    id,
                });
            }
        }
        ModelSource::selected(&self.store, &self.model_settings())
    }
    fn blocks_network(&self) -> bool {
        let journal = self.control.journal.lock().unwrap();
        let exclusive = journal.settings.exclusive.as_ref();
        exclusive.is_some_and(|ex| ex.block_network)
    }
    fn model_settings(&self) -> SessionSettings {
        let mut settings = self.control.journal.lock().unwrap().settings.clone();
        if self.tools.is_user_script() {
            if let Some(m) = &self.model_override {
                settings.model = Some(m.clone());
            }
        } else if self.agent_id != "root" && settings.exclusive.is_none() {
            settings.model = self.model_override.clone();
            settings.effort = self.effort_override.clone();
        }
        settings
    }
    fn prepare(
        &self,
        model: &model::Model,
        definitions: &[tools::ToolDefinition],
        history: &[HistoryEvent],
    ) -> Result<model::PreparedRequest, EngineError> {
        let assets = self.control.journal.lock().unwrap().dir.join("assets");
        let cache_key = self.cache_key(model, definitions)?;
        crate::attachments::validate(model.capabilities(), history, Some(&assets))?;
        let mut request = if self.continuing {
            if let Some(profile) = &self.child_profile {
                let context = self.control.journal.lock().unwrap().contexts[&self.agent_id];
                if model.matches_checkpoint(profile)
                    && serde_json::to_value(definitions).ok()
                        == serde_json::to_value(&profile.request.offered_tools).ok()
                    && context == profile.context
                    && history.len() >= profile.history_len
                    && model::history_hash(&history[..profile.history_len]) == profile.history_hash
                {
                    let mut prior = profile.request.clone();
                    prior.assets_dir = Some(assets.clone());
                    model::history::append(&prior, &history[profile.history_len..])?
                } else {
                    model.prepare_with_assets(
                        &self.prompt(Some(model)),
                        definitions,
                        history,
                        &cache_key,
                        Some(assets.clone()),
                    )?
                }
            } else {
                model.prepare_with_assets(
                    &self.prompt(Some(model)),
                    definitions,
                    history,
                    &cache_key,
                    Some(assets.clone()),
                )?
            }
        } else {
            model.prepare_with_assets(
                &self.prompt(Some(model)),
                definitions,
                history,
                &cache_key,
                Some(assets.clone()),
            )?
        };
        self.tools
            .configure_model(&self.agent_id, model.config.lsp.clone(), self.tool_names());
        request.tool_aliases = self.tool_names().names;
        self.control
            .journal
            .lock()
            .unwrap()
            .bind(&mut request, &self.agent_id);
        request.capability_catalog = Some(
            self.context_state
                .frozen
                .as_ref()
                .and_then(|c| c.catalog(&model.id()).cloned())
                .unwrap_or_else(|| self.available_definitions()),
        );
        if model.wire() == code_config::ProviderType::Command {
            request.command_context = self.command_context(model);
        }
        request.enable_tools()?;
        Ok(request)
    }
    /// What a command provider gets to know about this agent.
    fn command_context(&self, model: &model::Model) -> model::command::RequestContext {
        let journal = self.control.journal.lock().unwrap();
        let record = &journal.agents[&self.agent_id];
        let mut depth = 0;
        let mut parent = record.parent_id.as_ref();
        while let Some(id) = parent {
            depth += 1;
            parent = journal.agents.get(id).and_then(|a| a.parent_id.as_ref());
        }
        model::command::RequestContext {
            cwd: self.cwd.clone(),
            state_dir: Some(self.store.directories().data.join("command-conversations")),
            parent_conversation_id: record
                .parent_id
                .as_ref()
                .map(|id| format!("{}:{id}", journal.header.id))
                .unwrap_or_default(),
            depth,
            agent: record.agent.clone(),
            permission_mode: serde_json::to_value(
                journal
                    .settings
                    .mode
                    .unwrap_or(self.store.config().permissions.mode),
            )
            .ok()
            .and_then(|v| v.as_str().map(str::to_owned))
            .unwrap_or_else(|| "manual".into()),
            latest: model.command_latest(),
            output_file: None,
            ephemeral: false,
        }
    }
    fn metadata_operation(
        &self,
        call: ToolCall,
        target: Option<PathBuf>,
    ) -> tools::PreparedOperation {
        let mut op = tools::PreparedOperation::metadata(call, self.cwd.clone(), target)
            .with_shells(&self.control.shells());
        op.agent_id = self.agent_id.clone();
        op.breadcrumb = self.control.breadcrumb(&self.agent_id);
        op.job_id = self.job_id.clone();
        op.parent_call_id = self.parent_call_id.clone();
        op
    }
    fn history(&self) -> Vec<HistoryEvent> {
        self.control
            .journal
            .lock()
            .unwrap()
            .histories
            .get(&self.agent_id)
            .cloned()
            .unwrap_or_default()
    }
    fn raw_definitions(&self) -> Vec<tools::ToolDefinition> {
        // Its own statement: the depth lookup below locks the config again.
        let (generate, web_search) = {
            let config = self.config.lock().unwrap();
            (
                tools::generate::offered(&config),
                config.config().offers_web_search(),
            )
        };
        tool_profiles::Available {
            lsp: self.control.lsp.available(),
            terminal: self.control.user_terminals_enabled(),
            generate,
            web_search,
            remaining_depth: self.current_remaining_depth(),
            child: self.agent_id != "root",
        }
        .definitions()
    }
    fn live_definitions(&self) -> Vec<tools::ToolDefinition> {
        let mut definitions = self.raw_definitions();
        if let Ok(model) = self.model() {
            let helpers = self.store.config();
            tools::media::filter(&mut definitions, model.capabilities(), helpers);
        }
        let overrides = self.tool_overrides();
        let mut definitions = tool_names::apply(definitions, &overrides).unwrap_or_default();
        let names = tool_names::names(&overrides);
        self.control.shells().describe(&mut definitions, &names);
        user_terminal::describe(&mut definitions);
        self.control
            .describe_harnesses_in_tools(&mut definitions, &names);
        if self.control.flat_mode() {
            crate::flat::filter_tools(&mut definitions, self.agent_id != "root", &names);
        }
        definitions
    }
    /// This agent's frozen catalog includes the user terminal, usable or not.
    fn offers_user_terminal(&self) -> bool {
        self.available_definitions()
            .iter()
            .any(tools::ToolDefinition::is_user_terminal)
    }
    /// This agent's frozen catalog includes `user_queue`, usable or not.
    fn offers_user_queue(&self) -> bool {
        self.available_definitions()
            .iter()
            .any(tools::ToolDefinition::is_user_queue)
    }
    /// This agent's frozen catalog includes `user_script`, usable or not.
    fn offers_user_script(&self) -> bool {
        self.available_definitions()
            .iter()
            .any(tools::ToolDefinition::is_user_script)
    }
    /// This agent's frozen catalog includes any user-action tool (`terminal`, `user_script`, `user_queue`).
    fn offers_user_action(&self) -> bool {
        self.available_definitions()
            .iter()
            .any(tools::ToolDefinition::is_user_action)
    }
    /// Any user-action tool is among this agent's native tools, usable or not.
    fn native_user_terminal(&self) -> bool {
        self.definitions()
            .iter()
            .any(tools::ToolDefinition::is_user_action)
    }
    /// Frozen allowed capabilities, including extensions omitted from native tools.
    fn available_definitions(&self) -> Vec<tools::ToolDefinition> {
        if let Some(context) = &self.context_state.frozen {
            let id = self.model().map(|m| m.id()).unwrap_or_default();
            if let Some(catalog) = context.catalog(&id) {
                return catalog.clone();
            }
        }
        if let Some(profile) = &self.child_profile {
            return profile.request.catalog().to_vec();
        }
        self.live_definitions()
    }
    /// Requests to the current model can call this tool.
    fn has_tool(&self, canonical: &str) -> bool {
        if self.model().is_ok_and(|m| !m.offers_tools()) {
            return false;
        }
        let names = self.tool_names();
        self.available_definitions()
            .iter()
            .any(|tool| names.canonical(&tool.name) == canonical)
    }
    fn native_definitions(&self, catalog: &[tools::ToolDefinition]) -> Vec<tools::ToolDefinition> {
        let id = self.model().map(|m| m.id()).unwrap_or_default();
        let profile = self
            .context_state
            .frozen
            .as_ref()
            .map(|c| c.tool_profile(&id))
            .unwrap_or_else(|| tool_profiles::selected(&self.store.tool_profiles(), &id));
        let mut native = tool_profiles::native(catalog, profile, &self.tool_names());
        self.hold_back_terminal(&mut native);
        native
    }
    /// User actions stay available in unattended mode (non-blocking only) whenever the
    /// interactive frontend opted in; without a frontend they are absent from the catalog.
    fn hold_back_terminal(&self, native: &mut Vec<tools::ToolDefinition>) {
        if !self.control.user_terminals_enabled() {
            native.retain(|d| !d.is_user_action());
        }
    }
    fn definitions(&self) -> Vec<tools::ToolDefinition> {
        let mut defs = self
            .context_state
            .frozen
            .as_ref()
            .and_then(|c| {
                c.tools(self.model().ok().map(|m| m.id()).as_deref())
                    .cloned()
            })
            .or_else(|| {
                self.child_profile
                    .as_ref()
                    .map(|p| p.request.offered_tools.clone())
            })
            .unwrap_or_else(|| self.native_definitions(&self.available_definitions()));
        self.control
            .describe_harnesses_in_tools(&mut defs, &self.tool_names());
        defs
    }
    fn current_remaining_depth(&self) -> Option<usize> {
        if self.control.flat_mode() {
            return Some(usize::from(self.agent_id == "root"));
        }
        let max = self.config.lock().unwrap().config().subagents.max_depth;
        let journal = self.control.journal.lock().unwrap();
        let mut depth = 0usize;
        let mut id = self.agent_id.as_str();
        while let Some(parent) = journal.agents.get(id).and_then(|a| a.parent_id.as_deref()) {
            depth += 1;
            id = parent;
        }
        max.map(|n| n.saturating_sub(depth))
    }
    /// The system prompt of a request to `model`.
    fn prompt(&self, model: Option<&model::Model>) -> String {
        let offers_tools = model.is_none_or(|m| m.offers_tools());
        let prompt = self
            .context_state
            .frozen
            .as_ref()
            .map(|c| {
                let id = model.map(|m| m.id()).unwrap_or_default();
                c.prompt(&id, offers_tools)
            })
            .or_else(|| self.child_profile.as_ref().map(|p| p.system.clone()))
            .unwrap_or_else(|| {
                let role = self.control.journal.lock().unwrap().agents[&self.agent_id]
                    .stable_prompt
                    .clone();
                let catalog = self.available_definitions();
                let native = self.native_definitions(&catalog);
                tool_prompt::AgentTools {
                    native: if offers_tools { &native } else { &[] },
                    catalog: if offers_tools { &catalog } else { &[] },
                    names: self.tool_names(),
                    delegates: self.current_remaining_depth() != Some(0),
                }
                .instructions(&role)
            });
        // The agent knows its own model. Last in the prompt so a model switch
        // (which starts a new cache anyway) only changes the tail; effort is left out
        // so effort changes keep the cache.
        match model {
            Some(m) => {
                let label = m
                    .config
                    .label
                    .as_deref()
                    .map(|l| format!(" ({l})"))
                    .unwrap_or_default();
                format!("{prompt}\nYou are running as model `{}`{label}.\n", m.id())
            }
            None => prompt,
        }
    }
    fn freeze_context(&mut self) -> Result<(), EngineError> {
        if self.context_state.frozen.is_some() {
            return self.freeze_tool_model(&self.model()?);
        }
        let (existing, shared, global, role, client, project) = {
            let journal = self.control.journal.lock().unwrap();
            let role = journal.agents[&self.agent_id].stable_prompt.clone();
            let existing = journal.histories.get(&self.agent_id).and_then(|h| {
                h.iter().rev().find_map(|e| match e {
                    HistoryEvent::PromptContext { context } if context.cwd == self.cwd => {
                        Some(*context.clone())
                    }
                    _ => None,
                })
            });
            let shared = journal
                .histories
                .values()
                .flat_map(|h| h.iter())
                .find_map(|e| match e {
                    HistoryEvent::PromptContext { context } if context.cwd == self.cwd => {
                        Some(*context.clone())
                    }
                    _ => None,
                });
            let global = context::session_context(&journal.histories).cloned();
            let client = journal.settings.system_prompt.clone();
            // A directory the session was moved to adopts no other agent's
            // prompt, and reads its guidance only under the saved name.
            let moved = self.control.moved_guidance_scope(&self.cwd);
            let shared = shared.filter(|_| moved.is_none());
            let project =
                moved.or_else(|| context::frozen_project_scope(&journal.histories, &self.cwd));
            (existing, shared, global, role, client, project)
        };
        let mut context = if let Some(existing) = existing {
            existing
        } else {
            let mut context = if let Some(shared) = shared {
                shared.for_role(role)
            } else {
                let context = context::FrozenContext::capture_in(
                    &self.store,
                    &self.cwd,
                    role,
                    global.as_ref(),
                    client.as_ref(),
                    project,
                )?;
                let dir = self.control.journal.lock().unwrap().dir.clone();
                context.log_refusals(&dir);
                context
            };
            let id = self.model().ok().map(|m| m.id());
            let delegates = self.current_remaining_depth() != Some(0);
            context.freeze_offered(id, delegates, |context, overrides| {
                tool_names::apply(tool_defaults::definitions(), overrides)?;
                self.context_state.frozen = Some(context.clone());
                let catalog = self.live_definitions();
                Ok((self.native_definitions(&catalog), catalog))
            })?;
            self.control.commit(
                &self.agent_id,
                HistoryEvent::PromptContext {
                    context: Box::new(context.clone()),
                },
            )?;
            context
        };
        if context.needs_model_surfaces() {
            let raw = self.raw_definitions();
            for (provider, _, model, config) in self.store.models() {
                let mut raw = raw.clone();
                let helpers = self.store.config();
                tools::media::filter(&mut raw, &config.capabilities, helpers);
                context.freeze_model(format!("{provider}/{model}"), |overrides, profile| {
                    self.tool_surface(raw, overrides, profile)
                })?;
            }
            context.freeze_offered_model()?;
            self.control.commit(
                &self.agent_id,
                HistoryEvent::PromptContext {
                    context: Box::new(context.clone()),
                },
            )?;
            self.control.commit(
                &self.agent_id,
                HistoryEvent::SettingNoticed {
                    key: "terminal".into(),
                    value: serde_json::json!(self.control.terminal_availability_notice()),
                },
            )?;
        }
        // Whichever context was taken (restored, shared or fresh), a directory
        // a resumed session was moved to gets no new guidance authority.
        if let Some(scope) = self.control.moved_guidance_scope(&self.cwd) {
            context.confine_project_guidance(scope);
        }
        let observed = context.observe_sources(|path, bytes, watch| {
            let mut contents = self.context_state.source_contents.lock().unwrap();
            if watch {
                contents.remember(path, bytes);
                self.tools.watch_source(path, bytes);
            } else if let Ok(text) = std::str::from_utf8(bytes) {
                // What the guidance loader showed, linked or not.
                contents.remember_shown(path, text);
            }
        });
        self.context_state.observed_hashes = Some(observed);
        self.context_state.frozen = Some(context);
        self.freeze_tool_model(&self.model()?)
    }
    /// Native tools and callable catalog from a model's capability-filtered raw tools.
    fn tool_surface(
        &self,
        raw: Vec<tools::ToolDefinition>,
        overrides: &tool_names::Overrides,
        profile: code_config::tools::Profile,
    ) -> Result<context::Surface, EngineError> {
        let child = self.agent_id != "root";
        let flat_child = self.control.flat_mode().then_some(child);
        let (mut native, mut catalog) =
            tool_profiles::surface(raw, overrides, profile, flat_child)?;
        self.hold_back_terminal(&mut native);
        let names = tool_names::names(overrides);
        for tools in [&mut native, &mut catalog] {
            self.control.shells().describe(tools, &names);
            user_terminal::describe(tools);
        }
        Ok((native, catalog))
    }
    /// A model discovered after session creation gets its role surface exactly
    /// once, before its first request. Existing model surfaces are never rebuilt.
    fn freeze_tool_model(&mut self, model: &model::Model) -> Result<(), EngineError> {
        let Some(context) = self.context_state.frozen.as_ref() else {
            return Ok(());
        };
        let id = model.id();
        if context.has_model(&id) {
            return Ok(());
        }
        let mut context = context.clone();
        let mut raw = self.raw_definitions();
        tools::media::filter(&mut raw, model.capabilities(), self.store.config());
        context.freeze_new_model(id, |overrides, profile| {
            self.tool_surface(raw, overrides, profile)
        })?;
        self.control.commit(
            &self.agent_id,
            HistoryEvent::PromptContext {
                context: Box::new(context.clone()),
            },
        )?;
        self.context_state.frozen = Some(context);
        Ok(())
    }
    fn boundary_notices(&mut self) -> Result<(), EngineError> {
        self.control.deliver_subscriptions(&self.agent_id)?;
        self.control.deliver_growth(&self.agent_id)?;
        self.freeze_context()?;
        if self.native_user_terminal() && !self.control.user_terminals_enabled() {
            return Err(EngineError::bad(
                "this frozen session includes user-action tools and requires an interactive terminal frontend; headless and ACP runs must start a new session",
            ));
        }
        let context = self.context_state.frozen.as_ref().unwrap();
        let observed = context.changes(&self.store)?;
        let previous = self.context_state.observed_hashes.as_ref().unwrap();
        let mut changed = observed
            .keys()
            .chain(previous.keys())
            .filter(|p| observed.get(*p) != previous.get(*p))
            .cloned()
            .collect::<Vec<_>>();
        changed.sort();
        changed.dedup();
        changed.retain(|path| !self.tools.own_revision(path));
        if !changed.is_empty() {
            let diffs = changed
                .iter()
                .map(|p| {
                    // An AGENTS.md shows only what the one loader shows of it,
                    // read and compared under the privacy check. A private one
                    // gets the notice without a diff below, where its loader
                    // text, standing for no file, is never diffed.
                    let memory = &self.context_state.source_contents;
                    if let Some(Some((notice, refused))) =
                        self.control.with_non_private_path(p, || {
                            context.agents_md_notice(p, &memory.lock().unwrap())
                        })
                    {
                        if let Some(refusal) = refused {
                            let dir = self.control.journal.lock().unwrap().dir.clone();
                            agents_md::log_refusal(&dir, p, refusal);
                        }
                        return notice;
                    }
                    self.tools.read_notice(p).unwrap_or_else(|| {
                        if let Some(notice) = self.control.with_non_private_path(p, || {
                            self.context_state.source_contents.lock().unwrap().notice(p)
                        }) {
                            notice
                        } else {
                            self.context_state.source_contents.lock().unwrap().forget(p);
                            format!("{} changed; re-read it.", p.display())
                        }
                    })
                })
                .collect::<Vec<_>>()
                .join("\n");
            self.control.commit(&self.agent_id, HistoryEvent::SystemReminder { text:format!("{diffs}\nPrompt source files changed: {}. The session system prompt and skill catalog remain frozen. Read changed files{} for current contents; start a new session to rebuild context.", serde_json::json!(changed), if self.has_tool("script") { " or use skills.read" } else { "" }) })?;
        }
        self.context_state.observed_hashes = Some(observed);
        const SCRIPT_STATE_NOTICE: &str = "Monty state helpers are available through script: store(key,value) and load(key). Python locals/functions still start fresh each call. Values are per-agent JSON, capped at 1 MiB total/1024 keys (keys 1–256 bytes), cleared on agent end or process restart; missing keys return None. Existing tools[] and system prompt remain fixed.";
        if self.has_tool("script")
            && !self.history().iter().any(|event| matches!(event, HistoryEvent::SystemReminder { text } if text.contains("Monty state helpers are available")))
        {
            self.control.commit(&self.agent_id, HistoryEvent::SystemReminder { text: self.tool_names().rewrite(SCRIPT_STATE_NOTICE) })?;
        }
        if !self.context_state.announced_capabilities {
            if self.control.flat_mode() {
                self.control.commit(&self.agent_id, HistoryEvent::SystemReminder {
                    text: if self.agent_id == "root" {
                        "This session uses flat subagents, fixed for the session. Foreground children launched by native calls in one response run in parallel and the turn waits for all; background launches remain available. Children cannot spawn, and their questions go directly to the user. There are no descendant limits, finalization, growth notices or partial reports."
                    } else {
                        "You are a flat-mode child. You cannot spawn children, use tree controls or send partial reports. Questions you ask go directly to the user; your parent receives them and the answers in your final report. Finish with one final report to your parent."
                    }.into(),
                })?;
            }
            self.context_state.announced_capabilities = true;
        }
        let date = chrono::Local::now().format("%Y-%m-%d %Z").to_string();
        if self.context_state.date != date {
            let mode = self
                .control
                .journal
                .lock()
                .unwrap()
                .settings
                .mode
                .unwrap_or(self.store.config().permissions.mode);
            self.control.commit(&self.agent_id, HistoryEvent::SystemReminder { text:format!("Current date: {date}. cwd: {}. {} Permission mode: {:?}. Enabled MCP servers: {}.{}", self.cwd.display(), self.control.spaces.scratch_notice(), mode, serde_json::json!(self.control.mcp.statuses().into_iter().filter(|s|s.enabled).map(|s|s.name).collect::<Vec<_>>()), if self.agent_id != "root" { " You are a noninteractive subagent. Finish with a concise report for your parent. Your cwd is your inside-cwd permission boundary." } else { "" }) })?;
            self.context_state.date = date;
        }
        let changed_files = self.tools.context_observations();
        let signature = serde_json::to_string(&changed_files).unwrap();
        if signature != self.context_state.external_files && !changed_files.is_empty() {
            self.control.commit(
                &self.agent_id,
                HistoryEvent::SystemReminder {
                    text: format!(
                        "{}\n{}Re-read before editing; the stale-write check remains in force.",
                        changed_files
                            .iter()
                            .map(|(_, _, diff)| diff.as_str())
                            .collect::<Vec<_>>()
                            .join("\n"),
                        if self.tools.command_running() {
                            "A command of yours that is still running may have made these changes. "
                        } else {
                            ""
                        }
                    ),
                },
            )?;
        }
        self.context_state.external_files = signature;
        let remaining = self.current_remaining_depth();
        if self.remaining_depth != remaining {
            let was_available = self.remaining_depth != Some(0);
            let available = remaining != Some(0);
            self.remaining_depth = remaining;
            let task = if !self.has_tool("task") {
                String::new()
            } else if available {
                " `task` can launch children (the original model-facing schema remains fixed)."
                    .into()
            } else {
                " `task` launches are refused.".into()
            };
            let changed = if was_available != available {
                " The capability changed."
            } else {
                ""
            };
            let text = format!(
                "Subagent depth changed: remaining depth {}.{task}{changed}",
                serde_json::json!(remaining)
            );
            self.control.commit(
                &self.agent_id,
                HistoryEvent::SystemReminder {
                    text: self.tool_names().rewrite(&text),
                },
            )?;
        }
        for usage in self.control.usage.snapshot() {
            for warning in usage.warnings {
                let marker = format!(
                    "{} {}",
                    warning,
                    usage
                        .budget
                        .as_ref()
                        .and_then(|b| b.resets_at.as_deref())
                        .unwrap_or("")
                );
                if self.context_state.budget_warnings.insert(marker) {
                    self.control.commit(
                        &self.agent_id,
                        HistoryEvent::SystemReminder { text: warning },
                    )?;
                }
            }
        }
        self.root_update_notices()?;
        self.control.mcp.poll_health();
        for text in self.control.mcp.take_notices() {
            let recipients = self
                .control
                .journal
                .lock()
                .unwrap()
                .agents
                .values()
                .filter(|a| !a.hidden())
                .map(|a| a.agent_id.clone())
                .collect::<Vec<_>>();
            for recipient in recipients {
                self.control.commit(
                    &recipient,
                    HistoryEvent::Message {
                        from: "mcp".into(),
                        to: recipient.clone(),
                        text: text.clone(),
                    },
                )?;
            }
        }
        Ok(())
    }
    /// Root-only short-update guidance. Top-level agents owe the user a one
    /// short sentence before a group of tool calls, and one nudge after a long
    /// silent stretch of them; subagents report through their parent instead,
    /// so both notices stay out of their prompt (`boundary_notices` runs for
    /// every agent before each model request).
    fn root_update_notices(&mut self) -> Result<(), EngineError> {
        if self.agent_id != "root" {
            return Ok(());
        }
        if !self.context_state.turn_notice_sent {
            self.context_state.turn_notice_sent = true;
            self.control.commit(
                &self.agent_id,
                HistoryEvent::SystemReminder {
                    text: self.tool_names().rewrite(UPDATE_GUIDANCE),
                },
            )?;
        }
        if self.context_state.silent_stretch_due() {
            self.context_state.silent_reminded = true;
            self.control.commit(
                &self.agent_id,
                HistoryEvent::SystemReminder {
                    text: self.tool_names().rewrite(SILENT_UPDATE_REMINDER),
                },
            )?;
        }
        Ok(())
    }
    fn budget_notice(
        &mut self,
        request: &model::PreparedRequest,
        model: &model::Model,
    ) -> Result<bool, EngineError> {
        if model.command_latest() {
            return Ok(false);
        }
        let used = self.context_used(request.input_estimate).0;
        let Some(window) = self.control.effective_window_for(model) else {
            return Ok(false);
        };
        let bucket = if used >= window * 9 / 10 {
            90
        } else if used >= window * 3 / 4 {
            75
        } else if used >= window / 2 {
            50
        } else {
            0
        };
        if bucket <= self.context_state.budget_bucket {
            return Ok(false);
        }
        let compact = if self.has_tool("compact") {
            self.tool_names()
                .rewrite(" and consider `compact` with a focus")
        } else {
            String::new()
        };
        self.control.commit(&self.agent_id, HistoryEvent::SystemReminder { text:format!("Context token budget: approximately {used}/{window} input tokens used; reserve {} for output. Preserve the contract and open criteria{compact}.", model.output_reservation()) })?;
        self.context_state.budget_bucket = bucket;
        Ok(true)
    }
    fn id(&self) -> String {
        self.control.journal.lock().unwrap().header.id.clone()
    }
    fn cache_key(
        &self,
        model: &model::Model,
        definitions: &[tools::ToolDefinition],
    ) -> Result<String, EngineError> {
        use sha2::{Digest, Sha256};
        let role = if self.agent_id == "root" {
            "root"
        } else if self.control.flat_mode() {
            "flat_child"
        } else {
            "tree_child"
        };
        let profile = self
            .context_state
            .frozen
            .as_ref()
            .map(|c| c.tool_profile(&model.id()))
            .unwrap_or_else(|| tool_profiles::selected(&self.store.tool_profiles(), &model.id()));
        let profile = match profile {
            code_config::tools::Profile::Full => "full",
            code_config::tools::Profile::Core => "core",
        };
        let prefix = serde_json::to_vec(&(self.prompt(Some(model)), definitions))
            .map_err(|e| EngineError::bad(e.to_string()))?;
        let hash = crate::hex::hex(&Sha256::digest(&prefix));
        Ok(format!(
            "{}:{role}:{}:{profile}:{}",
            self.id(),
            model.id(),
            &hash[..16]
        ))
    }
    fn pair_interrupted_calls(&self) -> Result<(), EngineError> {
        // Only the latest assistant can be pending; earlier turns were paired before advancing.
        let history = self.history();
        let Some(index) = history
            .iter()
            .rposition(|e| matches!(e, HistoryEvent::Assistant { .. }))
        else {
            return Ok(());
        };
        let HistoryEvent::Assistant { tool_calls, .. } = &history[index] else {
            unreachable!()
        };
        for call in tool_calls {
            let paired = history[index + 1..]
                .iter()
                .any(|e| matches!(e, HistoryEvent::ToolResult { id, .. } if id == &call.id));
            if !paired {
                self.control.commit(&self.agent_id, HistoryEvent::ToolResult { details: Default::default(),
                    id: call.id.clone(), name: call.name.clone(),
                    output: "Error: previous process stopped before recording this tool's outcome; inspect state before retrying".into(),
                    is_error: true,
                })?;
            }
        }
        Ok(())
    }
    pub(crate) fn drain_mailbox(&self) -> Result<(), EngineError> {
        self.drain_local_commands()?;
        self.deliver_queue(false)?;
        self.deliver_settings()?;
        self.drain_mail(true)
    }
    /// `answering`: the turn that takes the mail runs the model on it.
    fn drain_mail(&self, answering: bool) -> Result<(), EngineError> {
        let mut mail_since = self.control.mail_since.lock().unwrap();
        let messages = self
            .control
            .journal
            .lock()
            .unwrap()
            .mailbox
            .get(&self.agent_id)
            .cloned()
            .unwrap_or_default();
        mail_since.remove(&self.agent_id);
        drop(mail_since);
        for text in messages {
            if let Some(hb_id) = sessions::heartbeat_mail_id(&text).map(str::to_owned) {
                // Revalidate heartbeat mail atomically under the journal lock before
                // committing the reminder so a concurrent goal clear/session end/stop
                // cannot race between snapshot and commit.
                let committed = {
                    let mut j = self.control.journal.lock().unwrap();
                    let still_queued = j
                        .mailbox
                        .get(&self.agent_id)
                        .is_some_and(|q| q.iter().any(|entry| entry == &text));
                    let hb_valid = !j.has_pending_heartbeat_end(&hb_id)
                        && j.heartbeat(&hb_id).is_some_and(|h| {
                            !matches!(
                                h.status,
                                HeartbeatStatus::Stopped
                                    | HeartbeatStatus::Cancelled
                                    | HeartbeatStatus::Ended
                            )
                        });
                    if !still_queued || !hb_valid {
                        None
                    } else {
                        let goal_gen = j.goal_generation();
                        let res = j.append(&self.agent_id, HistoryEvent::SystemReminder { text });
                        Some((res, goal_gen))
                    }
                };
                if let Some((res, goal_gen)) = committed {
                    self.control.committed(&self.agent_id, res)?;
                    if !answering && self.agent_id == "root" {
                        self.control
                            .root_heartbeat_mail_taken
                            .lock()
                            .unwrap()
                            .push((hb_id, goal_gen));
                    }
                }
                continue;
            }
            let wants_root_turn = !answering && self.agent_id == "root" && mail::wants_turn(&text);
            self.control
                .commit(&self.agent_id, HistoryEvent::SystemReminder { text })?;
            if wants_root_turn {
                self.control.set_mail_taken(true);
            }
        }
        Ok(())
    }
    async fn stream_model(
        &self,
        model: &model::Model,
        request: &model::PreparedRequest,
        tx: &EventSender,
        cancel: &CancellationToken,
    ) -> Result<model::Completion, EngineError> {
        self.stream_observed(model, request, tx, cancel).await?
    }
    /// `stream_model` keeping apart where a failure came from: the outer error
    /// is the session's (scheduling, cancellation, recording the stream's
    /// events), the inner one the model call's.
    async fn stream_observed(
        &self,
        model: &model::Model,
        request: &model::PreparedRequest,
        tx: &EventSender,
        cancel: &CancellationToken,
    ) -> Result<Result<model::Completion, EngineError>, EngineError> {
        let (_short, _stream) = if self.control.scheduler.contains(&self.agent_id) {
            self.control
                .scheduler
                .retarget(&self.agent_id, scheduler::Target::model(model));
            (
                None,
                Some(self.control.scheduler.enter(&self.agent_id, cancel).await?),
            )
        } else {
            (
                Some(
                    self.control
                        .scheduler
                        .short(&self.agent_id, model, cancel)
                        .await?,
                ),
                None,
            )
        };
        let (wire_tx, mut wire_rx) = mpsc::unbounded_channel();
        let stream_cancel = cancel.child_token();
        let mut interrupted = false;
        let mut text = String::new();
        let mut capture = |event: EngineEvent| -> Result<(), EngineError> {
            match &event {
                EngineEvent::Text { delta } => text.push_str(delta),
                EngineEvent::StreamReset { .. } => text.clear(),
                _ => {}
            }
            self.model_event(event, model, tx)
        };
        let result = {
            let future = model.stream(request, &wire_tx, &stream_cancel);
            tokio::pin!(future);
            loop {
                let changed = self.control.changed.notified();
                tokio::pin!(changed);
                changed.as_mut().enable();
                if !interrupted && self.control.has_interrupt(&self.agent_id) {
                    interrupted = true;
                    stream_cancel.cancel();
                }
                tokio::select! {
                    result = &mut future => break result,
                    event = wire_rx.recv() => { if let Some(event) = event { capture(event)?; } },
                    _ = &mut changed => {},
                }
            }
        };
        drop(wire_tx);
        while let Some(event) = wire_rx.recv().await {
            capture(event)?;
        }
        // Behind the call's last delta on the same stream.
        let _ = tx.send(EngineEvent::ReplyEnd);
        if interrupted && !cancel.is_cancelled() {
            return Ok(Ok(model::Completion {
                text,
                status: CompletionStatus::Cancelled,
                stop_reason: "interrupted".into(),
                ..Default::default()
            }));
        }
        Ok(result)
    }
    fn model_event(
        &self,
        event: EngineEvent,
        model: &model::Model,
        tx: &EventSender,
    ) -> Result<(), EngineError> {
        if let EngineEvent::Context { meter } = &event
            && self.agent_id == "root"
        {
            *self.control.meter.lock().unwrap() = meter.clone();
        }
        let mut reported = None;
        if let EngineEvent::Usage { usage } = &event {
            self.control.commit(
                &usage.agent_id,
                HistoryEvent::Usage {
                    usage: usage.clone(),
                },
            )?;
            // Author usage is authoritative immediately, including on the final
            // response. Auxiliary calls and failed attempts do not replace it.
            if usage.kind == "agent"
                && usage.agent_id == self.agent_id
                && usage.model == model.id()
                && !usage.partial
            {
                // The provider's own reported window wins when it sent one;
                // otherwise the learned-first rule (learned ceiling, stamp or
                // Control, over the configured window), never the configured
                // window before the learned one.
                let context = if let Some(used) = usage.context_used {
                    if model.command_latest() && usage.context_window.is_none() {
                        None
                    } else {
                        Some((
                            used,
                            usage
                                .context_window
                                .or_else(|| self.control.effective_window_for(model)),
                        ))
                    }
                } else if !model.command_latest() {
                    usage.tokens.input_tokens.map(|input| {
                        (
                            input.saturating_add(usage.tokens.output_tokens.unwrap_or(0)),
                            usage
                                .context_window
                                .or_else(|| self.control.effective_window_for(model)),
                        )
                    })
                } else {
                    None
                };
                if let Some((used, window)) = context {
                    let output = model.output_reservation();
                    let meter = ContextMeter {
                        used,
                        window,
                        output_reservation: output,
                        source: "provider".into(),
                        warning: window.is_some_and(|w| {
                            used.saturating_add(output) >= w.saturating_mul(9) / 10
                        }),
                    };
                    if self.agent_id == "root" {
                        *self.control.meter.lock().unwrap() = meter.clone();
                    }
                    reported = Some(meter);
                }
            }
        }
        let _ = tx.send(event);
        if let Some(meter) = reported {
            let _ = tx.send(EngineEvent::Context { meter });
        }
        Ok(())
    }
    fn model_reminder(&self, model: &model::Model) -> Result<(), EngineError> {
        let Some(steering) = self
            .context_state
            .frozen
            .as_ref()
            .and_then(|c| c.steering(&model.id()))
        else {
            return Ok(());
        };
        let Some(text) = &steering.reminder else {
            return Ok(());
        };
        let turn = {
            let j = self.control.journal.lock().unwrap();
            let count = j.model_turns.get(&self.agent_id).copied().unwrap_or(0);
            let previous = j
                .model_reminders
                .get(&(self.agent_id.clone(), model.id()))
                .copied()
                .unwrap_or(0);
            (count >= previous.saturating_add(steering.reminder_turns.max(1))).then_some(count)
        };
        if let Some(turn) = turn {
            self.control.commit(
                &self.agent_id,
                HistoryEvent::SystemReminder {
                    text: format!("Model reminder: {text}"),
                },
            )?;
            self.control.commit(
                &self.agent_id,
                HistoryEvent::ModelReminder {
                    model: model.id(),
                    turn,
                },
            )?;
        }
        Ok(())
    }
    fn context_used(&self, estimate: u64) -> (u64, &'static str) {
        if let Some((input, previous)) = self.anchor {
            (
                (input as i128 + estimate as i128 - previous as i128).max(0) as u64,
                "provider+tokenizer",
            )
        } else {
            (estimate, "tokenizer")
        }
    }
    fn meter(
        &self,
        request: &model::PreparedRequest,
        model: &model::Model,
    ) -> Result<(), EngineError> {
        if model.command_latest() {
            let history = self.history();
            let usage = history.iter().rev().find_map(|h| match h {
                HistoryEvent::Usage { usage }
                    if usage.model == model.id() && usage.kind == "agent" =>
                {
                    Some(usage)
                }
                _ => None,
            });
            let reported = usage.and_then(|u| u.context_used.zip(u.context_window));
            let reported = match reported {
                Some(pair) => Some(pair),
                None => usage
                    .and_then(|u| u.context_used)
                    .and_then(|u| self.control.effective_window_for(model).map(|w| (u, w))),
            };
            let meter = ContextMeter {
                used: reported.map_or(0, |(u, _)| u),
                window: reported.map(|(_, w)| w),
                output_reservation: model.output_reservation(),
                source: if reported.is_some() {
                    "provider"
                } else {
                    "unknown"
                }
                .into(),
                warning: reported.is_some_and(|(u, w)| u >= w.saturating_mul(9) / 10),
            };
            if self.agent_id == "root" {
                *self.control.meter.lock().unwrap() = meter.clone();
            }
            self.control
                .emit_for(&self.agent_id, EngineEvent::Context { meter });
            return Ok(());
        }
        let (used, source) = self.context_used(request.input_estimate);
        let output = model.output_reservation();
        let window = self.control.effective_window_for(model);
        let meter = ContextMeter {
            used,
            window,
            output_reservation: output,
            source: source.into(),
            warning: window.is_some_and(|w| used.saturating_add(output) >= w * 9 / 10),
        };
        if self.agent_id == "root" {
            *self.control.meter.lock().unwrap() = meter.clone();
        }
        self.control
            .emit_for(&self.agent_id, EngineEvent::Context { meter });
        if window.is_some_and(|window| used.saturating_add(output) >= window) {
            return Err(EngineError {
                kind: ErrorKind::ContextOverflow,
                message:
                    "context limit reached; use /compact, fork, a larger model, or a new session"
                        .into(),
                retryable: false,
                retry_after_secs: None,
                context_limit: None,
            });
        }
        Ok(())
    }
}
/// A turn that cannot start, and why.
fn refused(error: EngineError) -> mpsc::UnboundedReceiver<EngineEvent> {
    let (tx, rx) = mpsc::unbounded_channel();
    let _ = tx.send(EngineEvent::Error { error });
    let _ = tx.send(EngineEvent::TurnEnd {
        stop_reason: "error".into(),
    });
    rx
}
async fn run(
    state: &mut State,
    prompt: Option<(String, Vec<Attachment>)>,
    tx: &EventSender,
    cancel: &CancellationToken,
    barrier: Arc<CommitBarrier>,
) -> Result<String, EngineError> {
    let _skills_guard =
        skill_commands::RunGuard::new(state.control.clone(), state.agent_id.clone());
    state.control.check_owner()?;
    // Admit genuinely new root turns into the current goal generation once at turn start.
    // Child turns keep the generation captured at launch, and inner-loop config reloads
    // never advance a stale epoch.
    if state.agent_id == "root" {
        state.heartbeat_epoch = state.control.heartbeat_epoch();
    }
    *state.guidance_turn.lock().unwrap() = guidance_selector::Turn::default();
    state.control.agent_status(&state.agent_id, "running")?;
    state.pair_interrupted_calls()?;
    state.deliver_queue(state.agent_id != "root")?;
    // A fresh turn starts a new stretch: root owes no update for tools run in
    // an earlier turn, and the once-per-turn notice is spent.
    state.context_state.silent_tool_rounds = 0;
    state.context_state.silent_reminded = false;
    state.context_state.turn_notice_sent = false;
    // A local command the user ran reads before their next prompt.
    state.drain_local_commands()?;
    if let Some((prompt, attachments)) = prompt {
        // A child's prompt is its parent's; the engine frames its own as notices.
        if state.agent_id == "root" {
            state.control.user_message("root", prompt, attachments)?;
            state.control.user_spoke();
        } else {
            let input = prompt.clone();
            let envelope = state.control.commit(
                &state.agent_id,
                HistoryEvent::User {
                    text: prompt,
                    attachments,
                },
            )?;
            state.control.queue_skill_selection(
                &state.agent_id,
                &envelope.id,
                "task",
                &input,
                envelope.sequence,
            );
        }
    } else {
        state.drain_mailbox()?;
    }
    state.reload()?;
    if state.agent_id == "root"
        && let Some((harness_name, harness_model)) = state.control.active_root_harness_model()
    {
        // Drain any pending root mailbox items (e.g. heartbeats or child reports)
        // before running the external root turn so they are consumed cleanly and do
        // not trigger a spurious follow-up `"Continue."` mail turn.
        state.drain_mailbox()?;
        // Create a fresh per-call event relay inside `native_launcher` instead of
        // capturing the root turn's `tx`, so keeping `EngineHarnessCallbacks` alive
        // across root turns never blocks `Session::launch`'s `relay.await` on `TurnEnd`.
        let native_launcher: tree::harness::NativeChildSpawner =
            Arc::new(move |child_state, child_args, call_id, child_cancel| {
                Box::pin(async move {
                    let (child_tx, mut child_rx) = mpsc::unbounded_channel();
                    let emit_ctrl = child_state.control.clone();
                    let fwd = tokio::spawn(async move {
                        while let Some(ev) = child_rx.recv().await {
                            emit_ctrl.emit(ev);
                        }
                    });
                    let call = ToolCall {
                        id: call_id,
                        name: "task".into(),
                        arguments: child_args,
                        complete: true,
                    };
                    let res = tree::execute(
                        &child_state,
                        &call,
                        &child_cancel,
                        Arc::new(CommitBarrier::default()),
                        &child_tx,
                        None,
                    )
                    .await;
                    drop(child_tx);
                    let _ = fwd.await;
                    res
                })
            });
        return tree::harness_root::run_root_harness_turn(
            state,
            harness_name,
            harness_model,
            native_launcher,
            cancel,
            barrier,
        )
        .await;
    }
    state.await_model(cancel).await?;
    state.start_skill_selection(cancel)?;
    if state.agent_id == "root"
        && !state
            .control
            .journal
            .lock()
            .unwrap()
            .subscriptions
            .contains_key("root")
    {
        let paths = state.config.lock().unwrap().config().subscribe.clone();
        if !paths.is_empty() {
            state.control.set_subscriptions("root", &paths)?;
        }
    }
    state
        .control
        .project_reviewer_guidance(&state.cwd, cancel)
        .await?;
    let _run_slot = if state.agent_id == "root" {
        Some(state.control.scheduler.register(
            state.agent_id.clone(),
            state.agent_id.clone(),
            scheduler::Target::model(&state.model()?),
            None,
        ))
    } else {
        None
    };
    state.boundary_notices()?;
    state.control.commit(
        &state.agent_id,
        HistoryEvent::SystemReminder {
            text: state.control.scope_context_snapshot(&state.agent_id),
        },
    )?;
    if state.agent_id == "root" {
        for request in state
            .control
            .journal
            .lock()
            .unwrap()
            .scope_requests
            .values()
            .filter(|r| matches!(r.status.as_str(), "pending" | "applying"))
            .cloned()
            .collect::<Vec<_>>()
        {
            state
                .control
                .emit(EngineEvent::ScopeRequestUpdate { request });
        }

        for question in state
            .control
            .journal
            .lock()
            .unwrap()
            .questions
            .values()
            .filter(|q| q.answer.is_none() && q.recipient.is_none())
            .cloned()
            .collect::<Vec<_>>()
        {
            state.control.emit(EngineEvent::Question { question });
        }
    }
    let mut definitions = state.definitions();
    let mut guard = loop_guard::LoopGuard::new(&definitions);
    let mut unknown_tools = repair::UnknownTools::default();
    let mut invalid_arguments = repair::InvalidArguments::default();
    // Native thinking configuration must stay fixed across one assistant tool-use turn.
    state.active_model = None;
    let mut turn_model = state.model()?;
    let primary_model = turn_model.clone();
    let fallback_refs = turn_model.config.fallback.clone();
    let mut billing_providers = std::collections::BTreeSet::new();
    let mut fallback_tried = std::collections::BTreeSet::from([turn_model.id()]);
    let mut finish_warned = false;
    let mut criteria_warned = false;
    let mut empty_report_warned = false;
    let mut final_turn = false;
    let mut recovery = media_budget::Recovery::default();
    loop {
        if !final_turn && state.control.is_finalizing(&state.agent_id) {
            state
                .control
                .finalize_boundary(&state.agent_id, cancel)
                .await?;
            final_turn = true;
        }
        if !final_turn && state.control.roadblock_stops(&state.agent_id) {
            return Ok("roadblocked".into());
        }
        if state.agent_id == "root" && state.control.goal_limits()? {
            return Ok("goal-paused".into());
        }
        if cancel.is_cancelled() {
            return Err(EngineError::cancelled());
        }
        if !final_turn && state.control.discussing(&state.agent_id) {
            state.control.scheduler.park(&state.agent_id);
            if state.agent_id == "root" {
                return Ok("discuss".into());
            }
            state.control.agent_status(&state.agent_id, "waiting")?;
            loop {
                let changed = state.control.changed.notified();
                tokio::pin!(changed);
                changed.as_mut().enable();
                if !state.control.discussing(&state.agent_id) {
                    break;
                }
                tokio::select! { _ = &mut changed => {}, _ = cancel.cancelled() => return Err(EngineError::cancelled()) }
            }
            state.control.scheduler.wake(&state.agent_id);
        }
        state.reload()?;
        exclusive::check_mode(
            &state.model_settings(),
            state
                .model_settings()
                .mode
                .unwrap_or(state.store.config().permissions.mode),
        )?;
        if exclusive::check_model(&state.model_settings(), &turn_model).is_err() {
            state.active_model = None;
            turn_model = state.model()?;
            state
                .control
                .scheduler
                .retarget(&state.agent_id, scheduler::Target::model(&turn_model));
        }
        state
            .control
            .acquire_boundary(&state.agent_id, cancel)
            .await?;
        if !final_turn && state.control.discussing(&state.agent_id) {
            continue;
        }
        if exclusive::check_model(&state.model_settings(), &turn_model).is_err() {
            state.active_model = None;
            turn_model = state.model()?;
            state
                .control
                .scheduler
                .retarget(&state.agent_id, scheduler::Target::model(&turn_model));
            continue;
        }
        state.boundary_notices()?;
        state.model_reminder(&turn_model)?;
        state.control.scope_turn_serviced(&state.agent_id);
        state.drain_mailbox()?;
        state.start_skill_selection(cancel)?;
        if state.wait_skill_selection(cancel).await? {
            continue;
        }
        let provider = state
            .store
            .provider(&turn_model.provider_id)
            .ok_or_else(|| EngineError::bad("active provider was removed"))?
            .with_caching(turn_model.caching());
        let mut config = turn_model.config.clone();
        let steering = state
            .context_state
            .frozen
            .as_ref()
            .and_then(|c| c.steering(&turn_model.id()));
        config.model_prompt = steering.and_then(|s| s.prompt.clone());
        config.model_reminder = steering.and_then(|s| s.reminder.clone());
        config.model_reminder_turns = steering.map(|s| s.reminder_turns);
        config.kind = Some(turn_model.wire());
        config.reasoning.default = turn_model.effort.clone();
        let mut model = model::Model::new(
            turn_model.provider_id.clone(),
            turn_model.model_id.clone(),
            provider,
            config,
            None,
        )?;
        // This copy is built without ModelSource::build, so it would carry no
        // provider-stated ceiling: budget_full and the usage meter would judge
        // against the configured window while the session's model carries the
        // learned one. Stamp it from the turn model, then from Control for a
        // ceiling learned since that model was built.
        if let Some(limit) = turn_model.learned_ceiling() {
            model.learn_ceiling(limit);
        }
        if let Some(limit) = state.control.learned_window(&model.id()) {
            model.learn_ceiling(limit);
        }
        let requested_focus = state.compact_request.lock().unwrap().take();
        if let Some(focus) = requested_focus {
            Box::pin(compact(state, focus, false, tx, cancel)).await?;
        }
        state.apply_releases()?;
        Box::pin(state.read_for(&model, cancel)).await?;
        definitions = state.definitions();
        let revision = state.control.request_limits.revision(&model.id());
        let mut request = state.prepare(&model, &definitions, &state.history())?;
        if state.fit_media_budget(&model, &request)? {
            request = state.prepare(&model, &definitions, &state.history())?;
        }
        if state.agent_id != "root" && !model.command_latest() {
            let threshold = state
                .model_settings()
                .compact_at
                .get(&format!("{}/{}", model.provider_id, model.model_id))
                .copied()
                .or(model.config.compact_at)
                .unwrap_or(0.8);
            let used = state.context_used(request.input_estimate).0;
            let ratio = state
                .control
                .effective_window_for(&model)
                .map(|w| used as f64 / w.max(1) as f64)
                .unwrap_or(0.0);
            // Learned-first, like the ratio: a provider-stated ceiling the
            // copy does not carry must still hold the budget check.
            let budget_full = state
                .control
                .effective_window_for(&model)
                .is_some_and(|w| used.saturating_add(model.output_reservation()) >= w);
            if (ratio >= threshold || budget_full)
                && state.compacted_estimate.is_none_or(|previous| {
                    request.input_estimate
                        > previous.saturating_add(
                            state
                                .control
                                .effective_window_for(&model)
                                .unwrap_or(5120)
                                .saturating_div(20)
                                .max(256),
                        )
                })
            {
                Box::pin(compact(state, None, false, tx, cancel)).await?;
                definitions = state.definitions();
                request = state.prepare(&model, &definitions, &state.history())?;
            }
        }
        // Estimates above may compact; publish completed selections only once the
        // latest delivered message and the final pre-request context are in place.
        if state.commit_skill_selection(cancel)? {
            request = state.prepare(&model, &definitions, &state.history())?;
        }
        if state.budget_notice(&request, &model)? {
            request = state.prepare(&model, &definitions, &state.history())?;
        }
        let mut fits = state.meter(&request, &model);
        if fits.is_ok() && state.suggest_root_compaction(&model)? {
            request = state.prepare(&model, &definitions, &state.history())?;
            fits = state.meter(&request, &model);
        }
        if let Err(error) = fits {
            recovery = state.recover_overflow(recovery, &error, &model, &request, &revision)?;
            if recovery == media_budget::Recovery::Compacted {
                compact_overflow(state, &error, tx, cancel).await?;
            }
            continue;
        }
        if final_turn {
            request.disable_tools()?;
        }
        request.fallback_ready = fallback_refs.iter().any(|id| {
            !fallback_tried.contains(id) && state.control.model_allowed(&state.agent_id, id)
        });
        {
            let history = state.history();
            let checkpoint = model::ChildRequest {
                provider_id: model.provider_id.clone(),
                primary_config: primary_model.config.clone(),
                primary_effort: primary_model.effort.clone(),
                primary_caching: primary_model.caching(),
                request: request.clone(),
                system: state.prompt(Some(&model)),
                compacted_estimate: state.compacted_estimate,
                warned_context: state.warned_context,
                config: model.config.clone(),
                effort: model.effort.clone(),
                caching: model.caching(),
                history_len: history.len(),
                history_hash: model::history_hash(&history),
                context: state.control.journal.lock().unwrap().contexts[&state.agent_id],
            };
            state.control.commit(
                &state.agent_id,
                HistoryEvent::AgentRequest {
                    checkpoint: Box::new(checkpoint.clone()),
                },
            )?;
            if state.agent_id != "root" {
                state.child_profile = Some(checkpoint);
            } else {
                *state.control.last_root_request.lock().unwrap() =
                    Some((model.clone(), request.clone()));
            }
        }
        state.continuing = false;
        let mut completion = match state.stream_model(&model, &request, tx, cancel).await {
            Ok(c) => c,
            Err(error)
                if !cancel.is_cancelled()
                    && matches!(
                        error.kind,
                        ErrorKind::Network | ErrorKind::Unavailable | ErrorKind::Billing
                    ) =>
            {
                if error.kind == ErrorKind::Billing {
                    billing_providers.insert(model.provider_id.clone());
                }
                let mut selected = None;
                for id in &fallback_refs {
                    if !state.control.model_allowed(&state.agent_id, id) {
                        continue;
                    }
                    if id
                        .split_once('/')
                        .is_some_and(|(p, _)| billing_providers.contains(p))
                    {
                        fallback_tried.insert(id.clone());
                        continue;
                    }
                    if fallback_tried.contains(id) {
                        continue;
                    }
                    if error.kind == ErrorKind::Billing
                        && id
                            .split_once('/')
                            .is_some_and(|(p, _)| p == model.provider_id)
                    {
                        continue;
                    }
                    fallback_tried.insert(id.clone());
                    let mut settings = state.model_settings();
                    settings.model = Some(id.clone());
                    settings.effort = None;
                    let Ok(candidate) = build_model_with(&state.store, &settings, &state.control)
                    else {
                        continue;
                    };
                    if exclusive::check_model(&settings, &candidate).is_err()
                        || candidate.id() == model.id()
                    {
                        continue;
                    }
                    if !candidate
                        .config
                        .capabilities
                        .output
                        .contains(&code_config::Modality::Text)
                    {
                        continue;
                    }
                    let (reports, read) = Box::pin(state.reports_for(&candidate, cancel)).await;
                    if cancel.is_cancelled() {
                        return Err(EngineError::cancelled());
                    }
                    if read.is_err() {
                        continue;
                    }
                    let mut history = state.history();
                    drop_media(&mut history, &reports);
                    let assets = state.control.journal.lock().unwrap().dir.join("assets");
                    if attachments::validate(
                        &candidate.config.capabilities,
                        &history,
                        Some(&assets),
                    )
                    .is_err()
                    {
                        continue;
                    }
                    state.freeze_tool_model(&candidate)?;
                    let defs = state
                        .context_state
                        .frozen
                        .as_ref()
                        .and_then(|c| c.native_tools(id))
                        .cloned()
                        .unwrap_or_else(|| state.definitions());
                    let Ok(preview) = state.prepare(&candidate, &defs, &history) else {
                        continue;
                    };
                    if candidate.effective_window().is_some_and(|w| {
                        preview
                            .input_estimate
                            .saturating_add(candidate.config.max_output_tokens.unwrap_or(8192))
                            >= w
                    }) {
                        continue;
                    }
                    // Only for the model that needs them.
                    if !reports.is_empty() {
                        state.drop_for_reports(reports)?;
                    }
                    selected = Some(candidate);
                    break;
                }
                let Some(next) = selected else {
                    // No usable backup remains: pure connectivity loss still reconnects.
                    if error.kind == ErrorKind::Network && request.fallback_ready {
                        fallback_tried.extend(fallback_refs.iter().cloned());
                        continue;
                    }
                    return Err(error);
                };
                let from = model.id();
                let to = next.id();
                let reason = error.message;
                state.control.commit(
                    &state.agent_id,
                    HistoryEvent::ModelSwitch {
                        from: from.clone(),
                        to: to.clone(),
                        reason: reason.clone(),
                    },
                )?;
                state.control.emit_for(
                    &state.agent_id,
                    EngineEvent::ModelSwitched { from, to, reason },
                );
                state
                    .control
                    .emit_for(&state.agent_id, EngineEvent::StreamReset { attempt: 0 });
                state.active_model = Some(next.clone());
                turn_model = next;
                state.anchor = None;
                state.continuing = false;
                continue;
            }
            Err(error) if !cancel.is_cancelled() && error.kind == ErrorKind::ContextOverflow => {
                recovery = state.recover_overflow(recovery, &error, &model, &request, &revision)?;
                if recovery == media_budget::Recovery::Compacted {
                    compact_overflow(state, &error, tx, cancel).await?;
                }
                continue;
            }
            Err(error) => return Err(error),
        };
        recovery = Default::default();
        if completion.stop_reason == "interrupted" {
            if !completion.text.is_empty() {
                state.control.commit(
                    &state.agent_id,
                    HistoryEvent::Assistant {
                        text: completion.text.clone(),
                        reasoning: vec![],
                        tool_calls: vec![],
                        replay: None,
                        status: CompletionStatus::Cancelled,
                        native_reason: "interrupted".into(),
                    },
                )?;
            }
            state.control.emit_for(
                &state.agent_id,
                EngineEvent::PartialCompletion {
                    status: CompletionStatus::Cancelled,
                    native_reason: "interrupted".into(),
                    text: completion.text,
                },
            );
            continue;
        }
        state
            .control
            .journal
            .lock()
            .unwrap()
            .activities
            .entry(state.agent_id.clone())
            .and_modify(|a| a.1 = Some(completion.call_id.clone()));
        if state.agent_id == "root" {
            state.control.journal.lock().unwrap().attempt_id = Some(completion.call_id.clone());
        }
        if let Some(input) = completion
            .tokens
            .input_tokens
            .filter(|_| !model.command_latest())
        {
            state.anchor = Some((input, request.input_estimate));
        }
        if model.wire() == code_config::ProviderType::Command
            && completion.status == CompletionStatus::Cancelled
        {
            state.control.commit(
                &state.agent_id,
                HistoryEvent::Assistant {
                    text: completion.text.clone(),
                    reasoning: completion.reasoning,
                    tool_calls: vec![],
                    replay: None,
                    status: CompletionStatus::Cancelled,
                    native_reason: "cancelled".into(),
                },
            )?;
            state.control.emit_for(
                &state.agent_id,
                EngineEvent::PartialCompletion {
                    status: CompletionStatus::Cancelled,
                    native_reason: "cancelled".into(),
                    text: completion.text,
                },
            );
            return Err(EngineError::cancelled());
        }
        // A closed malformed call still gets an error result. Repair shape before
        // examining arguments; stream closure is independent of JSON validity.
        for call in &mut completion.tool_calls {
            let _ = repair::repair(call, &request.offered_tools);
        }
        if matches!(
            completion.status,
            CompletionStatus::OutputLimit | CompletionStatus::Paused
        ) {
            let had_calls = !completion.tool_calls.is_empty();
            let paused = completion.status == CompletionStatus::Paused;
            state.control.commit(
                &state.agent_id,
                HistoryEvent::Assistant {
                    text: completion.text.clone(),
                    reasoning: completion.reasoning,
                    tool_calls: vec![],
                    replay: if paused && !had_calls {
                        completion.replay
                    } else {
                        None
                    },
                    status: completion.status.clone(),
                    native_reason: completion.stop_reason.clone(),
                },
            )?;
            state.control.emit_for(
                &state.agent_id,
                EngineEvent::PartialCompletion {
                    status: completion.status,
                    native_reason: completion.stop_reason,
                    text: completion.text,
                },
            );
            let notice = if paused {
                "The provider paused this turn. Continue from where you stopped."
            } else if had_calls {
                "Your output was truncated inside a tool call. No tools from that reply were executed. Re-issue the call with smaller arguments; split large writes into smaller edits."
            } else {
                "Your output was truncated. The partial text is saved. Continue from where you stopped without repeating it."
            };
            state.control.commit(
                &state.agent_id,
                HistoryEvent::SystemReminder {
                    text: notice.into(),
                },
            )?;
            // A response without calls starts the count again.
            if !had_calls {
                invalid_arguments.clear();
            }
            continue;
        }
        if !completion.status.executable() && !completion.tool_calls.is_empty() {
            state.control.emit_for(
                &state.agent_id,
                EngineEvent::PartialCompletion {
                    status: completion.status.clone(),
                    native_reason: completion.stop_reason.clone(),
                    text: completion.text,
                },
            );
            return Err(EngineError::bad(
                "non-executable reply contained tool calls; no calls committed or executed",
            ));
        }
        if !completion.status.executable()
            && !matches!(
                completion.status,
                CompletionStatus::Refusal | CompletionStatus::Filtered
            )
        {
            state.control.emit_for(
                &state.agent_id,
                EngineEvent::PartialCompletion {
                    status: completion.status.clone(),
                    native_reason: completion.stop_reason.clone(),
                    text: completion.text,
                },
            );
            return Err(EngineError::bad(format!(
                "model completion {} ({}); no tool calls executed or assistant history committed",
                completion.status.as_str(),
                completion.stop_reason
            )));
        }
        if !final_turn
            && completion.tool_calls.is_empty()
            && model.config.text_tool_recovery
            && completion.status.executable()
            && let Some(calls) = text_recovery::recover(&completion.text, &request.offered_tools)
        {
            completion.tool_calls.extend(calls);
            completion.replay = None;
        }
        let reasoning = completion
            .reasoning
            .iter()
            .map(|r| r.text.as_str())
            .collect::<String>();
        if let Some(text) = text_recovery::rescue(
            &completion.text,
            &reasoning,
            completion.tool_calls.is_empty(),
        ) {
            completion.text = text.clone();
            completion.replay = None;
            // The surfaced answer is a reply of its own, finished at once.
            let _ = tx.send(EngineEvent::Text { delta: text });
            let _ = tx.send(EngineEvent::ReplyEnd);
        }
        for call in &mut completion.tool_calls {
            let _ = repair::repair(call, &request.offered_tools);
        }
        let mut calls = completion.tool_calls.clone();
        {
            let names = state.tool_names();
            // A response's tasks are one independent batch. Start it at the
            // first task, including tasks separated by other calls.
            if let Some(first) = calls
                .iter()
                .position(|call| names.canonical(&call.name) == "task")
            {
                let (batch, rest): (Vec<_>, Vec<_>) = calls
                    .drain(first..)
                    .partition(|call| names.canonical(&call.name) == "task");
                calls.extend(batch);
                calls.extend(rest);
            }
        }
        let assistant_index = state
            .history()
            .iter()
            .filter(|e| matches!(e, HistoryEvent::Assistant { .. }))
            .count();
        let thinking = prior_thinking::substitute(
            state.control.clone(),
            state.store.clone(),
            model.config.clone(),
            state.agent_id.clone(),
            assistant_index,
            completion.tool_calls.first().map(|c| c.id.clone()),
            completion.reasoning.clone(),
            cancel.clone(),
        );
        let empty_final = completion.text.trim().is_empty();
        let status = completion.status.clone();
        if state.agent_id == "root" {
            state
                .context_state
                .note_completion(empty_final, !completion.tool_calls.is_empty());
        }
        state.control.commit(
            &state.agent_id,
            HistoryEvent::Assistant {
                text: completion.text,
                reasoning: completion.reasoning,
                tool_calls: completion.tool_calls,
                replay: completion.replay,
                status: status.clone(),
                native_reason: completion.stop_reason,
            },
        )?;
        for call in &calls {
            state.control.commit(
                &state.agent_id,
                HistoryEvent::ToolCall { call: call.clone() },
            )?;
        }
        // A finalizing agent gets its final report turn instead.
        let offered = &request.offered_tools;
        let stopped = unknown_tools
            .check(&calls, |call| {
                offered.iter().any(|tool| tool.name == call.name)
            })
            .or_else(|| {
                invalid_arguments.check(&calls, |call| {
                    let mut call = call.clone();
                    match repair::repair(&mut call, offered) {
                        _ if !offered.iter().any(|tool| tool.name == call.name) => {
                            repair::Checked::Unknown
                        }
                        // Its arguments may be cut short.
                        _ if !call.complete => repair::Checked::Unclosed,
                        Ok(()) => repair::Checked::Runs,
                        Err(why) => repair::Checked::Invalid(why),
                    }
                })
            })
            .filter(|_| !state.control.is_finalizing(&state.agent_id));
        if final_turn {
            thinking.await?;
            for call in &calls {
                state.control.commit(
                    &state.agent_id,
                    HistoryEvent::ToolResult {
                        id: call.id.clone(),
                        name: call.name.clone(),
                        output:
                            "Tools are disabled during the final report turn; no call was executed."
                                .into(),
                        is_error: true,
                        details: Default::default(),
                    },
                )?;
            }
            return Ok("finalized".into());
        }
        if calls.is_empty() {
            thinking.await?;
            if state.control.is_finalizing(&state.agent_id) {
                continue;
            }
            if state.agent_id != "root"
                && status.executable()
                && empty_final
                && !empty_report_warned
            {
                empty_report_warned = true;
                let facts = tools::cap(&progress::facts(&state.control, &state.agent_id));
                state.control.commit(&state.agent_id, HistoryEvent::SystemReminder { text: format!("Your final report was empty. Provide a concise report to your parent: completed work, evidence, remaining work and blockers. If nothing was completed, say why. Do not repeat completed actions. Journal facts:\n{facts}") })?;
                continue;
            }
            let contract = state.control.contract(&state.agent_id);
            if state.agent_id != "root"
                && !criteria_warned
                && contract
                    .completion_criteria()
                    .any(|c| c.owner != "self" && c.status == "open" && c.override_note.is_none())
            {
                criteria_warned = true;
                state.control.commit(&state.agent_id,HistoryEvent::SystemReminder{text:"Before finishing: owned acceptance/findings criteria remain unmet. Record evidence with criteria.met, propose needed changes, or raise criteria.roadblock. If you finish now, your report will mark those criteria unmet.".into()})?;
                continue;
            }
            let running = state.control.running_owned(&state.agent_id);
            if state.agent_id != "root" && !running.is_empty() && !finish_warned {
                finish_warned = true;
                state.control.commit(&state.agent_id, HistoryEvent::SystemReminder { text: format!("Before finishing: you own running background jobs {}. Wait with jobs wait, kill them, or finish and they will be killed with you.", serde_json::to_string(&running).unwrap()) })?;
                continue;
            }
            if state.control.has_mail(&state.agent_id)
                || state.control.has_queued(&state.agent_id, false)
            {
                continue;
            }
            return Ok(status.as_str().into());
        }
        let stop = stopped.as_deref();
        let tool_execution = async {
            let mut index = 0;
            while index < calls.len() {
                let start = index;
                let names = state.tool_names();
                let parallel = |call: &ToolCall| {
                    let canonical = ToolCall {
                        name: names.canonical(&call.name).into(),
                        ..call.clone()
                    };
                    canonical.name == "task" || ToolBox::parallel(&canonical)
                };
                if parallel(&calls[index]) {
                    while index < calls.len() && parallel(&calls[index]) {
                        index += 1;
                    }
                } else {
                    index += 1;
                }
                let mut pending = vec![];
                for call in &mut calls[start..index] {
                    let failure = state.control.is_finalizing(&state.agent_id)
                        .then(|| "Subtree finalization requested; no new tool calls may start".into())
                        .or_else(|| repair::repair(call, &request.offered_tools).err())
                        .or_else(|| (!call.complete).then(|| "Tool call was not closed by the provider. Re-issue it with complete, smaller arguments.".into()))
                        .or_else(|| guard.check(call));
                    if failure
                        .as_ref()
                        .is_some_and(|s| s.starts_with("Loop blocked:"))
                    {
                        let mut history = state.history();
                        if loop_guard::collapse(&mut history, call) {
                            state.control.commit(
                                &state.agent_id,
                                HistoryEvent::HistoryReplace {
                                    history,
                                    reason: "collapse contiguous rejected identical calls".into(),
                                },
                            )?;
                        }
                    }
                    let _ = tx.send(EngineEvent::ToolStart { call: call.clone() });
                    pending.push((call.clone(), failure));
                }
                let state_ref = &*state;
                let batch = &tree::Batch::new(state_ref);
                let mut futures = FuturesOrdered::from_iter(pending.into_iter().map(|(call, failure)| {
                    let cancel = cancel.clone();
                    let barrier = barrier.clone();
                    let launch = (names.canonical(&call.name) == "task")
                        .then(tree::Launch::default);
                    batch.run(state_ref, launch.clone(), async move {
                        let finalizing = state_ref.control.is_finalizing(&state_ref.agent_id);
                        let failure = failure.or_else(|| {
                            finalizing.then(|| {
                                "Subtree finalization requested; this queued call was not started".into()
                            })
                        });
                        if let Some(output) = failure {
                            return ToolOutput {
                                details: Default::default(),
                                canonical_call: call,
                                output: if finalizing {
                                    "Tool call refused because this agent is finalizing. Write your final report without tools.".into()
                                } else if let Some(stop) = stop {
                                    format!("Tool call failed: {output}. {stop}")
                                } else {
                                    format!("Tool call failed: {output}. Correct the arguments and try again.")
                                },
                                is_error: true,
                            };
                        }
                        let mut owned;
                        let mut state = state_ref;
                        if let Some(launch) = launch {
                            owned = state.for_script(state.job_id.clone());
                            owned.script_depth = state.script_depth;
                            owned.tools = state.tools.for_launch(launch, batch.started);
                            state = &owned;
                        }
                        execute(state, call, cancel, barrier, tx).await
                    })
                }));
                let mut completed = start;
                while let Some(mut result) = futures.next().await {
                    completed += 1;
                    if completed == calls.len() {
                        result
                            .output
                            .push_str(&state.control.context_tag(&state.agent_id, &result.output));
                    }
                    let mut canonical = result.canonical_call.clone();
                    state.control.commit(
                        &state.agent_id,
                        HistoryEvent::CallUpdate {
                            call: canonical.clone(),
                            reason: "prepared/repaired canonical arguments".into(),
                        },
                    )?;
                    // Edits are reported only for text that reached the file, not for a write
                    // still waiting for its scope.
                    if !result.is_error
                        && matches!(names.canonical(&canonical.name), "write" | "edit")
                        && let Some(edit) = result.details.edits.first()
                        && tools::elision::elide(&mut canonical, &edit.path)
                    {
                        state.control.commit(
                            &state.agent_id,
                            HistoryEvent::CallUpdate {
                                call: canonical,
                                reason: "successful write/edit argument elision".into(),
                            },
                        )?;
                    }
                    let call = result.canonical_call;
                    state.control.commit(
                        &state.agent_id,
                        HistoryEvent::ToolResult {
                            details: result.details.clone(),
                            id: call.id.clone(),
                            name: call.name.clone(),
                            output: result.output.clone(),
                            is_error: result.is_error,
                        },
                    )?;
                    if !result.is_error
                        && matches!(
                            state.tool_names().canonical(&call.name),
                            "terminal" | "user_script"
                        )
                    {
                        state.control.ack_blocking_tool_result(&result.output);
                    }
                    let _ = tx.send(EngineEvent::ToolEnd {
                        details: result.details,
                        id: call.id,
                        name: call.name,
                        output: result.output,
                        is_error: result.is_error,
                    });
                }
            }
            Ok::<(), EngineError>(())
        };
        let (thinking_result, tool_result) = tokio::join!(thinking, tool_execution);
        thinking_result?;
        tool_result?;
        if cancel.is_cancelled() {
            return Err(EngineError::cancelled());
        }
        if let Some(stopped) = stopped {
            return Err(EngineError::bad(stopped));
        }
        if guard.exhausted() {
            return Err(EngineError::bad("loop guard: repeated identical calls"));
        }
    }
}
fn execute<'a>(
    state: &'a State,
    call: ToolCall,
    cancel: CancellationToken,
    barrier: Arc<CommitBarrier>,
    tx: &'a EventSender,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = ToolOutput> + Send + 'a>> {
    Box::pin(async move {
        let names = state.tool_names();
        let mut call = call;
        call.name = names.canonical(&call.name).to_owned();
        let progress = goal_controller::mutating_call(&call, &state.cwd);
        let started = std::time::Instant::now();
        let mut output = if state.script_depth == 0
            && matches!(call.name.as_str(), "shell" | "task" | "script")
            && call.arguments["background"] != true
            && !(call.name == "shell" && call.arguments["tty"] == true)
        {
            foreground::execute(state, call, cancel, barrier).await
        } else {
            execute_raw(state, call, cancel, barrier, tx).await
        };
        if output.canonical_call.name == "script" {
            for event in state.history() {
                if let HistoryEvent::ScriptCall {
                    parent_call_id: Some(parent),
                    result: Some(result),
                    ..
                } = event
                    && parent == output.canonical_call.id
                    && !result.is_error
                {
                    output.details.media.extend(result.details.media);
                }
            }
        }
        output.details.duration_ms =
            Some(started.elapsed().as_millis().min(u64::MAX as u128) as u64);
        output.canonical_call.name = names.configured(&output.canonical_call.name).to_owned();
        if progress && !output.is_error {
            state.control.goal_progress.fetch_add(1, Ordering::Relaxed);
        }
        output
    })
}
fn execute_raw<'a>(
    state: &'a State,
    call: ToolCall,
    cancel: CancellationToken,
    barrier: Arc<CommitBarrier>,
    tx: &'a EventSender,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = ToolOutput> + Send + 'a>> {
    Box::pin(async move {
        if let Err(error) = state.control.watch_reviewer_guidance(&state.cwd) {
            return ToolOutput {
                details: Default::default(),
                output: error.message,
                is_error: true,
                canonical_call: call,
            };
        }
        let check = matches!(
            call.name.as_str(),
            "shell" | "script" | "write" | "edit" | "generate"
        );
        let id = call.id.clone();
        let writing = matches!(call.name.as_str(), "write" | "edit");
        let nested_script = call.name == "script" && state.script_depth > 0;
        let mut result = execute_inner(state, call, cancel.clone(), barrier, tx).await;
        if writing && !state.tools.is_user_script() {
            guidance_selector::after_write(state, &mut result, &cancel).await;
        }
        if nested_script
            && let Ok(value) = serde_json::from_str::<serde_json::Value>(&result.output)
        {
            let notices = value["guidance"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|v| v.as_str().map(str::to_owned))
                .collect::<Vec<_>>();
            state.guidance_notices.lock().unwrap().extend(notices);
        }
        if check {
            let running = serde_json::from_str::<serde_json::Value>(&result.output)
                .ok()
                .is_some_and(|v| v["status"] == "running" && v["jobId"].is_string());
            let flag = state
                .control
                .check_reviewer_guidance(Some(&id), None, !running);
            // Keep Monty host results valid JSON, while carrying the flag to the model.
            if !flag.is_empty() {
                if let Ok(mut value) = serde_json::from_str::<serde_json::Value>(&result.output)
                    && let Some(object) = value.as_object_mut()
                {
                    object.insert("reviewerGuidanceTamper".into(), flag.trim().into());
                    result.output = value.to_string();
                } else {
                    result.output.push_str(&flag);
                }
            }
        }
        result
    })
}
fn execute_inner<'a>(
    state: &'a State,
    call: ToolCall,
    cancel: CancellationToken,
    barrier: Arc<CommitBarrier>,
    tx: &'a EventSender,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = ToolOutput> + Send + 'a>> {
    Box::pin(async move {
        let mut call = call;
        if let Err(error) = state.control.normalize_ids(&mut call) {
            return ToolOutput {
                details: Default::default(),
                output: format!("Error: {error}"),
                is_error: true,
                canonical_call: call,
            };
        }
        if state.control.flat_mode()
            && state.agent_id != "root"
            && matches!(
                call.name.as_str(),
                "task" | "agents" | "message" | "answer" | "escalate" | "models" | "report"
            )
        {
            return ToolOutput {
                details: Default::default(),
                output: "Tree controls and delegation are unavailable to flat-mode children."
                    .into(),
                is_error: true,
                canonical_call: call,
            };
        }
        let drafting = state.agent_id == "root"
            && state
                .control
                .goal_state()
                .is_some_and(|g| g.phase == "drafting");
        let draft_allowed = (matches!(
            call.name.as_str(),
            "read"
                | "read_image"
                | "read_video"
                | "open_asset"
                | "release_asset"
                | "grep"
                | "glob"
                | "history"
                | "models"
                | "script"
                | "skill"
        ) && call.arguments["background"] != true)
            || (call.name == "criteria"
                && matches!(
                    call.arguments["action"].as_str(),
                    Some("show" | "query" | "set_objective" | "add" | "step")
                ));
        let draft_allowed = draft_allowed
            || (call.name == "agents"
                && matches!(
                    call.arguments["action"].as_str(),
                    Some("list" | "show" | "ask")
                ));
        let is_queue_cancel =
            call.name == "user_queue" && call.arguments["action"].as_str() == Some("cancel");
        let is_heartbeat_stop =
            call.name == "heartbeat" && call.arguments["action"].as_str() == Some("stop");
        let is_heartbeat_list =
            call.name == "heartbeat" && call.arguments["action"].as_str() == Some("list");
        let draft_allowed = draft_allowed
            || call.name == "decisions"
            || is_queue_cancel
            || is_heartbeat_stop
            || is_heartbeat_list;
        if drafting && !draft_allowed {
            return ToolOutput { details: Default::default(),output:"Goal drafting is read-only. Allowed: read, grep, glob, history, models, criteria draft changes, and script containing those functions.".into(),is_error:true,canonical_call:call};
        }
        if state.control.roadblock_stops(&state.agent_id)
            && !(call.name == "criteria"
                && matches!(call.arguments["action"].as_str(), Some("show" | "query")))
            && !is_queue_cancel
            && !is_heartbeat_stop
        {
            return ToolOutput{ details: Default::default(),output:"Contract is roadblocked; stop and wait for the owner to pivot, stop or override.".into(),is_error:true,canonical_call:call};
        }
        if tools::media::handles(&call.name) {
            return tools::media::execute(state, call, cancel, barrier).await;
        }
        let mut variation_note = None;
        let result:Result<String,EngineError>=async{
        state.control.check_owner()?;
        if tools::web::handles(&call.name) {
            let blocked = state.blocks_network();
            let web = state.config.lock().unwrap().config().web.clone();
            return tools::web::execute(state.gate.as_ref(), state.metadata_operation(call.clone(), None), &web, blocked, &cancel)
                .await
                .map_err(|e| EngineError::bad(format!("{e:#}")));
        }
        if call.name == "generate" {
            let (session_id, assets, temp) = { let j = state.control.journal.lock().unwrap(); (j.header.id.clone(), j.dir.join("assets"), j.dir.join("tmp")) };
            let snapshot = state.config.lock().unwrap().clone();
            let generated = tools::generate::execute(tools::generate::Context {
                control: &state.control,
                gate: state.gate.as_ref(),
                barrier: &barrier,
                op: state.metadata_operation(call.clone(), None),
                snapshot,
                session_id,
                agent_id: state.agent_id.clone(),
                assets,
                temp,
                cancel: &cancel,
            })
            .await
            .map_err(|e| EngineError::bad(format!("{e:#}")))?;
            return Ok(generated.output);
        }
        let mut approved_target = None;
        if let Some((target, scope, named)) = external_metadata(state, &call)? {
            let mut operation = state.metadata_operation(call.clone(), Some(target));
            operation.cwd = scope;
            if call.name == "task" {
                operation.requested.arguments["cwd"] = serde_json::json!(named);
            }
            if let Some((revised, note)) = state
                .gate
                .revise(&operation, true, &cancel)
                .await
                .map_err(|e| EngineError::bad(e.to_string()))?
            {
                call = revised;
                variation_note = Some(note);
                let resolved = external_metadata(state, &call)?;
                let scope = resolved
                    .as_ref()
                    .map(|(_, scope, _)| scope.clone())
                    .unwrap_or_else(|| {
                        if call.name == "task" {
                            state.control.journal.lock().unwrap().header.cwd.clone()
                        } else {
                            state.cwd.clone()
                        }
                    });
                let revised_named = resolved.as_ref().map(|(_, _, named)| named.clone());
                operation =
                    state.metadata_operation(call.clone(), resolved.map(|(target, _, _)| target));
                operation.cwd = scope;
                if call.name == "task"
                    && let Some(named) = revised_named
                {
                    operation.requested.arguments["cwd"] = serde_json::json!(named);
                }
            }
            state.gate.authorize(&operation,&cancel).await.map_err(|e|EngineError::bad(e.to_string()))?;
            if let Some(path) = &operation.target {
                paths::Resolver::new(state.cwd.clone()).validate(path).map_err(|e|EngineError::bad(e.to_string()))?;
            }
            approved_target = operation.target;
        }
        let fg_notes: Vec<String> = variation_note
            .as_deref()
            .map(|note| tools::cap_at(note, 1024))
            .into_iter()
            .collect();
        state.tools.revise_foreground(&call, &fg_notes);
        match call.name.as_str(){
            "release_asset" => state.release_asset(&call.arguments),
            "terminal" => user_terminal::execute(state, &call, &cancel).await,
            "user_script" => user_terminal::script::execute(state, &call, &cancel).await,
            "user_queue" => user_terminal::queue::execute_queue(state, &call, &cancel).await,
            "heartbeat" => mail::heartbeat::execute(
                &state.control,
                &state.agent_id,
                state.heartbeat_epoch,
                &call.arguments,
                &cancel,
                &barrier,
            ),
            "skill" => skill_commands::read(state, &call.arguments, &cancel, barrier.clone(), tx).await,
            "script" => script::execute(state, &call, &cancel, barrier.clone(), tx).await,
            "history"=>{
                let target={let j=state.control.journal.lock().unwrap();call.arguments["session"].as_str().filter(|id|*id!="current"&&*id!=j.header.id).map(|id|j.dir.parent().unwrap().join(id))};
                let resolver=paths::Resolver::new(state.cwd.clone());
                let target=target.map(|path|resolver.resolve(&path.to_string_lossy())).transpose().map_err(|e|EngineError::bad(e.to_string()))?;
                if let Some(target)=&target {resolver.validate(target).map_err(|e|EngineError::bad(e.to_string()))?;}
                session_tools::history(&state.control.journal.lock().unwrap(),&state.agent_id,&call.arguments,target.as_deref()).map_err(|e|EngineError::bad(e.to_string()))
            }
            "criteria" => goal::execute(state,&call.arguments,&cancel,barrier.clone(),tx).await,
            "question" => {
                let questions = questions::parse(&call.arguments)?;
                let blocking = match call.arguments.get("wait") {
                    Some(serde_json::Value::String(wait)) if wait == "blocking" => true,
                    Some(serde_json::Value::String(wait)) if wait == "whenever" => false,
                    None => {
                        let mode = state.control.journal.lock().unwrap().settings.mode
                            .unwrap_or_else(|| state.config.lock().unwrap().config().permissions.mode);
                        mode == PermissionMode::Manual
                    },
                    _ => return Err(EngineError::bad("wait must be blocking or whenever")),
                };
                // Yolo and unattended never wait for a person: a blocking ask
                // degrades to whenever and the result says so.
                let waits = blocking && state.control.may_wait_for_person();
                let id = state.control.ask_questions(&state.agent_id, Some(call.id.clone()), questions, waits)?;
                let answer = if waits {
                    state.control.wait_question(&state.agent_id, &id, &cancel).await?
                } else {
                    None
                };
                let mut result = serde_json::json!({"questionId":id,"callId":call.id});
                if let Some(answer) = answer {
                    let answers = state.control.journal.lock().unwrap().questions.get(&id).and_then(|q|q.answers.clone());
                    result["answer"] = answer.into();
                    result["answers"] = serde_json::json!(answers);
                } else {
                    result["status"] = "pending; answer arrives at next model boundary".into();
                    if blocking {
                        result["note"] = "wait \"blocking\" was treated as \"whenever\": this session never waits for a person. Continue now with your best assumption and state that assumption in your report; the answer arrives as background mail when the user returns.".into();
                    }
                }
                Ok(result.to_string())
            },
            _=>tree::execute(state, &call, &cancel, barrier.clone(), tx, approved_target.as_deref()).await,

        }
    }.await;
        if !tree::handles(&call)
            && !matches!(
                call.name.as_str(),
                "history"
                    | "criteria"
                    | "release_asset"
                    | "skill"
                    | "question"
                    | "terminal"
                    | "user_script"
                    | "user_queue"
                    | "heartbeat"
                    | "script"
                    | "web_search"
                    | "web_fetch"
                    | "generate"
            )
        {
            return state.tools.execute(call, cancel, barrier, tx).await;
        }
        let details = ToolResultDetails {
            variation_notes: variation_note
                .into_iter()
                .map(|note| tools::cap_at(&note, 1024))
                .collect(),
            ..Default::default()
        };
        match result {
            Ok(output) => ToolOutput {
                details,
                output: if state.script_depth > 0
                    || call.name == "terminal" // bounded, and never in a file
                    || call.name == "user_script" // bounded and redacted, never in a file
                    || (call.name == "script"
                        && serde_json::from_str::<serde_json::Value>(&output)
                            .is_ok_and(|v| v["guidance"].is_array()))
                {
                    output
                } else {
                    state
                        .control
                        .retain_text(&call.id, &output)
                        .unwrap_or_else(|e| {
                            format!("{}\nArtifact retention failed: {e}", tools::cap(&output))
                        })
                },
                is_error: false,
                canonical_call: call,
            },
            Err(e) => ToolOutput {
                details: Default::default(),
                output: format!("Error: {e}"),
                is_error: true,
                canonical_call: call,
            },
        }
    })
}
fn external_metadata(
    state: &State,
    call: &ToolCall,
) -> Result<Option<(PathBuf, PathBuf, PathBuf)>, EngineError> {
    let resolver = paths::Resolver::new(state.cwd.clone());
    let raw = if call.name == "history" {
        let j = state.control.journal.lock().unwrap();
        call.arguments["session"]
            .as_str()
            .filter(|id| *id != "current" && *id != j.header.id)
            .map(|id| {
                j.dir
                    .parent()
                    .unwrap()
                    .join(id)
                    .to_string_lossy()
                    .into_owned()
            })
    } else if call.name == "task" && tree::task_continue(&call.arguments)?.is_none() {
        Some(call.arguments["cwd"].as_str().unwrap_or(".").to_owned())
    } else {
        None
    };
    let Some(raw) = raw else {
        return Ok(None);
    };
    let named = resolver
        .named(&raw)
        .map_err(|e| EngineError::bad(e.to_string()))?;
    let target = resolver
        .resolve(&raw)
        .map_err(|e| EngineError::bad(e.to_string()))?;
    let scope = if call.name == "task" {
        state.control.journal.lock().unwrap().header.cwd.clone()
    } else {
        state.cwd.clone()
    };
    // A child started in a credential-shaped directory reads its files
    // (AGENTS.md) into its prompt, so it follows the credential rule.
    if call.name == "task"
        && target.starts_with(&scope)
        && !sensitive_paths::credential_path(&target)
        && !sensitive_paths::credential_file(&named)
    {
        return Ok(None);
    }
    Ok(Some((target, scope, named)))
}
fn compaction_git_status(cwd: &std::path::Path) -> tokio::process::Command {
    let mut command = tokio::process::Command::new("git");
    command
        .args([
            "--no-optional-locks",
            "status",
            "--porcelain=v1",
            "--branch",
            "--untracked-files=normal",
        ])
        .current_dir(cwd)
        .kill_on_drop(true);
    command
}

/// Compacts because a request failed with `error`.
async fn compact_overflow(
    state: &mut State,
    error: &EngineError,
    tx: &EventSender,
    cancel: &CancellationToken,
) -> Result<(), EngineError> {
    // Boxed: its future would otherwise be part of every run's.
    match Box::pin(compact(state, None, true, tx, cancel)).await {
        Err(failure) if !cancel.is_cancelled() => {
            let why = format!("automatic compaction failed: {}", failure.message);
            Err(media_budget::overflow(error, &why))
        }
        result => result.map(|_| ()),
    }
}

/// `overflow`: a request just failed to fit, so a fork of it cannot fit either.
async fn compact(
    state: &mut State,
    focus: Option<String>,
    overflow: bool,
    tx: &EventSender,
    cancel: &CancellationToken,
) -> Result<String, EngineError> {
    state.control.check_owner()?;
    state.reload()?;
    if state.agent_id == "root"
        && let Some((harness_name, harness_model)) = state.control.active_root_harness_model()
    {
        return compaction::compact_root_harness(
            state,
            harness_name,
            harness_model,
            focus,
            tx,
            cancel,
        )
        .await;
    }
    state.await_model(cancel).await?;
    state.pair_interrupted_calls()?;
    // The user's messages wait for a turn that answers them; mail it takes gets one after.
    state.drain_local_commands()?;
    // Settings notices depend on the tools this agent knows.
    state.freeze_context()?;
    state.deliver_settings()?;
    state.drain_mail(false)?;
    let mut model = state.model()?;
    let window = state.control.effective_window_for(&model).unwrap_or(65536);
    model.reserve_output(model.output_reservation().min((window / 8).max(256)));

    state.apply_releases()?;
    // Best effort: what stays unread is named in the new context.
    let read = Box::pin(state.read_for(&model, cancel)).await;
    if cancel.is_cancelled() {
        read?;
    }
    let mut history = state.history();
    state.without_media(&mut history);
    let latest = history.iter().rposition(|e| match e {
        HistoryEvent::User {..} => true,
        HistoryEvent::SystemReminder {text} => injection::body(text).unwrap_or(text).starts_with("Latest unanswered"),
        HistoryEvent::Message {to,..} => to == &state.agent_id,
        _ => false,
    }).and_then(|i| {
        let answered = history[i+1..].iter().any(|e| matches!(e,HistoryEvent::Assistant {tool_calls,status,..} if tool_calls.is_empty() && matches!(status,CompletionStatus::EndTurn|CompletionStatus::Refusal|CompletionStatus::Filtered)));
        if answered { None } else {
            let request = match &history[i] {
            HistoryEvent::Message {from,text,..} => HistoryEvent::SystemReminder {text:format!("Latest unanswered message from {from} (continue from the summary; do not repeat completed steps): {text}")},
            HistoryEvent::User { attachments, .. } if !attachments.is_empty() => history[i].clone(),
            HistoryEvent::User { text, .. } => HistoryEvent::SystemReminder {text:format!("Latest unanswered user request (continue from the summary; do not repeat completed steps): {text}")},
            HistoryEvent::SystemReminder { text } => HistoryEvent::SystemReminder { text:injection::body(text).unwrap_or(text).to_owned() },
            event => event.clone(),
            };
            Some((i, vec![request]))
        }
    });
    // Bytes can be scarcer than tokens.
    let max_bytes = state.control.request_limits.get(&model.id());
    let mut tail_start = compaction::tail_start(&history, window / 4, max_bytes / 4);
    #[cfg(test)]
    if let Some(at) = state
        .control
        .skill_compaction_tail_start
        .lock()
        .unwrap()
        .take()
    {
        tail_start = at;
    }
    let mut focus = focus.unwrap_or_else(|| "all unfinished work".into());
    let focused = focus.clone();
    let mut shortenings = 0;
    let mut forkable = !overflow;
    state.control.agent_status(&state.agent_id, "compacting")?;
    let (summary, events, context, active_model) = loop {
        // Its older prompt contexts would win over the new one on resume.
        let mut tail = history[tail_start..].to_vec();
        tail.retain(|e| !matches!(e, HistoryEvent::PromptContext { .. }));
        // The fork reuses the provider's cache; the transcript draft is the fallback.
        let forked = if forkable {
            compaction::fork(state, &model, &history, tail_start, &focus, tx, cancel).await?
        } else {
            None
        };
        forkable &= forked.is_some();
        let brief = match forked {
            Some(brief) => brief,
            None => {
                compaction::draft(
                    state,
                    &model,
                    &history[..tail_start],
                    Some(&focus),
                    tx,
                    cancel,
                )
                .await?
            }
        };
        let facts = progress::facts(&state.control, &state.agent_id);
        let git = compaction_git_status(&state.cwd).output();
        let git = tokio::select! {
            _ = cancel.cancelled() => return Err(EngineError::cancelled()),
            result = tokio::time::timeout(std::time::Duration::from_secs(3), git) => {
                match result {
                    Ok(Ok(output)) if output.status.success() => {
                        let text = String::from_utf8_lossy(&output.stdout);
                        format!("Git: {}; dirty entries: {}", text.lines().next().unwrap_or("unknown branch"), text.lines().skip(1).count())
                    }
                    _ => "Git: unavailable (not a repository, timeout, or command error)".into(),
                }
            }
        };
        let appendix = format!("Deterministic journal appendix:\n{facts}\n{git}");
        // Keep a bounded appendix and an explicit history pointer if unusually large.
        let appendix_limit = (window / 10).max(128);
        let mut appendix_end = appendix.len();
        while model::count_tokens(&appendix.as_bytes()[..appendix_end]) > appendix_limit {
            appendix_end = appendix_end * 3 / 4;
            while !appendix.is_char_boundary(appendix_end) {
                appendix_end -= 1;
            }
        }
        let appendix = if appendix_end < appendix.len() {
            format!(
                "{}\n[Appendix abbreviated; complete facts remain in earlier context history.]\n{git}",
                &appendix[..appendix_end]
            )
        } else {
            appendix
        };
        let footer = session_tools::earlier_context_footer(
            &state.control.journal.lock().unwrap(),
            &state.agent_id,
        );
        let footer = state.control.tool_names(&state.agent_id).rewrite(&footer);
        let summary = format!("{brief}\n\n{appendix}\n\n{footer}");
        state.freeze_context()?;
        let mut context = state.context_state.frozen.as_ref().unwrap().clone();
        let id = state.model()?.id();
        let retooled = state
            .control
            .retool(&state.agent_id, Some(&id), &mut context);
        let prompt = if retooled.is_some() {
            "only the tool section of the session system prompt changed"
        } else {
            "the session system prompt is unchanged"
        };
        let mut events = vec![
            HistoryEvent::PromptContext {
                context: Box::new(context.clone()),
            },
            HistoryEvent::SystemReminder {
                text: format!(
                    "cwd: {}. {} Continue from this compacted context; {prompt}.",
                    state.cwd.display(),
                    state.control.spaces.scratch_notice()
                ),
            },
            HistoryEvent::Compaction {
                summary: summary.clone(),
            },
        ];
        events.extend(retooled);
        let contract = state.control.contract(&state.agent_id);
        events.push(HistoryEvent::Goal {
            contract: contract.clone(),
        });
        events.push(HistoryEvent::SystemReminder {
            text: format!(
                "Your current contract (authoritative after compaction): {}",
                serde_json::to_string(&contract).unwrap()
            ),
        });
        events.push(HistoryEvent::SystemReminder {
            text: state.control.decision_context(&state.agent_id),
        });
        events.push(HistoryEvent::SystemReminder {
            text: state.control.background_snapshot(&state.agent_id),
        });
        events.push(HistoryEvent::SystemReminder {
            text: state.control.scope_context_snapshot(&state.agent_id),
        });
        if let Some((at, latest)) = &latest
            && *at < tail_start
        {
            events.extend(latest.clone());
            // Only restore frames dropped with this unanswered request. Retained
            // events keep their original order, including any suggestion copies.
            events.extend(
                history[at + 1..tail_start]
                    .iter()
                    .filter(|event| matches!(event, HistoryEvent::SkillSuggestion { .. }))
                    .cloned(),
            );
        }
        let tail_len = tail.len();
        events.extend(tail);
        let mut active_model = state.model()?;
        if let Some(limit) = state.control.learned_window(&active_model.id()) {
            active_model.learn_ceiling(limit);
        }
        // Sized with the new tools, which replace the old ones only once rotated.
        let mut planner = state.for_script(None);
        planner.context_state.frozen = Some(context.clone());
        let final_request = planner.prepare(&active_model, &planner.definitions(), &events)?;
        if active_model.budget_full(final_request.input_estimate) {
            return Err(EngineError::bad(
                "compacted summary, whole-exchange tail and authoritative criteria do not fit; current context retained",
            ));
        }
        // Rejected drafts lower the limit.
        let max_bytes = state.control.request_limits.get(&model.id());
        if final_request.body.len() as u64 <= max_bytes || shortenings == 2 {
            // The limit is below what was rejected, so a little more may still do.
            break (summary, events, context, active_model);
        }
        // Again without a tail, and with a handoff that fits what else is sent.
        let mut rest = events[..events.len() - tail_len].to_vec();
        if let Some((at, latest)) = &latest
            && *at >= tail_start
        {
            rest.extend(latest.clone());
        }
        for event in &mut rest {
            if let HistoryEvent::Compaction { summary } = event {
                summary.drain(..brief.len());
            }
        }
        let fixed = planner
            .prepare(&active_model, &planner.definitions(), &rest)?
            .body
            .len() as u64;
        // The next request starts with a few notices more.
        let room = max_bytes.saturating_sub(fixed + 4096);
        if room == 0 {
            break (summary, events, context, active_model);
        }
        shortenings += 1;
        // Escapes take bytes too; the second time, ask for half.
        let bound = room * 9 / 10 / shortenings;
        tail_start = history.len();
        focus = format!("{focused}. Keep the whole handoff under {bound} bytes");
    };
    state
        .control
        .commit(&state.agent_id, HistoryEvent::Compaction { summary })?;
    let envelopes = state
        .control
        .journal
        .lock()
        .unwrap()
        .rotate(&state.agent_id, events)?;
    state.context_state.frozen = Some(context);
    for envelope in envelopes {
        state.control.emit(EngineEvent::Committed { envelope });
    }
    *state.guidance_turn.lock().unwrap() = guidance_selector::Turn::default();
    state.continuing = false;
    state.anchor = None;
    state.warned_context = false;
    state.context_state.budget_bucket = 0;
    state.context_state.external_files.clear();
    // Estimate the actual rotated history (including canonical notice wrappers)
    // with the same frozen prefix used by the next author request.
    let request = state.prepare(&active_model, &state.definitions(), &state.history())?;
    state.compacted_estimate = Some(request.input_estimate);
    state.control.agent_status(&state.agent_id, "running")?;
    state.meter(&request, &active_model)?;
    Ok("compacted".into())
}

#[cfg(test)]
mod test_support {
    pub(crate) fn session_config(mut config: serde_json::Value) -> serde_json::Value {
        // Real HOME may hold skills; session fixtures opt in to selector calls explicitly.
        if config.get("skills").is_none() {
            config["skills"] = serde_json::json!({"suggest":false});
        }
        config
    }

    #[test]
    fn skill_suggestions_are_opt_in_for_session_fixtures() {
        let (_temp, store) = store(serde_json::json!({}));
        assert!(!store.config().skills.suggest);
    }

    #[test]
    fn skill_settings_in_session_fixtures_are_preserved() {
        for skills in [
            serde_json::json!({}),
            serde_json::json!({"suggest":true,"suggestTimeoutSecs":2}),
            serde_json::json!({"suggest":false}),
        ] {
            let (_temp, store) = store(serde_json::json!({"skills":skills}));
            let saved: serde_json::Value = serde_json::from_slice(
                &std::fs::read(store.directories().config.join("config.json")).unwrap(),
            )
            .unwrap();
            assert_eq!(saved["skills"], skills);
        }
    }

    pub(crate) fn store(
        config: serde_json::Value,
    ) -> (tempfile::TempDir, code_config::ConfigStore) {
        let config = session_config(config);
        let temp = tempfile::tempdir().unwrap();
        let config_dir = temp.path().join("config");
        std::fs::create_dir_all(&config_dir).unwrap();
        std::fs::write(
            config_dir.join("config.json"),
            serde_json::to_vec(&config).unwrap(),
        )
        .unwrap();
        let store = code_config::ConfigStore::load(code_config::Directories {
            config: config_dir,
            data: temp.path().join("data"),
            cache: temp.path().join("cache"),
        })
        .unwrap();
        (temp, store)
    }

    /// Refuses everything, and keeps the paths as requested.
    #[cfg(unix)]
    #[derive(Default)]
    pub(crate) struct RefusingGate(std::sync::Mutex<Vec<String>>);
    #[cfg(unix)]
    impl RefusingGate {
        pub(crate) fn requested(&self) -> Vec<String> {
            self.0.lock().unwrap().clone()
        }
    }
    #[cfg(unix)]
    #[async_trait::async_trait]
    impl crate::tools::PermissionGate for RefusingGate {
        async fn authorize(
            &self,
            op: &crate::tools::PreparedOperation,
            _: &tokio_util::sync::CancellationToken,
        ) -> anyhow::Result<()> {
            let path = op.requested.arguments["path"].as_str();
            self.0.lock().unwrap().push(path.unwrap_or_default().into());
            anyhow::bail!("refused")
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    fn test_lsp_exe() -> String {
        std::env::current_exe()
            .unwrap()
            .to_str()
            .expect("utf-8 test binary path")
            .to_owned()
    }

    #[cfg(unix)]
    fn demo_lsp_store() -> (tempfile::TempDir, code_config::ConfigStore) {
        crate::test_support::store(serde_json::json!({
            "lsp": {"demo": {
                "command": test_lsp_exe(),
                "fileGlobs": ["*.demo"],
                "rootMarkers": []
            }}
        }))
    }

    /// A new session never walks the tree on the opening path: `lsp_servers`
    /// stays unresolved (`None`) until background detection finishes, then
    /// adopts and matches a synchronous resolve.
    #[cfg(unix)]
    #[tokio::test]
    async fn lsp_detection_finishes_after_the_session_opens() {
        use std::sync::atomic::Ordering;
        use std::time::Duration;
        let (_temp, store) = demo_lsp_store();
        let cwd = tempfile::tempdir().unwrap();
        std::fs::write(cwd.path().join("sample.demo"), "x").unwrap();
        let release = Arc::new(AtomicBool::new(false));
        let release_hook = Arc::clone(&release);
        let _hook = lsp_defaults::install_test_hook(cwd.path(), move |cancel| {
            while !release_hook.load(Ordering::Acquire) && !cancel.is_cancelled() {
                std::thread::sleep(Duration::from_millis(5));
            }
        });
        let session = Session::create(store, cwd.path().to_owned(), Default::default()).unwrap();
        // While detection is pending, settings keep `lsp_servers == None` (never Some(empty)).
        assert!(session.settings().lsp_servers.is_none());
        assert!(!session.control.lsp.available());
        release.store(true, Ordering::Release);
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        loop {
            let resolved = session
                .settings()
                .lsp_servers
                .is_some_and(|s| s.contains_key("demo"));
            if resolved {
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "background LSP detection never finished"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let expected_exe = test_lsp_exe();
        let servers = session.settings().lsp_servers.unwrap();
        let demo = &servers["demo"];
        assert_eq!(demo.command, expected_exe);
        assert_eq!(demo.file_globs, vec!["*.demo".to_string()]);
        assert!(session.control.lsp.available());
        let (language, adopted) = session
            .control
            .lsp
            .select(&serde_json::json!({}), &cwd.path().join("sample.demo"))
            .expect("detected server must route");
        assert_eq!(language, "demo");
        assert_eq!(adopted.command, expected_exe);
        // Adopting again cannot replace a settled non-empty set.
        session.control.lsp.adopt(Default::default());
        assert!(session.control.lsp.available());
        session.shutdown().await.unwrap();
    }

    /// Persisting a session while background LSP detection is still pending
    /// must keep `lspServers` unset on disk so resuming re-runs detection
    /// instead of permanently locking in an empty server map.
    #[cfg(unix)]
    #[tokio::test]
    async fn early_persistence_before_lsp_detection_finishes_reruns_on_resume() {
        use std::sync::atomic::Ordering;
        use std::time::Duration;
        let (_temp, store) = demo_lsp_store();
        let cwd = tempfile::tempdir().unwrap();
        std::fs::write(cwd.path().join("sample.demo"), "x").unwrap();
        let entered = Arc::new(AtomicBool::new(false));
        let entered_hook = Arc::clone(&entered);
        let hook = lsp_defaults::install_test_hook(cwd.path(), move |cancel| {
            entered_hook.store(true, Ordering::Release);
            while !cancel.is_cancelled() {
                std::thread::sleep(Duration::from_millis(5));
            }
        });
        let session =
            Session::create(store.clone(), cwd.path().to_owned(), Default::default()).unwrap();
        let id = session.id();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        while !entered.load(Ordering::Acquire) {
            assert!(tokio::time::Instant::now() < deadline);
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        // Trigger `ensure_persisted()` before detection finishes.
        session.rename("early persist").unwrap();
        assert!(session.settings().lsp_servers.is_none());
        session.shutdown().await.unwrap();
        // Verify disk state did NOT freeze an empty `lspServers` map.
        let persisted_journal = Journal::load(&store, &id, false).unwrap();
        assert!(
            persisted_journal.settings.lsp_servers.is_none(),
            "early persistence must leave lspServers unresolved"
        );
        drop(persisted_journal);
        // Remove the blocking hook and resume: detection must now run and persist.
        drop(hook);
        let resumed = Session::resume(store.clone(), &id, Default::default()).unwrap();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        loop {
            if resumed
                .settings()
                .lsp_servers
                .is_some_and(|s| s.contains_key("demo"))
            {
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "resumed session did not re-run LSP detection"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        resumed.shutdown().await.unwrap();
        // And the resolved map is now persisted on disk.
        let reloaded = Journal::load(&store, &id, false).unwrap();
        assert!(
            reloaded
                .settings
                .lsp_servers
                .as_ref()
                .is_some_and(|s| s.contains_key("demo"))
        );
    }

    /// Shutting down a session cancels in-flight LSP detection promptly without
    /// publishing stale results or emitting DiscoveryUpdated.
    #[cfg(unix)]
    #[tokio::test]
    async fn shutdown_cancels_in_flight_lsp_detection_without_publishing() {
        use std::sync::atomic::Ordering;
        use std::time::{Duration, Instant};
        let (_temp, store) = demo_lsp_store();
        let cwd = tempfile::tempdir().unwrap();
        std::fs::write(cwd.path().join("sample.demo"), "x").unwrap();
        let entered = Arc::new(AtomicBool::new(false));
        let cancelled = Arc::new(AtomicBool::new(false));
        let entered_hook = Arc::clone(&entered);
        let cancelled_hook = Arc::clone(&cancelled);
        let _hook = lsp_defaults::install_test_hook(cwd.path(), move |cancel| {
            entered_hook.store(true, Ordering::Release);
            let limit = Instant::now() + Duration::from_secs(10);
            while Instant::now() < limit {
                if cancel.is_cancelled() {
                    cancelled_hook.store(true, Ordering::Release);
                    return;
                }
                std::thread::sleep(Duration::from_millis(5));
            }
        });
        let session = Session::create(store, cwd.path().to_owned(), Default::default()).unwrap();
        let mut events = session.subscribe();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        while !entered.load(Ordering::Acquire) {
            assert!(tokio::time::Instant::now() < deadline);
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        let started = Instant::now();
        session.shutdown().await.unwrap();
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "shutdown waited too long for stalled LSP detection: {:?}",
            started.elapsed()
        );
        assert!(cancelled.load(Ordering::Acquire));
        assert!(session.settings().lsp_servers.is_none());
        assert!(!session.control.lsp.available());
        while let Ok(ev) = events.try_recv() {
            assert!(
                !matches!(ev, EngineEvent::DiscoveryUpdated { .. }),
                "cancelled detection must not publish DiscoveryUpdated"
            );
        }
    }

    /// Synchronous `Session::close()` serializes with `apply_lsp_detection` so
    /// neither LSP adoption nor `DiscoveryUpdated` can happen after `close()` returns.
    #[cfg(unix)]
    #[tokio::test]
    async fn close_blocks_any_subsequent_lsp_adoption_or_event() {
        use std::sync::atomic::Ordering;
        use std::time::Duration;
        let (_temp, store) = demo_lsp_store();
        let cwd = tempfile::tempdir().unwrap();
        std::fs::write(cwd.path().join("sample.demo"), "x").unwrap();
        let entered = Arc::new(AtomicBool::new(false));
        let release = Arc::new(AtomicBool::new(false));
        let entered_hook = Arc::clone(&entered);
        let release_hook = Arc::clone(&release);
        let _hook = lsp_defaults::install_test_hook(cwd.path(), move |cancel| {
            entered_hook.store(true, Ordering::Release);
            while !release_hook.load(Ordering::Acquire) && !cancel.is_cancelled() {
                std::thread::sleep(Duration::from_millis(5));
            }
        });
        let session = Session::create(store, cwd.path().to_owned(), Default::default()).unwrap();
        let mut events = session.subscribe();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        while !entered.load(Ordering::Acquire) {
            assert!(tokio::time::Instant::now() < deadline);
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        session.close().unwrap();
        release.store(true, Ordering::Release);
        // Even a direct late publication call after close() must be a strict no-op.
        let mut servers = std::collections::BTreeMap::new();
        servers.insert(
            "demo".into(),
            code_config::lsp::LspServer {
                command: test_lsp_exe(),
                args: vec![],
                file_globs: vec!["*.demo".into()],
                root_markers: vec![],
            },
        );
        session.control.apply_lsp_detection(
            lsp_defaults::Detection {
                servers,
                hints: vec!["stale hint".into()],
                scan_truncated: false,
            },
            &CancellationToken::new(),
        );
        tokio::time::sleep(Duration::from_millis(30)).await;
        assert!(session.settings().lsp_servers.is_none());
        assert!(!session.control.lsp.available());
        while let Ok(ev) = events.try_recv() {
            assert!(
                !matches!(ev, EngineEvent::DiscoveryUpdated { .. }),
                "DiscoveryUpdated must never emit after Session::close()"
            );
        }
    }

    /// Dropping a session without calling `shutdown()` cancels an in-flight
    /// stalled LSP walk so Tokio runtime teardown completes promptly instead of
    /// hanging for the 10-second walk stall timeout.
    #[cfg(unix)]
    #[test]
    fn dropping_session_cancels_stalled_lsp_detection_without_hanging_runtime() {
        use std::sync::atomic::Ordering;
        use std::time::{Duration, Instant};
        let (_temp, store) = demo_lsp_store();
        let cwd = tempfile::tempdir().unwrap();
        std::fs::write(cwd.path().join("sample.demo"), "x").unwrap();
        let entered = Arc::new(AtomicBool::new(false));
        let cancelled = Arc::new(AtomicBool::new(false));
        let entered_hook = Arc::clone(&entered);
        let cancelled_hook = Arc::clone(&cancelled);
        let _hook = lsp_defaults::install_test_hook(cwd.path(), move |cancel| {
            entered_hook.store(true, Ordering::Release);
            let limit = Instant::now() + Duration::from_secs(10);
            while Instant::now() < limit {
                if cancel.is_cancelled() {
                    cancelled_hook.store(true, Ordering::Release);
                    return;
                }
                std::thread::sleep(Duration::from_millis(5));
            }
        });
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let session =
                Session::create(store, cwd.path().to_owned(), Default::default()).unwrap();
            let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
            while !entered.load(Ordering::Acquire) {
                assert!(tokio::time::Instant::now() < deadline);
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            drop(session);
        });
        let drop_start = Instant::now();
        drop(rt);
        assert!(
            drop_start.elapsed() < Duration::from_secs(2),
            "runtime drop stalled on background LSP detection: {:?}",
            drop_start.elapsed()
        );
        assert!(cancelled.load(Ordering::Acquire));
    }

    /// Opening a session outside a Tokio runtime resolves LSP defaults
    /// synchronously instead of leaving `lsp_servers` permanently unset.
    #[cfg(unix)]
    #[test]
    fn opening_session_outside_tokio_resolves_lsp_defaults_synchronously() {
        assert!(tokio::runtime::Handle::try_current().is_err());
        let (_temp, store) = demo_lsp_store();
        let cwd = tempfile::tempdir().unwrap();
        std::fs::write(cwd.path().join("sample.demo"), "x").unwrap();
        let session = Session::create(store, cwd.path().to_owned(), Default::default()).unwrap();
        let servers = session
            .settings()
            .lsp_servers
            .expect("LSP servers must be resolved synchronously outside Tokio");
        assert!(servers.contains_key("demo"));
        assert!(session.control.lsp.available());
        let (language, adopted) = session
            .control
            .lsp
            .select(&serde_json::json!({}), &cwd.path().join("sample.demo"))
            .expect("synchronously resolved server must route");
        assert_eq!(language, "demo");
        assert_eq!(adopted.command, test_lsp_exe());
        session.close().unwrap();
    }

    /// The deferral also keeps a tree whose ignore file blocks the walker
    /// from stalling the open itself.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_blocked_tree_does_not_stall_the_session_open() {
        use std::time::{Duration, Instant};
        let tree = crate::tools::ignore_files::tests::blocking_tree();
        let (_temp, store) = demo_lsp_store();
        let started = Instant::now();
        let session = Session::create(store, tree.path().to_owned(), Default::default()).unwrap();
        let elapsed = started.elapsed();
        assert!(
            elapsed < Duration::from_secs(3),
            "the open stalled on the tree walk: {elapsed:?}"
        );
        session.shutdown().await.unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn compaction_git_status_is_killed_when_output_is_dropped() {
        use std::os::unix::fs::PermissionsExt;
        use std::time::Duration;

        let temp = tempfile::tempdir().unwrap();
        let git = temp.path().join("git");
        let pid_file = temp.path().join("pid");
        std::fs::write(
            &git,
            "#!/bin/sh\nprintf '%s' \"$$\" > \"$COCKPIT_TEST_PID\"\nexec /bin/sleep 30\n",
        )
        .unwrap();
        std::fs::set_permissions(&git, std::fs::Permissions::from_mode(0o755)).unwrap();
        let mut command = compaction_git_status(temp.path());
        command
            .env("PATH", temp.path())
            .env("COCKPIT_TEST_PID", &pid_file);
        let task = tokio::spawn(command.output());
        let pid: i32 = tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                if let Ok(raw) = std::fs::read_to_string(&pid_file)
                    && let Ok(pid) = raw.parse()
                {
                    break pid;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("git stub did not start");
        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());
        let exited = tokio::time::timeout(Duration::from_secs(3), async {
            while unsafe { libc::kill(pid, 0) } == 0 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await;
        if exited.is_err() {
            unsafe { libc::kill(pid, libc::SIGKILL) };
        }
        exited.expect("dropping git output left the child running");
    }

    /// A model call's end reaches the frontend behind all of its text, on
    /// the same stream: a frontend can start the next reply afresh.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_model_call_ends_with_reply_end_behind_its_text() {
        let temp = tempfile::tempdir().unwrap();
        let config = temp.path().join("config");
        std::fs::create_dir_all(config.join("providers")).unwrap();
        std::fs::write(
            config.join("config.json"),
            crate::test_support::session_config(serde_json::json!({"defaultModel":"p/m"}))
                .to_string(),
        )
        .unwrap();
        // The first call answers in text; the second (after "think") only in
        // reasoning, which the engine surfaces as text afterwards.
        let script = r#"if grep -q think "$1"; then printf '%s\n' '{"type":"reasoning","delta":"deep"}' '{"type":"done","stopReason":"end_turn"}'; else printf '%s\n' '{"type":"text","delta":"hel"}' '{"type":"text","delta":"lo"}' '{"type":"done","stopReason":"end_turn"}'; fi"#;
        std::fs::write(
            config.join("providers/p.json"),
            serde_json::json!({"type":"command", "command":{"argv":["sh", "-c", format!("cat > /dev/null; {script}"), "adapter", "{messagesFile}"], "output":"jsonl"},
                "models":{"m":{"capabilities":{"output":["text"], "tools":true}}}})
            .to_string(),
        )
        .unwrap();
        let store = code_config::ConfigStore::load(code_config::Directories {
            config,
            data: temp.path().join("data"),
            cache: temp.path().join("cache"),
        })
        .unwrap();
        let session = Session::create(store, temp.path().to_owned(), Default::default()).unwrap();
        let mut turn = session.send("hi");
        let mut seen = String::new();
        while let Some(event) = turn.recv().await {
            match event {
                EngineEvent::Text { delta } => seen.push_str(&delta),
                EngineEvent::ReplyEnd => seen.push('|'),
                EngineEvent::TurnEnd { .. } => break,
                _ => {}
            }
        }
        assert_eq!(seen, "hello|");
        let mut turn = session.send("think");
        let mut seen = String::new();
        while let Some(event) = turn.recv().await {
            match event {
                EngineEvent::Text { delta } => seen.push_str(&delta),
                EngineEvent::ReplyEnd => seen.push('|'),
                EngineEvent::TurnEnd { .. } => break,
                _ => {}
            }
        }
        // The surfaced answer is closed too: a later reply cannot join it.
        assert!(seen.ends_with("deep|"), "{seen}");
        session.shutdown().await.unwrap();
    }

    /// The model sees one unchanging placeholder for a long write from the next call on.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_successful_long_write_is_elided_from_later_requests() {
        let temp = tempfile::tempdir().unwrap();
        let cwd = temp.path().canonicalize().unwrap();
        let config = cwd.join("config");
        std::fs::create_dir_all(config.join("providers")).unwrap();
        std::fs::write(
            config.join("config.json"),
            crate::test_support::session_config(
                serde_json::json!({"defaultModel":"p/m","permissions":{"mode":"yolo"}}),
            )
            .to_string(),
        )
        .unwrap();
        let text = "line\n".repeat(300);
        let write = serde_json::json!({"type":"tool_call","id":"w","name":"write",
            "arguments":{"path":"f.txt","content":text}});
        let done = r#"{"type":"done","stopReason":"tool_use"}"#;
        std::fs::write(cwd.join("write"), format!("{write}\n{done}\n")).unwrap();
        let script = r#"cat > /dev/null; n=title; grep -q rename_session "$1" || { n=$(($(ls "$0" | wc -l))); cp "$1" "$0/$n"; }; if [ "$n" = 0 ]; then cat "$0/../write"; else printf '%s\n' '{"type":"text","delta":"ok"}' '{"type":"done","stopReason":"end_turn"}'; fi"#;
        let requests = cwd.join("requests");
        std::fs::create_dir(&requests).unwrap();
        std::fs::write(
            config.join("providers/p.json"),
            serde_json::json!({"type":"command","command":{"argv":["sh","-c",script,requests,"{messagesFile}"],"output":"jsonl"},
                "models":{"m":{"capabilities":{"output":["text"],"tools":true}}}})
            .to_string(),
        )
        .unwrap();
        let store = code_config::ConfigStore::load(code_config::Directories {
            config,
            data: cwd.join("data"),
            cache: cwd.join("cache"),
        })
        .unwrap();
        let session = Session::create(store, cwd.clone(), Default::default()).unwrap();
        for message in ["go", "again"] {
            let mut turn = session.send(message);
            while !matches!(turn.recv().await, Some(EngineEvent::TurnEnd { .. }) | None) {}
        }
        session.shutdown().await.unwrap();
        assert_eq!(std::fs::read_to_string(cwd.join("f.txt")).unwrap(), text);
        let placeholder = format!(
            "[content written to {} ({} bytes, sha256 {}); read the file to see it]",
            cwd.join("f.txt").display(),
            text.len(),
            context::digest(text.as_bytes())
        );
        let request = |n| std::fs::read_to_string(requests.join(n)).unwrap();
        for n in ["1", "2"] {
            assert!(request(n).contains(&placeholder), "{}", request(n));
            assert!(!request(n).contains(r#""content":"line"#));
        }
    }

    /// web_search is offered only with a web.provider, and a resumed session keeps its tools.
    #[cfg(unix)]
    #[tokio::test]
    async fn web_search_is_offered_only_when_configured() {
        let temp = tempfile::tempdir().unwrap();
        let cwd = temp.path().canonicalize().unwrap();
        let config = cwd.join("config");
        std::fs::create_dir_all(config.join("providers")).unwrap();
        let script = r#"cat > /dev/null; printf '%s\n' '{"type":"text","delta":"ok"}' '{"type":"done","stopReason":"end_turn"}'"#;
        std::fs::write(
            config.join("providers/p.json"),
            serde_json::json!({"type":"command","command":{"argv":["sh","-c",script],"output":"jsonl"},
                "models":{"m":{"capabilities":{"output":["text"],"tools":true}}}})
            .to_string(),
        )
        .unwrap();
        let store = |web: serde_json::Value| {
            std::fs::write(
                config.join("config.json"),
                crate::test_support::session_config(
                    serde_json::json!({"defaultModel":"p/m","web":web}),
                )
                .to_string(),
            )
            .unwrap();
            code_config::ConfigStore::load(code_config::Directories {
                config: config.clone(),
                data: cwd.join("data"),
                cache: cwd.join("cache"),
            })
            .unwrap()
        };
        async fn offered(session: &Session) -> Vec<(String, String)> {
            let mut turn = session.send("hi");
            while !matches!(turn.recv().await, Some(EngineEvent::TurnEnd { .. }) | None) {}
            let j = session.control.journal.lock().unwrap();
            j.histories["root"]
                .iter()
                .find_map(|event| match event {
                    HistoryEvent::PromptContext { context } => context.catalog("p/m"),
                    _ => None,
                })
                .unwrap()
                .iter()
                .map(|d| (d.name.clone(), d.description.clone()))
                .collect()
        }
        let search = serde_json::json!({"provider":"firecrawl"});
        let session = Session::create(
            store(serde_json::json!({})),
            cwd.clone(),
            Default::default(),
        )
        .unwrap();
        let id = session.id();
        let without = offered(&session).await;
        assert!(without.iter().any(|(name, _)| name == "web_fetch"));
        for (name, description) in &without {
            assert!(
                name != "web_search" && !description.contains("web_search"),
                "{name}"
            );
        }
        session.shutdown().await.unwrap();
        let session =
            Session::resume(store(search.clone()), &id, SessionOptions::default()).unwrap();
        assert_eq!(offered(&session).await, without);
        session.shutdown().await.unwrap();
        let session = Session::create(store(search), cwd.clone(), Default::default()).unwrap();
        let with = offered(&session).await;
        assert!(with.iter().any(|(name, _)| name == "web_search"));
        session.shutdown().await.unwrap();
    }

    /// Switching to unattended refuses what waits for the user.
    #[tokio::test]
    async fn unattended_refuses_pending_approvals() {
        let (temp, store) = crate::test_support::store(serde_json::json!({}));
        let cwd = temp.path().canonicalize().unwrap();
        let session = Session::create(store, cwd.clone(), Default::default()).unwrap();
        let mut events = session.subscribe();
        let ask = |name: &str, arguments, target| {
            let call = ToolCall {
                id: name.into(),
                name: name.into(),
                arguments,
                complete: true,
            };
            let operation = tools::PreparedOperation::metadata(call, cwd.clone(), target);
            let gate = session.gate.clone();
            tokio::spawn(async move {
                let cancel = CancellationToken::new();
                gate.authorize(&operation, &cancel).await
            })
        };
        let shell = ask("shell", serde_json::json!({"command":"touch x"}), None);
        while let Some(event) = events.recv().await {
            if let EngineEvent::ApprovalRequest { .. } = event {
                break;
            }
        }
        // Queued behind it, so it asks only after the switch.
        let queued = ask("shell", serde_json::json!({"command":"touch y"}), None);
        session.set_mode(PermissionMode::Unattended).unwrap();
        // Switching straight back does not revive what was refused.
        session.set_mode(PermissionMode::Manual).unwrap();
        let error = shell.await.unwrap().unwrap_err().to_string();
        assert!(error.contains(UNATTENDED_DENIED), "{error}");
        session.set_mode(PermissionMode::Unattended).unwrap();
        let error = queued.await.unwrap().unwrap_err().to_string();
        assert!(
            error.contains(UNATTENDED_DENIED) || error.contains("safety model unavailable"),
            "{error}"
        );
        assert!(session.control.approvals.lock().unwrap().is_empty());
        // A protected guidance write never opens an approval request in
        // unattended mode: the safety sidecar judges it (unavailable here,
        // so it is refused with that reason) and the session moves on.
        let guidance = ask(
            "write",
            serde_json::json!({}),
            Some(cwd.join(".cockpit-code/reviewer-guidance.md")),
        );
        let error = tokio::time::timeout(std::time::Duration::from_secs(20), guidance)
            .await
            .expect("unattended must not wait for a person")
            .unwrap()
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("safety model unavailable") || error.contains(UNATTENDED_DENIED),
            "{error}"
        );
        assert!(session.control.approvals.lock().unwrap().is_empty());
        session.shutdown().await.unwrap();
    }

    /// A new default mode refuses what waits for the user, whoever reads it.
    #[tokio::test]
    async fn an_unattended_default_mode_refuses_pending_approvals() {
        let (temp, store) = crate::test_support::store(serde_json::json!({}));
        let file = store.directories().config.join("config.json");
        let session = Session::create(store, temp.path().to_owned(), Default::default()).unwrap();
        let mut state = session.state.lock().await;
        let default = |mode: &str| {
            let config = serde_json::json!({"permissions":{"mode":mode}});
            std::fs::write(&file, config.to_string()).unwrap();
        };
        for by_child in [true, false] {
            default("manual");
            session.reload_configuration().unwrap();
            let (decision, decided) = oneshot::channel();
            let pending = PendingApproval {
                decision,
                safety: None,
                agent: "root".into(),
            };
            let approvals = || session.control.approvals.lock().unwrap();
            approvals().insert("a".into(), pending);
            default("unattended");
            if by_child {
                state.agent_id = "child".into();
                state.reload().unwrap();
            } else {
                session.reload_configuration().unwrap();
            }
            assert!(matches!(
                decided.await,
                Ok(ApprovalDecision::Deny { feedback }) if feedback == UNATTENDED_DENIED
            ));
        }
        // What was read before another configuration was shared is read again.
        default("manual");
        state.reload().unwrap();
        let old = session.configuration();
        let mut reads = 0;
        let control = &session.control;
        let read = |shared: &ConfigStore| {
            reads += 1;
            if reads == 1 {
                default("unattended");
                session.reload_configuration().unwrap();
                return Ok(old.clone());
            }
            Ok(shared.clone())
        };
        control.replace_config(read).unwrap();
        assert!(reads == 2 && control.unattended());
        // An agent that cannot read the files keeps what it has to itself.
        default("manual");
        state.reload().unwrap();
        default("unattended");
        session.reload_configuration().unwrap();
        std::fs::write(&file, "{").unwrap();
        state.reload().unwrap_err();
        assert!(session.control.unattended());
        drop(state);
        session.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn a_failed_settings_snapshot_still_refuses_pending_approvals() {
        let (temp, store) = crate::test_support::store(serde_json::json!({}));
        let session = Session::create(store, temp.path().to_owned(), Default::default()).unwrap();
        session.set_mode(PermissionMode::Manual).unwrap();
        let (decision, decided) = oneshot::channel();
        session.control.approvals.lock().unwrap().insert(
            "a".into(),
            PendingApproval {
                decision,
                safety: None,
                agent: "root".into(),
            },
        );
        // The snapshot cannot replace a directory; the journal append succeeds.
        let dir = session.control.journal.lock().unwrap().dir.clone();
        std::fs::remove_file(dir.join("settings.json")).unwrap();
        std::fs::create_dir_all(dir.join("settings.json/x")).unwrap();
        session.set_mode(PermissionMode::Unattended).unwrap_err();
        assert!(session.control.unattended());
        assert!(matches!(
            decided.await,
            Ok(ApprovalDecision::Deny { feedback }) if feedback == UNATTENDED_DENIED
        ));
        session.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn resume_preserves_an_explicitly_absent_safety_model() {
        let (temp, store) = crate::test_support::store(
            serde_json::json!({"permissions":{"autoModel":"unused/model"}}),
        );
        let journal =
            Journal::create(&store, temp.path().to_owned(), SessionSettings::default()).unwrap();
        let session = Session::from_journal(store, journal, None).unwrap();
        assert!(session.settings().safety_model.is_none());
        session.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn current_question_sets_and_frozen_catalogs_are_used() {
        let (temp, store) = crate::test_support::store(serde_json::json!({}));
        let session =
            Session::create(store, temp.path().to_owned(), SessionOptions::default()).unwrap();
        let id = session
            .control
            .ask_question("root", "Where?".into(), false)
            .unwrap();
        assert_eq!(session.pending_questions()[0].questions[0].id, "q1");
        session.answer(&id, "Here").unwrap();
        {
            let j = session.control.journal.lock().unwrap();
            assert_eq!(
                j.questions[&id].answers.as_ref().unwrap()[0]
                    .text
                    .as_deref(),
                Some("Here")
            );
            assert!(
                j.histories["root"]
                    .iter()
                    .any(|e| matches!(e, HistoryEvent::QuestionsAnswered { .. }))
            );
        }
        {
            let mut state = session.state.lock().await;
            // No configured model gives the empty model key; catalog contents are still frozen.
            let context: context::FrozenContext = serde_json::from_value(serde_json::json!({
                "cwd":temp.path(), "sharedPrompt":"", "rolePrompt":"", "skills":[], "sourceHashes":{},
                "modelCatalogs":{"":crate::intel::definitions()}, "modelTools":{"":[]}
            })).unwrap();
            state.context_state.frozen = Some(context);
            assert_eq!(
                state.available_definitions().len(),
                crate::intel::NAMES.len()
            );
            let context: context::FrozenContext = serde_json::from_value(serde_json::json!({
                "cwd":temp.path(), "sharedPrompt":"", "rolePrompt":"", "skills":[], "sourceHashes":{},
                "modelCatalogs":{"":[]}, "modelTools":{"":crate::intel::definitions()}
            })).unwrap();
            state.context_state.frozen = Some(context);
            assert!(state.available_definitions().is_empty());
        }
        session.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn current_profiles_do_not_receive_old_schema_migration_notices() {
        let (temp, store) = crate::test_support::store(serde_json::json!({"defaultModel":"p/m"}));
        std::fs::create_dir_all(store.directories().config.join("providers")).unwrap();
        std::fs::write(
            store.directories().config.join("providers/p.json"),
            serde_json::to_vec(&serde_json::json!({
                "type":"openai-chat", "baseUrl":"http://127.0.0.1:9",
                "models":{"m":{"capabilities":{"input":["text"],"output":["text"],"tools":true}}}
            }))
            .unwrap(),
        )
        .unwrap();
        let store = ConfigStore::load(store.directories()).unwrap();
        let session = Session::create(store, temp.path().to_owned(), Default::default()).unwrap();
        {
            let mut state = session.state.lock().await;
            state.boundary_notices().unwrap();
            let history = state.history();
            let reminders = history
                .iter()
                .filter_map(|event| match event {
                    HistoryEvent::SystemReminder { text } => Some(text),
                    _ => None,
                })
                .collect::<Vec<_>>();
            assert!(
                reminders
                    .iter()
                    .all(|text| !text.contains("older frozen") && !text.contains("retired"))
            );
            let model = state.model().unwrap();
            let prompt = state.prompt(Some(&model));
            assert!(prompt.contains("- question(questions: [...]"), "{prompt}");
            assert!(prompt.contains("- graph("), "{prompt}");
            // The tool text stays as frozen when the depth limit changes later.
            std::fs::write(
                state.store.directories().config.join("config.json"),
                r#"{"defaultModel":"p/m","subagents":{"maxDepth":0}}"#,
            )
            .unwrap();
            assert!(state.config.lock().unwrap().reload_if_changed().unwrap());
            assert_eq!(state.current_remaining_depth(), Some(0));
            assert_eq!(state.prompt(Some(&model)), prompt);
            assert!(state.has_tool("script"));
            // A model without native tools is not told to call any.
            let mut text_only = model.clone();
            text_only.config.capabilities.tools = false;
            let text = state.prompt(Some(&text_only));
            assert!(!text.contains("Native tools"), "{text}");
            state.active_model = Some(text_only);
            assert!(!state.has_tool("script"));
            state.active_model = None;
            let catalog = state.available_definitions();
            let task = catalog.iter().find(|d| d.name == "task").unwrap();
            assert!(task.schema["properties"].get("title").is_some());
            assert!(task.schema["properties"].get("acceptance").is_some());
            let questions = catalog.iter().find(|d| d.name == "question").unwrap();
            assert!(questions.schema["properties"].get("questions").is_some());
        }
        session.shutdown().await.unwrap();
    }

    /// A command provider that calls `read` as many times as the file `trips`
    /// says before it answers.
    #[cfg(unix)]
    fn tool_session(discovers: bool) -> (tempfile::TempDir, Session) {
        let (temp, store) = crate::test_support::store(serde_json::json!({"defaultModel":"p/m"}));
        let root = temp.path().to_owned();
        std::fs::write(root.join("f.txt"), "text\n").unwrap();
        std::fs::write(root.join("trips"), "0").unwrap();
        let config = store.directories().config;
        std::fs::create_dir_all(config.join("providers")).unwrap();
        let script = r#"cat > /dev/null; n=$(cat "$1/trips"); if [ "$n" -gt 0 ]; then echo $((n-1)) > "$1/trips"; printf '%s\n' '{"type":"tool_call","id":"c'$$'","name":"read","arguments":{"path":"f.txt","limit":'$$'}}' '{"type":"done","stopReason":"tool_use"}'; else printf '%s\n' '{"type":"text","delta":"done"}' '{"type":"done","stopReason":"end_turn"}'; fi"#;
        let model =
            serde_json::json!({"capabilities":{"input":["text"], "output":["text"], "tools":true}});
        let mut provider = serde_json::json!({"type":"command", "command":{
            "argv":["sh", "-c", script, "adapter", root], "output":"jsonl"},
            "models":{"m":model, "other":model}});
        provider["models"]["other"]["reasoning"] = serde_json::json!({"efforts":["high"]});
        if discovers {
            std::fs::write(
                root.join("answer"),
                r#"{"protocol":"cockpit-code.provider/1","models":{"found":{"contextWindow":1000,"capabilities":{"input":["text"],"output":["text"]}}}}"#,
            )
            .unwrap();
            provider["command"]["discover"] =
                serde_json::json!({"argv":["cat", root.join("answer")], "ttlSecs":3600});
        }
        std::fs::write(config.join("providers/p.json"), provider.to_string()).unwrap();
        let mut store = ConfigStore::load(store.directories()).unwrap();
        if discovers {
            store.refresh_discovery("p").unwrap();
        }
        let session = Session::create(store, root, Default::default()).unwrap();
        // A named session makes no title requests.
        session.rename("t").unwrap();
        (temp, session)
    }
    /// The models built by one turn with `trips` tool round trips.
    #[cfg(unix)]
    async fn turn_builds(session: &Session, trips: usize) -> usize {
        std::fs::write(session.cwd().join("trips"), trips.to_string()).unwrap();
        let before = model::BUILDS.get();
        let (mut turn, mut results) = (session.send("go"), 0);
        while let Some(event) = turn.recv().await {
            match event {
                EngineEvent::ToolEnd { is_error, .. } => {
                    assert!(!is_error);
                    results += 1;
                }
                EngineEvent::TurnEnd { .. } => break,
                EngineEvent::Error { error } => panic!("{}", error.message),
                _ => {}
            }
        }
        assert_eq!(results, trips);
        model::BUILDS.get() - before
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_tool_round_trip_builds_one_model_per_request() {
        // A discovering provider's configuration is read again at each boundary.
        for (discovers, expected) in [(false, [0, 2, 1, 2, 3]), (true, [0, 3, 3, 5, 7])] {
            let before = model::BUILDS.get();
            let (_temp, session) = tool_session(discovers);
            let mut builds = vec![model::BUILDS.get() - before];
            for trips in [0, 0, 1, 2] {
                builds.push(turn_builds(&session, trips).await);
            }
            assert_eq!(builds, expected, "discovers: {discovers}");
            session.shutdown().await.unwrap();
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_cached_model_is_rebuilt_when_anything_it_was_built_from_changes() {
        let (temp, session) = tool_session(true);
        turn_builds(&session, 0).await;
        let directories = session.directories.clone();
        let edit = |change: &dyn Fn(&mut serde_json::Value)| {
            let path = directories.config.join("providers/p.json");
            let mut value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
            change(&mut value);
            std::fs::write(path, value.to_string()).unwrap();
        };
        let mut state = session.state.lock().await;
        let built = |state: &State| {
            let before = model::BUILDS.get();
            let model = state.model().unwrap();
            state.definitions();
            state.tool_names();
            (model, model::BUILDS.get() - before)
        };
        state.model().unwrap();
        assert_eq!(built(&state).1, 0);
        // Discovery in the background.
        session.set_model("p/found").unwrap();
        assert_eq!(built(&state).0.context_window(), Some(1000));
        std::fs::write(
            temp.path().join("answer"),
            r#"{"protocol":"cockpit-code.provider/1","models":{"found":{"contextWindow":2000,"capabilities":{"input":["text"],"output":["text"]}}}}"#,
        )
        .unwrap();
        let mut background = ConfigStore::load(directories.clone()).unwrap();
        background.refresh_discovery("p").unwrap();
        assert_eq!(built(&state).1, 0);
        state.reload().unwrap();
        assert_eq!(built(&state).0.context_window(), Some(2000));
        session.set_model("p/m").unwrap();
        assert_eq!(built(&state).1, 1);
        // Configuration and credentials.
        edit(&|p| p["models"]["m"]["contextWindow"] = 5000.into());
        state.reload().unwrap();
        let (model, builds) = built(&state);
        assert_eq!((model.context_window(), builds), (Some(5000), 1));
        edit(&|p| p["command"]["env"] = serde_json::json!({"TOKEN":"renewed"}));
        state.reload().unwrap();
        assert_eq!(built(&state).1, 1);
        // The selection and its settings.
        session.set_model("p/other").unwrap();
        let (model, builds) = built(&state);
        assert_eq!((model.id().as_str(), builds), ("p/other", 1));
        session.set_effort(Some("high".into())).unwrap();
        assert_eq!(built(&state).0.effort.as_deref(), Some("high"));
        for strict in [true, false] {
            let mut journal = session.control.journal.lock().unwrap();
            journal
                .settings
                .strict_tools
                .insert("p/other".into(), strict);
            drop(journal);
            assert_eq!(built(&state).0.config.strict_tools, Some(strict));
        }
        // A child keeps the settings it started with.
        let mut profile = session
            .control
            .journal
            .lock()
            .unwrap()
            .checkpoint("root")
            .unwrap()
            .clone();
        state.model_override = Some("p/m".into());
        for window in [7000, 8000] {
            profile.primary_config.context_window = Some(window);
            state.child_profile = Some(profile.clone());
            let (model, builds) = built(&state);
            assert_eq!((model.context_window(), builds), (Some(window), 1));
        }
        state.child_profile = None;
        // A model that is gone is not served from the cache.
        assert!(state.model().is_ok());
        edit(&|p| p["enabled"] = false.into());
        state.reload().unwrap();
        assert!(state.model().is_err());
        drop(state);
        session.shutdown().await.unwrap();
    }

    /// A limit a provider stated in a rejection is remembered for the process,
    /// the smallest stated wins, nothing is learned without one, and the
    /// session reports it when its configuration names no window.
    #[tokio::test]
    async fn a_provider_stated_context_limit_is_learned_and_kept() {
        let (temp, store) = crate::test_support::store(serde_json::json!({"defaultModel":"p/m"}));
        std::fs::create_dir_all(store.directories().config.join("providers")).unwrap();
        std::fs::write(
            store.directories().config.join("providers/p.json"),
            serde_json::to_vec(&serde_json::json!({
                "type":"openai-chat", "baseUrl":"http://127.0.0.1:9",
                "models":{"m":{"capabilities":{"input":["text"],"output":["text"],"tools":true}}}
            }))
            .unwrap(),
        )
        .unwrap();
        let store = ConfigStore::load(store.directories()).unwrap();
        let session = Session::create(store, temp.path().to_owned(), Default::default()).unwrap();
        let control = session.control.clone();
        // Absent and dummy ceilings learn nothing.
        control.learn_window("p/m", None);
        control.learn_window("p/m", Some(1));
        assert_eq!(control.learned_window("p/m"), None);
        // A stated limit is remembered; the smaller of two wins.
        control.learn_window("p/m", Some(64000));
        assert_eq!(control.learned_window("p/m"), Some(64000));
        control.learn_window("p/m", Some(32000));
        control.learn_window("p/m", Some(131072));
        assert_eq!(control.learned_window("p/m"), Some(32000));
        // The session's own window falls back to it when none is configured.
        session.set_model("p/m").unwrap();
        assert_eq!(session.context_window(), Some(32000));
        session.shutdown().await.unwrap();
    }

    /// A provider-stated ceiling beats a larger configured window: the
    /// display, the session window and newly built models all report the
    /// observed effective maximum, not the configured belief.
    #[tokio::test]
    async fn a_learned_ceiling_beats_a_larger_configured_window() {
        let (temp, store) = crate::test_support::store(serde_json::json!({"defaultModel":"p/m"}));
        std::fs::create_dir_all(store.directories().config.join("providers")).unwrap();
        std::fs::write(
            store.directories().config.join("providers/p.json"),
            serde_json::to_vec(&serde_json::json!({
                "type":"openai-chat", "baseUrl":"http://127.0.0.1:9",
                "models":{"m":{"contextWindow":131072,"capabilities":{"input":["text"],"output":["text"],"tools":true}}}
            }))
            .unwrap(),
        )
        .unwrap();
        let store = ConfigStore::load(store.directories()).unwrap();
        let session = Session::create(store, temp.path().to_owned(), Default::default()).unwrap();
        let control = session.control.clone();
        // Nothing learned yet: the configured window.
        assert_eq!(session.context_window(), Some(131072));
        // The provider states a smaller effective ceiling.
        control.learn_window("p/m", Some(64000));
        // The session window reports the learned ceiling.
        assert_eq!(session.context_window(), Some(64000));
        // A model built now carries it: effective_window and budget_full
        // judge against 64000, while context_window stays the configuration.
        let state = session.state.lock().await;
        let model = state.model().unwrap();
        assert_eq!(model.context_window(), Some(131072));
        assert_eq!(model.effective_window(), Some(64000));
        assert_eq!(control.effective_window_for(&model), Some(64000));
        assert!(model.budget_full(64000));
        assert!(!model.budget_full(1000));
        drop(state);
        session.shutdown().await.unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn root_gets_once_per_turn_guidance_and_one_silent_stretch_reminder() {
        let (temp, store) = crate::test_support::store(serde_json::json!({"defaultModel":"p/m"}));
        std::fs::create_dir_all(store.directories().config.join("providers")).unwrap();
        std::fs::write(
            store.directories().config.join("providers/p.json"),
            serde_json::to_vec(&serde_json::json!({
                "type":"openai-chat", "baseUrl":"http://127.0.0.1:9",
                "models":{"m":{"capabilities":{"input":["text"],"output":["text"],"tools":true}}}
            }))
            .unwrap(),
        )
        .unwrap();
        let store = ConfigStore::load(store.directories()).unwrap();
        let session = Session::create(store, temp.path().to_owned(), Default::default()).unwrap();
        let mut state = session.state.lock().await;
        let reminders = |state: &mut State| {
            state.boundary_notices().unwrap();
            state
                .history()
                .iter()
                .filter_map(|e| match e {
                    HistoryEvent::SystemReminder { text } => Some(text.clone()),
                    _ => None,
                })
                .collect::<Vec<_>>()
        };
        let guidance = |reminders: &[String]| {
            reminders
                .iter()
                .filter(|t| t.contains("Before a group of tool calls"))
                .count()
        };
        let nudges = |reminders: &[String]| {
            reminders
                .iter()
                .filter(|t| t.contains("several groups of tool calls"))
                .count()
        };
        // The first boundary of the turn carries the once-per-turn guidance.
        let first = reminders(&mut state);
        assert_eq!(guidance(&first), 1, "{first:?}");
        assert_eq!(nudges(&first), 0);
        // A second boundary in the same turn does not repeat it.
        assert_eq!(guidance(&reminders(&mut state)), 1);
        // Eight silent tool rounds make exactly one boundary carry the nudge.
        for _ in 0..8 {
            state.context_state.note_completion(true, true);
        }
        assert_eq!(nudges(&reminders(&mut state)), 1);
        assert_eq!(nudges(&reminders(&mut state)), 1);
        // Text ends the stretch: no further nudge is owed.
        state.context_state.note_completion(false, true);
        assert_eq!(nudges(&reminders(&mut state)), 1);
        drop(state);
        session.shutdown().await.unwrap();
    }

    /// A too-long rejection that states its limit teaches it to the engine:
    /// the next meter and the session's window use the provider's number.
    #[tokio::test]
    async fn an_overflow_error_stating_a_limit_teaches_it_to_the_engine() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let (temp, store) = crate::test_support::store(serde_json::json!({"defaultModel":"p/m"}));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        std::fs::create_dir_all(store.directories().config.join("providers")).unwrap();
        std::fs::write(
            store.directories().config.join("providers/p.json"),
            serde_json::to_vec(&serde_json::json!({
                "type":"openai-chat", "baseUrl":format!("http://127.0.0.1:{port}/v1"),
                "models":{"m":{"capabilities":{"input":["text"],"output":["text"],"tools":true}}}
            }))
            .unwrap(),
        )
        .unwrap();
        let store = ConfigStore::load(store.directories()).unwrap();
        // vLLM's wording, on every request: the turn keeps overflowing.
        let server = tokio::spawn(async move {
            let body = serde_json::json!({
                "error":{
                    "message":"This model's maximum context length is 8192 tokens. However, you requested 9000 tokens (5000 in the messages, 4000 in the completion). Please reduce the length of the messages or completion.",
                    "type":"BadRequestError","param":"messages","code":400
                }
            })
            .to_string();
            let reply = format!(
                "HTTP/1.1 400 Bad Request\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            while let Ok((mut sock, _)) = listener.accept().await {
                let mut buf = vec![0u8; 65536];
                let _ = sock.read(&mut buf).await;
                let _ = sock.write_all(reply.as_bytes()).await;
                let _ = sock.shutdown().await;
            }
        });
        let session = Session::create(store, temp.path().to_owned(), Default::default()).unwrap();
        let mut turn = session.send("hello");
        let mut saw_overflow = false;
        while let Some(event) = turn.recv().await {
            if let EngineEvent::Error { error } = event {
                assert_eq!(error.kind, ErrorKind::ContextOverflow, "{}", error.message);
                assert_eq!(error.context_limit, Some(8192));
                saw_overflow = true;
            }
        }
        assert!(saw_overflow, "the provider's rejection never arrived");
        assert_eq!(session.control.learned_window("p/m"), Some(8192));
        assert_eq!(session.context_window(), Some(8192));
        server.abort();
        session.shutdown().await.unwrap();
    }

    /// Regression for the per-turn copy `run()` rebuilds around a request:
    /// a ceiling learned from one turn's rejection must survive into the next
    /// turn's copy, so the usage meter reports the provider's number rather
    /// than falling back to the configured window the bare rebuild carries.
    #[tokio::test]
    async fn a_learned_ceiling_survives_the_per_turn_model_rebuild() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let (temp, store) = crate::test_support::store(serde_json::json!({"defaultModel":"p/m"}));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        std::fs::create_dir_all(store.directories().config.join("providers")).unwrap();
        std::fs::write(
            store.directories().config.join("providers/p.json"),
            serde_json::to_vec(&serde_json::json!({
                "type":"openai-chat", "baseUrl":format!("http://127.0.0.1:{port}/v1"),
                "models":{"m":{"contextWindow":131072,"capabilities":{"input":["text"],"output":["text"],"tools":true}}}
            }))
            .unwrap(),
        )
        .unwrap();
        let store = ConfigStore::load(store.directories()).unwrap();
        // The first request is rejected stating a 64000 ceiling (vLLM's
        // wording); every later one succeeds, reporting usage but no window.
        let server = tokio::spawn(async move {
            let rejected = serde_json::json!({
                "error":{
                    "message":"This model's maximum context length is 64000 tokens. However, you requested 100000 tokens (90000 in the messages, 10000 in the completion). Please reduce the length of the messages or completion.",
                    "type":"BadRequestError","param":"messages","code":400
                }
            })
            .to_string();
            let usage = serde_json::json!({"prompt_tokens":1000,"completion_tokens":50});
            let done = serde_json::json!({"choices":[{"index":0,"delta":{},"finish_reason":"stop"}],"usage":usage});
            let accepted = format!(
                "data: {}\n\ndata: {}\n\ndata: [DONE]\n\n",
                serde_json::json!({"choices":[{"index":0,"delta":{"content":"done"}}]}),
                done
            );
            let mut first = true;
            while let Ok((mut sock, _)) = listener.accept().await {
                let mut buf = vec![0u8; 65536];
                let _ = sock.read(&mut buf).await;
                let reply = if first {
                    first = false;
                    format!(
                        "HTTP/1.1 400 Bad Request\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
                        rejected.len(),
                        rejected
                    )
                } else {
                    format!(
                        "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
                        accepted.len(),
                        accepted
                    )
                };
                let _ = sock.write_all(reply.as_bytes()).await;
                let _ = sock.shutdown().await;
            }
        });
        let session = Session::create(store, temp.path().to_owned(), Default::default()).unwrap();
        // Turn one learns the ceiling from the rejection.
        {
            let mut turn = session.send("hello");
            let mut saw_overflow = false;
            while let Some(event) = turn.recv().await {
                if let EngineEvent::Error { error } = event {
                    assert_eq!(error.kind, ErrorKind::ContextOverflow, "{}", error.message);
                    assert_eq!(error.context_limit, Some(64000));
                    saw_overflow = true;
                }
            }
            assert!(saw_overflow, "the provider's rejection never arrived");
        }
        assert_eq!(session.control.learned_window("p/m"), Some(64000));
        // Turn two's request is answered with usage but no window. Its copy is
        // rebuilt fresh inside run(), so the learned ceiling has to be stamped
        // onto it there — the meter must show 64000, not the configured 131072.
        {
            let mut turn = session.send("again");
            let mut finished = false;
            while let Some(event) = turn.recv().await {
                if let EngineEvent::Error { error } = &event {
                    panic!("second turn failed: {} ({:?})", error.message, error.kind);
                }
                if matches!(event, EngineEvent::TurnEnd { .. }) {
                    finished = true;
                }
            }
            assert!(finished, "the second turn never completed");
        }
        let meter = session.context_meter();
        assert_eq!(
            meter.window,
            Some(64000),
            "meter must use the learned ceiling"
        );
        assert_eq!(meter.used, 1050);
        server.abort();
        session.shutdown().await.unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_subagent_never_gets_the_short_update_notices() {
        let (temp, store) = crate::test_support::store(serde_json::json!({"defaultModel":"p/m"}));
        std::fs::create_dir_all(store.directories().config.join("providers")).unwrap();
        std::fs::write(
            store.directories().config.join("providers/p.json"),
            serde_json::to_vec(&serde_json::json!({
                "type":"openai-chat", "baseUrl":"http://127.0.0.1:9",
                "models":{"m":{"capabilities":{"input":["text"],"output":["text"],"tools":true}}}
            }))
            .unwrap(),
        )
        .unwrap();
        let store = ConfigStore::load(store.directories()).unwrap();
        let session = Session::create(store, temp.path().to_owned(), Default::default()).unwrap();
        let mut state = session.state.lock().await;
        // A registered subagent speaking through the same state machinery.
        session
            .control
            .journal
            .lock()
            .unwrap()
            .register(crate::sessions::AgentRecord {
                agent_id: "sub".into(),
                parent_id: Some("root".into()),
                agent: "explore".into(),
                model: Some("p/m".into()),
                status: "running".into(),
                created_at: crate::sessions::now(),
                stable_prompt: String::new(),
            })
            .unwrap();
        // The same state as root's, but speaking for a subagent: nothing is owed.
        state.agent_id = "sub".into();
        for _ in 0..12 {
            state.context_state.note_completion(true, true);
        }
        state.boundary_notices().unwrap();
        let reminders = state
            .history()
            .iter()
            .filter_map(|e| match e {
                HistoryEvent::SystemReminder { text } => Some(text.clone()),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert!(
            !reminders
                .iter()
                .any(|t| t.contains("Before a group of tool calls")
                    || t.contains("several groups of tool calls")),
            "{reminders:?}"
        );
        drop(state);
        session.shutdown().await.unwrap();
    }
}
