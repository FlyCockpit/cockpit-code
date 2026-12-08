//! A closed read-only host used by reviewers and hidden variations.
use crate::permissions::referenced::{self, FileId};
use crate::{
    schema::{EngineError, ToolCall},
    script::{HostFunction, MontyRuntime, ScriptLimits, ScriptProgress, ScriptRuntime},
    tools::{CommitBarrier, PermissionGate, PreparedOperation, ToolBox, ToolDefinition},
};
use anyhow::{Result, bail};
use async_trait::async_trait;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    io::Write,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};
use tokio_util::sync::CancellationToken;

pub(crate) const ALLOWED: &str =
    "Allowed actions: read, grep, glob, and script using only read, grep, glob.";
/// What a script of these agents can call; the agents' own description names
/// tools they do not have.
const SCRIPT: &str = "Batch/filter reads in bounded Monty Python; each VM starts fresh. Functions, with keyword arguments: read(path=...), grep(pattern=...,path=...), glob(pattern=...,path=...). At most 32 calls. No imports, top-level return, other tools or background; set only `code`. Print bounded answers.";
#[derive(Clone, Debug)]
pub(crate) struct Receipt {
    pub path: PathBuf,
    pub hash: String,
    pub args: Value,
    pub output: String,
}
impl Receipt {
    pub fn unchanged(&self) -> bool {
        digest(&self.path).as_deref() == Some(&self.hash)
    }
}
pub(crate) fn digest(path: &std::path::Path) -> Option<String> {
    use std::os::unix::fs::OpenOptionsExt;
    // Never through a link, and never blocking on a FIFO put in its place.
    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW)
        .open(path)
        .ok()?;
    let metadata = file.metadata().ok()?;
    if !metadata.is_file() || metadata.len() > 32 * 1024 * 1024 {
        return None;
    }
    let mut bytes = Vec::new();
    std::io::Read::read_to_end(
        &mut std::io::Read::take(file, 32 * 1024 * 1024 + 1),
        &mut bytes,
    )
    .ok()?;
    (bytes.len() <= 32 * 1024 * 1024).then(|| crate::hex::hex(&Sha256::digest(bytes)))
}
struct Scope(Vec<PathBuf>);
#[async_trait]
impl PermissionGate for Scope {
    async fn authorize(&self, op: &PreparedOperation, _: &CancellationToken) -> Result<()> {
        if !matches!(op.call.name.as_str(), "read" | "grep" | "glob") {
            bail!("{ALLOWED}");
        }
        if op
            .target
            .as_ref()
            .is_none_or(|path| !self.0.iter().any(|root| path.starts_with(root)))
        {
            bail!(
                "Read-only scope is limited to the session cwd and git root, and to reading the files the reviewed action names. {ALLOWED}"
            );
        }
        Ok(())
    }
}
/// Fork chats may use the web tools; they pass through the session's policy.
#[derive(Clone)]
pub(crate) struct WebAccess {
    /// The chat's model slot, released while a web call waits for its review.
    pub slot: Arc<crate::scheduler::Reservation>,
    pub gate: Arc<dyn PermissionGate>,
    pub config: Arc<Mutex<code_config::ConfigStore>>,
    pub blocked: Arc<dyn Fn() -> bool + Send + Sync>,
    pub agent_id: String,
    pub breadcrumb: String,
}
#[derive(Clone)]
pub(crate) struct ReadOnly {
    allowed: Option<std::collections::BTreeSet<String>>,
    aliases: crate::tool_names::Names,
    checks: Option<CheckAccess>,
    web: Option<WebAccess>,
    tools: ToolBox,
    resolver: crate::paths::Resolver,
    roots: Vec<PathBuf>,
    /// The files the reviewed action names, symlinks resolved: `read` opens
    /// them, outside `roots` too, only by these paths and only while they are
    /// still these files, and nothing else reads or searches them.
    files: Arc<BTreeMap<PathBuf, FileId>>,
    /// Named files with other names, which nothing reads.
    unreadable: Arc<BTreeMap<PathBuf, FileId>>,
    /// Every name a named file had, and the file it named.
    names: Arc<BTreeMap<PathBuf, PathBuf>>,
    /// Whether credential stores stay unread, as for a safety review.
    credentials: bool,
    receipts: Arc<Mutex<Vec<Receipt>>>,
}
impl ReadOnly {
    /// Appends the unchanged files in scope this reader has read, except
    /// those `skip` selects, to `references` unless an identical receipt is
    /// already there. A named file outside the scope belongs to the one
    /// review that read it.
    pub(crate) fn extend_references(
        &self,
        references: &mut Vec<Receipt>,
        skip: impl Fn(&Receipt) -> bool,
    ) {
        for receipt in self.receipts.lock().unwrap().iter() {
            if skip(receipt) || !self.in_scope(&receipt.path) {
                continue;
            }
            if !references
                .iter()
                .any(|r| r.path == receipt.path && r.hash == receipt.hash && r.args == receipt.args)
            {
                references.push(receipt.clone());
            }
        }
    }
    /// What this reader has shown of files, at the revisions it showed.
    pub(crate) fn seen(&self) -> Vec<Receipt> {
        self.receipts.lock().unwrap().clone()
    }
    fn in_scope(&self, path: &Path) -> bool {
        self.roots.iter().any(|root| path.starts_with(root))
    }
    fn scoped(&mut self) {
        let scope = Arc::new(Scope(self.roots.clone()));
        let hidden = crate::tools::Hidden {
            files: self
                .files
                .values()
                .chain(self.unreadable.values())
                .copied()
                .collect(),
            paths: self
                .names
                .keys()
                .chain(self.files.keys())
                .chain(self.unreadable.keys())
                .cloned()
                .collect(),
            credentials: self.credentials.then(|| {
                // Opened files report where they really are.
                let real = self
                    .roots
                    .iter()
                    .filter_map(|r| std::fs::canonicalize(r).ok());
                self.roots.iter().cloned().chain(real).collect()
            }),
        };
        self.tools = ToolBox::new(self.resolver.cwd.clone(), scope).hiding(hidden);
    }
    pub(crate) fn with_outputs(mut self, dir: PathBuf) -> Self {
        self.roots.push(dir);
        self.scoped();
        self
    }
    /// The files the reviewed action names: `read` opens one, by any name it
    /// had, while it is still that file, outside the scope up to
    /// [`referenced::MAX_BYTES`].
    pub(crate) fn with_files(mut self, referenced: &referenced::Referenced) -> Self {
        self.files = Arc::new(referenced.files.clone());
        self.unreadable = Arc::new(referenced.unreadable.clone());
        self.names = Arc::new(referenced.names.clone());
        self.credentials = true;
        self.scoped();
        self
    }
    pub(crate) fn with_allowed(mut self, allowed: std::collections::BTreeSet<String>) -> Self {
        self.allowed = Some(allowed);
        self
    }
    fn available(&self, name: &str) -> bool {
        self.allowed.as_ref().is_none_or(|a| a.contains(name))
    }
    pub(crate) fn with_aliases(
        mut self,
        names: std::collections::BTreeMap<String, String>,
    ) -> Self {
        self.aliases = crate::tool_names::Names { names };
        self
    }
    pub fn new(cwd: PathBuf) -> Self {
        let mut roots = vec![cwd.clone()];
        if let Some(root) = cwd.ancestors().find(|p| p.join(".git").exists()) {
            roots.push(root.to_owned());
        }
        Self {
            allowed: None,
            aliases: crate::tool_names::Names::default(),
            checks: None,
            web: None,
            tools: ToolBox::new(cwd.clone(), Arc::new(Scope(roots.clone()))),
            resolver: crate::paths::Resolver::new(cwd),
            roots,
            files: Arc::default(),
            unreadable: Arc::default(),
            names: Arc::default(),
            credentials: false,
            receipts: Arc::default(),
        }
    }
    /// Read-only view strictly rooted at `cwd` (never widening to an enclosing `.git` root).
    pub(crate) fn new_scoped(cwd: PathBuf) -> Self {
        let roots = vec![cwd.clone()];
        Self {
            allowed: None,
            aliases: crate::tool_names::Names::default(),
            checks: None,
            web: None,
            tools: ToolBox::new(cwd.clone(), Arc::new(Scope(roots.clone()))),
            resolver: crate::paths::Resolver::new(cwd),
            roots,
            files: Arc::default(),
            unreadable: Arc::default(),
            names: Arc::default(),
            credentials: false,
            receipts: Arc::default(),
        }
    }
    pub(crate) fn with_checks(mut self, checks: CheckAccess) -> Self {
        self.checks = Some(checks);
        self
    }
    pub fn definitions() -> Vec<ToolDefinition> {
        let mut defs = ToolBox::definitions()
            .into_iter()
            .filter(|t| matches!(t.name.as_str(), "read" | "grep" | "glob"))
            .collect::<Vec<_>>();
        let mut script = crate::script::definition();
        script.description = SCRIPT.into();
        defs.push(script);
        defs
    }
    pub fn with_web(mut self, web: WebAccess) -> Self {
        self.web = Some(web);
        self
    }
    /// `web_search`/`web_fetch` for a fork chat; unavailable to reviewers.
    pub(crate) async fn web(
        &self,
        call: &ToolCall,
        cancel: &CancellationToken,
    ) -> Result<String, EngineError> {
        let Some(web) = self.web.as_ref().filter(|_| self.available(&call.name)) else {
            return Err(EngineError::bad(ALLOWED));
        };
        let mut op = PreparedOperation::metadata(call.clone(), self.resolver.cwd.clone(), None);
        op.agent_id = web.agent_id.clone();
        op.breadcrumb = web.breadcrumb.clone();
        op.in_chat = true;
        let config = web.config.lock().unwrap().config().web.clone();
        web.slot
            .released_while(
                cancel,
                crate::tools::web::execute(web.gate.as_ref(), op, &config, (web.blocked)(), cancel),
            )
            .await?
            .map(|output| crate::tools::cap(&output))
            .map_err(|e| EngineError::bad(format!("{e:#}")))
    }
    pub async fn call(
        &self,
        call: &ToolCall,
        cancel: &CancellationToken,
    ) -> Result<String, EngineError> {
        let mut call = call.clone();
        call.name = self.aliases.canonical(&call.name).to_owned();
        if !self.available(&call.name) {
            return Err(EngineError::bad(format!(
                "tool {} is unavailable",
                self.aliases.configured(&call.name)
            )));
        }
        if call.name == "script" {
            return self.script(&call.arguments, cancel).await;
        }
        self.read(&call, cancel).await
    }
    async fn read(
        &self,
        call: &ToolCall,
        cancel: &CancellationToken,
    ) -> Result<String, EngineError> {
        let mut call = call.clone();
        call.name = self.aliases.canonical(&call.name).to_owned();
        if !self.available(&call.name)
            || !call.complete
            || !matches!(call.name.as_str(), "read" | "grep" | "glob")
        {
            return Err(EngineError::bad(ALLOWED));
        }
        let raw = call.arguments["path"].as_str().unwrap_or(".");
        if self.credentials && call.name != "glob" && self.credential(raw) {
            return Err(EngineError::bad(
                "this path is a credential store: the safety review never reads it",
            ));
        }
        if call.name != "read" && self.searches_named(raw) {
            return Err(EngineError::bad(
                "this search would go through a link to a file the reviewed action names: read that file by the path it names",
            ));
        }
        let raw = (call.name == "read")
            .then(|| call.arguments["path"].as_str())
            .flatten();
        let resolved = raw.and_then(|s| self.resolver.resolve(s).ok());
        if let Some((real, id)) = raw.and_then(|raw| self.named(raw)) {
            let Some(id) = id else {
                return Err(EngineError::bad(
                    "this file the reviewed action names has other names (hard links): the review cannot read it",
                ));
            };
            let limit = if self.in_scope(&real) {
                32 * 1024 * 1024
            } else {
                referenced::MAX_BYTES
            };
            return self.read_named(&call, real, id, limit, cancel).await;
        }
        let (tx, _) = tokio::sync::mpsc::unbounded_channel();
        let result = self
            .tools
            .execute(
                call.clone(),
                cancel.clone(),
                Arc::new(CommitBarrier::default()),
                &tx,
            )
            .await;
        if result.is_error {
            return Err(EngineError::bad(result.output));
        }
        // At the bytes the read showed.
        if let Some(path) = resolved.filter(|path| self.in_scope(path))
            && let Some(seen) = self.tools.seen(&path)
        {
            self.receipt(Receipt {
                path,
                hash: crate::hex::hex(&seen),
                args: call.arguments.clone(),
                output: result.output.clone(),
            });
        }
        Ok(result.output)
    }
    /// The named file `raw` names, by any name on its way: a name the file
    /// had still names it, whatever it holds now.
    fn named(&self, raw: &str) -> Option<(PathBuf, Option<FileId>)> {
        let requested = self.resolver.named(raw).ok()?;
        let resolved = self.resolver.resolve(raw).ok();
        let real = std::fs::canonicalize(&requested).ok();
        let key = referenced::links(&requested)
            .into_iter()
            .chain(resolved)
            .chain(real)
            .find_map(|name| {
                self.names
                    .get(&name)
                    .cloned()
                    .or_else(|| self.files.contains_key(&name).then_some(name))
            })?;
        let id = self.files.get(&key).copied();
        Some((key, id))
    }
    /// Whether `raw` names a credential store by any name on its way.
    fn credential(&self, raw: &str) -> bool {
        let Ok(requested) = self.resolver.named(raw) else {
            return false;
        };
        let resolved = self.resolver.resolve(raw).ok();
        let real = std::fs::canonicalize(&requested).ok();
        referenced::links(&requested)
            .into_iter()
            .chain(resolved)
            .chain(real)
            .any(|name| crate::permissions::credential_below(&self.roots, &name))
    }
    /// Whether a search of `raw` could show a named file under another path:
    /// `raw` is one of its names, or leads through a link to where they are.
    fn searches_named(&self, raw: &str) -> bool {
        if self.files.is_empty() {
            return false;
        }
        if self.named(raw).is_some() {
            return true;
        }
        let Ok(requested) = self.resolver.named(raw) else {
            return true;
        };
        let Ok(real) = std::fs::canonicalize(&requested) else {
            return false;
        };
        let names = self.names.keys().chain(self.files.keys());
        let hops = referenced::links(&requested);
        hops.len() > 1
            && names
                .into_iter()
                .any(|name| hops.iter().chain([&real]).any(|hop| name.starts_with(hop)))
    }
    fn receipt(&self, receipt: Receipt) {
        let mut receipts = self.receipts.lock().unwrap();
        if !receipts
            .iter()
            .any(|r| r.path == receipt.path && r.hash == receipt.hash && r.args == receipt.args)
        {
            receipts.push(receipt);
        }
    }
    /// Reads a file the action names, by the file descriptor of the very file
    /// it named, never through a link, at most `limit` bytes.
    async fn read_named(
        &self,
        call: &ToolCall,
        path: PathBuf,
        id: FileId,
        limit: u64,
        cancel: &CancellationToken,
    ) -> Result<String, EngineError> {
        let (args, token, file) = (call.arguments.clone(), cancel.clone(), path.clone());
        let (bytes, output) = tokio::task::spawn_blocking(move || {
            let bytes = named_bytes(&file, id, limit)?;
            let output = crate::tools::numbered(&args, crate::tools::text(&bytes)?, &token)?;
            anyhow::Ok((bytes, output))
        })
        .await
        .map_err(|e| EngineError::bad(e.to_string()))?
        .map_err(|e| EngineError::bad(format!("{e:#}")))?;
        self.receipt(Receipt {
            path,
            hash: crate::hex::hex(&Sha256::digest(&bytes)),
            args: call.arguments.clone(),
            output: output.clone(),
        });
        Ok(output)
    }
    async fn script(
        &self,
        args: &Value,
        cancel: &CancellationToken,
    ) -> Result<String, EngineError> {
        self.fork_script(args, 0, &[], cancel)
            .await
            .map(|(output, _)| output)
    }
    pub(crate) async fn fork_script(
        &self,
        args: &Value,
        index: usize,
        functions: &[crate::hidden_fork::ForkFunction],
        cancel: &CancellationToken,
    ) -> Result<(String, bool), EngineError> {
        if args["background"] == true {
            return Err(EngineError::bad(ALLOWED));
        }
        let code = args["code"]
            .as_str()
            .ok_or_else(|| EngineError::bad("script requires code"))?
            .to_owned();
        if code.len() > 1024 * 1024 {
            return Err(EngineError::bad("script is too large"));
        }
        let mut runtime = MontyRuntime::new(cancel.clone());
        let mut hosts = ["read", "grep", "glob"]
            .into_iter()
            .map(|name| HostFunction {
                name: name.into(),
                description: ALLOWED.into(),
            })
            .collect::<Vec<_>>();
        if self.checks.is_some() {
            hosts.push(HostFunction{name:"goal_check".into(),description:"Run an existing contract check by criterion ID through the session permission gate. goal_check(id=...).".into()});
        }
        if self.web.is_some() {
            hosts.extend(["web_search", "web_fetch"].map(|name| HostFunction {
                name: name.into(),
                description: "Web search / fetch (permission-gated)".into(),
            }));
        }
        hosts.retain(|h| {
            self.available(self.aliases.canonical(&h.name))
                || !["read", "grep", "glob", "web_search", "web_fetch"]
                    .contains(&self.aliases.canonical(&h.name))
        });
        let configured = hosts
            .iter()
            .filter_map(|h| {
                let name = self.aliases.configured(&h.name);
                (name != h.name).then(|| HostFunction {
                    name: name.into(),
                    description: h.description.clone(),
                })
            })
            .collect::<Vec<_>>();
        hosts.extend(configured);
        hosts.extend(functions.iter().map(|f| HostFunction {
            name: f.name.clone(),
            description: f.description.clone(),
        }));
        runtime
            .load_host_functions(hosts)
            .map_err(|e| EngineError::bad(e.to_string()))?;
        let mut output = Capture(Vec::new());
        let (mut runtime, mut output, mut progress) = tokio::task::spawn_blocking(move || {
            let result = runtime.run(
                &code,
                ScriptLimits {
                    cpu_secs: 1,
                    max_calls: 32,
                },
                &mut output,
            );
            (runtime, output, result)
        })
        .await
        .map_err(|e| EngineError::bad(e.to_string()))?;
        let mut called = false;
        for _ in 0..32 {
            if cancel.is_cancelled() {
                return Err(EngineError::cancelled());
            }
            match progress {
                Ok(ScriptProgress::Complete(Err(error))) if !called => {
                    return Err(EngineError::bad(format!(
                        "{error}\n{}",
                        String::from_utf8_lossy(&output.0)
                    )));
                }
                Ok(ScriptProgress::Complete(value)) => {
                    let value = value.unwrap_or(Value::Null);
                    return Ok((
                        json!({"stdout":String::from_utf8_lossy(&output.0),"value":value})
                            .to_string(),
                        called,
                    ));
                }
                Ok(ScriptProgress::Call { tool, args }) => {
                    let call = ToolCall {
                        id: uuid::Uuid::new_v4().to_string(),
                        name: self.aliases.canonical(&tool).into(),
                        arguments: args,
                        complete: true,
                    };
                    let result = if let Some(function) =
                        functions.iter().find(|f| f.name == call.name)
                    {
                        let result = (function.call)(index, call.arguments);
                        called |= result.is_ok();
                        result
                    } else if call.name == "goal_check" {
                        if let Some(checks) = &self.checks {
                            checks
                                .slot
                                .released_while(cancel, checks.run(&call.arguments, cancel))
                                .await
                                .and_then(|result| result)
                                .map(|text| {
                                    serde_json::from_str(&text).unwrap_or(Value::String(text))
                                })
                                .map_err(|e| e.message)
                        } else {
                            Err(ALLOWED.into())
                        }
                    } else if crate::tools::web::handles(&call.name) {
                        self.web(&call, cancel)
                            .await
                            .map(Value::String)
                            .map_err(|e| e.message)
                    } else {
                        self.read(&call, cancel)
                            .await
                            .map(|text| serde_json::from_str(&text).unwrap_or(Value::String(text)))
                            .map_err(|e| e.message)
                    };
                    (runtime, output, progress) = tokio::task::spawn_blocking(move || {
                        let result = runtime.resume(result, &mut output);
                        (runtime, output, result)
                    })
                    .await
                    .map_err(|e| EngineError::bad(e.to_string()))?;
                }
                Err(error) => {
                    return Err(EngineError::bad(format!(
                        "{error}. {ALLOWED}\n{}",
                        String::from_utf8_lossy(&output.0)
                    )));
                }
            }
        }
        Err(EngineError::bad(format!(
            "script call limit reached. {ALLOWED}"
        )))
    }
}
/// The bytes of the regular file `id` at `path`, up to `limit`.
fn named_bytes(path: &Path, id: FileId, limit: u64) -> Result<Vec<u8>> {
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
    let too_large = |len: u64| {
        anyhow::anyhow!(
            "{} holds {len} bytes; a file the action names may be read only up to {} KiB here",
            path.display(),
            limit / 1024
        )
    };
    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW)
        .open(path)?;
    let meta = file.metadata()?;
    if !meta.is_file()
        || (meta.dev(), meta.ino()) != id
        || crate::paths::opened_path(&file).is_none_or(|real| real != path)
    {
        bail!("{} is no longer the file the action names", path.display());
    }
    if meta.len() > limit {
        return Err(too_large(meta.len()));
    }
    let mut bytes = Vec::new();
    std::io::Read::read_to_end(&mut std::io::Read::take(file, limit + 1), &mut bytes)?;
    if bytes.len() as u64 > limit {
        return Err(too_large(bytes.len() as u64));
    }
    Ok(bytes)
}
struct Capture(Vec<u8>);
impl Write for Capture {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        if self.0.len().saturating_add(bytes.len()) > 8192 {
            return Err(std::io::Error::other("script output limit reached"));
        }
        self.0.extend_from_slice(bytes);
        Ok(bytes.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[derive(Clone)]
pub(crate) struct CheckAccess {
    /// The reviewer's model slot, released while a check runs.
    pub slot: Arc<crate::scheduler::Reservation>,
    pub checks: Vec<(String, crate::goal::CriterionCheck)>,
    pub gate: Arc<dyn PermissionGate>,
    pub tools: ToolBox,
    pub cwd: PathBuf,
    pub control: Arc<crate::Control>,
    pub agent_id: String,
    pub barrier: Arc<CommitBarrier>,
}
impl CheckAccess {
    pub(crate) async fn run(
        &self,
        args: &Value,
        cancel: &CancellationToken,
    ) -> Result<String, EngineError> {
        let id = args["id"]
            .as_str()
            .ok_or_else(|| EngineError::bad("goal_check requires criterion id"))?;
        let check = &self
            .checks
            .iter()
            .find(|(key, _)| key == id)
            .ok_or_else(|| EngineError::bad("goal_check may run only an existing contract check"))?
            .1;
        let named = check.cwd.as_ref().and_then(|p| p.to_str()).unwrap_or(".");
        let cwd = crate::paths::Resolver::new(self.cwd.clone())
            .resolve(named)
            .map_err(|e| EngineError::bad(e.to_string()))?;
        crate::paths::Resolver::new(self.cwd.clone())
            .validate(&cwd)
            .map_err(|e| EngineError::bad(e.to_string()))?;
        if !cwd.starts_with(&self.cwd) {
            let call = ToolCall {
                id: uuid::Uuid::new_v4().to_string(),
                name: "read".into(),
                arguments: json!({"path":named}),
                complete: true,
            };
            let mut op = PreparedOperation::metadata(call, self.cwd.clone(), Some(cwd.clone()));
            op.agent_id = self.agent_id.clone();
            op.breadcrumb = self.agent_id.clone();
            self.gate
                .authorize(&op, cancel)
                .await
                .map_err(|e| EngineError::bad(e.to_string()))?;
        }
        let tools = self
            .tools
            .fork_for_agent(self.agent_id.clone(), self.agent_id.clone(), cwd);
        let call = ToolCall {
            id: uuid::Uuid::new_v4().to_string(),
            name: "shell".into(),
            arguments: json!({"command":check.command,"timeout_secs":check.timeout_secs.unwrap_or(120)}),
            complete: true,
        };
        self.control.commit(
            &self.agent_id,
            crate::schema::HistoryEvent::ToolCall { call: call.clone() },
        )?;
        let (tx, _) = tokio::sync::mpsc::unbounded_channel();
        let result = tools
            .execute(call, cancel.clone(), self.barrier.clone(), &tx)
            .await;
        self.control.commit(
            &self.agent_id,
            crate::schema::HistoryEvent::ToolResult {
                details: Default::default(),
                id: result.canonical_call.id,
                name: "shell".into(),
                output: result.output.clone(),
                is_error: result.is_error,
            },
        )?;
        Ok(json!({"passed":!result.is_error,"outputTail":result.output.chars().rev().take(4096).collect::<String>().chars().rev().collect::<String>()}).to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_restricted_script_advertises_only_what_it_binds() {
        let script = ReadOnly::definitions()
            .into_iter()
            .find(|d| d.name == "script")
            .unwrap();
        for absent in ["tools.", "mcp", "store(", "skills", "web_", "jobId"] {
            assert!(!script.description.contains(absent), "{absent}");
        }
        for bound in ["read(", "grep(", "glob("] {
            assert!(script.description.contains(bound), "{bound}");
        }
    }
}
