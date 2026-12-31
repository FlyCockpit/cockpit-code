//! Builtin tools. Every dispatch passes through PermissionGate; policy is external to tools.
mod file_write;
use file_write::{check_space, publish_file, stage_file};
mod data_syntax;
mod edit_match;
pub(crate) mod elision;
pub(crate) mod generate;
pub(crate) mod ignore_files;
pub(crate) mod lsp;
pub(crate) mod media;
mod own_changes;
pub(crate) use own_changes::Hidden;
mod paging;
pub(crate) use paging::{numbered, text};
pub(crate) mod shell_compress;
mod shell_hints;
mod shells;
pub(crate) mod web;
use crate::{
    model::EventSender,
    schema::{EditHunk, EngineEvent, FileEdit, HistoryEvent, ToolCall, ToolResultDetails},
    spaces::{Space, Spaces},
};
use anyhow::{Context, Result, bail};
use async_trait::async_trait;
use grep_regex::RegexMatcherBuilder;
use grep_searcher::{SearcherBuilder, sinks};
#[cfg(unix)]
use ignore::WalkBuilder;
use serde::Serialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    io::{Read, Write},
    path::{Path, PathBuf},
    sync::{Arc, Mutex, OnceLock, Weak},
    time::Duration,
};
use tokio_util::sync::CancellationToken;

pub use crate::tool_definition::ToolDefinition;
pub(crate) use own_changes::Writes;
pub use shells::Shells;
pub(crate) use shells::{SecretRedactor, ShellLimits};
/// Authorization sees exactly the target, canonical arguments and diff execution will use.
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PreparedOperation {
    /// The shell a shell call runs in, empty for other tools.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub shell: String,
    pub requested: ToolCall,
    pub call: ToolCall,
    pub cwd: PathBuf,
    /// Shell execution directory; cwd remains the agent's permission boundary.
    pub execution_cwd: Option<PathBuf>,
    pub target: Option<PathBuf>,
    pub diff: Option<String>,
    pub command: Option<String>,
    pub spans: Vec<Value>,
    pub agent_id: String,
    pub breadcrumb: String,
    pub job_id: Option<String>,
    pub parent_call_id: Option<String>,
    pub edits: Vec<FileEdit>,
    #[serde(skip)]
    expected: Option<Vec<u8>>,
    #[serde(skip)]
    bytes: Option<Vec<u8>>,
    #[serde(skip)]
    note: String,
    /// Where outside the cwd a write may go as if inside.
    #[serde(skip)]
    space: Option<Space>,
    #[serde(skip)]
    unreviewed: Option<PathBuf>,
    /// The text a non-exact edit match replaces.
    #[serde(skip)]
    replaced: Option<String>,
    /// [`Self::named`] as it was when the call was made.
    #[serde(skip)]
    name: Option<PathBuf>,
    /// Made in a private chat beside the agent (a side chat or a question's fork):
    /// it never uses what the user allowed the agent for one time.
    #[serde(skip)]
    pub(crate) in_chat: bool,
    /// The external harness whose own shell runs this action, which gets
    /// that harness's environment rather than this session's.
    #[serde(skip)]
    pub(crate) harness: Option<String>,
}
impl PreparedOperation {
    pub(crate) fn expected_digest(&self) -> Option<String> {
        self.expected
            .as_ref()
            .map(|hash| hash.iter().map(|b| format!("{b:02x}")).collect())
    }
    pub fn metadata(call: ToolCall, cwd: PathBuf, target: Option<PathBuf>) -> Self {
        let mut canonical = call.clone();
        if let Some(path) = &target
            && matches!(
                call.name.as_str(),
                "read" | "write" | "edit" | "grep" | "glob"
            )
        {
            canonical.arguments["path"] = json!(path);
        }
        if let Some(path) = &target {
            if call.name == "shell" {
                canonical.arguments["cwd"] = json!(path);
            } else if call.name == "lsp" {
                canonical.arguments["file"] = json!(path);
            } else if crate::intel::NAMES.contains(&call.name.as_str()) {
                if call.name != "context_pack" {
                    canonical.arguments["path"] = json!(path);
                } else if call.arguments["kind"] == "path"
                    || (call.arguments["kind"]
                        .as_str()
                        .is_none_or(|kind| kind == "auto")
                        && call.arguments["target"].as_str().is_some_and(|raw| {
                            crate::paths::Resolver::new(cwd.clone())
                                .resolve(raw)
                                .is_ok_and(|p| p == *path && p.exists())
                        }))
                {
                    canonical.arguments["target"] = json!(path);
                }
            }
        }
        Self {
            shell: match call.name.as_str() {
                "shell" => call.arguments["shell"].as_str().unwrap_or("bash"),
                _ => "",
            }
            .to_owned(),
            execution_cwd: (call.name == "shell").then(|| target.clone()).flatten(),
            // Only a shell call has a command; tools that show one (web,
            // media) set it themselves.
            command: (call.name == "shell")
                .then(|| call.arguments["command"].as_str().map(str::to_owned))
                .flatten(),
            requested: call,
            call: canonical,
            cwd,
            target,
            diff: None,
            spans: vec![],
            agent_id: "root".into(),
            breadcrumb: "root".into(),
            job_id: None,
            parent_call_id: None,
            edits: vec![],
            expected: None,
            bytes: None,
            note: String::new(),
            space: None,
            unreviewed: None,
            replaced: None,
            name: None,
            in_chat: false,
            harness: None,
        }
    }
    /// The read a write or edit of existing text needs first. Like the write,
    /// it is judged by the path as requested too.
    fn pre_read(&self) -> Self {
        let mut read = self.clone();
        read.call.name = "read".into();
        read.requested.name = "read".into();
        read.call.arguments = json!({"path": self.target});
        read.requested.arguments = json!({"path": self.requested.arguments["path"]});
        read
    }
    /// The path as requested, expanded and decoded but with its symlinks kept.
    pub(crate) fn named(&self) -> Option<PathBuf> {
        let field = match self.call.name.as_str() {
            "generate" => "outPath",
            _ => "path",
        };
        let raw = self.requested.arguments[field].as_str().unwrap_or(".");
        self.name.clone().or_else(|| {
            crate::paths::Resolver::new(self.cwd.clone())
                .named(raw)
                .ok()
        })
    }
    /// Also judges this operation by an earlier name of its path, where that
    /// is the stricter of the two: a revision or a scope request starts from
    /// the resolved path.
    pub(crate) fn keep_name(&mut self, earlier: &Path) {
        let strictness = |path: &Path| {
            let name = path.file_name().unwrap_or_default().to_string_lossy();
            if crate::permissions::credential_path(path) {
                2
            } else {
                usize::from(name.starts_with('.'))
            }
        };
        if self
            .named()
            .is_some_and(|name| strictness(earlier) > strictness(&name))
        {
            self.requested.arguments["path"] = json!(earlier);
            self.name = Some(earlier.to_owned());
        }
    }
    pub fn outside(&self) -> bool {
        self.space.is_none()
            && self
                .target
                .as_ref()
                .is_some_and(|p| !p.starts_with(&self.cwd))
    }
    /// Finds the space a write's target lies in.
    pub(crate) fn locate(&mut self, spaces: &Spaces) -> Result<()> {
        self.unreviewed = (self.call.name == "shell")
            .then(|| spaces.unreviewed().map(Path::to_owned))
            .flatten();
        self.space = match (self.call.name.as_str(), &self.target) {
            ("write" | "edit" | "generate", Some(path)) => {
                let named = self.named().unwrap_or_else(|| path.clone());
                let credential = crate::permissions::credential_path(&named)
                    || crate::permissions::credential_path(path);
                spaces
                    .of(&named, path, &self.cwd)?
                    .filter(|space| !(space.reviewed && credential))
            }
            _ => None,
        };
        Ok(())
    }
    /// Where files are written without review, for a shell command.
    pub(crate) fn unreviewed(&self) -> Option<&Path> {
        self.unreviewed.as_deref()
    }
    /// A write in the session's own scratch directory.
    pub(crate) fn in_scratch(&self) -> bool {
        self.space.as_ref().is_some_and(|space| !space.reviewed)
    }
    pub(crate) fn in_space(&self) -> bool {
        self.space.is_some()
    }
    /// The session's shells decide which one a shell call that names none uses.
    pub(crate) fn with_shells(mut self, shells: &Shells) -> Self {
        if self.call.name == "shell" {
            self.shell = shells.name(self.call.arguments["shell"].as_str());
        }
        self
    }
    pub fn effective_cwd(&self) -> &Path {
        self.execution_cwd.as_deref().unwrap_or(&self.cwd)
    }
}
/// Request sent to the safety reviewer for a user-run action (`terminal` or `user_script`).
#[derive(Clone, Debug)]
pub struct UserRunReviewRequest {
    pub id: String,
    pub agent_id: String,
    pub breadcrumb: String,
    pub cwd: PathBuf,
    pub kind: crate::schema::UserActionKind,
    pub prompt: String,
    pub share: crate::terminals::ShareMode,
    pub changed_by_agent: bool,
    pub edited_by_user: bool,
    pub revision: u64,
}
#[async_trait]
pub trait PermissionGate: Send + Sync {
    /// Candidate selection precedes authorization; the dispatcher re-prepares every revision.
    async fn revise(
        &self,
        _operation: &PreparedOperation,
        _improve: bool,
        _cancel: &CancellationToken,
    ) -> Result<Option<(ToolCall, String)>> {
        Ok(None)
    }
    async fn authorize(
        &self,
        operation: &PreparedOperation,
        cancel: &CancellationToken,
    ) -> Result<()>;
    /// Fails if what the approval of `operation` rests on changed since: called
    /// just before it runs.
    fn confirm(&self, _operation: &PreparedOperation) -> Result<()> {
        Ok(())
    }
    /// Advisory review for a user-run action (warn only, never blocks).
    async fn review_user_action(
        &self,
        request: &UserRunReviewRequest,
        _cancel: &CancellationToken,
    ) -> crate::schema::UserActionReview {
        crate::schema::UserActionReview {
            status: crate::schema::UserReviewStatus::NotReviewed,
            reason: "no safety reviewer attached".into(),
            hint: None,
            model: None,
            reviewed_revision: request.revision,
        }
    }
    /// Holds any session ownership guard across the final filesystem replacement.
    fn commit(&self, action: Box<dyn FnOnce() -> Result<()> + Send + '_>) -> Result<()> {
        action()
    }
    /// Holds any session ownership guard across the final filesystem replacement,
    /// atomically enforcing `write_scope` under the same journal guard when requested.
    fn commit_checked(
        &self,
        _write_scope: Option<(&str, &Path)>,
        action: Box<dyn FnOnce() -> Result<()> + Send + '_>,
    ) -> Result<()> {
        self.commit(action)
    }
}
pub struct YoloGate;
#[async_trait]
impl PermissionGate for YoloGate {
    async fn authorize(
        &self,
        _operation: &PreparedOperation,
        _cancel: &CancellationToken,
    ) -> Result<()> {
        Ok(())
    }
}
/// Cancellation and the last check+rename take this same short barrier.
#[derive(Default)]
pub struct CommitBarrier {
    revoked: Mutex<bool>,
    parent: Mutex<Option<Arc<CommitBarrier>>>,
}
impl CommitBarrier {
    pub(crate) fn linked(parent: Arc<Self>) -> Self {
        Self {
            revoked: Mutex::new(false),
            parent: Mutex::new(Some(parent)),
        }
    }
    pub(crate) fn detach(&self) -> Result<()> {
        let revoked = self.revoked.lock().unwrap();
        if *revoked {
            bail!("cancelled before background adoption");
        }
        let mut parent = self.parent.lock().unwrap();
        if let Some(parent) = &*parent {
            parent.commit(|| Ok(()))?;
        }
        parent.take();
        Ok(())
    }
    pub fn revoke(&self) {
        *self.revoked.lock().unwrap() = true;
    }
    pub(crate) fn commit<T>(&self, action: impl FnOnce() -> Result<T>) -> Result<T> {
        let revoked = self.revoked.lock().unwrap();
        if *revoked {
            bail!("cancelled before commit");
        }
        let parent = self.parent.lock().unwrap();
        if let Some(parent) = &*parent {
            parent.commit(action)
        } else {
            action()
        }
    }
}
pub(crate) fn path_barrier(path: &Path) -> Arc<Mutex<()>> {
    static PATHS: OnceLock<Mutex<HashMap<PathBuf, Weak<Mutex<()>>>>> = OnceLock::new();
    let mut paths = PATHS.get_or_init(Mutex::default).lock().unwrap();
    paths.retain(|_, weak| weak.strong_count() > 0);
    if let Some(lock) = paths.get(path).and_then(Weak::upgrade) {
        return lock;
    }
    let lock = Arc::new(Mutex::new(()));
    paths.insert(path.to_owned(), Arc::downgrade(&lock));
    lock
}
#[derive(Clone)]
pub struct ToolBox {
    control: Weak<crate::Control>,
    scope_permit: Option<Arc<crate::scopes::ScopePermit>>,
    pub(crate) cwd: PathBuf,
    pub(crate) resolver: crate::paths::Resolver,
    agent_id: String,
    breadcrumb: String,
    job_id: Option<String>,
    parent_call_id: Option<String>,
    structured: bool,
    spaces: Option<Arc<Spaces>>,
    pub(crate) foreground: Option<Arc<crate::foreground::Output>>,
    launch: Option<(crate::tree::Launch, tokio::time::Instant)>,
    gate: Arc<dyn PermissionGate>,
    reads: Arc<Mutex<HashMap<PathBuf, Vec<u8>>>>,
    read_contents: Arc<Mutex<crate::file_notices::ReadMemory>>,
    own_writes: Arc<Mutex<Writes>>,
    /// The revisions of changed files this agent was last told about.
    announced: Arc<Mutex<HashMap<PathBuf, Vec<u8>>>>,
    lsp: Arc<lsp::Manager>,
    pub(crate) intel: Arc<crate::intel::Manager>,
    shell_history: Arc<Mutex<HashMap<String, shell_hints::History>>>,
    names: Arc<Mutex<crate::tool_names::Names>>,
    secret_redactor: Option<SecretRedactor>,
    /// Files this tool box never reads or searches: by (device, inode), and
    /// any file at these paths.
    hidden: Option<Arc<Hidden>>,
}
pub struct ToolOutput {
    pub details: ToolResultDetails,
    pub output: String,
    pub is_error: bool,
    pub canonical_call: ToolCall,
}
impl ToolBox {
    pub fn new(cwd: PathBuf, gate: Arc<dyn PermissionGate>) -> Self {
        Self {
            control: Weak::new(),
            scope_permit: None,
            resolver: crate::paths::Resolver::new(cwd.clone()),
            agent_id: "root".into(),
            breadcrumb: "root".into(),
            job_id: None,
            parent_call_id: None,
            structured: false,
            spaces: None,
            foreground: None,
            launch: None,
            cwd,
            gate,
            reads: Arc::default(),
            read_contents: Arc::default(),
            own_writes: Arc::default(),
            announced: Arc::default(),
            lsp: Arc::default(),
            intel: Arc::default(),
            shell_history: Arc::default(),
            names: Arc::default(),
            secret_redactor: None,
            hidden: None,
        }
    }
    /// A tool box whose session-dependent tools (jobs, scopes, terminals) reach `control`.
    pub(crate) fn attached(
        cwd: PathBuf,
        gate: Arc<dyn PermissionGate>,
        control: &Arc<crate::Control>,
    ) -> Self {
        let spaces = control.spaces.clone();
        Self {
            control: Arc::downgrade(control),
            own_writes: control.writes.clone(),
            resolver: crate::paths::Resolver::new(cwd.clone())
                .with_scratch(Some(spaces.scratch_base())),
            spaces: Some(spaces),
            ..Self::new(cwd, gate)
        }
    }
    /// The session's root tool box, sharing the session's language servers.
    pub(crate) fn for_session(
        cwd: PathBuf,
        gate: Arc<dyn PermissionGate>,
        control: &Arc<crate::Control>,
        lsp: Arc<lsp::Manager>,
    ) -> Self {
        Self {
            lsp,
            ..Self::attached(cwd, gate, control)
        }
    }
    /// Children inherit a snapshot of read revisions; later sibling reads cannot authorize stale writes.
    pub fn fork_for_agent(&self, agent_id: String, breadcrumb: String, cwd: PathBuf) -> Self {
        Self {
            control: self.control.clone(),
            scope_permit: None,
            resolver: crate::paths::Resolver::new(cwd.clone())
                .with_scratch(self.spaces.as_ref().map(|s| s.scratch_base())),
            cwd,
            agent_id,
            breadcrumb,
            job_id: None,
            parent_call_id: None,
            structured: false,
            spaces: self.spaces.clone(),
            foreground: None,
            launch: None,
            gate: self.gate.clone(),
            reads: Arc::new(Mutex::new(self.reads.lock().unwrap().clone())),
            read_contents: Arc::new(Mutex::new(self.read_contents.lock().unwrap().clone())),
            own_writes: self.own_writes.clone(),
            announced: Arc::default(),
            lsp: self.lsp.clone(),
            intel: self.intel.clone(),
            shell_history: self.shell_history.clone(),
            names: Arc::new(Mutex::new(self.names.lock().unwrap().clone())),
            secret_redactor: None,
            hidden: self.hidden.clone(),
        }
    }
    pub(crate) fn for_job(&self, job_id: Option<String>) -> Self {
        let mut tools = self.clone();
        tools.job_id = job_id;
        tools.structured = true;
        tools
    }
    pub(crate) fn with_gate(&self, gate: Arc<dyn PermissionGate>) -> Self {
        let mut tools = self.clone();
        tools.gate = gate;
        tools
    }
    pub(crate) fn with_secret_redactor(&self, redactor: SecretRedactor) -> Self {
        let mut tools = self.clone();
        tools.secret_redactor = Some(redactor);
        tools
    }
    pub(crate) fn is_user_script(&self) -> bool {
        self.secret_redactor.is_some()
    }
    fn contains_secret(&self, text: &str) -> bool {
        self.secret_redactor
            .as_ref()
            .is_some_and(|redact| redact.redact(text) != text)
    }
    /// Tool calls a script makes are reported under the script's own call.
    pub(crate) fn for_script_call(&self, job_id: Option<String>, call_id: String) -> Self {
        let mut tools = self.for_job(job_id);
        tools.parent_call_id = Some(call_id);
        tools
    }
    /// The same tools, streaming output into a foreground run that may move to the background.
    pub(crate) fn for_foreground(&self, output: Arc<crate::foreground::Output>) -> Self {
        let mut tools = self.clone();
        tools.foreground = Some(output);
        tools
    }
    /// The same tools, for a `task` call that reports the child it runs to `launch`, in a
    /// batch of parallel calls that began at `started`.
    pub(crate) fn for_launch(
        &self,
        launch: crate::tree::Launch,
        started: tokio::time::Instant,
    ) -> Self {
        let mut tools = self.clone();
        tools.launch = Some((launch, started));
        tools
    }
    pub(crate) fn batch_started(&self) -> Option<tokio::time::Instant> {
        self.launch.as_ref().map(|(_, started)| *started)
    }
    pub(crate) fn launched_run(&self, finished: CancellationToken) {
        if let Some((launch, _)) = &self.launch {
            let _ = launch.set(finished);
        }
    }
    #[cfg(all(test, unix))]
    pub(crate) fn with_spaces(mut self, spaces: Spaces) -> Self {
        self.spaces = Some(Arc::new(spaces));
        self
    }
    /// Keeps the foreground run's call and variation notes in step with the dispatcher.
    pub(crate) fn revise_foreground(&self, call: &ToolCall, notes: &[String]) {
        if let Some(foreground) = &self.foreground {
            foreground.revise(call, notes);
        }
    }
    pub(crate) fn launched_child(&self, id: &str) {
        if let Some(foreground) = &self.foreground {
            foreground.launched_child(id);
        }
    }
    /// The session's frozen shells.
    pub(crate) fn shells(&self) -> Shells {
        match self.control.upgrade() {
            Some(control) => control.shells(),
            None => Shells::resolve(),
        }
    }
    /// `id` is the foreground run itself, not a call nested in it.
    fn owns_foreground(&self, id: &str) -> bool {
        self.foreground.as_ref().is_some_and(|f| f.owns(id))
    }
    /// The foreground run starts (`true`) or stops waiting for a child's report.
    pub(crate) fn wait_child(&self, waiting: bool) {
        if let Some(foreground) = &self.foreground {
            foreground.wait_child(waiting);
        }
    }
    /// Whether the foreground run may return early with its child's question.
    pub(crate) fn yield_to_question(&self) -> bool {
        self.foreground
            .as_ref()
            .is_none_or(|output| output.yield_to_question())
    }
    /// The foreground run these tools stream into has moved to the background.
    /// Runs `work` while the result of this call still reaches the model as its own.
    pub(crate) fn in_foreground<T>(&self, work: impl FnOnce() -> T) -> Option<T> {
        match &self.foreground {
            Some(output) => output.in_foreground(work),
            None => Some(work()),
        }
    }
    pub(crate) fn in_background(&self) -> bool {
        self.foreground
            .as_ref()
            .is_some_and(|output| output.is_background())
    }
    /// Per-request model settings: language-server overrides and the tool names it sees.
    pub(crate) fn configure_model(
        &self,
        agent_id: &str,
        lsp: Option<code_config::lsp::LspOverrides>,
        names: crate::tool_names::Names,
    ) {
        self.lsp.set_model_override(agent_id, lsp);
        *self.names.lock().unwrap() = names;
    }
    pub(crate) fn resolve_path(&self, raw: &str) -> Result<PathBuf> {
        self.resolver.resolve(raw)
    }
    pub(crate) fn validate_path(&self, path: &Path) -> Result<()> {
        self.resolver.validate(path)
    }
    /// Observe revisions without authorizing a stale write or advancing read state.
    pub(crate) fn context_observations(&self) -> Vec<(PathBuf, String, String)> {
        let reads = self.reads.lock().unwrap().clone();
        let mut changed = reads
            .into_keys()
            .filter_map(|path| {
                // Not while a command's change to it is being taken as the agent's own.
                let lock = path_barrier(&path);
                let _guard = lock.lock().unwrap();
                let expected = self.reads.lock().unwrap().get(&path).cloned()?;
                match read_bytes(&path) {
                    Ok(bytes) if hash(&bytes) == expected => None,
                    Ok(bytes) => {
                        let revision = hash(&bytes);
                        let shown = revision.iter().map(|b| format!("{b:02x}")).collect();
                        self.announced
                            .lock()
                            .unwrap()
                            .insert(path.clone(), revision);
                        let notice = if let Some(control) = self.control.upgrade() {
                            if let Some(n) = control.with_non_private_path(&path, || {
                                self.read_contents.lock().unwrap().notice(&path)
                            }) {
                                n
                            } else {
                                self.read_contents.lock().unwrap().forget(&path);
                                format!("{} changed; re-read it.", path.display())
                            }
                        } else {
                            self.read_contents.lock().unwrap().notice(&path)
                        };
                        Some((path, shown, notice))
                    }
                    Err(_) => {
                        let notice =
                            format!("{} removed or unreadable; re-read it.", path.display());
                        Some((path, "unreadable or removed".into(), notice))
                    }
                }
            })
            .collect::<Vec<_>>();
        changed.sort_by(|a, b| a.0.cmp(&b.0));
        changed
    }
    pub(crate) fn watch_source(&self, path: &Path, bytes: &[u8]) {
        self.read_contents.lock().unwrap().remember(path, bytes);
    }
    pub(crate) fn read_notice(&self, path: &Path) -> Option<String> {
        let has = self
            .read_contents
            .lock()
            .unwrap()
            .paths()
            .iter()
            .any(|p| p == path);
        if !has {
            return None;
        }
        if let Some(control) = self.control.upgrade() {
            if let Some(notice) = control
                .with_non_private_path(path, || self.read_contents.lock().unwrap().notice(path))
            {
                return Some(notice);
            }
            self.read_contents.lock().unwrap().forget(path);
            return Some(format!("{} changed; re-read it.", path.display()));
        }
        Some(self.read_contents.lock().unwrap().notice(path))
    }
    pub fn definitions() -> Vec<ToolDefinition> {
        let string = json!({"type":"string"});
        let number = json!({"type":"integer","minimum":1});
        let path = json!({"type":"string","x-cockpit-kind":"path","x-cockpit-aliases":["file_path","filePath","filepath","file","absolute_path"],"description":"Absolute path or path relative to cwd"});
        let def = |name: &str, description: &str, props: Value, required: Value| ToolDefinition {
            name: name.into(),
            description: description.into(),
            schema: json!({"type":"object","properties":props,"required":required,"additionalProperties":false}),
        };
        let mut definitions = vec![
            def(
                "read",
                "Read UTF-8 text with line numbers; use read_image for pixels. Read existing files before write/edit. Default 2000 lines within 8 KiB; continue with returned offset/start_byte.",
                json!({"path":path,"offset":number,"limit":number,"start_byte":{"type":"integer","minimum":0,"description":"UTF-8 byte cursor within the selected line; use the returned cursor"}}),
                json!(["path"]),
            ),
            def(
                "write",
                "Create or replace a whole file atomically; use edit for a matching region. Read existing files first; re-read if changed.",
                json!({"path":path,"content":string,"wait":{"type":"boolean","description":"Wait for an out-of-scope request; default false"}}),
                json!(["path", "content"]),
            ),
            def(
                "edit",
                "Change a matching region in a previously read file; use write for whole-file replacement. Include unique old_string context. If old_string is not found exactly, a fuzzy fallback may match similar text, and the result then shows the text it replaced. exact:true, or edit.fuzzyFallback:false in config.json, turns the fallback off.",
                json!({"path":path,"old_string":{"type":"string","x-cockpit-aliases":["oldString"]},"new_string":{"type":"string","x-cockpit-aliases":["newString"]},"replace_all":{"type":"boolean","x-cockpit-aliases":["replaceAll"]},"exact":{"type":"boolean","description":"Match old_string exactly, without the fuzzy fallback; default false"},"wait":{"type":"boolean","description":"Wait for an out-of-scope request; default false"}}),
                json!(["path", "old_string", "new_string"]),
            ),
            def(
                "shell",
                "Run OS commands/processes; script orchestrates harness calls/discovery. Fresh shell per call, no startup files. Optional cwd resolves against your agent cwd. TMPDIR is the session's scratch directory. Scope and permission rules are unchanged; no shell state persists. Files you have read or subscribed to that change while it runs are listed as its changes. Output previews compressed. Large output is saved to a session file for read/grep. A command still running after yieldMs (0–600000 ms; default 15000, tty 1000) continues as a background job: you get its jobId and output so far. background:true does so at once. In script, `shell` without yieldMs/tty/background waits for the end. timeout_secs (1–86400) is a hard kill limit from the start that also applies to background jobs; omit it on background/yielded jobs for no timeout (default none, or 120 when script waits for the end). Jobs end with you; jobs wait/output/kill collects them. tty:true uses a PTY; jobs.input(jobId,chars) sends input to tty/background jobs (in script also yieldMs ones), empty chars polls.",
                json!({"command":{"type":"string","x-cockpit-aliases":["cmd"]},"description":{"type":"string","description":"One short plain-words sentence (about 5-10 words) saying what this call does, shown to the user next to the command; it never affects permissions"},"timeout_secs":{"type":"integer","minimum":1,"maximum":86400,"x-cockpit-aliases":["timeoutSecs"]},"background":{"type":"boolean"},"tty":{"type":"boolean"},"shell":{"type":"string","description":"Installed shell to run command in; the default is listed first"},"yieldMs":{"type":"integer","minimum":0,"maximum":600000},"cwd":{"type":"string","description":"Working directory, absolute or relative to agent cwd; default agent cwd"}}),
                json!(["command"]),
            ),
            def(
                "grep",
                "Search repository text/regex lines in UTF-8 files or saved output; use glob for paths, code for definitions/outlines. Respects ignores. Returns path:line:text within 8 KiB; offset is the 1-based match index, start_byte pages long matches.",
                json!({"pattern":string,"path":path,"glob":string,"case_sensitive":{"type":"boolean"},"offset":number,"start_byte":{"type":"integer","minimum":0},"limit":{"type":"integer","minimum":1,"maximum":1000}}),
                json!(["pattern"]),
            ),
            def(
                "glob",
                "Find file paths by glob, not file contents (use grep). Relative to path (default cwd); respects ignores. Page with returned 1-based offset/start_byte.",
                json!({"pattern":string,"path":path,"offset":number,"start_byte":{"type":"integer","minimum":0},"limit":{"type":"integer","minimum":1,"maximum":1000}}),
                json!(["pattern"]),
            ),
        ];
        definitions.extend(media::definitions());
        definitions.push(lsp::definition());
        definitions.extend(crate::intel::definitions());
        definitions.push(crate::user_terminal::definition());
        definitions.push(crate::user_terminal::script::definition());
        definitions.push(crate::user_terminal::queue::queue_definition());
        definitions
    }
    pub fn read_only(name: &str) -> bool {
        matches!(
            name,
            "read" | "grep" | "glob" | "history" | "lsp" | "skill" | "read_image" | "read_video"
        ) || crate::intel::NAMES.contains(&name)
    }
    /// Action-aware dispatch classification. Mutating actions stay as barriers.
    pub fn parallel(call: &ToolCall) -> bool {
        match call.name.as_str() {
            "web_fetch" | "web_search" => true,
            "models" => matches!(
                call.arguments["action"].as_str(),
                Some("list" | "rank" | "describe")
            ),
            "decisions" => matches!(call.arguments["action"].as_str(), Some("list" | "search")),
            "agents" => matches!(
                call.arguments["action"].as_str(),
                Some("list" | "show" | "ask")
            ),
            "criteria" => matches!(call.arguments["action"].as_str(), Some("show" | "query")),
            "jobs" => matches!(
                call.arguments["action"].as_str(),
                Some("list" | "status" | "output")
            ),
            "history" => matches!(
                call.arguments["action"].as_str(),
                Some("query" | "search" | "contexts" | "summaries" | "read" | "get")
            ),
            "lsp" => matches!(
                call.arguments["operation"].as_str(),
                Some(
                    "definition"
                        | "references"
                        | "hover"
                        | "document_symbols"
                        | "workspace_symbols"
                        | "diagnostics"
                        | "rename_preview"
                )
            ),
            name => Self::read_only(name),
        }
    }
    pub fn target(&self, call: &ToolCall) -> Result<Option<PathBuf>> {
        if call.name == "shell" {
            return call.arguments["cwd"]
                .as_str()
                .map(|raw| self.resolver.resolve(raw))
                .transpose();
        }
        if call.name == "lsp" {
            return Ok(Some(
                self.resolver
                    .resolve(call.arguments["file"].as_str().unwrap_or("."))?,
            ));
        }
        if crate::intel::NAMES.contains(&call.name.as_str()) {
            return Ok(Some(crate::intel::target(&self.resolver, call)?));
        }
        if matches!(
            call.name.as_str(),
            "read" | "write" | "edit" | "grep" | "glob"
        ) {
            let raw = call.arguments["path"]
                .as_str()
                .or_else(|| matches!(call.name.as_str(), "grep" | "glob").then_some("."))
                .context("path is required")?;
            return Ok(Some(self.resolver.resolve(raw)?));
        }
        Ok(None)
    }
    /// The operation a call asks for, not yet authorized. The call may revise
    /// `before`.
    pub(crate) fn prepare(
        &self,
        call: ToolCall,
        before: Option<&PreparedOperation>,
        shells: &Shells,
    ) -> Result<PreparedOperation> {
        let target = self.target(&call)?;
        let mut op =
            PreparedOperation::metadata(call, self.cwd.clone(), target).with_shells(shells);
        op.agent_id = self.agent_id.clone();
        op.breadcrumb = self.breadcrumb.clone();
        op.job_id = self.job_id.clone();
        op.parent_call_id = self.parent_call_id.clone();
        // Its symlinks may change before the call runs.
        op.name = op.named();
        // Every name counts: one that leads out is refused, and one that does
        // not count as inside decides.
        self.locate(&mut op)?;
        let inside = op.in_space();
        let revised = before.filter(|before| before.target == op.target);
        let permit = self.scope_permit.as_ref();
        for earlier in [
            revised.and_then(PreparedOperation::named),
            permit.and_then(|permit| permit.requested_path.clone()),
        ]
        .into_iter()
        .flatten()
        {
            op.keep_name(&earlier);
        }
        self.locate(&mut op)?;
        op.space = op.space.filter(|_| inside);
        Ok(op)
    }
    pub async fn execute(
        &self,
        call: ToolCall,
        cancel: CancellationToken,
        barrier: Arc<CommitBarrier>,
        _tx: &EventSender,
    ) -> ToolOutput {
        let mut canonical = call.clone();
        let mut details = ToolResultDetails::default();
        let result: Result<String> = async {
            if cancel.is_cancelled() {
                bail!("cancelled");
            }
            let shells = self.shells();
            if call.name == "shell" {
                ShellLimits::new(&call.arguments)?;
                shells.select(shell_arg(&call.arguments)?)?;
            }
            let mut prepared = self.prepare(call, None, &shells)?;
            if let Some(control) = self.control.upgrade() {
                let dir = control.outputs_dir();
                // Use `resolve_literal` (NOT `resolve`) so a non-existent `<session>/outputs`
                // never suffix-salvages to `<cwd>/outputs`, while still canonicalizing symlinked
                // ancestors such as macOS `/var` -> `/private/var`.
                let resolved_dir = self
                    .resolver
                    .resolve_literal(&dir.to_string_lossy())
                    .unwrap_or_else(|_| dir.clone());
                if prepared
                    .target
                    .as_ref()
                    .is_some_and(|p| p.starts_with(&dir) || p.starts_with(&resolved_dir))
                    && matches!(prepared.call.name.as_str(), "write" | "edit" | "generate")
                {
                    bail!("session output files are read-only; writes there are refused");
                }
            }
            // An outside-cwd or credential-shaped edit needs a read decision
            // before reading bytes to compute its diff.
            // In a space, the stale check tells an agent nothing about bytes it has not read.
            if (prepared.outside() || crate::permissions::credential_operation(&prepared))
                && matches!(prepared.call.name.as_str(), "write" | "edit")
                && prepared.target.as_ref().is_some_and(|p| p.exists())
            {
                self.gate.authorize(&prepared.pre_read(), &cancel).await?;
            }
            if matches!(prepared.call.name.as_str(), "write" | "edit") {
                let this = self.clone();
                let token = cancel.clone();
                prepared =
                    tokio::task::spawn_blocking(move || this.prepare_write(prepared, &token))
                        .await??;
            }
            canonical = prepared.call.clone();
            if let Some(output) = self.check_write_scope(&prepared, &cancel).await? {
                return Ok(output);
            }
            let mut variation_notes = Vec::new();
            for improve in [false, true] {
                if let Some((call, note)) = self.gate.revise(&prepared, improve, &cancel).await? {
                    // Keeping the prepared call keeps what its match found.
                    if call.arguments == prepared.call.arguments {
                        variation_notes.push(note);
                        continue;
                    }
                    prepared = self.prepare(call, Some(&prepared), &shells)?;
                    if (prepared.outside() || crate::permissions::credential_operation(&prepared))
                        && matches!(prepared.call.name.as_str(), "write" | "edit")
                        && prepared.target.as_ref().is_some_and(|p| p.exists())
                    {
                        self.gate.authorize(&prepared.pre_read(), &cancel).await?;
                    }
                    if matches!(prepared.call.name.as_str(), "write" | "edit") {
                        let this = self.clone();
                        let token = cancel.clone();
                        prepared = tokio::task::spawn_blocking(move || {
                            this.prepare_write(prepared, &token)
                        })
                        .await??;
                    }
                    canonical = prepared.call.clone();
                    variation_notes.push(note);
                }
            }
            if let Some(output) = self.check_write_scope(&prepared, &cancel).await? {
                return Ok(output);
            }
            self.gate.authorize(&prepared, &cancel).await?;
            self.gate.confirm(&prepared)?;
            if cancel.is_cancelled() {
                bail!("cancelled");
            }
            if let Some(path) = &prepared.target {
                self.resolver.validate(path)?;
            }
            let redact = self.secret_redactor.as_ref();
            details.variation_notes = variation_notes
                .into_iter()
                .map(|n| cap_at(&n, 1024))
                .map(|n| match redact {
                    Some(r) => r.redact(&n),
                    None => n,
                })
                .collect();
            self.revise_foreground(&prepared.call, &details.variation_notes);
            let output = match prepared.call.name.as_str() {
                "lsp" => self.lsp(&prepared.call.arguments, &cancel).await,
                name if crate::intel::NAMES.contains(&name) => {
                    self.intelligence(&prepared.call, &cancel).await
                }
                "shell" => {
                    if self.secret_redactor.is_some() {
                        if prepared.call.arguments["background"] == true
                            || prepared.call.arguments["tty"] == true
                            || prepared
                                .call
                                .arguments
                                .get("yieldMs")
                                .is_some_and(|v| !v.is_null())
                        {
                            bail!(
                                "background, tty, and yieldMs shell calls are refused inside user_script"
                            );
                        }
                        let _sub_guard = self
                            .control
                            .upgrade()
                            .map(|c| c.subscription_guard_secret_op(None));
                        self.run_shell(
                            &prepared.call.id,
                            &prepared.call.arguments,
                            &cancel,
                            None,
                        )
                        .await
                    } else if prepared.call.arguments["background"] == true
                        || prepared.call.arguments["tty"] == true
                        || (prepared.call.arguments["yieldMs"].is_u64()
                            && !self.owns_foreground(&prepared.call.id))
                    {
                        self.interactive_shell(&prepared.call, &cancel).await
                    } else {
                        self.watched_shell(
                            &prepared.call.id,
                            &prepared.call.arguments,
                            &cancel,
                            None,
                        )
                        .await
                    }
                }
                "write" | "edit" => {
                    let path = prepared.target.clone().context("missing write path")?;
                    let text =
                        String::from_utf8(prepared.bytes.clone().context("missing write bytes")?)?;
                    let secret_mode = self.secret_redactor.is_some();
                    // Never forward any user_script write (even private user.text or literal
                    // "[secret]") to an external LSP server.
                    let before = if secret_mode {
                        None
                    } else {
                        Some(
                            self.lsp
                                .before_write(&self.cwd, &path, &self.agent_id, &cancel)
                                .await,
                        )
                    };
                    let edits = prepared.edits.clone();
                    let this = self.clone();
                    let _sub_guard = if secret_mode {
                        self.control
                            .upgrade()
                            .map(|c| c.subscription_guard_secret_op(Some(path.clone())))
                    } else {
                        None
                    };
                    let output =
                        tokio::task::spawn_blocking(move || this.commit_write(prepared, &barrier))
                            .await??;
                    details.edits = edits;
                    let note = if let Some(before) = before {
                        match self.lsp.after_write(before, &path, &text, &cancel).await {
                            Some(note) => note,
                            None => tokio::task::spawn_blocking(move || {
                                data_syntax::check(&path, &text)
                            })
                            .await
                            .unwrap_or_default(),
                        }
                    } else {
                        String::new()
                    };
                    Ok(format!("{output}{note}"))
                }
                _ => {
                    let this = self.clone();
                    let token = cancel.clone();
                    tokio::task::spawn_blocking(move || this.file_tool(&mut prepared.call, &token))
                        .await?
                }
            }?;
            Ok(output)
        }
        .await;
        if let Some(redact) = &self.secret_redactor {
            redact.redact_json(&mut canonical.arguments);
            for edit in &mut details.edits {
                edit.path = PathBuf::from(redact.redact(&edit.path.to_string_lossy()));
                for hunk in &mut edit.hunks {
                    let old_next = redact.redact(&hunk.old_text);
                    if old_next != hunk.old_text {
                        shells::zeroize_string_bytes(&mut hunk.old_text);
                        hunk.old_text = old_next;
                    }
                    let new_next = redact.redact(&hunk.new_text);
                    if new_next != hunk.new_text {
                        shells::zeroize_string_bytes(&mut hunk.new_text);
                        hunk.new_text = new_next;
                    }
                }
            }
        }
        match result {
            Ok(output) => {
                let output = match &self.secret_redactor {
                    Some(redact) => redact.redact(&output),
                    None => output,
                };
                ToolOutput {
                    details,
                    output: if self.structured && serde_json::from_str::<Value>(&output).is_ok() {
                        output
                    } else {
                        cap(&output)
                    },
                    is_error: false,
                    canonical_call: canonical,
                }
            }
            Err(e) => {
                let raw = format!("Error: {e:#}");
                let output = match &self.secret_redactor {
                    Some(redact) => redact.redact(&raw),
                    None => raw,
                };
                ToolOutput {
                    details: Default::default(),
                    output: cap(&output),
                    is_error: true,
                    canonical_call: canonical,
                }
            }
        }
    }
    pub(crate) fn prepare_scope_apply(
        &mut self,
        request: &crate::scopes::ScopeRequest,
    ) -> Result<()> {
        self.agent_id = request.requester.clone();
        self.breadcrumb = self
            .control
            .upgrade()
            .map(|c| c.breadcrumb(&self.agent_id))
            .unwrap_or_default();
        self.job_id = request.job_id.clone();
        self.parent_call_id = request.parent_call_id.clone();
        if let Ok(bytes) = read_bytes(&request.path) {
            self.reads
                .lock()
                .unwrap()
                .insert(request.path.clone(), hash(&bytes));
        }
        self.scope_permit = Some(Arc::new(crate::scopes::ScopePermit {
            request_id: request.id.clone(),
            path: request.path.clone(),
            requested_path: request.requested_path.clone(),
        }));
        Ok(())
    }
    fn locate(&self, op: &mut PreparedOperation) -> Result<()> {
        match &self.spaces {
            Some(spaces) => op.locate(spaces),
            None => Ok(()),
        }
    }
    async fn check_write_scope(
        &self,
        op: &PreparedOperation,
        cancel: &CancellationToken,
    ) -> Result<Option<String>> {
        let Some(control) = self.control.upgrade() else {
            return Ok(None);
        };
        if !matches!(op.call.name.as_str(), "write" | "edit") {
            return Ok(None);
        }
        if let Some(permit) = &self.scope_permit {
            if op.target.as_ref() != Some(&permit.path)
                || control
                    .journal
                    .lock()
                    .unwrap()
                    .scope_requests
                    .get(&permit.request_id)
                    .is_none_or(|r| {
                        r.status != "applying" || r.expected_hash != op.expected_digest()
                    })
            {
                bail!("scope request changed during approval; retry with a fresh request");
            }
            return Ok(None);
        }
        if self.secret_redactor.is_some() {
            if !op.in_space()
                && let Some(path) = &op.target
                && control.write_scope_blocked(&op.agent_id, path)
            {
                bail!("writing outside the agent's write scope is refused inside user_script");
            }
            // Never fall through to durable `request_scope` inside user_script.
            return Ok(None);
        }
        control
            .request_scope(op, cancel)
            .await
            .map_err(anyhow::Error::from)
    }
    fn path(&self, args: &Value, optional: bool) -> Result<PathBuf> {
        self.resolver.resolve(
            args["path"]
                .as_str()
                .or(optional.then_some("."))
                .context("path is required")?,
        )
    }
    /// Whether config.json leaves the fuzzy edit fallback on.
    fn fuzzy_edits(&self) -> bool {
        self.control
            .upgrade()
            .is_none_or(|c| c.config.lock().unwrap().config().edit.fuzzy_fallback)
    }
    /// Dry-run the ordinary edit cascade against the already authorized source.
    /// An exact call's alternatives stay exact.
    pub(crate) fn validate_combined_edit(
        op: &PreparedOperation,
        call: &mut ToolCall,
        fuzzy: bool,
    ) -> Result<()> {
        if call.name != "edit" || call.arguments == op.call.arguments {
            return Ok(());
        }
        if op.call.arguments["exact"] == true {
            call.arguments["exact"] = json!(true);
        }
        let resolver = crate::paths::Resolver::new(op.cwd.clone());
        let path = resolver.resolve(field(&call.arguments, "path")?)?;
        if op.target.as_ref() != Some(&path) {
            bail!("combined edits must retain the reviewed target");
        }
        resolver.validate(&path)?;
        let bytes = read_bytes(&path)?;
        let body = std::str::from_utf8(&bytes)?;
        let target = field(&call.arguments, "old_string")?;
        refuse_placeholders(&call.arguments, body)?;
        let matched = edit_match::find_match(
            body,
            target,
            call.arguments["replace_all"].as_bool().unwrap_or(false),
            fuzzy && call.arguments["exact"] != true,
        )?
        .context("combined edit does not apply")?;
        let replacement = line_endings(field(&call.arguments, "new_string")?, &bytes);
        edit_match::replace_spans(body, &matched.spans, &replacement)?;
        Ok(())
    }
    fn prepare_write(
        &self,
        mut prepared: PreparedOperation,
        cancel: &CancellationToken,
    ) -> Result<PreparedOperation> {
        if cancel.is_cancelled() {
            bail!("cancelled");
        }
        let path = prepared
            .target
            .as_ref()
            .context("missing prepared target")?;
        self.resolver.validate(path)?;
        let old = if path.exists() {
            let bytes = read_bytes(path)?;
            self.check_stale(path, &bytes)?;
            Some(bytes)
        } else {
            None
        };
        let args = &prepared.call.arguments;
        refuse_placeholders(
            args,
            &String::from_utf8_lossy(old.as_deref().unwrap_or(&[])),
        )?;
        let (body, note) = if prepared.call.name == "write" {
            (field(args, "content")?.to_owned(), "wrote file".to_owned())
        } else {
            let bytes = old.as_ref().context("file does not exist")?;
            let body = std::str::from_utf8(bytes).context("file is not UTF-8")?;
            let target = field(args, "old_string")?;
            let replacement = line_endings(field(args, "new_string")?, bytes);
            let fuzzy_off = if args["exact"] == true {
                Some("exact: true")
            } else {
                (!self.fuzzy_edits()).then_some("edit.fuzzyFallback: false in config.json")
            };
            let matched = edit_match::find_match(
                body,
                target,
                args["replace_all"].as_bool().unwrap_or(false),
                fuzzy_off.is_none(),
            )?
            .with_context(|| {
                let why = fuzzy_off
                    .map(|by| format!(" exactly (fuzzy fallback is disabled by {by})"))
                    .unwrap_or_default();
                let crlf =
                    if fuzzy_off.is_some() && body.contains("\r\n") && !target.contains("\r\n") {
                        "; the file uses CRLF line endings"
                    } else {
                        ""
                    };
                format!(
                    "old_string not found{why}{crlf}; nearest region:\n{}",
                    cap(&edit_match::nearest_miss(body, target))
                )
            })?;
            let result = edit_match::replace_spans(body, &matched.spans, &replacement)?;
            prepared.spans = matched.spans.iter().map(|span| json!({"start":span.start,"end":span.end,"old":&body[span.clone()],"new":replacement})).collect();
            prepared.replaced =
                (matched.stage != "exact").then(|| edit_match::replaced_text(body, &matched.spans));
            prepared.call.arguments["old_string"] = json!(matched.canonical);
            prepared.call.arguments["new_string"] = json!(replacement);
            (
                result,
                format!(
                    "edited {} occurrence(s), match stage {}",
                    matched.spans.len(),
                    matched.stage
                ),
            )
        };
        let body = old
            .as_ref()
            .map_or(body.clone(), |old| line_endings(&body, old));
        let before = old
            .as_ref()
            .map(|b| String::from_utf8_lossy(b).into_owned())
            .unwrap_or_default();
        let diff = similar::TextDiff::configure()
            .algorithm(similar::Algorithm::RawMyers)
            .diff_lines(&before, &body)
            .unified_diff()
            .context_radius(3)
            .header(&path.to_string_lossy(), &path.to_string_lossy())
            .to_string();
        let changes = similar::TextDiff::configure()
            .algorithm(similar::Algorithm::RawMyers)
            .diff_lines(&before, &body);
        let old_lines: Vec<_> = changes.iter_old_slices().collect();
        let new_lines: Vec<_> = changes.iter_new_slices().collect();
        let hunks = changes
            .grouped_ops(3)
            .into_iter()
            .map(|ops| {
                let first = ops.first().unwrap();
                let last = ops.last().unwrap();
                let old = first.old_range().start..last.old_range().end;
                let new = first.new_range().start..last.new_range().end;
                EditHunk {
                    start_line: new.start + 1,
                    old_start_line: old.start + 1,
                    old_text: old_lines[old].concat(),
                    new_text: new_lines[new].concat(),
                }
            })
            .collect();
        prepared.edits = vec![FileEdit {
            path: path.clone(),
            hunks,
        }];
        prepared.diff = Some(diff);
        prepared.expected = old.as_ref().map(|b| hash(b));
        prepared.bytes = Some(body.into_bytes());
        prepared.note = note;
        Ok(prepared)
    }
    fn commit_write(&self, prepared: PreparedOperation, barrier: &CommitBarrier) -> Result<String> {
        let path = prepared.target.as_ref().context("missing target")?;
        let bytes = prepared.bytes.as_ref().context("missing prepared bytes")?;
        // No closure is abandoned: even slow staging finishes before the turn acknowledges cancel.
        self.resolver.validate(path)?;
        let expected = prepared.expected.as_deref();
        let temp = stage_file(prepared.space.as_ref(), path, expected)?;
        if let Some(control) = self.control.upgrade() {
            control.subscription_stage(temp.path());
        }
        temp.as_file().write_all(bytes)?;
        temp.as_file().sync_all()?;
        let path_lock = path_barrier(path);
        let _path_guard = path_lock.lock().unwrap();
        let check_scope = (self.secret_redactor.is_some() && !prepared.in_space())
            .then_some((self.agent_id.as_str(), path.as_path()));
        barrier.commit(|| {
            self.gate.commit_checked(
                check_scope,
                Box::new(|| {
                    self.resolver.validate(path)?;
                    check_space(prepared.space.as_ref(), path)?;
                    #[cfg(unix)]
                    if expected.is_none() && path.exists() {
                        bail!("file appeared during approval/preparation; read it first");
                    }
                    publish_file(temp, path, expected)?;
                    let has_secret_bytes = self.secret_redactor.is_some()
                        || self.contains_secret(&String::from_utf8_lossy(bytes));
                    self.saw(path, hash(bytes));
                    if !has_secret_bytes {
                        self.remember_write(path, bytes);
                    }
                    Ok(())
                }),
            )
        })?;
        let has_secret_bytes =
            self.secret_redactor.is_some() || self.contains_secret(&String::from_utf8_lossy(bytes));
        if let Some(control) = self.control.upgrade() {
            if !has_secret_bytes {
                control.subscription_write_bytes(&self.agent_id, path, bytes)?;
            }
            control.notice_parent_scope_write(&self.agent_id, path)?;
        }
        let replaced = prepared
            .replaced
            .as_ref()
            .map(|text| format!("\nreplaced text (differs from old_string):\n{text}"))
            .unwrap_or_default();
        if self.secret_redactor.is_some() {
            Ok(format!("{}: {}{replaced}", prepared.note, path.display()))
        } else {
            Ok(format!(
                "{}: {} ({} bytes){replaced}",
                prepared.note,
                path.display(),
                bytes.len()
            ))
        }
    }
    fn file_tool(&self, call: &mut ToolCall, cancel: &CancellationToken) -> Result<String> {
        let args = &call.arguments;
        match call.name.as_str() {
            "read" => {
                let path = self.path(args, false)?;
                if crate::paths::metadata(&path).is_ok_and(|meta| meta.is_dir()) {
                    bail!(
                        "{} is a directory. Use glob with this path and pattern \"*\" to list files, or grep to search its contents.",
                        path.display()
                    );
                }
                let opened = read_file(&path)?;
                self.refuse_hidden(&path, &opened)?;
                let bytes = opened.bytes;
                let body = text(&bytes)?;
                self.saw(&path, hash(&bytes));
                self.read_contents.lock().unwrap().remember(&path, &bytes);
                numbered(args, body, cancel)
            }
            "grep" | "glob" => self.search(call, cancel),
            _ => bail!(
                "unknown tool {}; available: read, write, edit, `shell`, grep, glob",
                call.name
            ),
        }
    }
    fn check_stale(&self, path: &Path, bytes: &[u8]) -> Result<()> {
        let seen = self.reads.lock().unwrap();
        let expected = seen
            .get(path)
            .context("read the file before overwriting it")?;
        if *expected != hash(bytes) {
            bail!("file changed since it was read; read it again")
        }
        Ok(())
    }
    fn search(&self, call: &ToolCall, cancel: &CancellationToken) -> Result<String> {
        let args = &call.arguments;
        let root = self.path(args, true)?;
        let mut page = paging::Page::new(args, 200);
        let mut more = true;
        let pattern = field(args, "pattern")?;
        let glob = if call.name == "glob" {
            Some(pattern)
        } else {
            args["glob"].as_str()
        };
        let filter = glob
            .map(globset::Glob::new)
            .transpose()?
            .map(|g| g.compile_matcher());
        let matcher = if call.name == "grep" {
            Some(
                RegexMatcherBuilder::new()
                    .case_insensitive(!args["case_sensitive"].as_bool().unwrap_or(true))
                    .build(pattern)?,
            )
        } else {
            None
        };
        #[cfg(unix)]
        let mut walk = {
            let mut walk = WalkBuilder::new(&root);
            walk.hidden(true)
                .require_git(false)
                .sort_by_file_path(|a, b| a.cmp(b))
                .max_filesize(Some(32 * 1024 * 1024));
            ignore_files::walk(walk, &root, ignore_files::STALL, cancel)?
        };
        #[cfg(windows)]
        let mut walk = ignore_files::walk_local(
            &root,
            ignore_files::STALL,
            cancel,
            true,
            Some(32 * 1024 * 1024),
        )?;
        let mut errors = Vec::new();
        let mut hidden = 0;
        let mut credentials = 0;
        for entry in walk.by_ref() {
            if cancel.is_cancelled() {
                bail!("cancelled")
            }
            let entry = match entry {
                Ok(e) => e,
                Err(e) => {
                    errors.push(e.to_string());
                    continue;
                }
            };
            if !entry.file_type().is_some_and(|t| t.is_file()) {
                continue;
            }
            let path = entry.path();
            let rel = path.strip_prefix(&root).unwrap_or(path);
            if filter.as_ref().is_some_and(|g| {
                !g.is_match(rel) && !g.is_match(path.file_name().unwrap_or_default())
            }) {
                continue;
            }
            if crate::sensitive_paths::credential_result(&root, path) {
                credentials += 1;
                continue;
            }
            if let Some(matcher) = &matcher {
                let mut searcher = SearcherBuilder::new()
                    .line_number(true)
                    .binary_detection(grep_searcher::BinaryDetection::quit(0))
                    .build();
                let bytes = match read_file(path) {
                    Ok(opened) if self.hides(path, &opened) => {
                        hidden += 1;
                        continue;
                    }
                    Ok(opened) => opened.bytes,
                    Err(e) => {
                        errors.push(format!("{}: {e}", path.display()));
                        continue;
                    }
                };
                if let Err(e) = searcher.search_slice(
                    matcher,
                    &bytes,
                    sinks::UTF8(|line, text| {
                        if cancel.is_cancelled() {
                            return Ok(false);
                        }
                        more = page
                            .push(&format!("{}:{line}:", path.display()), text.trim_end())
                            .map_err(std::io::Error::other)?;
                        Ok(more)
                    }),
                ) {
                    errors.push(format!("{}: {e}", path.display()));
                }
            } else {
                more = page.push("", &path.display().to_string())?;
            }
            if !more {
                break;
            }
        }
        if cancel.is_cancelled() {
            bail!("cancelled")
        }
        errors.extend(walk.skipped());
        let mut output = page.finish("[no matches in this range]");
        if credentials > 0 {
            output.push_str(&format!(
                "\n[{credentials} credential-shaped files skipped; name one as path to ask for approval]"
            ));
        }
        output.push_str(&Hidden::note(hidden));
        output.push_str(&self.unreadable_note(&errors));
        Ok(output)
    }
    pub(crate) async fn background_shell(
        &self,
        call_id: &str,
        args: &Value,
        cancel: &CancellationToken,
        job: Arc<crate::jobs::JobHandle>,
    ) -> Result<String> {
        self.watched_shell(call_id, args, cancel, Some(job)).await
    }
    async fn interactive_shell(
        &self,
        call: &crate::schema::ToolCall,
        cancel: &CancellationToken,
    ) -> Result<String> {
        if self.secret_redactor.is_some() {
            bail!("background or tty shell is refused inside user_script");
        }
        let control = self
            .control
            .upgrade()
            .context("interactive commands require a session")?;
        let wait = if call.arguments["background"] == true {
            0
        } else {
            ShellLimits::new(&call.arguments)?.wait_ms(1000)
        };
        let token = CancellationToken::new();
        let job = control.start_job(
            &self.agent_id,
            "shell",
            field(&call.arguments, "command")?.into(),
            None,
            token.clone(),
            Arc::new(CommitBarrier::default()),
        )?;
        job.set_execution_context(
            self.resolver
                .resolve(call.arguments["cwd"].as_str().unwrap_or("."))?,
            field(&call.arguments, "command")?,
        );
        control.guidance_job(&call.id, &job.id);
        let mut toolbox = self.clone();
        toolbox.foreground = None;
        let args = call.arguments.clone();
        let call_id = call.id.clone();
        let runner = job.clone();
        let owner = control.clone();
        *job.task.lock().await = Some(tokio::spawn(async move {
            let result = toolbox
                .background_shell(&call_id, &args, &token, runner.clone())
                .await;
            let status = if token.is_cancelled() {
                "killed"
            } else if result.is_ok() {
                "done"
            } else {
                "failed"
            };
            let report = result.unwrap_or_else(|e| format!("Error: {e:#}"));
            let _ = owner.finish_job(&runner.id, status, report, None);
        }));
        Ok(control.wait_job_yield(&job.id, wait, cancel).await?)
    }
    async fn run_shell(
        &self,
        call_id: &str,
        args: &Value,
        cancel: &CancellationToken,
        job: Option<Arc<crate::jobs::JobHandle>>,
    ) -> Result<String> {
        use std::process::Stdio;
        let command = field(args, "command")?;
        let cwd = self.resolver.resolve(args["cwd"].as_str().unwrap_or("."))?;
        if !crate::paths::metadata(&cwd).is_ok_and(|meta| meta.is_dir()) {
            bail!("`shell` cwd must be an existing directory");
        }
        let limits = ShellLimits::new(args)?;
        let own_run = self.owns_foreground(call_id);
        let waits = job.is_none() && !own_run;
        let mut cmd = self.shells().command(shell_arg(args)?, command)?;
        if let Some(spaces) = &self.spaces
            && spaces.create_scratch().is_ok()
        {
            cmd.env("TMPDIR", spaces.scratch());
        }
        cmd.current_dir(&cwd)
            .stdin(if job.is_some() {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        let pty = if args["tty"] == true {
            Some(crate::pty::Pty::open(&mut cmd)?)
        } else {
            None
        };
        #[cfg(unix)]
        let (mut child, guard) =
            crate::process_groups::ProcessGroup::spawn(&mut cmd, pty.is_none())
                .context("start shell")?;
        #[cfg(windows)]
        let mut spawn = || {
            if cancel.is_cancelled() {
                bail!("shell launch cancelled");
            }
            crate::process_groups::ProcessGroup::spawn(&mut cmd, pty.is_none())
                .context("start shell")
        };
        #[cfg(windows)]
        let (mut child, guard) = match self.control.upgrade() {
            Some(control) => control.with_attended_shell(spawn)?,
            None => spawn()?,
        };
        if own_run && let Some(foreground) = &self.foreground {
            foreground.started(Duration::from_millis(limits.wait_ms(SHELL_YIELD_MS)));
        }
        // Drain every raw byte to disk before bounded preview capture/compression,
        // except in user_script secret-redacted runs where no raw output may touch disk.
        let spool = if job.is_none() && self.secret_redactor.is_none() {
            Some(Arc::new(Mutex::new(tempfile::tempfile()?)))
        } else {
            None
        };
        if let Some(job) = &job {
            if let Some(pty) = &pty {
                job.set_input(crate::jobs::Input::Pty(pty.clone())).await;
                if let Some(control) = self.control.upgrade() {
                    let terminal = crate::terminals::TerminalInfo {
                        id: job.id.clone(),
                        agent_id: self.agent_id.clone(),
                        job_id: Some(job.id.clone()),
                        cwd: cwd.clone(),
                        status: "running".into(),
                        kind: crate::terminals::TerminalKind::Job,
                        breadcrumb: self.breadcrumb.clone(),
                        prompt: None,
                        command: Some(command.into()),
                        share: crate::terminals::ShareMode::Output,
                        wait: None,
                        run_once: false,
                        exit_status: None,
                        shared_selection_bytes: 0,
                        review: None,
                        changed_by_agent: false,
                    };
                    control
                        .terminals
                        .infos
                        .lock()
                        .unwrap()
                        .insert(job.id.clone(), terminal.clone());
                    *job.terminal_tx.lock().unwrap() = Some(control.terminals.bytes.clone());
                    control.emit(EngineEvent::TerminalChanged { terminal });
                }
            } else if let Some(stdin) = child.stdin.take() {
                job.set_input(crate::jobs::Input::Pipe(stdin)).await;
            }
        }
        let stdout: Box<dyn tokio::io::AsyncRead + Unpin + Send> = if let Some(pty) = &pty {
            Box::new(crate::pty::Reader(pty.clone()))
        } else {
            Box::new(child.stdout.take().unwrap())
        };
        let stderr: Box<dyn tokio::io::AsyncRead + Unpin + Send> = if pty.is_some() {
            Box::new(tokio::io::empty())
        } else {
            Box::new(child.stderr.take().unwrap())
        };
        let (out_task, err_task) = if let Some(redactor) = self.secret_redactor.clone() {
            (
                tokio::spawn(shells::capture_redacted(stdout, redactor.clone())),
                tokio::spawn(shells::capture_redacted(stderr, redactor)),
            )
        } else {
            (
                tokio::spawn(shells::capture(
                    stdout,
                    job.clone(),
                    self.foreground.clone(),
                    spool.clone(),
                )),
                tokio::spawn(shells::capture(
                    stderr,
                    job.clone(),
                    self.foreground.clone(),
                    spool.clone(),
                )),
            )
        };
        // One deadline from the start, also during the grace after an interrupt.
        let expired = limits.expired(waits, self.foreground.as_deref());
        tokio::pin!(expired);
        let (status, reason) = tokio::select! {
            status = child.wait() => (status?,None),
            _ = cancel.cancelled() => {
                guard.interrupt();
                let interrupted = tokio::select! {
                    status = child.wait() => Some(status?),
                    _ = tokio::time::sleep(Duration::from_secs(5)) => None,
                    _ = &mut expired => None,
                };
                let status = match interrupted {
                    Some(status) => status,
                    None => { guard.kill(); child.wait().await? }
                };
                (status,Some("cancelled"))
            },
            _ = &mut expired => { guard.kill(); (child.wait().await?,Some("timed out")) },
        };
        if let Some(job) = &job {
            job.close_input().await;
            if let Some(control) = self.control.upgrade()
                && let Some(info) = control.terminals.infos.lock().unwrap().get_mut(&job.id)
            {
                info.exit_status = status.code();
            }
        }
        // Foreground shell ownership ends here, including descendants holding output pipes open.
        drop(guard);
        let stdout = out_task.await??;
        let stderr = err_task.await??;
        let (stdout, stderr) = if let Some(redact) = &self.secret_redactor {
            (redact.redact(&stdout), redact.redact(&stderr))
        } else {
            (stdout, stderr)
        };
        let mut output = format!(
            "exit: {}{}\nstdout:\n{}\nstderr:\n{}",
            status
                .code()
                .map(|s| s.to_string())
                .unwrap_or_else(|| "signal".into()),
            reason.map(|s| format!(" ({s})")).unwrap_or_default(),
            shell_compress::compress_stream(command, &stdout),
            shell_compress::compress_stream(command, &stderr)
        );
        if self.secret_redactor.is_none() {
            let hint = {
                let control = self.control.upgrade();
                let journal = control.as_ref().map(|c| c.journal.lock().unwrap());
                let context = journal
                    .as_ref()
                    .and_then(|j| j.contexts.get(&self.agent_id))
                    .copied()
                    .unwrap_or(0);
                let mut histories = self.shell_history.lock().unwrap();
                let history = histories.entry(self.agent_id.clone()).or_default();
                if history.context != context {
                    let names = self.names.lock().unwrap();
                    *history = shell_hints::History::restore(context, |tip| {
                        let tip = names.rewrite(&format!("[tip: {tip}]"));
                        journal
                            .as_ref()
                            .and_then(|j| j.histories.get(&self.agent_id))
                            .is_some_and(|events| {
                                events.iter().any(|event| match event {
                                    HistoryEvent::ToolResult { output, .. } => {
                                        output.contains(&tip)
                                    }
                                    HistoryEvent::ScriptCall {
                                        result: Some(result),
                                        ..
                                    } => result.output.contains(&tip),
                                    _ => false,
                                })
                            })
                    });
                }
                drop(journal);
                shell_hints::append(
                    history,
                    command,
                    status.success() && reason.is_none(),
                    &stdout,
                    &stderr,
                )
            };
            output.push_str(&self.names.lock().unwrap().rewrite(&hint));
        }
        let raw_bytes = if let Some(spool) = &spool {
            spool.lock().unwrap().metadata()?.len()
        } else if let Some(job) = &job {
            self.control
                .upgrade()
                .and_then(|c| c.job_record(&job.id).ok())
                .map_or(0, |j| j.output_bytes)
        } else {
            0
        };
        if self.secret_redactor.is_none()
            && (raw_bytes > 8192 || output.len() > 8192)
            && let Some(control) = self.control.upgrade()
        {
            let path = if let Some(job) = &job {
                let record = control.job_record(&job.id)?;
                let source = record.output_path.clone().unwrap_or_else(|| {
                    control
                        .journal
                        .lock()
                        .unwrap()
                        .dir
                        .join("jobs")
                        .join(format!("{}.log", job.id))
                });
                let path = control.save_output(call_id, &mut std::fs::File::open(source)?)?;
                let mut record = record;
                record.output_path = Some(path.clone());
                control.commit(&self.agent_id, HistoryEvent::JobUpdate { job: record })?;
                path
            } else {
                let id = control.store_shell_output(
                    &self.agent_id,
                    command,
                    call_id,
                    &mut spool.as_ref().unwrap().lock().unwrap(),
                    status.success() && reason.is_none(),
                )?;
                control.job_record(&id)?.output_path.unwrap()
            };
            let status_line = output.lines().next().unwrap_or("").to_owned();
            output = format!("{status_line}\n{}", crate::outputs::preview(&path)?);
        }
        if status.success() && reason.is_none() {
            Ok(output)
        } else {
            bail!("{output}")
        }
    }
}
/// How long a direct shell call waits before its command moves to the background.
const SHELL_YIELD_MS: u64 = 15_000;
/// Script calls are not schema-checked: anything but a name is refused, not ignored.
fn shell_arg(args: &Value) -> Result<Option<&str>> {
    match &args["shell"] {
        Value::Null => Ok(None),
        value => Ok(Some(value.as_str().context("shell must be a shell name")?)),
    }
}
fn field<'a>(args: &'a Value, key: &str) -> Result<&'a str> {
    args[key]
        .as_str()
        .with_context(|| format!("{key} must be a string"))
}
/// Refuses a write or edit whose text holds a placeholder the file at hand does not.
fn refuse_placeholders(args: &Value, current: &str) -> Result<()> {
    for key in ["content", "old_string", "new_string"] {
        if let Some(text) = args[key].as_str() {
            elision::refuse(key, text, current)?;
        }
    }
    Ok(())
}
fn hash(bytes: &[u8]) -> Vec<u8> {
    Sha256::digest(bytes).to_vec()
}
pub(crate) fn read_bytes(path: &Path) -> Result<Vec<u8>> {
    read_file(path).map(|opened| opened.bytes)
}
struct OpenedFile {
    bytes: Vec<u8>,
    real: Option<PathBuf>,
    id: Option<crate::permissions::referenced::FileId>,
    links: Option<u64>,
}

/// The bytes and metadata of the regular file `path` names, not through a
/// link, up to 32 MiB.
fn read_file(path: &Path) -> Result<OpenedFile> {
    const MAX: u64 = 32 * 1024 * 1024;
    if !crate::paths::metadata(path)?.is_file() {
        bail!("only regular files can be read");
    }
    let file = crate::file_text::open_nofollow(path)
        .with_context(|| format!("read {}", path.display()))?;
    let meta = file.metadata()?;
    if !meta.is_file() {
        bail!("only regular files can be read");
    }
    let real = crate::paths::opened_path(&file);
    #[cfg(unix)]
    let (id, links) = {
        use std::os::unix::fs::MetadataExt;
        (Some((meta.dev(), meta.ino())), Some(meta.nlink()))
    };
    #[cfg(windows)]
    let (id, links) = (
        crate::windows_fs::identity(&file).ok(),
        crate::windows_fs::hard_links(&file).ok().map(u64::from),
    );
    let mut bytes = Vec::new();
    file.take(MAX + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX {
        return Err(std::io::Error::new(
            std::io::ErrorKind::FileTooLarge,
            "file exceeds 32 MiB; read a range with `shell`",
        )
        .into());
    }
    Ok(OpenedFile {
        bytes,
        real,
        id,
        links,
    })
}
fn line_endings(body: &str, old: &[u8]) -> String {
    if old.windows(2).any(|w| w == b"\r\n") {
        body.replace("\r\n", "\n").replace('\n', "\r\n")
    } else {
        body.to_owned()
    }
}

pub fn cap(body: &str) -> String {
    cap_at(body, 8192)
}
pub(crate) fn cap_at(body: &str, limit: usize) -> String {
    if body.len() <= limit {
        return body.into();
    }
    let marker = format!("\n… [output truncated; {} bytes total] …\n", body.len());
    let budget = limit - marker.len();
    let mut head = budget * 3 / 5;
    let mut tail = body.len() - (budget - head);
    while !body.is_char_boundary(head) {
        head -= 1;
    }
    while !body.is_char_boundary(tail) {
        tail += 1;
    }
    format!("{}{marker}{}", &body[..head], &body[tail..])
}
