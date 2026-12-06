//! Backend-neutral suspension boundary and the Monty adapter, lifted from Cockpit's bridge.
use crate::{
    State,
    model::EventSender,
    schema::*,
    tools::{self, CommitBarrier, ToolDefinition},
};
use anyhow::{Result, bail};
use monty::{FunctionCall, MontyRun, RunProgress};
use monty_types::{
    CompileOptions, ExcType, ExtFunctionResult, MontyException, MontyObject, MontyUuid,
    NameLookupResult, ObjectRef, PrintWriter, PrintWriterCallback, ResourceLimits, ResourceTracker,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{borrow::Cow, collections::BTreeMap, io::Write, sync::Arc, time::Duration};
use tokio_util::sync::CancellationToken;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct HostFunction {
    pub name: String,
    pub description: String,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct ScriptLimits {
    pub cpu_secs: u64,
    pub max_calls: usize,
}
impl Default for ScriptLimits {
    fn default() -> Self {
        Self {
            cpu_secs: 10,
            max_calls: 1000,
        }
    }
}
#[derive(Debug)]
pub enum ScriptProgress {
    Call {
        tool: String,
        args: Value,
    },
    /// The final value, or why it has no JSON form.
    Complete(Result<Value>),
}
/// A backend owns the suspended VM. All host calls are serviced outside this trait.
/// No backend may invoke tools, filesystem or network directly.
pub trait ScriptRuntime: Send {
    fn load_host_functions(&mut self, functions: Vec<HostFunction>) -> Result<()>;
    fn run(
        &mut self,
        code: &str,
        limits: ScriptLimits,
        output: &mut dyn Write,
    ) -> Result<ScriptProgress>;
    fn resume(
        &mut self,
        result: Result<Value, String>,
        output: &mut dyn Write,
    ) -> Result<ScriptProgress>;
}
pub struct MontyRuntime {
    functions: Vec<HostFunction>,
    pending: Option<FunctionCall>,
    cancel: CancellationToken,
    callable: BTreeMap<MontyUuid, String>,
    remaining_suspensions: usize,
}
impl MontyRuntime {
    pub fn new(cancel: CancellationToken) -> Self {
        Self {
            functions: vec![],
            pending: None,
            cancel,
            callable: BTreeMap::new(),
            remaining_suspensions: 1000,
        }
    }
}
struct Printer<'a> {
    output: &'a mut dyn Write,
    cancel: &'a CancellationToken,
}
impl PrintWriterCallback for Printer<'_> {
    fn stdout_write(&mut self, value: Cow<'_, str>) -> Result<(), MontyException> {
        self.poll_flush()?;
        self.output
            .write_all(value.as_bytes())
            .map_err(|e| MontyException::new(ExcType::RuntimeError, Some(e.to_string())))
    }
    fn stdout_push(&mut self, value: char) -> Result<(), MontyException> {
        self.stdout_write(Cow::Owned(value.to_string()))
    }
    fn poll_flush(&mut self) -> Result<(), MontyException> {
        if self.cancel.is_cancelled() {
            return Err(MontyException::new(
                ExcType::RuntimeError,
                Some("script cancelled".into()),
            ));
        }
        Ok(())
    }
}
const JSON_HINT: &str = "None or a JSON-compatible value (dict, list, str, number, bool)";
/// Why a script value is not JSON, and where inside the value.
struct NotJson {
    path: String,
    what: String,
}
impl NotJson {
    fn new(what: impl Into<String>) -> Self {
        Self {
            path: String::new(),
            what: what.into(),
        }
    }
    fn inside(mut self, key: impl std::fmt::Display) -> Self {
        self.path.insert_str(0, &format!("[{key}]"));
        self
    }
    fn final_value(self) -> anyhow::Error {
        let Self { path, what } = self;
        if path.is_empty() {
            return anyhow::anyhow!(
                "the script's final expression evaluated to {what}, which can't be returned; end with {JSON_HINT}"
            );
        }
        anyhow::anyhow!(
            "the script's final expression evaluated to a value containing {what} at {path}, which can't be returned; end with {JSON_HINT}"
        )
    }
    fn argument(self, tool: &str, argument: impl std::fmt::Display) -> anyhow::Error {
        let Self { path, what } = self;
        anyhow::anyhow!(
            "{tool} argument {argument}{path} is {what}, which can't be passed to a tool; pass {JSON_HINT}"
        )
    }
}
fn describe(value: ObjectRef<'_>) -> String {
    match value.type_name() {
        "function" | "builtin_function_or_method" => "a function".into(),
        // Values without a host form (script functions, iterators) arrive as their repr.
        "repr" if value.py_repr().contains("<function") => "a function".into(),
        "repr" => "an object without a JSON form".into(),
        "cycle" => "a cyclic value".into(),
        "type" => "a class".into(),
        name => format!("a value of type {name}"),
    }
}
fn json_value(value: ObjectRef<'_>, depth: usize) -> Result<Value, NotJson> {
    if depth > 64 {
        return Err(NotJson::new("a cyclic value or more than 64 levels"));
    }
    if value.type_name() == "NoneType" {
        return Ok(Value::Null);
    }
    if let Some(v) = value.as_bool() {
        return Ok(json!(v));
    }
    if let Some(v) = value.as_int() {
        return Ok(json!(v));
    }
    if let Some(v) = value.as_float() {
        if !v.is_finite() {
            return Err(NotJson::new("a number that is not finite"));
        }
        return Ok(json!(v));
    }
    if let Some(v) = value.as_str() {
        return Ok(json!(v));
    }
    // Class types and modules also have pairs: their attributes.
    if !matches!(value.type_name(), "type" | "module")
        && let Some(pairs) = value.pairs()
    {
        let mut out = serde_json::Map::new();
        for (k, v) in pairs {
            let key = k.as_str().ok_or_else(|| {
                NotJson::new(format!(
                    "a dict with the non-string key {}",
                    k.py_repr().chars().take(80).collect::<String>()
                ))
            })?;
            out.insert(
                key.into(),
                json_value(v, depth + 1).map_err(|e| e.inside(json!(key)))?,
            );
        }
        return Ok(Value::Object(out));
    }
    if let Some(items) = value.items() {
        return Ok(Value::Array(
            items
                .into_iter()
                .enumerate()
                .map(|(n, v)| json_value(v, depth + 1).map_err(|e| e.inside(n)))
                .collect::<Result<_, _>>()?,
        ));
    }
    Err(NotJson::new(describe(value)))
}
fn monty_value(value: Value) -> MontyObject {
    match value {
        Value::Null => MontyObject::none(),
        Value::Bool(v) => MontyObject::bool(v),
        Value::Number(v) => {
            if let Some(n) = v.as_i64() {
                MontyObject::int(n)
            } else {
                MontyObject::float(v.as_f64().unwrap_or(0.0))
            }
        }
        Value::String(v) => MontyObject::string(v),
        Value::Array(v) => MontyObject::list(v.into_iter().map(monty_value)),
        Value::Object(v) => MontyObject::dict(
            v.into_iter()
                .map(|(k, v)| (MontyObject::string(k), monty_value(v))),
        ),
    }
}
#[derive(Default)]
struct Namespace {
    function: Option<HostFunction>,
    children: BTreeMap<String, Namespace>,
}
impl Namespace {
    fn object(
        self,
        name: &str,
        path: &str,
        callable: &mut BTreeMap<MontyUuid, String>,
    ) -> MontyObject {
        if self.children.is_empty()
            && let Some(f) = self.function
        {
            return MontyObject::function(f.name, Some(f.description));
        }
        let mut attrs = self
            .children
            .into_iter()
            .map(|(n, child)| {
                let object = child.object(&n, &format!("{path}.{n}"), callable);
                (MontyObject::string(n), object)
            })
            .collect::<Vec<_>>();
        let id = MontyUuid::from_bytes(*uuid::Uuid::new_v4().as_bytes());
        if let Some(f) = self.function {
            callable.insert(id, f.name.clone());
            attrs.push((
                MontyObject::string("__call__"),
                MontyObject::function(f.name, Some(f.description)),
            ));
        }
        let class = MontyObject::class_type(
            name,
            MontyUuid::from_bytes(*uuid::Uuid::new_v4().as_bytes()),
            true,
            false,
            [],
        );
        MontyObject::class_instance(class, id, attrs)
    }
}
fn dir_blocked() -> MontyException {
    MontyException::new(
        ExcType::NameError,
        Some("dir() is unavailable in script; use tools.list() for every callable tool or tools.search(query='...') to find one".into()),
    )
}
impl MontyRuntime {
    /// `dir` reaches the host as an unknown function unless a tool is renamed to it.
    /// Forks have no `tools.list`, so they keep their own unknown-name errors.
    fn blocked_dir(&self, name: &str) -> bool {
        let loaded = |tool| self.functions.iter().any(|f| f.name == tool);
        name == "dir" && loaded("tools.list") && !loaded("dir")
    }
    fn progress(
        &mut self,
        mut progress: RunProgress,
        output: &mut dyn Write,
    ) -> Result<ScriptProgress> {
        loop {
            if !matches!(progress, RunProgress::Complete(_)) {
                if self.remaining_suspensions == 0 {
                    bail!("script suspension limit exceeded");
                }
                self.remaining_suspensions -= 1;
            }
            match progress {
                RunProgress::Complete(value) => {
                    return Ok(ScriptProgress::Complete(
                        json_value(value.as_ref(), 0).map_err(NotJson::final_value),
                    ));
                }
                RunProgress::FunctionCall(call) if self.blocked_dir(&call.function_name) => {
                    let mut printer = Printer {
                        output,
                        cancel: &self.cancel,
                    };
                    progress = call.resume(
                        ExtFunctionResult::Error(dir_blocked()),
                        PrintWriter::Callback(&mut printer),
                    )?;
                }
                RunProgress::FunctionCall(call) => {
                    let mut tool = call.function_name.clone();
                    if tool == "__call__"
                        && let Some(name) = call.object_id.and_then(|id| self.callable.get(&id))
                    {
                        tool = name.clone();
                    }
                    let mut args = serde_json::Map::new();
                    for (k, v) in call.args.kwargs() {
                        let key = k
                            .as_str()
                            .ok_or_else(|| anyhow::anyhow!("keyword name must be a string"))?;
                        let value = json_value(v, 0).map_err(|e| e.argument(&tool, key))?;
                        args.insert(key.into(), value);
                    }
                    let positional = call
                        .args
                        .args()
                        .enumerate()
                        .map(|(n, v)| json_value(v, 0).map_err(|e| e.argument(&tool, n + 1)))
                        .collect::<Result<Vec<_>>>()?;
                    if !positional.is_empty() {
                        let keys: &[&str] = match tool.as_str() {
                            "tools.list" => &[],
                            "tools.search" | "mcp.search" => &["query"],
                            "tools.describe" | "mcp.describe" => &["name"],
                            "answer_question" => &["questionId", "answers", "summary"],
                            "btw_search" => &["chatId", "query"],
                            "store" => &["key", "value"],
                            "load" => &["key"],
                            _ => bail!("{tool} requires keyword arguments"),
                        };
                        if positional.len() > keys.len() {
                            bail!("{tool} takes at most {} positional arguments", keys.len());
                        }
                        for (key, value) in keys.iter().zip(positional) {
                            if args.contains_key(*key) {
                                bail!("{tool} received {key} twice");
                            }
                            args.insert((*key).into(), value);
                        }
                    }
                    self.pending = Some(call);
                    return Ok(ScriptProgress::Call {
                        tool,
                        args: Value::Object(args),
                    });
                }
                RunProgress::NameLookup(lookup) => {
                    let result = if lookup.object_id().is_none() && self.blocked_dir(&lookup.name) {
                        NameLookupResult::Error(dir_blocked())
                    } else {
                        NameLookupResult::Undefined
                    };
                    let mut printer = Printer {
                        output,
                        cancel: &self.cancel,
                    };
                    progress = lookup.resume(result, PrintWriter::Callback(&mut printer))?;
                }
                RunProgress::OsCall(call) => {
                    let mut printer = Printer {
                        output,
                        cancel: &self.cancel,
                    };
                    progress=call.resume(ExtFunctionResult::Error(MontyException::new(ExcType::RuntimeError,Some("script OS access requires builtin tools such as read(path=...) or shell(command=...)".into()))),PrintWriter::Callback(&mut printer))?;
                }
                RunProgress::ResolveFutures(_) => {
                    bail!("pending futures unsupported; use sequential host calls")
                }
            }
        }
    }
}
impl ScriptRuntime for MontyRuntime {
    fn load_host_functions(&mut self, functions: Vec<HostFunction>) -> Result<()> {
        self.functions = functions;
        Ok(())
    }
    fn run(
        &mut self,
        code: &str,
        limits: ScriptLimits,
        output: &mut dyn Write,
    ) -> Result<ScriptProgress> {
        self.remaining_suspensions = limits.max_calls;
        let mut root = Namespace::default();
        for f in &self.functions {
            let mut node = &mut root;
            for part in f.name.split('.') {
                node = node.children.entry(part.into()).or_default();
            }
            node.function = Some(f.clone());
        }
        let mut names = vec![];
        let mut values = vec![];
        for (name, node) in root.children {
            values.push(node.object(&name, &name, &mut self.callable));
            names.push(name);
        }
        let runner = MontyRun::new(code.into(), "script.py", names, CompileOptions::default())?;
        let limits = ResourceLimits::default()
            .max_feed_duration(Duration::from_secs(limits.cpu_secs.max(1)))
            .max_turn_duration(Duration::from_secs(limits.cpu_secs.max(1)));
        let mut printer = Printer {
            output,
            cancel: &self.cancel,
        };
        let progress = runner.start(
            values,
            ResourceTracker::new(limits),
            PrintWriter::Callback(&mut printer),
        )?;
        self.progress(progress, output)
    }
    fn resume(
        &mut self,
        result: Result<Value, String>,
        output: &mut dyn Write,
    ) -> Result<ScriptProgress> {
        let call = self
            .pending
            .take()
            .ok_or_else(|| anyhow::anyhow!("script is not suspended"))?;
        let result = match result {
            Ok(v) => ExtFunctionResult::Return(monty_value(v)),
            Err(e) => ExtFunctionResult::Error(MontyException::new(ExcType::RuntimeError, Some(e))),
        };
        let mut printer = Printer {
            output,
            cancel: &self.cancel,
        };
        let progress = call.resume(result, PrintWriter::Callback(&mut printer))?;
        self.progress(progress, output)
    }
}

pub(crate) fn definition() -> ToolDefinition {
    ToolDefinition { name:"script".into(),description:"Batch/filter harness calls in bounded Monty Python; each VM starts fresh; store(key,value)/load(key) retain agent-local JSON between calls (1 MiB, 1024 keys; cleared at agent end/restart). Use `shell` for OS commands. No host imports/packages or top-level return. Functions use keyword arguments; action tools have methods. Known tool: call directly or inspect tools.describe(name=...) for its schema. tools.list() returns name/summary of every callable tool (dir() is blocked); tools.search(query=...) returns a list of dicts; tools.describe returns a dict with schema. grep(pattern=...) searches files. mcp.search/describe are discovery aliases. Extensions: graph for relationship shortlists, context_pack for scoped maps, change_impact for explicit diff impact, available lsp for semantic identity, web_fetch for external pages, models for unfamiliar child models, decide/decisions for lasting choices. Native code finds definitions/outlines; history recovers exchanges. Inspect a schema with tools.describe(name='graph'), then call graph(kind='deps',path='src/main.ts'). Batch/filter before printing bounded answers; skills.search/read finds/reads skills. MCP: mcp.SERVER.TOOL(...). Inner calls retain permissions. background returns jobId for jobs output/wait/kill; CPU/call budgets exclude approval waits. Canonical names remain aliases.".into(),schema:json!({"type":"object","properties":{"code":{"type":"string"},"background":{"type":"boolean"},"cpuSecs":{"type":"integer","minimum":1},"maxCalls":{"type":"integer","minimum":1}},"required":["code"],"additionalProperties":false}) }
}
fn definitions(state: &State) -> Vec<ToolDefinition> {
    state.available_definitions()
}
fn skill_definitions() -> Vec<ToolDefinition> {
    vec![
        ToolDefinition {
            name: "skills.search".into(),
            description: "Search the frozen skill catalog by name and description.".into(),
            schema: json!({"type":"object","properties":{"query":{"type":"string"}},"required":["query"],"additionalProperties":false}),
        },
        ToolDefinition {
            name: "skills.read".into(),
            description: "Read the current SKILL.md contents for a catalog skill name.".into(),
            schema: json!({"type":"object","properties":{"name":{"type":"string"}},"required":["name"],"additionalProperties":false}),
        },
    ]
}
fn functions(defs: &[ToolDefinition], names: &crate::tool_names::Names) -> Vec<HostFunction> {
    let mut functions = defs
        .iter()
        .map(|d| HostFunction {
            name: d.name.clone(),
            description: d.description.clone(),
        })
        .collect::<Vec<_>>();
    for d in defs {
        if matches!(
            names.canonical(&d.name),
            "criteria"
                | "history"
                | "jobs"
                | "models"
                | "scope"
                | "agents"
                | "decisions"
                | "user_queue"
                | "heartbeat"
        ) && let Some(actions) = d.schema["properties"]["action"]["enum"].as_array()
        {
            for action in actions.iter().filter_map(Value::as_str) {
                functions.push(HostFunction {
                    name: format!("{}.{action}", d.name),
                    description: d.description.clone(),
                });
            }
        }
    }
    functions.push(HostFunction {
        name: "tools.list".into(),
        description: "List every tool this agent can call (native, script-only and mcp.SERVER.TOOL) as name/summary dicts, without a limit: tools.list().".into(),
    });
    functions.push(HostFunction {
        name: "tools.search".into(),
        description: "Discover allowed tools only (tools.list() returns all of them): tools.search(query='semantic references', limit=10) returns a list of name/description dicts. Does not search files; use grep(pattern=...) for repository text.".into(),
    });
    functions.push(HostFunction {
        name: "tools.describe".into(),
        description: "Inspect one allowed schema with tools.describe(name='...') (names come from tools.list() or tools.search), then call that function with keyword arguments.".into(),
    });
    // Unambiguous metadata aliases, never direct MCP tool execution.
    functions.push(HostFunction {
        name: "mcp.search".into(),
        description:
            "Alias of tools.search(query=...); discovers tools, never searches repository files."
                .into(),
    });
    functions.push(HostFunction {
        name: "mcp.describe".into(),
        description: "Alias of tools.describe(name=...); inspect an allowed schema.".into(),
    });
    functions.extend(skill_definitions().into_iter().map(|d| HostFunction {
        name: d.name,
        description: d.description,
    }));
    if !functions.iter().any(|function| function.name == "store") {
        functions.push(HostFunction { name: "store".into(), description: "store(key, value): keep a JSON value for this agent across script calls. 1 MiB serialized map, 1024 keys, keys 1–256 bytes; cleared at agent end or process restart.".into() });
    }
    if !functions.iter().any(|function| function.name == "load") {
        functions.push(HostFunction { name: "load".into(), description: "load(key): copy this agent's stored JSON value; None if missing. Python locals do not persist.".into() });
    }
    functions
}
/// The first sentence of a description, on one line of about 160 characters.
/// MCP descriptions keep a short untrusted marker instead of the full notice.
fn summary(description: &str) -> String {
    if let Some(text) = description.strip_prefix(crate::mcp::protocol::UNTRUSTED_NOTICE) {
        return format!("(untrusted) {}", summary(text))
            .trim_end()
            .to_owned();
    }
    let text = description.trim().lines().next().unwrap_or_default();
    let end = text
        .match_indices(". ")
        .map(|(at, _)| at + 1)
        .find(|end| !text[..*end].ends_with("e.g.") && !text[..*end].ends_with("i.e."))
        .unwrap_or(text.len());
    let sentence = &text[..end];
    match sentence.char_indices().nth(160) {
        None => sentence.to_owned(),
        Some(_) => sentence.chars().take(159).chain(['…']).collect(),
    }
}
impl State {
    pub(crate) fn for_script(&self, job_id: Option<String>) -> Self {
        Self {
            store: self.store.clone(),
            tools: self.tools.for_job(job_id.clone()),
            gate: self.gate.clone(),
            config: self.config.clone(),
            control: self.control.clone(),
            cwd: self.cwd.clone(),
            anchor: self.anchor,
            agent_id: self.agent_id.clone(),
            remaining_depth: self.remaining_depth,
            model_override: self.model_override.clone(),
            effort_override: self.effort_override.clone(),
            compact_request: self.compact_request.clone(),
            job_id,
            script_depth: self.script_depth + 1,
            parent_call_id: self.parent_call_id.clone(),
            warned_context: self.warned_context,
            compacted_estimate: self.compacted_estimate,
            child_profile: self.child_profile.clone(),
            continuing: self.continuing,
            guidance_turn: self.guidance_turn.clone(),
            guidance_notices: Arc::default(),
            context_state: self.context_state.clone(),
            active_model: self.active_model.clone(),
            model_cache: self.model_cache.clone(),
            heartbeat_epoch: self.heartbeat_epoch,
        }
    }
    /// Guidance for writes a script made outlives the script's error.
    fn append_guidance(&self, text: &mut String) {
        for notice in self.guidance_notices.lock().unwrap().drain(..) {
            text.push('\n');
            text.push_str(&notice);
        }
    }
    /// A nested script run whose tool calls report `call_id` as their parent call.
    fn for_script_call(&self, job_id: Option<String>, call_id: &str) -> Self {
        let mut nested = self.for_script(job_id.clone());
        nested.parent_call_id = Some(call_id.to_owned());
        nested.tools = self.tools.for_script_call(job_id, call_id.to_owned());
        nested
    }
}
struct Output {
    text: String,
    foreground: Option<Arc<crate::foreground::Output>>,
    job: Option<Arc<crate::jobs::JobHandle>>,
}
impl Write for Output {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        if self.text.len() + bytes.len() > 10 * 1024 * 1024 {
            return Err(std::io::Error::other("script print output exceeds 10 MiB"));
        }
        if let Some(job) = &self.job {
            job.append(bytes)?;
        }
        if let Some(foreground) = &self.foreground {
            foreground.append(bytes)?;
        }
        self.text.push_str(&String::from_utf8_lossy(bytes));
        Ok(bytes.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}
pub(crate) async fn execute(
    state: &State,
    call: &ToolCall,
    cancel: &CancellationToken,
    barrier: Arc<CommitBarrier>,
    tx: &EventSender,
) -> Result<String, EngineError> {
    let args = &call.arguments;
    if cancel.is_cancelled() {
        return Err(EngineError::cancelled());
    }
    if state.script_depth >= 4 {
        return Err(EngineError::bad("script nesting exceeds 4"));
    }
    let code = args["code"]
        .as_str()
        .ok_or_else(|| EngineError::bad("script code required"))?
        .to_owned();
    if code.len() > 1024 * 1024 {
        return Err(EngineError::bad("script source exceeds 1 MiB"));
    }
    let config = state.config.lock().unwrap().config().script.clone();
    let limits = ScriptLimits {
        cpu_secs: args["cpuSecs"].as_u64().unwrap_or(config.cpu_secs),
        max_calls: args["maxCalls"]
            .as_u64()
            .map(|n| n as usize)
            .unwrap_or(config.max_calls),
    };
    if limits.cpu_secs == 0 || limits.max_calls == 0 {
        return Err(EngineError::bad("script limits must be positive"));
    }
    if args["background"] == true {
        let token = CancellationToken::new();
        let barrier = Arc::new(CommitBarrier::default());
        let job = state.control.start_job(
            &state.agent_id,
            "script",
            code.clone(),
            None,
            token.clone(),
            barrier.clone(),
        )?;
        let nested = state.for_script_call(Some(job.id.clone()), &call.id);
        let control = state.control.clone();
        let worker = job.clone();
        // A session-owned job must not retain the launching turn's relay sender.
        let (tx, mut events) = tokio::sync::mpsc::unbounded_channel();
        let relay_control = control.clone();
        let owner = state.agent_id.clone();
        let relay = tokio::spawn(async move {
            while let Some(event) = events.recv().await {
                relay_control.emit_for(&owner, event);
            }
        });
        let task = tokio::spawn(async move {
            let result = run(
                &nested,
                code,
                limits,
                &token,
                barrier,
                &tx,
                Some(worker.clone()),
            )
            .await;
            drop(tx);
            let _ = relay.await;
            let status = if token.is_cancelled() {
                "killed"
            } else if result.is_ok() {
                "done"
            } else {
                "failed"
            };
            let mut report = result.unwrap_or_else(|e| format!("Error: {e}"));
            nested.append_guidance(&mut report);
            let _ = control.finish_job(&worker.id, status, report, None);
        });
        *job.task.lock().await = Some(task);
        Ok(json!({"jobId":job.id,"status":"running"}).to_string())
    } else {
        let nested = state.for_script_call(state.job_id.clone(), &call.id);
        let mut result = run(&nested, code, limits, cancel, barrier, tx, None).await;
        if let Err(error) = &mut result {
            if state.script_depth > 0 {
                let notices = std::mem::take(&mut *nested.guidance_notices.lock().unwrap());
                state.guidance_notices.lock().unwrap().extend(notices);
            } else {
                nested.append_guidance(&mut error.message);
            }
        }
        result
    }
}
async fn run(
    state: &State,
    code: String,
    limits: ScriptLimits,
    cancel: &CancellationToken,
    barrier: Arc<CommitBarrier>,
    tx: &EventSender,
    job: Option<Arc<crate::jobs::JobHandle>>,
) -> Result<String, EngineError> {
    let defs = definitions(state);
    let names = state.tool_names();
    let mut hosts = functions(&defs, &names);
    let aliases = defs
        .iter()
        .filter(|d| names.canonical(&d.name) != d.name)
        .cloned()
        .map(|mut d| {
            d.name = names.canonical(&d.name).into();
            d
        })
        .collect::<Vec<_>>();
    let alias_hosts = functions(&aliases, &names);
    for host in alias_hosts {
        if !hosts.iter().any(|h| h.name == host.name) {
            hosts.push(host);
        }
    }
    // Catalog errors stay local to that server so builtins remain available.
    let mut catalog = vec![];
    for server in state
        .control
        .mcp
        .statuses()
        .into_iter()
        .filter(|s| s.enabled)
    {
        match state.control.mcp.catalog(&server.name, cancel).await {
            Ok(tools) => {
                for tool in tools {
                    let name = format!("mcp.{}.{}", server.name, tool.name);
                    hosts.push(HostFunction {
                        name: name.clone(),
                        description: tool.description.clone(),
                    });
                    catalog.push(ToolDefinition {
                        name,
                        description: tool.description,
                        schema: tool.input_schema,
                    });
                }
            }
            Err(e) => {
                catalog.push(ToolDefinition {
                    name: format!("mcp.{}", server.name),
                    description: format!("(unavailable) {e}"),
                    schema: Value::Null,
                });
            }
        }
    }
    let mut callable = defs.clone();
    callable.extend(catalog);
    callable.extend(skill_definitions());
    let mut runtime: Box<dyn ScriptRuntime> = Box::new(MontyRuntime::new(cancel.clone()));
    runtime
        .load_host_functions(hosts)
        .map_err(|e| EngineError::bad(e.to_string()))?;
    let mut output = Output {
        foreground: state.tools.foreground.clone(),
        text: String::new(),
        job,
    };
    let max_calls = limits.max_calls;
    let (r, o, p) = tokio::task::spawn_blocking(move || {
        let p = runtime.run(&code, limits, &mut output);
        (runtime, output, p)
    })
    .await
    .map_err(|e| EngineError::bad(e.to_string()))?;
    runtime = r;
    output = o;
    let mut progress = p;
    let mut count = 0;
    loop {
        if cancel.is_cancelled() {
            return Err(EngineError::cancelled());
        }
        match progress {
            Err(e) | Ok(ScriptProgress::Complete(Err(e))) => {
                return Err(EngineError::bad(format!(
                    "{e}\n{}",
                    tools::cap(&output.text)
                )));
            }
            Ok(ScriptProgress::Complete(Ok(value))) => {
                if let Some(job) = &output.job {
                    let _ = job.append(format!("\nResult: {value}\n").as_bytes());
                }
                let notices = std::mem::take(&mut *state.guidance_notices.lock().unwrap());
                let mut result = json!({"stdout":output.text,"value":value});
                if notices.is_empty() {
                    return Ok(result.to_string());
                }
                // Preserve guidance even when a script did not print the write's return value.
                let ordinary = result.to_string();
                result =
                    serde_json::from_str(&ordinary).unwrap_or_else(|_| json!({"output":ordinary}));
                result["guidance"] = json!(notices);
                return Ok(result.to_string());
            }
            Ok(ScriptProgress::Call { tool, args }) => {
                count += 1;
                if count > max_calls {
                    return Err(EngineError::bad("script host-call limit exceeded"));
                }
                let summary = tools::cap(&args.to_string())
                    .chars()
                    .take(256)
                    .collect::<String>();
                let id = uuid::Uuid::new_v4().to_string();
                let (base, method) = tool
                    .split_once('.')
                    .map_or((tool.as_str(), None), |(b, m)| (b, Some(m)));
                let call = ToolCall {
                    id: id.clone(),
                    name: format!(
                        "{}{}",
                        names.configured(base),
                        method.map(|m| format!(".{m}")).unwrap_or_default()
                    ),
                    arguments: args.clone(),
                    complete: true,
                };
                let emit = |result: Option<ToolResultData>| -> Result<(), EngineError> {
                    state.control.commit(
                        &state.agent_id,
                        HistoryEvent::ScriptCall {
                            parent_call_id: state.parent_call_id.clone(),
                            call: call.clone(),
                            result: result.clone(),
                        },
                    )?;
                    state.control.emit(EngineEvent::ScriptCall {
                        call: call.clone(),
                        parent_call_id: state.parent_call_id.clone(),
                        job_id: state.job_id.clone(),
                        agent_id: state.agent_id.clone(),
                        tool: call.name.clone(),
                        args_summary: summary.clone(),
                        status: result
                            .as_ref()
                            .map_or(
                                "started",
                                |r| if r.is_error { "error" } else { "completed" },
                            )
                            .into(),
                        result,
                    });
                    Ok(())
                };
                emit(None)?;
                let started = std::time::Instant::now();
                let mut details = ToolResultDetails::default();
                let mut result = dispatch(
                    state,
                    &callable,
                    &tool,
                    &id,
                    args,
                    cancel,
                    barrier.clone(),
                    tx,
                    &mut details,
                )
                .await;
                details.duration_ms =
                    Some(started.elapsed().as_millis().min(u64::MAX as u128) as u64);
                let record = |result: &Result<Value, String>, details| {
                    let output = match result {
                        Ok(Value::String(text)) => text.clone(),
                        Ok(v) => v.to_string(),
                        Err(e) => e.clone(),
                    };
                    let is_error = result.is_err();
                    emit(Some(ToolResultData {
                        output: output.clone(),
                        is_error,
                        details,
                    }))?;
                    if !is_error && matches!(names.canonical(base), "terminal" | "user_script") {
                        state.control.ack_blocking_tool_result(&output);
                    }
                    Ok(())
                };
                if details.media.is_empty() {
                    record(&result, details)?;
                } else if let Some(recorded) = state
                    .tools
                    .in_foreground(|| record(&result, details.clone()))
                {
                    recorded?;
                } else {
                    result = Err("the script moved to the background, where files cannot reach you; open it again in the foreground".into());
                    details.media.clear();
                    record(&result, details)?;
                }
                let (r, o, p) = tokio::task::spawn_blocking(move || {
                    let p = runtime.resume(result, &mut output);
                    (runtime, output, p)
                })
                .await
                .map_err(|e| EngineError::bad(e.to_string()))?;
                runtime = r;
                output = o;
                progress = p;
            }
        }
    }
}
/// Whether the root may call a canonical tool name while it drafts a goal.
fn drafting_allows(name: &str) -> bool {
    if matches!(
        name,
        "user_queue.cancel" | "heartbeat.list" | "heartbeat.stop"
    ) {
        return true;
    }
    matches!(
        name.split('.').next().unwrap_or(name),
        "read"
            | "read_image"
            | "read_video"
            | "open_asset"
            | "release_asset"
            | "grep"
            | "glob"
            | "history"
            | "models"
            | "agents"
            | "decisions"
            | "criteria"
            | "script"
            | "skills"
            | "tools"
    )
}
#[allow(clippy::too_many_arguments)]
async fn dispatch(
    state: &State,
    defs: &[ToolDefinition],
    name: &str,
    call_id: &str,
    mut args: Value,
    cancel: &CancellationToken,
    barrier: Arc<CommitBarrier>,
    tx: &EventSender,
    details: &mut ToolResultDetails,
) -> Result<Value, String> {
    let names = state.tool_names();
    let (base, method) = name
        .split_once('.')
        .map_or((name, None), |(b, m)| (b, Some(m)));
    let canonical_name = format!(
        "{}{}",
        names.canonical(base),
        method.map(|m| format!(".{m}")).unwrap_or_default()
    );
    let name = match canonical_name.as_str() {
        "mcp.search" => "tools.search",
        "mcp.describe" => "tools.describe",
        other => other,
    };
    let result: Result<Value> = async {
        state.control.check_owner()?;
        if cancel.is_cancelled() {
            bail!("script cancelled");
        }
        if name == "store" || name == "load" {
            let key = args["key"].as_str().ok_or_else(|| anyhow::anyhow!("key must be a string"))?;
            if key.is_empty() || key.len() > 256 { bail!("store keys must be 1–256 bytes"); }
            let mut agents = state.control.script_values.lock().unwrap();
            if name == "load" {
                return Ok(agents.get(&state.agent_id).and_then(|values| values.get(key)).cloned().unwrap_or(Value::Null));
            }
            if args.as_object().is_none_or(|args| !args.contains_key("value")) { bail!("value required"); }
            let mut values = agents.get(&state.agent_id).cloned().unwrap_or_default();
            values.insert(key.into(), args["value"].clone());
            if values.len() > 1024 || serde_json::to_vec(&values)?.len() > 1024 * 1024 {
                bail!("agent script store exceeds 1 MiB or 1024 keys; previous values retained");
            }
            agents.insert(state.agent_id.clone(), values);
            return Ok(Value::Null);
        }
        let drafting = state.agent_id=="root" && state.control.goal_state().is_some_and(|g|g.phase=="drafting");
        if drafting && !drafting_allows(name) {
            bail!("Goal drafting is read-only; MCP, `shell`, write/edit and task calls are unavailable. Use read, grep, glob, history, models or criteria draft actions.");
        }
        if name == "skills.search" || name == "skills.read" {
            let context = state
                .context_state
                .frozen
                .as_ref()
                .ok_or_else(|| anyhow::anyhow!("skill catalog is not initialized"))?;
            if name == "skills.search" {
                let query = args["query"]
                    .as_str()
                    .ok_or_else(|| anyhow::anyhow!("query required"))?;
                let call = ToolCall {
                    id: call_id.into(),
                    name: name.into(),
                    arguments: args.clone(),
                    complete: true,
                };
                state
                    .gate
                    .authorize(&state.metadata_operation(call, None), cancel)
                    .await?;
                let skills = context.model_skills().cloned().collect::<Vec<_>>();
                return Ok(json!(state.control.skill_index(&skills, &context.cwd).await.map_err(|e|anyhow::anyhow!(e.message))?.search(query, 100)));
            }
            let skill_name = args["name"]
                .as_str()
                .ok_or_else(|| anyhow::anyhow!("name required"))?;
            let skill = context
                .skill(skill_name)
                .ok_or_else(|| anyhow::anyhow!("skill not found: {skill_name}"))?;
            crate::skill_commands::model_allowed(skill).map_err(|e|anyhow::anyhow!(e.message))?;
            if skill.disable_model_invocation { bail!("Skill {skill_name} is user-only (disable-model-invocation); ask the user to invoke it."); }
            // Use the ordinary read boundary, including outside-cwd approval and
            // no-follow path validation. No direct skill tool exists today.
            let call = ToolCall {
                id: call_id.into(),
                name: "read".into(),
                arguments: json!({"path":skill.path,"limit":10000}),
                complete: true,
            };
            let result = crate::execute(state, call, cancel.clone(), barrier, tx).await;
            *details = result.details;
        if result.is_error {
                bail!("{}", result.output);
            }
            return Ok(json!({"name":skill.name,"path":skill.path,"content":result.output}));
        }
        if matches!(name, "tools.list" | "tools.search" | "tools.describe") {
            let call = ToolCall {
                id: call_id.into(),
                name: name.into(),
                arguments: args.clone(),
                complete: true,
            };
            state
                .gate
                .authorize(&state.metadata_operation(call, None), cancel)
                .await?;
            // As of this call: the mode and exclusive setting may have changed.
            let terminal = state.control.user_terminals_enabled();
            let offline = state.blocks_network();
            let defs = defs
                .iter()
                .filter(|d| terminal || !d.is_user_action())
                .filter(|d| !offline || !tools::web::handles(names.canonical(&d.name)))
                .collect::<Vec<_>>();
            if name == "tools.list" {
                if args.as_object().is_some_and(|args| !args.is_empty()) {
                    bail!("tools.list() takes no arguments; use tools.search(query='...') to filter");
                }
                // The helpers below stay callable while drafting.
                let mut tools = defs
                    .iter()
                    .filter(|d| !drafting || drafting_allows(names.canonical(&d.name)))
                    .map(|d| (d.name.clone(), summary(&d.description)))
                    .collect::<Vec<_>>();
                for helper in functions(&[], &names) {
                    if !tools.iter().any(|(name, _)| *name == helper.name) {
                        tools.push((helper.name, summary(&helper.description)));
                    }
                }
                return Ok(tools.into_iter().map(|(name, summary)| json!({"name":name,"summary":summary})).collect());
            }
            let text_route = defs.iter().find(|d| names.canonical(&d.name) == "grep")
                .map(|d| format!("For repository text call {}(pattern='...', path='...', glob='...').", d.name))
                .unwrap_or_else(|| "No repository text tool is available to this agent.".into());
            if name == "tools.search" && args.get("pattern").is_some() {
                bail!("tools.search is capability discovery, not file execution: tools.search(query='semantic references'). {text_route} Native code finds syntax definitions/outlines. Inspect tools.describe(name='...') before calling a needed function.");
            }
            let key = if name == "tools.search" { "query" } else { "name" };
            let allowed: &[&str] = if name == "tools.search" { &["query","limit"] } else { &["name"] };
            if args.as_object().is_some_and(|o|o.keys().any(|k|!allowed.contains(&k.as_str()))) {
                bail!("Use tools.search(query='...', limit=10) to discover capabilities or tools.describe(name='...') for a schema. {text_route}");
            }
            let query = args[key].as_str().ok_or_else(||anyhow::anyhow!("Use tools.search(query='...') for capability discovery or tools.describe(name='...') for a schema. {text_route}"))?.to_lowercase();
            if name == "tools.describe" {
                return defs.iter().find(|d| d.name.to_lowercase() == query || names.canonical(&d.name).to_lowercase() == query)
                    .map(|d|json!(d)).ok_or_else(|| anyhow::anyhow!("Tool unavailable: {query}. Discover allowed names with tools.search(query='...'); inspect with tools.describe(name='...')."));
            }
            let cap = args.get("limit").map(|v|v.as_u64().filter(|n|(1..=100).contains(n)).ok_or_else(||anyhow::anyhow!("tools.search limit must be 1..100"))).transpose()?.unwrap_or(10) as usize;
            let terms = query.split(|c:char| !c.is_alphanumeric() && c != '_').filter(|t|!t.is_empty()).collect::<Vec<_>>();
            let mut ranked = defs.iter().filter_map(|d| {
                let canonical = names.canonical(&d.name).to_lowercase();
                let name = d.name.to_lowercase();
                let text = format!("{canonical} {name} {}", d.description).to_lowercase();
                let score = if query.is_empty() { 1 }
                    else if name == query || canonical == query { 1000 }
                    else { terms.iter().map(|t| if name.contains(t) || canonical.contains(t) { 3 } else if text.contains(t) { 1 } else { 0 }).sum() };
                (score>0).then_some((score,d))
            }).collect::<Vec<_>>();
            ranked.sort_by(|(a,da),(b,db)| b.cmp(a).then_with(||da.name.cmp(&db.name)));
            return Ok(Value::Array(ranked.into_iter().take(cap).map(|(_,d)|json!({"name":d.name,"description":d.description})).collect()));
        }
        if let Some(rest) = name.strip_prefix("mcp.") {
            // Resolve longest configured server prefix, preserving dots in wire tool names.
            let server = state
                .control
                .mcp
                .statuses()
                .into_iter()
                .filter(|s| rest.starts_with(&format!("{}.", s.name)))
                .max_by_key(|s| s.name.len())
                .ok_or_else(|| anyhow::anyhow!("MCP server not found"))?;
            let tool = &rest[server.name.len() + 1..];
            let call = ToolCall {
                id: call_id.into(),
                name: "mcp".into(),
                arguments: json!({"server":server.name,"tool":tool,"arguments":args}),
                complete: true,
            };
            let mut op = state.metadata_operation(call, None);
            let mut note = None;
            if let Some((revised, reason)) = state.gate.revise(&op, true, cancel).await? {
                op = state.metadata_operation(revised, None);
                note = Some(reason);
            }
            state.gate.authorize(&op, cancel).await?;
            let value = state
                .control
                .mcp
                .call(
                    &server.name,
                    tool,
                    op.call.arguments["arguments"].clone(),
                    cancel,
                )
                .await?;
            if value["isError"] == true {
                bail!("MCP tool error: {value}");
            }
            state.control.goal_progress.fetch_add(1,std::sync::atomic::Ordering::Relaxed);
            let result = value.get("structuredContent").cloned().unwrap_or_else(|| {
                if let Some(content) = value["content"].as_array() {
                    if content.iter().any(|block| block["type"] != "text") {
                        return value;
                    }
                    Value::String(
                        content
                            .iter()
                            .filter_map(|block| block["text"].as_str())
                            .collect::<Vec<_>>()
                            .join("\n"),
                    )
                } else {
                    value
                }
            });
            return Ok(if let Some(note) = note {
                json!({"result":result,"variationNote":note})
            } else {
                result
            });
        }
        let (base, action) = name
            .split_once('.')
            .map_or((name, None), |(b, a)| (b, Some(a)));
        if !defs.iter().any(|d| names.canonical(&d.name) == base) {
            bail!("tool {name} is unavailable to this agent; use tools.search(query='...') for allowed capabilities, then tools.describe(name='...')");
        }
        if let Some(action) = action {
            if !matches!(base, "jobs" | "models" | "criteria" | "history" | "scope" | "agents" | "decisions" | "user_queue" | "heartbeat") {
                bail!("unknown builtin method");
            }
            args["action"] = json!(action);
        }
        let call = ToolCall {
            id: call_id.into(),
            name: base.into(),
            arguments: args,
            complete: true,
        };
        if !matches!(
            base,
            "read"
                | "write"
                | "edit"
                | "grep"
                | "glob"
                | "shell"
                | "script"
                | "lsp"
                | "code"
                | "graph"
                | "context_pack"
                | "change_impact"
                | "web_search"
                | "web_fetch"
                | "generate"
                | "agents"
                | "decide"
                | "decisions"
                | "heartbeat"
                | "release_asset"
        ) {
            state
                .gate
                .authorize(&state.metadata_operation(call.clone(), None), cancel)
                .await?;
        }
        let result = crate::execute(state, call, cancel.clone(), barrier, tx).await;
        *details = result.details;
        if result.is_error {
            bail!("{}", result.output);
        }
        Ok(serde_json::from_str(&result.output).unwrap_or(Value::String(result.output)))
    }
    .await;
    result.map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn skill_script_dispatch_searches_full_catalog_caps_and_authorizes_reads() {
        let (temp, store) = crate::test_support::store(
            json!({"defaultModel":"p/m", "permissions":{"mode":"unattended"}}),
        );
        let providers = store.directories().config.join("providers");
        std::fs::create_dir_all(&providers).unwrap();
        std::fs::write(providers.join("p.json"), json!({"type":"command","command":{"argv":["false"],"output":"jsonl"},"models":{"m":{"capabilities":{"input":["text"],"output":["text"],"tools":true}}}}).to_string()).unwrap();
        let store = code_config::ConfigStore::load(store.directories()).unwrap();
        let root = temp.path().canonicalize().unwrap().join(".agents/skills");
        for i in 0..2000 {
            let dir = root.join(format!("skill-{i:04}"));
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(
                dir.join("SKILL.md"),
                format!(
                    "---\nname: skill-{i:04}\ndescription: common topic{i:04}\n---\nbody{i:04}"
                ),
            )
            .unwrap();
        }
        let private = root.join("user-only");
        std::fs::create_dir_all(&private).unwrap();
        std::fs::write(private.join("SKILL.md"), "---\nname: user-only\ndescription: common privateword\ndisable-model-invocation: true\n---\nprivatebody").unwrap();
        let outside = tempfile::tempdir().unwrap();
        let outside_path = outside.path().join("SKILL.md");
        std::fs::write(
            &outside_path,
            "---\nname: outside\ndescription: outsideword\n---\noutsidebody",
        )
        .unwrap();
        let session = crate::Session::create(
            store,
            temp.path().canonicalize().unwrap(),
            Default::default(),
        )
        .unwrap();
        {
            let mut state = session.state.lock().await;
            state.freeze_context().unwrap();
            let context = state.context_state.frozen.as_mut().unwrap();
            context.skills.retain(|s| s.scope == "project");
            context.skills.push(crate::context::Skill {
                name: "outside".into(),
                description: "outsideword".into(),
                path: outside_path,
                scope: "global".into(),
                disable_model_invocation: false,
                shadows_global: false,
            });
            let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
            let cancel = CancellationToken::new();
            let mut details = ToolResultDetails::default();
            let barrier = Arc::new(CommitBarrier::default());
            let defs = vec![];
            for query in ["", "common"] {
                let found = dispatch(
                    &state,
                    &defs,
                    "skills.search",
                    "search",
                    json!({"query":query}),
                    &cancel,
                    barrier.clone(),
                    &tx,
                    &mut details,
                )
                .await
                .unwrap();
                let rows = found.as_array().unwrap();
                assert_eq!(rows.len(), 100);
                assert!(rows.iter().all(|row| row["name"] != "user-only"));
                let row = rows.iter().find(|row| row["name"] == "skill-0000").unwrap();
                assert_eq!(
                    row,
                    &json!({"name":"skill-0000", "description":"common topic0000", "path":root.join("skill-0000/SKILL.md"), "scope":"project", "disableModelInvocation":false, "shadowsGlobal":false})
                );
            }
            let found = dispatch(
                &state,
                &defs,
                "skills.search",
                "search",
                json!({"query":"topic1999"}),
                &cancel,
                barrier.clone(),
                &tx,
                &mut details,
            )
            .await
            .unwrap();
            assert_eq!(found.as_array().unwrap().len(), 1);
            assert_eq!(found[0]["name"], "skill-1999");
            let private = dispatch(
                &state,
                &defs,
                "skills.search",
                "search",
                json!({"query":"privateword"}),
                &cancel,
                barrier.clone(),
                &tx,
                &mut details,
            )
            .await
            .unwrap();
            assert_eq!(private, json!([]));
            let read = dispatch(
                &state,
                &defs,
                "skills.read",
                "read",
                json!({"name":"skill-1999"}),
                &cancel,
                barrier.clone(),
                &tx,
                &mut details,
            )
            .await
            .unwrap();
            assert_eq!(read["name"], "skill-1999");
            assert_eq!(read["path"], json!(root.join("skill-1999/SKILL.md")));
            assert!(read["content"].as_str().unwrap().contains("body1999"));
            for (name, expected) in [
                ("user-only", "user-only"),
                ("outside", "safety model unavailable"),
                ("missing", "skill not found"),
            ] {
                let error = dispatch(
                    &state,
                    &defs,
                    "skills.read",
                    "read",
                    json!({"name":name}),
                    &cancel,
                    barrier.clone(),
                    &tx,
                    &mut details,
                )
                .await
                .unwrap_err();
                assert!(error.contains(expected), "{name}: {error}");
                assert!(!error.contains("outsidebody"));
            }
        }
        session.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn discovery_lists_current_intel_and_rejects_unknown_search() {
        let (temp, store) = crate::test_support::store(json!({}));
        let session =
            crate::Session::create(store, temp.path().to_owned(), Default::default()).unwrap();
        {
            let state = session.state.lock().await;
            let defs = crate::intel::definitions();
            let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
            let cancel = CancellationToken::new();
            let barrier = Arc::new(CommitBarrier::default());
            let mut details = ToolResultDetails::default();
            let found = dispatch(
                &state,
                &defs,
                "tools.describe",
                "d",
                json!({"name":"code"}),
                &cancel,
                barrier.clone(),
                &tx,
                &mut details,
            )
            .await
            .unwrap();
            assert_eq!(found["name"], "code");
            for name in ["search", "unknown"] {
                let error = dispatch(
                    &state,
                    &defs,
                    name,
                    "d",
                    json!({}),
                    &cancel,
                    barrier.clone(),
                    &tx,
                    &mut details,
                )
                .await
                .unwrap_err();
                assert!(error.contains("unavailable to this agent"));
                let error = dispatch(
                    &state,
                    &defs,
                    "tools.describe",
                    "d",
                    json!({"name":name}),
                    &cancel,
                    barrier.clone(),
                    &tx,
                    &mut details,
                )
                .await
                .unwrap_err();
                assert!(error.contains("Tool unavailable:"));
            }
        }
        session.shutdown().await.unwrap();
    }

    async fn run_code(state: &State, code: &str) -> Result<Value, String> {
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let call = ToolCall {
            id: "s".into(),
            name: "script".into(),
            arguments: json!({"code": code}),
            complete: true,
        };
        execute(
            state,
            &call,
            &CancellationToken::new(),
            Arc::new(CommitBarrier::default()),
            &tx,
        )
        .await
        .map(|result| serde_json::from_str(&result).unwrap())
        .map_err(|e| e.message)
    }

    #[test]
    fn summary_is_one_short_sentence() {
        assert_eq!(
            summary("Ask for input, e.g. a password. Never share it.\nMore."),
            "Ask for input, e.g. a password."
        );
        assert_eq!(summary("First line\nsecond. line"), "First line");
        assert_eq!(summary(""), "");
        assert_eq!(summary(&"é".repeat(161)).chars().count(), 160);
        assert_eq!(
            summary(&format!(
                "{} Read a page. More.",
                crate::mcp::protocol::UNTRUSTED_NOTICE
            )),
            "(untrusted) Read a page."
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn tools_list_returns_every_callable_tool_and_survives_a_broken_mcp_server() {
        let (temp, store) = crate::test_support::store(json!({}));
        let mcps = store.directories().config.join("mcps");
        std::fs::create_dir_all(&mcps).unwrap();
        let tools = (0..120)
            .map(|n| json!({"name":format!("t{n}"),"description":"Read a page. More.","inputSchema":{}}))
            .collect::<Vec<_>>();
        let server = format!(
            "read -r a; echo '{}'; read -r b; read -r c; echo '{}'; read -r d",
            json!({"jsonrpc":"2.0","id":1,"result":{}}),
            json!({"jsonrpc":"2.0","id":2,"result":{"tools":tools}}),
        );
        for (name, args) in [("good", server.as_str()), ("bad", "exit 1")] {
            std::fs::write(
                mcps.join(format!("{name}.json")),
                json!({"transport":"stdio","command":"sh","args":["-c",args],"enabledByDefault":true})
                    .to_string(),
            )
            .unwrap();
        }
        let store = code_config::ConfigStore::load(store.directories()).unwrap();
        let session =
            crate::Session::create(store, temp.path().to_owned(), Default::default()).unwrap();
        {
            let state = session.state.lock().await;
            let result = run_code(&state, "tools.list()").await.unwrap();
            let listed = result["value"].as_array().unwrap();
            let names = listed
                .iter()
                .map(|tool| tool["name"].as_str().unwrap())
                .collect::<Vec<_>>();
            for definition in state.available_definitions() {
                assert!(
                    names.contains(&definition.name.as_str()),
                    "{}",
                    definition.name
                );
            }
            for name in [
                "read",
                "script",
                "graph",
                "skills.read",
                "store",
                "tools.describe",
                "mcp.good.t119",
            ] {
                assert!(names.contains(&name), "{name}");
            }
            for tool in listed {
                let summary = tool["summary"].as_str().unwrap();
                assert!(!summary.is_empty() && !summary.contains('\n'), "{tool}");
            }
            assert!(
                listed
                    .contains(&json!({"name":"mcp.good.t0","summary":"(untrusted) Read a page."}))
            );
            let bad = listed
                .iter()
                .find(|tool| tool["name"] == "mcp.bad")
                .unwrap();
            assert!(
                bad["summary"]
                    .as_str()
                    .unwrap()
                    .starts_with("(unavailable) ")
            );
            assert_eq!(
                names.len(),
                names
                    .iter()
                    .collect::<std::collections::BTreeSet<_>>()
                    .len()
            );
            for code in ["tools.list(limit=3)", "tools.list('read')"] {
                assert!(run_code(&state, code).await.is_err(), "{code}");
            }
        }
        session.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn discovery_hides_web_tools_while_the_network_is_blocked() {
        let (temp, store) = crate::test_support::store(json!({"web":{"provider":"firecrawl"}}));
        let session =
            crate::Session::create(store, temp.path().to_owned(), Default::default()).unwrap();
        for blocked in [false, true, false] {
            session.control.journal.lock().unwrap().settings.exclusive =
                blocked.then(|| crate::exclusive::Exclusive {
                    model: "p/m".into(),
                    safety: None,
                    block_network: true,
                });
            let state = session.state.lock().await;
            for web in ["web_search", "web_fetch"] {
                for code in ["tools.list()", "tools.search(query='web', limit=100)"] {
                    let result = run_code(&state, code).await.unwrap();
                    let found = result["value"].as_array().unwrap();
                    assert_eq!(found.iter().any(|t| t["name"] == web), !blocked, "{code}");
                }
                let describe = format!("tools.describe(name='{web}')");
                assert_eq!(run_code(&state, &describe).await.is_err(), blocked);
            }
            if blocked {
                let error = run_code(&state, "web_fetch(url='https://example.invalid')").await;
                assert!(error.unwrap_err().contains("blocked by exclusive mode"));
            }
        }
        session.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn non_json_values_say_what_they_are_and_what_to_do() {
        let (temp, store) = crate::test_support::store(json!({}));
        let session =
            crate::Session::create(store, temp.path().to_owned(), Default::default()).unwrap();
        {
            let state = session.state.lock().await;
            let hint = "end with None or a JSON-compatible value (dict, list, str, number, bool)";
            for (code, what) in [
                ("read", "evaluated to a function, which can't be returned"),
                (
                    "def f():\n    pass\nf",
                    "evaluated to a function, which can't be returned",
                ),
                (
                    "lambda: 1",
                    "evaluated to a function, which can't be returned",
                ),
                ("len", "evaluated to a function, which can't be returned"),
                ("iter([1])", "evaluated to an object without a JSON form,"),
                ("b'x'", "evaluated to a value of type bytes,"),
                ("type(tools)", "evaluated to a class,"),
                ("x = []\nx.append(x)\nx", "a cyclic value"),
                ("float('nan')", "evaluated to a number that is not finite,"),
                (
                    "{'a': [1, read]}",
                    "evaluated to a value containing a function at [\"a\"][1], which",
                ),
                (
                    "{1: 'x'}",
                    "evaluated to a dict with the non-string key 1, which",
                ),
                (
                    "{'a': {1: 'x'}}",
                    "containing a dict with the non-string key 1 at [\"a\"], which",
                ),
            ] {
                let error = run_code(&state, &format!("print('before')\n{code}"))
                    .await
                    .unwrap_err();
                assert!(
                    error.starts_with("the script's final expression"),
                    "{error}"
                );
                assert!(error.contains(what), "{code}: {error}");
                assert!(error.contains(hint), "{code}: {error}");
                assert!(error.ends_with("\nbefore\n"), "{code}: {error}");
            }
            for (code, what) in [
                ("read(path=read)", "read argument path is a function,"),
                (
                    "grep(pattern='x', path=[1, len])",
                    "grep argument path[1] is a function,",
                ),
                (
                    "tools.describe(len)",
                    "tools.describe argument 1 is a function,",
                ),
            ] {
                let error = run_code(&state, &format!("print('before')\n{code}"))
                    .await
                    .unwrap_err();
                assert!(error.contains(what), "{code}: {error}");
                assert!(
                    error.contains("pass None or a JSON-compatible value"),
                    "{error}"
                );
                assert!(error.ends_with("\nbefore\n"), "{code}: {error}");
            }
            let ok = run_code(&state, "{'a': [1, 2.5, None, True, (1, 2)]}")
                .await
                .unwrap();
            assert_eq!(ok["value"], json!({"a":[1,2.5,null,true,[1,2]]}));
        }
        session.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn a_fork_keeps_its_own_errors_and_its_recorded_call() {
        let temp = tempfile::tempdir().unwrap();
        let reader = crate::read_only::ReadOnly::new(temp.path().to_owned());
        let functions = [crate::hidden_fork::ForkFunction {
            name: "record".into(),
            description: String::new(),
            call: Arc::new(|_, _| Ok(json!({}))),
        }];
        let run = async |code: &str| {
            reader
                .fork_script(
                    &json!({"code":code}),
                    0,
                    &functions,
                    &CancellationToken::new(),
                )
                .await
                .map_err(|e| e.message)
        };
        let (output, called) = run("record()\nrecord").await.unwrap();
        assert!(called && output.contains("\"value\":null"), "{output}");
        let error = run("print('before')\nrecord").await.unwrap_err();
        assert!(error.contains("evaluated to a function"), "{error}");
        assert!(error.ends_with("\nbefore\n"), "{error}");
        let error = run("print('before')\nread(path=read)").await.unwrap_err();
        assert!(
            error.contains("read argument path is a function"),
            "{error}"
        );
        assert!(error.ends_with("\nbefore\n"), "{error}");
        let error = run("dir()").await.unwrap_err();
        assert!(!error.contains("tools.list"), "{error}");
    }

    #[tokio::test]
    async fn script_errors_keep_guidance_notices() {
        let (temp, store) = crate::test_support::store(json!({}));
        let session =
            crate::Session::create(store, temp.path().to_owned(), Default::default()).unwrap();
        {
            let state = session.state.lock().await;
            let nested = state.for_script(None);
            nested
                .guidance_notices
                .lock()
                .unwrap()
                .push("notice".into());
            let mut text = "error".to_owned();
            nested.append_guidance(&mut text);
            assert_eq!(text, "error\nnotice");
            assert!(nested.guidance_notices.lock().unwrap().is_empty());
        }
        session.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn dir_is_blocked_and_points_to_tools_list() {
        let (temp, store) = crate::test_support::store(json!({}));
        let session =
            crate::Session::create(store, temp.path().to_owned(), Default::default()).unwrap();
        {
            let state = session.state.lock().await;
            for code in ["dir()", "dir(tools)", "f = dir"] {
                let error = run_code(&state, &format!("print('before')\n{code}"))
                    .await
                    .unwrap_err();
                assert!(error.contains("tools.list()"), "{code}: {error}");
                assert!(error.contains("tools.search"), "{code}: {error}");
                assert!(error.ends_with("before\n"), "{code}: {error}");
            }
            let caught = run_code(
                &state,
                "try:\n    dir()\nexcept NameError:\n    print('caught')",
            )
            .await
            .unwrap();
            assert_eq!(caught["stdout"], "caught\n");
        }
        session.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn script_task_outside_cwd_needs_approval_whatever_continue_holds() {
        let (temp, store) =
            crate::test_support::store(json!({"permissions":{"mode":"unattended"}}));
        let cwd = temp.path().canonicalize().unwrap();
        let session = crate::Session::create(store, cwd, Default::default()).unwrap();
        {
            let state = session.state.lock().await;
            let defs = crate::tree::definitions(None, false);
            let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
            let cancel = CancellationToken::new();
            let barrier = Arc::new(CommitBarrier::default());
            let mut details = ToolResultDetails::default();
            let base = json!({"agent":"explore","prompt":"look around","cwd":"/"});
            let mut null = base.clone();
            null["continue"] = Value::Null;
            // Absent and null both start a new child rooted outside the
            // session, so both must reach the gate (denied: no safety model).
            for args in [base.clone(), null] {
                let error = dispatch(
                    &state,
                    &defs,
                    "task",
                    "t",
                    args,
                    &cancel,
                    barrier.clone(),
                    &tx,
                    &mut details,
                )
                .await
                .unwrap_err();
                assert!(error.contains("safety model unavailable"), "{error}");
            }
            let mut number = base.clone();
            number["continue"] = json!(7);
            let error = dispatch(
                &state,
                &defs,
                "task",
                "t",
                number,
                &cancel,
                barrier.clone(),
                &tx,
                &mut details,
            )
            .await
            .unwrap_err();
            assert!(
                error.contains("continue must be an agent id string"),
                "{error}"
            );
            // A string continues an existing child: no new cwd, no outside gate.
            let string = json!({"continue":"explore-1","prompt":"carry on"});
            let error = dispatch(
                &state,
                &defs,
                "task",
                "t",
                string,
                &cancel,
                barrier.clone(),
                &tx,
                &mut details,
            )
            .await
            .unwrap_err();
            assert!(!error.contains("safety model"), "{error}");
            assert!(error.contains("not found"), "{error}");
            // Real Monty code can pass an explicit None for `continue`.
            let call = ToolCall {
                id: "s".into(),
                name: "script".into(),
                arguments: json!({"code":
                    "task(agent='explore', prompt='look', cwd='/', **{'continue': None})"}),
                complete: true,
            };
            let error = execute(&state, &call, &cancel, barrier.clone(), &tx)
                .await
                .unwrap_err();
            assert!(
                error.message.contains("safety model unavailable"),
                "{}",
                error.message
            );
            // start_child enforces the gate itself when no approval is passed.
            let call = ToolCall {
                id: "t".into(),
                name: "task".into(),
                arguments: base,
                complete: true,
            };
            let error = crate::tree::execute(&state, &call, &cancel, barrier.clone(), &tx, None)
                .await
                .unwrap_err();
            assert!(
                error.message.contains("was not approved"),
                "{}",
                error.message
            );
        }
        session.shutdown().await.unwrap();
    }
}
