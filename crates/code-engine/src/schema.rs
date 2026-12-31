//! Stable, provider-independent history and frontend protocol (JSONL-ready).
use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SkillSuggestion {
    pub id: String,
    pub agent_id: String,
    pub message: String,
    pub trigger: String,
    pub model: String,
    pub names: Vec<String>,
    pub reason: String,
    pub duration_ms: u64,
    pub error: Option<String>,
    pub created: String,
    pub frame: String,
    pub dropped: Vec<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ToolCall {
    pub id: String,
    pub name: String,
    pub arguments: Value,
    pub complete: bool,
}
impl ToolCall {
    pub(crate) fn replay_arguments(&self) -> Value {
        if self.arguments.is_object() {
            self.arguments.clone()
        } else {
            serde_json::json!({"_invalid_arguments": self.arguments})
        }
    }
}
fn complete_call() -> bool {
    true
}

/// File coordinates and fragments captured from the committed edit, for replay.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EditHunk {
    pub start_line: usize,
    pub old_start_line: usize,
    pub old_text: String,
    pub new_text: String,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FileEdit {
    pub path: std::path::PathBuf,
    pub hunks: Vec<EditHunk>,
}
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct ToolResultDetails {
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub media: Vec<MediaInput>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub edits: Vec<FileEdit>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub variation_notes: Vec<String>,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolResultData {
    pub output: String,
    pub is_error: bool,
    #[serde(flatten)]
    pub details: ToolResultDetails,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReasoningBlock {
    pub text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub field: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signature: Option<String>,
    /// Opaque provider details are retained for signed/encrypted reasoning round trips.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub details: Vec<Value>,
}
/// Typed model input returned by a media tool; payload bytes stay in assets/.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "source", rename_all = "snake_case")]
pub enum MediaInput {
    Attachment { attachment: Attachment },
    Url { url: String, mime_type: String },
}
/// Immutable file in this session's assets directory. `path` is one relative filename.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Attachment {
    pub path: String,
    pub name: String,
    pub mime_type: String,
    /// Text sent instead of the bytes once they were dropped from the context.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub placeholder: Option<String>,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum HistoryEvent {
    SkillSuggestion {
        suggestion: SkillSuggestion,
    },
    /// Diagnostic only: never injected into the model's retained context.
    CompactionDraftRejected {
        draft: String,
        attempt: u32,
        reason: String,
        stop_reason: String,
        max_output_tokens: u64,
    },
    GuidanceSelected {
        selection: crate::guidance_selector::GuidanceSelection,
    },
    Subscriptions {
        paths: Vec<std::path::PathBuf>,
    },
    SubscriptionChanged {
        change: crate::subscriptions::SubscriptionChange,
    },
    SubscriptionOverflow,
    /// The user ran `!cmd` locally while viewing this agent. Only the
    /// facts are recorded (never the output); the notice is delivered once,
    /// before the agent's next model request, as a system reminder.
    LocalCommand {
        command: String,
        exit_code: Option<i32>,
        duration_ms: u64,
        output_bytes: u64,
    },
    SubscriptionNotice {
        changes: Vec<crate::subscriptions::SubscriptionChange>,
        overflow: bool,
        text: String,
    },
    AgentScope {
        scope: crate::scopes::AgentScope,
    },
    ScopeRequest {
        request: crate::scopes::ScopeRequest,
    },
    ModelSwitch {
        from: String,
        to: String,
        reason: String,
    },
    ModelReminder {
        model: String,
        turn: u64,
    },
    /// Durable failure, including errors before an agent_request exists.
    TurnError {
        error: EngineError,
    },
    User {
        text: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        attachments: Vec<Attachment>,
    },
    /// A change of the session's approval ledger; never sent to an agent.
    ApprovalLedger {
        change: crate::approval_ledger::LedgerChange,
    },
    /// The user spoke where no user message delivers it; see the envelope.
    UserSpoke,
    /// Durable lifecycle record for a root external-harness live mid-turn steer
    /// (idempotency key, pre-dispatch durability, and explicit indeterminate state).
    RootSteer {
        steer_id: String,
        status: RootSteerStatus,
        #[serde(default, skip_serializing_if = "String::is_empty")]
        text: String,
        #[serde(default, skip_serializing_if = "String::is_empty")]
        harness: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
    },
    Assistant {
        text: String,
        reasoning: Vec<ReasoningBlock>,
        tool_calls: Vec<ToolCall>,
        #[serde(default)]
        replay: Option<NativeReplay>,
        status: CompletionStatus,
        native_reason: String,
    },
    CallUpdate {
        call: ToolCall,
        reason: String,
    },
    /// A once-only replacement before this assistant block's first replay.
    ThinkingUpdate {
        assistant: usize,
        #[serde(default)]
        call_id: Option<String>,
        reasoning: Vec<ReasoningBlock>,
    },
    OperationPrepared {
        operation: Value,
    },
    ApprovalRequested {
        request: ApprovalRequest,
    },
    Pruned {
        history: Vec<HistoryEvent>,
        report: crate::PruneReport,
    },
    HistoryReplace {
        history: Vec<HistoryEvent>,
        reason: String,
    },
    ToolMedia {
        id: String,
        inputs: Vec<MediaInput>,
    },
    /// What an image shows, to stand for it once it is dropped from the context.
    MediaDescribed {
        path: String,
        description: String,
    },
    /// What the agent wants to stand for an asset from its next request on.
    AssetReleased {
        path: String,
        placeholder: String,
    },
    /// Media dropped from the context: asset path to the text that stands for it.
    MediaShed {
        placeholders: std::collections::BTreeMap<String, String>,
    },
    ToolResult {
        id: String,
        name: String,
        output: String,
        is_error: bool,
        #[serde(flatten)]
        details: ToolResultDetails,
    },
    /// Display-only host-call record; never serialized as a native model tool pair.
    ScriptCall {
        parent_call_id: Option<String>,
        call: ToolCall,
        result: Option<ToolResultData>,
    },
    SystemReminder {
        text: String,
    },
    PromptContext {
        context: Box<crate::context::FrozenContext>,
    },
    /// Legacy standalone record retained for v1.0 and v1.1 journals.
    Reasoning {
        block: ReasoningBlock,
    },
    ToolCall {
        call: ToolCall,
    },
    Message {
        from: String,
        to: String,
        text: String,
    },
    Question {
        question: QuestionRecord,
    },
    QuestionsAnswered {
        id: String,
        answers: Vec<QuestionAnswer>,
    },
    QuestionDiscussed {
        id: String,
    },
    DiscussionResumed {
        asker: String,
    },
    QuestionForkAnswered {
        id: String,
        answers: Vec<QuestionAnswer>,
        summary: String,
    },
    Approval {
        id: String,
        granted: bool,
        reason: String,
        #[serde(default)]
        verdict: Option<String>,
        #[serde(default)]
        hint: Option<String>,
    },
    Goal {
        contract: crate::goal::GoalContract,
    },
    GoalState {
        state: Box<crate::goal_controller::GoalRun>,
    },
    JobUpdate {
        job: JobRecord,
    },
    AgentStarted {
        agent: crate::sessions::AgentRecord,
        execution: AgentExecution,
        #[serde(default)]
        task_call_id: Option<String>,
    },
    AgentState {
        agent: crate::sessions::AgentRecord,
    },
    /// Action executed by an external harness without requesting cockpit-code permission.
    #[serde(rename_all = "camelCase")]
    HarnessNotGated {
        tool_call_id: String,
        title: String,
        action_kind: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        harness: Option<String>,
    },
    /// Permission decision evaluated for an external harness action or client-fs request.
    /// Replay/audit only; never sent to a native model request.
    #[serde(rename_all = "camelCase")]
    HarnessPermission {
        #[serde(default, skip_serializing_if = "String::is_empty")]
        tool_call_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        harness: Option<String>,
        action_kind: String,
        title: String,
        /// `"allow"`, `"reject"`, or `"cancel"`.
        decision: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        command: Option<String>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        paths: Vec<String>,
    },
    /// Tool call lifecycle update observed from an external harness.
    /// Replay/audit only; never sent to a native model request.
    #[serde(rename_all = "camelCase")]
    HarnessToolCall {
        tool_call_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        harness: Option<String>,
        title: String,
        action_kind: String,
        status: String,
        gated: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        raw_input: Option<Value>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        locations: Vec<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        meta_tool_name: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        output: Option<String>,
        #[serde(default)]
        is_error: bool,
    },
    /// Replay-only record of a native `task` call synthesized when an external
    /// harness starts a subagent via `cockpit-code-mcp` `agents(action="start")`.
    /// Excluded from native model wires (`model/history.rs`).
    HarnessTaskCall {
        call: ToolCall,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        result: Option<ToolResultData>,
    },
    /// Replay-only segmented thinking block emitted by an external harness.
    /// Excluded from native model wires (`model/history.rs`) so switching to a
    /// native model never forwards unsigned harness thinking blocks.
    HarnessThinking {
        text: String,
    },
    /// Replay-only ordered prose segment emitted by an external harness so
    /// `/resume` preserves interleaved `thinking -> prose -> tool -> thinking -> prose`
    /// ordering without altering the canonical `Assistant` record used on native wires.
    HarnessText {
        text: String,
    },
    DecisionRecorded {
        record: crate::DecisionRecord,
    },
    DecisionReviewed {
        record: crate::DecisionRecord,
    },
    AgentReport {
        report: String,
        transcript: String,
    },
    AgentPartialReport {
        agent_id: String,
        text: String,
    },
    SubtreeGrowthDelivered {
        launches: Vec<String>,
    },
    AgentFinalizeRequested {
        target: String,
        agents: Vec<String>,
    },
    AgentFinalTurn,
    AgentFinalized,
    RootMailSuspended,
    AgentAsked {
        target: String,
        question: String,
        answer: Option<String>,
        error: Option<String>,
    },
    AgentStopped {
        target: String,
        reason: String,
        report: String,
    },
    AgentRequest {
        checkpoint: Box<crate::model::ChildRequest>,
    },
    Usage {
        usage: UsageRecord,
    },
    SettingChange {
        key: String,
        value: Value,
        /// The effective value before the change (null is one too); absent
        /// when no agent is told.
        #[serde(
            default,
            deserialize_with = "present",
            skip_serializing_if = "Option::is_none"
        )]
        before: Option<Value>,
    },
    /// The owning agent was told this effective setting value.
    SettingNoticed {
        key: String,
        value: Value,
    },
    TitleChange {
        title: String,
        source: TitleSource,
    },
    HiddenForkOutcome {
        outcome: HiddenForkOutcome,
    },
    Compaction {
        summary: String,
    },
    UserQueueUpserted {
        item: Box<UserQueueItem>,
    },
    UserInboxAdded {
        item: SessionInboxItem,
    },
    UserInboxRead {
        id: String,
    },
    HeartbeatUpserted {
        heartbeat: Box<HeartbeatRecord>,
    },
}
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TitleSource {
    #[default]
    Auto,
    User,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HiddenForkOutcome {
    /// Text-answer contracts may complete without a supplied function call.
    #[serde(default)]
    pub accepted_plain_text: bool,
    pub purpose: String,
    pub copy: usize,
    pub steps: usize,
    pub succeeded: bool,
    pub reason: Option<String>,
    pub author_prefix_bytes: usize,
    pub author_prefix_sha256: String,
    pub cache_hit_observed: bool,
}
/// Durable execution metadata, separate from the existing registry row.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentExecution {
    pub title: String,
    #[serde(default)]
    pub spawning_context: Option<u32>,
    #[serde(default)]
    pub max_descendants: Option<u64>,
    pub model_policy: Vec<crate::ModelPolicy>,
    #[serde(deserialize_with = "launch_identity")]
    pub launch_id: String,
    pub original_task: String,
    #[serde(default)]
    pub reasoning_effort: Option<String>,
    pub agent_id: String,
    pub cwd: std::path::PathBuf,
    pub remaining_depth: Option<usize>,
    pub task: String,
    pub background: bool,
}
/// Keeps an explicit null apart from an absent field.
fn present<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<Option<Value>, D::Error> {
    Value::deserialize(deserializer).map(Some)
}
fn launch_identity<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<String, D::Error> {
    let id = String::deserialize(deserializer)?;
    if id.is_empty() {
        return Err(serde::de::Error::custom("launchId must be nonempty"));
    }
    Ok(id)
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct JobRecord {
    pub id: String,
    pub owner: String,
    pub kind: String,
    pub status: String,
    pub command: String,
    pub agent_id: Option<String>,
    pub started: String,
    pub updated: String,
    pub output_bytes: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_path: Option<std::path::PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<Value>,
    pub report: Option<String>,
    pub transcript: Option<String>,
}
impl JobRecord {
    pub fn running(&self) -> bool {
        self.status == "running"
    }
}
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Tokens {
    /// Total input, including cache reads and writes, on every wire.
    pub input_tokens: Option<u64>,
    pub output_tokens: Option<u64>,
    pub cache_read_tokens: Option<u64>,
    pub cache_write_tokens: Option<u64>,
    pub reasoning_tokens: Option<u64>,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UsageRecord {
    pub call_id: String,
    pub session_id: String,
    pub agent_id: String,
    pub provider: String,
    pub endpoint: String,
    pub attempt: usize,
    #[serde(default)]
    pub input_estimate: Option<u64>,
    pub model: String,
    pub kind: String,
    pub tokens: Tokens,
    pub cost_usd: Option<f64>,
    pub partial: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_used: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_window: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quota: Option<Value>,
}
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ErrorKind {
    Auth,
    Network,
    Billing,
    RateLimit,
    ContextOverflow,
    BadRequest,
    Unavailable,
    LockConflict,
    ReadOnly,
}
#[derive(Clone, Debug, Serialize, Deserialize, thiserror::Error)]
#[error("{message}")]
pub struct EngineError {
    pub kind: ErrorKind,
    pub message: String,
    pub retryable: bool,
    pub retry_after_secs: Option<u64>,
    /// The context limit the provider stated while rejecting the request as
    /// too long, when its response carried one (`None` = not stated).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_limit: Option<u64>,
}
impl EngineError {
    pub fn bad(message: impl Into<String>) -> Self {
        Self {
            kind: ErrorKind::BadRequest,
            message: message.into(),
            retryable: false,
            retry_after_secs: None,
            context_limit: None,
        }
    }
    pub fn unavailable(message: impl Into<String>) -> Self {
        Self {
            kind: ErrorKind::Unavailable,
            message: message.into(),
            retryable: true,
            retry_after_secs: None,
            context_limit: None,
        }
    }
    pub fn network(message: impl Into<String>) -> Self {
        Self {
            kind: ErrorKind::Network,
            ..Self::unavailable(message)
        }
    }
    pub fn cancelled() -> Self {
        Self {
            kind: ErrorKind::Unavailable,
            message: "turn cancelled".into(),
            retryable: false,
            retry_after_secs: None,
            context_limit: None,
        }
    }
}
/// Native wire items retain their original order, IDs, phases and opaque signatures.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NativeReplay {
    pub provider: String,
    pub model: String,
    pub wire: code_config::ProviderType,
    pub items: Vec<Value>,
}
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum CompletionStatus {
    #[default]
    EndTurn,
    ToolUse,
    OutputLimit,
    Refusal,
    Filtered,
    Paused,
    Incomplete,
    Cancelled,
}
impl CompletionStatus {
    pub fn executable(&self) -> bool {
        matches!(self, Self::EndTurn | Self::ToolUse)
    }
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::EndTurn => "end_turn",
            Self::ToolUse => "tool_use",
            Self::OutputLimit => "max_tokens",
            Self::Refusal => "refusal",
            Self::Filtered => "content_filter",
            Self::Paused => "pause_turn",
            Self::Incomplete => "incomplete",
            Self::Cancelled => "cancelled",
        }
    }
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EventEnvelope {
    pub version: u32,
    #[serde(rename = "eventId")]
    pub id: String,
    pub session_id: String,
    pub agent_id: String,
    pub turn_id: Option<String>,
    pub attempt_id: Option<String>,
    pub sequence: u64,
    pub ts: String,
    /// What the user typed, where this event delivers it (see `user_words`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub words: Option<String>,
    /// Atomic root-steer ledger transition persisted on the exact same JSONL
    /// line as `event` so crash recovery applies both or neither.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub root_steer_transition: Option<Box<RootSteerTransition>>,
    #[serde(flatten)]
    pub event: HistoryEvent,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct QuestionRecord {
    #[serde(default)]
    pub discussing: bool,
    #[serde(default)]
    pub call_id: Option<String>,
    #[serde(deserialize_with = "question_set")]
    pub questions: Vec<QuestionSpec>,
    #[serde(default)]
    pub answers: Option<Vec<QuestionAnswer>>,
    #[serde(default)]
    pub blocking: bool,
    pub id: String,
    pub asker: String,
    pub recipient: Option<String>,
    pub breadcrumb: String,
    pub text: String,
    pub answer: Option<String>,
    pub note: Option<String>,
}
fn question_set<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Vec<QuestionSpec>, D::Error> {
    let questions = Vec::<QuestionSpec>::deserialize(deserializer)?;
    if questions.is_empty() {
        return Err(serde::de::Error::custom("at least one question required"));
    }
    Ok(questions)
}
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum QuestionKind {
    #[default]
    Text,
    Choice,
    Boolean,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct QuestionOption {
    pub label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct QuestionSpec {
    #[serde(default)]
    pub id: String,
    pub text: String,
    pub kind: QuestionKind,
    #[serde(default)]
    pub options: Vec<QuestionOption>,
    #[serde(default)]
    pub multi_select: bool,
    #[serde(default = "complete_call")]
    pub allow_other: bool,
}
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct QuestionAnswer {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    pub id: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub labels: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub other: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub boolean: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub skipped: bool,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "decision", rename_all = "snake_case")]
pub enum ApprovalDecision {
    Once,
    Session,
    Deny {
        feedback: String,
    },
    /// Decide the call again as the session is now; a missing safety model
    /// is discovered again first.
    Retry,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ApprovalRequest {
    pub id: String,
    pub call_id: String,
    #[serde(default)]
    pub parent_call_id: Option<String>,
    pub agent_id: String,
    pub breadcrumb: String,
    pub tool: String,
    pub job_id: Option<String>,
    pub target: Option<String>,
    pub diff: Option<String>,
    pub command: Option<String>,
    pub requested: Value,
    pub resolved: Value,
    pub reason: String,
    #[serde(default)]
    pub sidecar_verdict: Option<String>,
    #[serde(default)]
    pub sidecar_reason: Option<String>,
    #[serde(default)]
    pub sidecar_hint: Option<String>,
    /// What "allow for session" would grant; None means the operation can
    /// only be allowed once, so no session choice is offered.
    pub grant_key: Option<String>,
    /// For shell grants, the directory the grant is limited to.
    #[serde(default)]
    pub grant_scope: Option<String>,
    /// The safety model was discovered and is not available. `Retry` runs its
    /// discovery again; choosing another safety model or manual mode also
    /// decides the call again.
    #[serde(default)]
    pub safety_unavailable: bool,
}
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ContextMeter {
    pub used: u64,
    pub window: Option<u64>,
    pub output_reservation: u64,
    pub source: String,
    pub warning: bool,
}
impl HistoryEvent {
    /// Attachments this event adds to the model's context.
    pub(crate) fn attachments_mut(&mut self) -> Box<dyn Iterator<Item = &mut Attachment> + '_> {
        fn attachment(input: &mut MediaInput) -> Option<&mut Attachment> {
            match input {
                MediaInput::Attachment { attachment } => Some(attachment),
                MediaInput::Url { .. } => None,
            }
        }
        match self {
            HistoryEvent::User { attachments, .. } => Box::new(attachments.iter_mut()),
            HistoryEvent::ToolResult { details, .. } => {
                Box::new(details.media.iter_mut().filter_map(attachment))
            }
            _ => Box::new(std::iter::empty()),
        }
    }
}
/// Records the text that stands for each named attachment from now on.
pub(crate) fn drop_media(
    history: &mut [HistoryEvent],
    placeholders: &std::collections::BTreeMap<String, String>,
) {
    for attachment in history.iter_mut().flat_map(HistoryEvent::attachments_mut) {
        if attachment.placeholder.is_none() {
            attachment.placeholder = placeholders.get(&attachment.path).cloned();
        }
    }
}
/// Durable delivery state of an external-harness root live mid-turn steer.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RootSteerStatus {
    Dispatched,
    Accepted,
    Refused,
    Indeterminate,
    ResolvedResend,
    ResolvedDismiss,
    Delivered,
}

/// Atomic root-steer ledger state transition embedded on an [`EventEnvelope`]
/// (e.g. marking a steer `Accepted`/`Delivered` alongside `HistoryEvent::User`,
/// or superseding a prior steer ID alongside a fresh `RootSteer::Dispatched`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RootSteerTransition {
    pub steer_id: String,
    pub status: RootSteerStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// User resolution for an indeterminate external-harness live mid-turn steer.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IndeterminateSteerResolution {
    Resend,
    Dismiss,
}

/// An external-harness root live steer whose remote delivery could not be
/// confirmed and requires explicit user resolution (`Resend` or `Dismiss`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct IndeterminateSteer {
    pub steer_id: String,
    pub text: String,
    pub harness: String,
    pub reason: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub queue_id: Option<u64>,
}

/// The single reducer used by live commits, resume, snapshots and fork.
pub fn reduce(history: &mut Vec<HistoryEvent>, event: &HistoryEvent) {
    match event {
        HistoryEvent::SubscriptionNotice { text, .. } => {
            history.push(HistoryEvent::SystemReminder { text: text.clone() })
        }
        HistoryEvent::AgentRequest { .. }
        | HistoryEvent::CompactionDraftRejected { .. }
        | HistoryEvent::MediaDescribed { .. }
        | HistoryEvent::AssetReleased { .. }
        | HistoryEvent::SettingChange { .. }
        | HistoryEvent::SettingNoticed { .. }
        | HistoryEvent::UserSpoke
        | HistoryEvent::RootSteer { .. }
        | HistoryEvent::ApprovalLedger { .. }
        | HistoryEvent::UserQueueUpserted { .. }
        | HistoryEvent::UserInboxAdded { .. }
        | HistoryEvent::UserInboxRead { .. }
        | HistoryEvent::HeartbeatUpserted { .. } => {}
        HistoryEvent::ThinkingUpdate {
            assistant,
            call_id,
            reasoning,
        } => {
            let target = if let Some(id) = call_id {
                history.iter_mut().find(|e|matches!(e,HistoryEvent::Assistant{tool_calls,..}if tool_calls.iter().any(|c|&c.id == id)))
            } else {
                history
                    .iter_mut()
                    .filter(|e| matches!(e, HistoryEvent::Assistant { .. }))
                    .nth(*assistant)
            };
            if let Some(HistoryEvent::Assistant {
                reasoning: prior,
                replay,
                ..
            }) = target
            {
                *prior = reasoning.clone();
                *replay = None;
            }
        }
        HistoryEvent::Pruned {
            history: replacement,
            ..
        } => *history = replacement.clone(),
        HistoryEvent::HistoryReplace {
            history: replacement,
            ..
        } => *history = replacement.clone(),
        HistoryEvent::MediaShed { placeholders } => drop_media(history, placeholders),
        HistoryEvent::CallUpdate { call, .. } => {
            for h in history.iter_mut().rev() {
                if let HistoryEvent::Assistant {
                    tool_calls, replay, ..
                } = h
                    && let Some(c) = tool_calls.iter_mut().find(|c| c.id == call.id)
                {
                    *c = call.clone();
                    if let Some(replay) = replay {
                        for item in &mut replay.items {
                            match replay.wire {
                                code_config::ProviderType::Anthropic
                                    if item["type"] == "tool_use" && item["id"] == call.id =>
                                {
                                    item["input"] = call.replay_arguments();
                                    item["name"] = Value::String(call.name.clone());
                                }
                                code_config::ProviderType::OpenaiResponses
                                    if item["type"] == "function_call"
                                        && (item["call_id"] == call.id
                                            || item["id"] == call.id) =>
                                {
                                    item["arguments"] =
                                        Value::String(call.replay_arguments().to_string());
                                    item["name"] = Value::String(call.name.clone());
                                }
                                _ => {}
                            }
                        }
                    }
                    break;
                }
            }
        }
        _ => history.push(event.clone()),
    }
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum EngineEvent {
    SkillSuggested {
        suggestion: SkillSuggestion,
    },
    /// Metadata only. Terminal bytes use Session::subscribe_terminals.
    TerminalChanged {
        terminal: crate::terminals::TerminalInfo,
    },
    UserQueueChanged {
        item: Box<UserQueueItem>,
        waiting_count: usize,
    },
    UserInboxChanged {
        unread_count: usize,
    },
    UserScriptPrompt {
        request: UserScriptPromptRequest,
    },
    UserScriptPromptClosed {
        item_id: String,
        prompt_id: String,
    },
    HeartbeatChanged {
        heartbeat: Box<HeartbeatRecord>,
        active_count: usize,
    },
    DecisionUpdated {
        record: Box<crate::DecisionRecord>,
        open_count: usize,
    },
    GuidanceSelected {
        selection: crate::guidance_selector::GuidanceSelection,
    },
    SubscriptionNotice {
        agent_id: String,
        changes: Vec<crate::subscriptions::SubscriptionChange>,
        overflow: bool,
    },
    ScopeRequestUpdate {
        request: crate::scopes::ScopeRequest,
    },
    ReviewerGuidanceTrustRequest {
        request: crate::ReviewerGuidanceRequest,
    },
    /// A change of the approval ledger asks for the user's confirmation; see
    /// `Session::resolve_ledger_request`.
    LedgerRequest {
        request: crate::LedgerRequest,
    },
    /// The request `id` was answered or has nothing left to ask.
    LedgerRequestClosed {
        id: String,
    },
    /// The approval ledger changed; `Session::approval_ledger` has it. `error`: a
    /// project or global ledger newly cannot be read, and reviews fail until it is
    /// fixed or removed.
    LedgerChanged {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error: Option<String>,
    },
    IdleCompacted,
    RootCompactionSuggested {
        used: u64,
        window: u64,
        threshold: f64,
    },
    /// Background discovery completed; call Session::configuration for the new snapshot.
    DiscoveryUpdated {
        errors: Vec<String>,
    },
    GoalDraft {
        contract: crate::goal::GoalContract,
    },
    GoalUpdate {
        state: Box<crate::goal_controller::GoalRun>,
    },
    #[serde(rename_all = "camelCase")]
    ProposalRequest {
        agent_id: String,
        proposal: crate::goal::Proposal,
    },
    #[serde(rename_all = "camelCase")]
    RoadblockRequest {
        agent_id: String,
        roadblock: crate::goal::Roadblock,
    },
    /// The session's frontend queue changed; query Session::queued_messages.
    QueueChanged,
    /// A compaction waits for root's turn to end, or a waiting one changed.
    CompactionQueued {
        compaction: crate::QueuedCompaction,
    },
    /// The queued compaction starts; its turn follows.
    CompactionStarted {
        compaction: crate::QueuedCompaction,
    },
    /// The queued compaction will not run.
    CompactionDropped {
        compaction: crate::QueuedCompaction,
    },
    QueuedMessageDelivered {
        message: crate::QueuedMessage,
    },
    IndeterminateSteer {
        steer: IndeterminateSteer,
    },
    IndeterminateSteerResolved {
        steer_id: String,
        resolution: IndeterminateSteerResolution,
    },
    MovedToBackground {
        call_id: String,
        job_id: String,
        reason: String,
    },
    #[serde(rename_all = "camelCase")]
    ForkChat {
        fork_id: String,
        question_id: String,
        asker: String,
        kind: String,
        text: String,
        messages: Vec<crate::ForkChatMessage>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        tool_call: Option<ToolCall>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        tool_result: Option<ToolResultData>,
    },
    TitleChanged {
        title: String,
        source: TitleSource,
    },
    HiddenForkFinished {
        outcome: HiddenForkOutcome,
    },
    #[serde(rename_all = "camelCase")]
    ScriptCall {
        call: ToolCall,
        parent_call_id: Option<String>,
        result: Option<ToolResultData>,
        job_id: Option<String>,
        agent_id: String,
        tool: String,
        args_summary: String,
        status: String,
    },
    /// Child display events are wrapped; canonical envelopes and usage already carry identity.
    #[serde(rename_all = "camelCase")]
    AgentEvent {
        agent_id: String,
        breadcrumb: String,
        event: Box<EngineEvent>,
    },
    AgentStarted {
        agent: crate::sessions::AgentRecord,
        execution: AgentExecution,
        breadcrumb: String,
        #[serde(default, rename = "taskCallId")]
        task_call_id: Option<String>,
    },
    #[serde(rename_all = "camelCase")]
    AgentStatus {
        agent_id: String,
        status: String,
        breadcrumb: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        question_id: Option<String>,
    },
    /// Action executed by an external harness without requesting cockpit-code permission.
    #[serde(rename_all = "camelCase")]
    HarnessNotGated {
        tool_call_id: String,
        title: String,
        action_kind: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        harness: Option<String>,
    },
    /// Background startup capability probe finished for one or more external harnesses.
    #[serde(rename_all = "camelCase")]
    HarnessCapabilitiesUpdated {
        probing: Vec<String>,
    },
    /// Session or config harness enable/disable state changed.
    HarnessesChanged,
    #[serde(rename_all = "camelCase")]
    AgentFinished {
        agent_id: String,
        status: String,
        report: String,
        transcript: String,
        breadcrumb: String,
    },
    AgentMessage {
        from: String,
        to: String,
        text: String,
        breadcrumb: String,
    },
    Job {
        job: JobRecord,
    },
    Committed {
        envelope: EventEnvelope,
    },
    Context {
        meter: ContextMeter,
    },
    ApprovalRequest {
        request: ApprovalRequest,
    },
    #[serde(rename_all = "camelCase")]
    SafetyReview {
        call_id: String,
        agent_id: String,
        breadcrumb: String,
        model: String,
        /// `discovering` (the safety model is not known yet), `queued`
        /// (waiting for its model slot), `started` or `finished`.
        phase: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        verdict: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
        /// How long the review took; set when it finished.
        #[serde(skip_serializing_if = "Option::is_none")]
        elapsed_ms: Option<u64>,
    },
    Question {
        question: QuestionRecord,
    },
    SessionClaimed {
        session_id: String,
        message: String,
    },
    PartialCompletion {
        status: CompletionStatus,
        native_reason: String,
        text: String,
    },
    Text {
        delta: String,
    },
    /// A model call of the agent finished streaming: sent on the agent's
    /// event stream after the call's last delta, so the next text is a new
    /// reply.
    ReplyEnd,
    Reasoning {
        delta: String,
    },
    ToolCallDelta {
        index: usize,
        id: Option<String>,
        name: Option<String>,
        arguments: String,
    },
    ToolStart {
        call: ToolCall,
    },
    ToolEnd {
        id: String,
        name: String,
        output: String,
        is_error: bool,
        #[serde(flatten)]
        details: ToolResultDetails,
    },
    Usage {
        usage: UsageRecord,
    },
    Reconnecting {
        attempt: usize,
        delay_ms: u64,
    },
    Pruned {
        report: crate::PruneReport,
    },
    ModelSwitched {
        from: String,
        to: String,
        reason: String,
    },
    Retry {
        attempt: usize,
        delay_ms: u64,
        /// Why the attempt failed (the error's first line), for display.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
    },
    /// Discard the current partial assistant response before replaying the request.
    StreamReset {
        attempt: usize,
    },
    Error {
        error: EngineError,
    },
    TurnEnd {
        stop_reason: String,
    },
}

/// Safety review outcome for a user-run action (warn only, never blocks).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UserReviewStatus {
    Safe,
    Warn,
    NotReviewed,
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UserActionReview {
    pub status: UserReviewStatus,
    pub reason: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hint: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    pub reviewed_revision: u64,
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum UserActionKind {
    #[serde(rename_all = "camelCase")]
    Terminal {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        command: Option<String>,
        cwd: std::path::PathBuf,
        run_once: bool,
    },
    #[serde(rename_all = "camelCase")]
    UserScript {
        code: String,
        cwd: std::path::PathBuf,
        cpu_secs: u64,
        max_calls: usize,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        model: Option<String>,
    },
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UserActionStatus {
    Queued,
    Opened,
    Running,
    Completed,
    Failed,
    Rejected,
    Cancelled,
}
impl UserActionStatus {
    pub fn is_waiting(self) -> bool {
        matches!(self, Self::Queued | Self::Opened | Self::Running)
    }
    pub fn is_final(self) -> bool {
        !self.is_waiting()
    }
}
/// One lasting per-session queued user-run action (`terminal` or `user_script`).
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UserQueueItem {
    pub id: String,
    pub agent_id: String,
    pub breadcrumb: String,
    pub prompt: String,
    #[serde(flatten)]
    pub kind: UserActionKind,
    pub share: crate::terminals::ShareMode,
    pub wait: String,
    pub status: UserActionStatus,
    pub opened: bool,
    #[serde(default)]
    pub changed_by_agent: bool,
    pub revision: u64,
    pub review: UserActionReview,
    pub created_at: String,
    pub updated_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub terminal_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<Value>,
    #[serde(default)]
    pub result_delivered: bool,
}
/// Kind of interactive user prompt requested by a running `user_script`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum UserScriptPromptKind {
    Secret,
    Text {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        default: Option<String>,
    },
    Confirm,
    #[serde(rename_all = "camelCase")]
    Choose {
        options: Vec<String>,
        multiple: bool,
        allow_custom: bool,
    },
}
/// Metadata for an active interactive prompt from a user-run script.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UserScriptPromptRequest {
    pub item_id: String,
    pub prompt_id: String,
    pub breadcrumb: String,
    pub prompt: String,
    #[serde(flatten)]
    pub kind: UserScriptPromptKind,
}
/// In-process answer from the frontend to a running `user_script` prompt.
/// Deliberately NOT Serialize/Deserialize so secret answers can never be journaled.
pub enum UserScriptPromptAnswer {
    Secret(String),
    Text(String),
    Confirm(bool),
    Choose(Vec<String>),
    Cancel,
}
impl Drop for UserScriptPromptAnswer {
    fn drop(&mut self) {
        if let Self::Secret(s) = self {
            let mut bytes = std::mem::take(s).into_bytes();
            let cap = bytes.capacity();
            let ptr = bytes.as_mut_ptr();
            // SAFETY: `ptr` points to a valid allocation of `cap` bytes owned by `bytes`.
            unsafe {
                for i in 0..cap {
                    std::ptr::write_volatile(ptr.add(i), 0);
                }
            }
            std::sync::atomic::compiler_fence(std::sync::atomic::Ordering::SeqCst);
            bytes.clear();
        }
    }
}
impl std::fmt::Debug for UserScriptPromptAnswer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Secret(_) => f.write_str("UserScriptPromptAnswer::Secret([secret])"),
            Self::Text(_) => f.write_str("UserScriptPromptAnswer::Text(<redacted>)"),
            Self::Confirm(v) => f.debug_tuple("Confirm").field(v).finish(),
            Self::Choose(v) => f.debug_tuple("Choose").field(&v.len()).finish(),
            Self::Cancel => f.write_str("UserScriptPromptAnswer::Cancel"),
        }
    }
}
/// Fallback session inbox item when an asking agent and its parents cannot be resumed.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionInboxItem {
    pub id: String,
    pub source_item_id: String,
    pub agent_id: String,
    pub breadcrumb: String,
    pub summary: String,
    pub created_at: String,
    #[serde(default)]
    pub read: bool,
}
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionTotals {
    pub calls: u64,
    #[serde(default)]
    pub token_reported_calls: u64,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_read_tokens: u64,
    pub cache_write_tokens: u64,
    pub known_cost_usd: f64,
    pub known_cost_calls: u64,
    pub unknown_cost_calls: u64,
}
impl SessionTotals {
    pub fn add(&mut self, usage: &UsageRecord) {
        self.calls += 1;
        if usage.tokens.input_tokens.is_some()
            || usage.tokens.output_tokens.is_some()
            || usage.tokens.cache_read_tokens.is_some()
            || usage.tokens.cache_write_tokens.is_some()
            || usage.tokens.reasoning_tokens.is_some()
        {
            self.token_reported_calls += 1;
        }
        self.input_tokens += usage.tokens.input_tokens.unwrap_or(0);
        self.output_tokens += usage.tokens.output_tokens.unwrap_or(0);
        self.cache_read_tokens += usage.tokens.cache_read_tokens.unwrap_or(0);
        self.cache_write_tokens += usage.tokens.cache_write_tokens.unwrap_or(0);
        match usage.cost_usd {
            Some(cost) => {
                self.known_cost_usd += cost;
                self.known_cost_calls += 1;
            }
            None => self.unknown_cost_calls += 1,
        }
    }
    /// True when at least one usage call reported token counts or USD cost.
    pub fn has_reported_usage(&self) -> bool {
        self.token_reported_calls > 0 || self.known_cost_calls > 0
    }
    pub fn cost_display(&self) -> String {
        if self.known_cost_calls == 0 {
            "cost unknown".into()
        } else {
            let precision = if self.known_cost_usd < 0.01 { 4 } else { 2 };
            format!(
                "${:.*}{}",
                precision,
                self.known_cost_usd,
                if self.unknown_cost_calls > 0 { "+" } else { "" }
            )
        }
    }
    pub fn summary(&self) -> String {
        format!(
            "Usage: {} calls; {} input, {} output, {} cache read, {} cache write tokens; {}",
            self.calls,
            self.input_tokens,
            self.output_tokens,
            self.cache_read_tokens,
            self.cache_write_tokens,
            self.cost_display()
        )
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HeartbeatStatus {
    Active,
    Completed,
    Expired,
    Stopped,
    Cancelled,
    Ended,
}

impl HeartbeatStatus {
    pub fn is_active(self) -> bool {
        matches!(self, Self::Active)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HeartbeatRecord {
    pub id: String,
    pub agent_id: String,
    pub breadcrumb: String,
    #[serde(default)]
    pub label: Option<String>,
    pub interval_secs: u64,
    pub max_duration_secs: u64,
    #[serde(default)]
    pub max_count: Option<u64>,
    pub fired_count: u64,
    pub status: HeartbeatStatus,
    pub created_at: String,
    pub expires_at: String,
    pub next_fire_at: String,
    pub last_check_at: String,
    pub updated_at: String,
    #[serde(default)]
    pub end_reason: Option<String>,
}

/// Format a human-readable attribution message for an external harness action
/// that ran under the user's harness pre-approval settings without prompting
/// cockpit-code's permission gate.
pub fn format_harness_preapproved(harness: Option<&str>, action_kind: &str, title: &str) -> String {
    let who = harness
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("harness");
    format!("approved by {who} settings — {action_kind}: {title}")
}

/// Format a human-readable notice for a persisted external-harness permission
/// decision (primarily rejections surfaced in `/resume`, ACP replay, and resumed context).
pub fn format_harness_permission(
    harness: Option<&str>,
    action_kind: &str,
    title: &str,
    decision: &str,
    reason: Option<&str>,
) -> String {
    let who = harness
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("harness");
    let verb = match decision {
        "allow" => "allowed",
        "cancel" => "cancelled",
        _ => "denied",
    };
    match reason.map(str::trim).filter(|s| !s.is_empty()) {
        Some(why) => format!("{verb} {who} {action_kind}: {title} ({why})"),
        None => format!("{verb} {who} {action_kind}: {title}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn assert_required_fields<T: Serialize + serde::de::DeserializeOwned>(
        value: serde_json::Value,
        fields: &[&str],
    ) {
        let record: T = serde_json::from_value(value).unwrap();
        let saved = serde_json::to_value(record).unwrap();
        let restored: T = serde_json::from_value(saved.clone()).unwrap();
        assert_eq!(serde_json::to_value(restored).unwrap(), saved);
        for field in fields {
            let mut missing = saved.clone();
            assert!(missing.as_object_mut().unwrap().remove(*field).is_some());
            let error = serde_json::from_value::<T>(missing).err().unwrap();
            assert!(error.to_string().contains(field), "{field}: {error}");
        }
    }

    #[test]
    fn stored_tool_calls_preserve_incomplete_calls_and_require_completeness() {
        for complete in [false, true] {
            assert_required_fields::<ToolCall>(
                serde_json::json!({"id":"call", "name":"shell", "arguments":{}, "complete":complete}),
                &["complete"],
            );
        }
    }

    #[test]
    fn stored_assistant_events_require_completion_metadata() {
        assert_required_fields::<HistoryEvent>(
            serde_json::json!({"kind":"assistant", "text":"partial", "reasoning":[],
                "tool_calls":[], "status":"output_limit", "native_reason":"max_tokens"}),
            &["status", "native_reason"],
        );
    }

    #[test]
    fn stored_usage_requires_attribution_even_when_empty_or_zero() {
        assert_required_fields::<UsageRecord>(
            serde_json::json!({"callId":"call", "sessionId":"", "agentId":"", "provider":"p",
                "endpoint":"p:command", "attempt":0, "model":"p/m", "kind":"agent",
                "tokens":{}, "costUsd":null, "partial":false}),
            &["sessionId", "agentId", "provider", "endpoint", "attempt"],
        );
    }

    #[test]
    fn stored_approval_requests_require_call_identity() {
        assert_required_fields::<ApprovalRequest>(
            serde_json::json!({"id":"approval", "callId":"call", "agentId":"root",
                "breadcrumb":"root", "tool":"shell", "requested":{}, "resolved":{},
                "reason":"approval"}),
            &["callId"],
        );
    }

    fn question_record() -> serde_json::Value {
        serde_json::json!({"id":"set", "asker":"root", "recipient":null, "breadcrumb":"root",
            "text":"Proceed?", "answer":null, "note":null,
            "questions":[{"id":"q1", "text":"Proceed?", "kind":"boolean"}]})
    }

    #[test]
    fn question_storage_requires_a_nonempty_structured_set() {
        let value = question_record();
        let question: QuestionRecord = serde_json::from_value(value.clone()).unwrap();
        assert_eq!(question.questions[0].kind, QuestionKind::Boolean);
        let round_trip: QuestionRecord =
            serde_json::from_value(serde_json::to_value(question).unwrap()).unwrap();
        assert_eq!(round_trip.questions[0].id, "q1");
        let mut empty = value.clone();
        empty["questions"] = serde_json::json!([]);
        assert!(serde_json::from_value::<QuestionRecord>(empty).is_err());
        let mut missing = value;
        missing.as_object_mut().unwrap().remove("questions");
        assert!(serde_json::from_value::<QuestionRecord>(missing).is_err());
    }

    #[test]
    fn question_answer_events_use_structured_answers_only() {
        let event = HistoryEvent::QuestionsAnswered {
            id: "set".into(),
            answers: vec![QuestionAnswer {
                id: "q1".into(),
                boolean: Some(true),
                ..Default::default()
            }],
        };
        let value = serde_json::to_value(event).unwrap();
        assert_eq!(value["kind"], "questions_answered");
        assert!(serde_json::from_value::<HistoryEvent>(value).is_ok());
        assert!(
            serde_json::from_value::<HistoryEvent>(
                serde_json::json!({"kind":"answer", "id":"set", "text":"yes"})
            )
            .is_err()
        );
    }

    #[test]
    fn launch_storage_requires_a_current_nonempty_identity() {
        let value = serde_json::json!({"launchId":"launch", "agentId":"child", "cwd":".",
            "title":"", "modelPolicy":[],
            "remainingDepth":null, "originalTask":"original", "task":"task", "background":false});
        assert_required_fields::<AgentExecution>(value.clone(), &["title", "modelPolicy"]);
        let execution: AgentExecution = serde_json::from_value(value.clone()).unwrap();
        assert_eq!(execution.launch_id, "launch");
        assert_eq!(execution.original_task, "original");
        let round_trip: AgentExecution =
            serde_json::from_value(serde_json::to_value(&execution).unwrap()).unwrap();
        assert_eq!(round_trip.original_task, "original");
        let mut no_original = value.clone();
        no_original.as_object_mut().unwrap().remove("originalTask");
        assert!(serde_json::from_value::<AgentExecution>(no_original).is_err());
        let mut missing = value.clone();
        missing.as_object_mut().unwrap().remove("launchId");
        assert!(serde_json::from_value::<AgentExecution>(missing).is_err());
        let mut empty = value;
        empty["launchId"] = serde_json::json!("");
        assert!(serde_json::from_value::<AgentExecution>(empty).is_err());
    }
}
