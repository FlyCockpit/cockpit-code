//! User-run Monty scripts (`user_script` tool): queued for explicit user review,
//! editing, and execution, with `user.{secret,text,confirm,choose,format_secret}`
//! prompts, opaque sealed secret handles, host-only substitution, and redaction.

use crate::{
    Control, Session, State,
    schema::*,
    sessions,
    terminals::{PendingScriptPrompt, ShareMode},
    tools::{
        self, CommitBarrier, PermissionGate, PreparedOperation, SecretRedactor, ToolBox,
        ToolDefinition, UserRunReviewRequest,
    },
    user_terminal::{
        SHARED_CAP,
        secrets::{DualValue, SecretString, SecretVault, make_secret_token},
        vm::{
            HostFn, MAX_CHOOSE_OPTIONS, MAX_OPTION_BYTES, MAX_PROMPT_BYTES, Step, UserCall,
            UserScriptVm, monty_value,
        },
    },
};
use anyhow::{Result, bail};
use async_trait::async_trait;
use monty_types::{ExcType, ExtFunctionResult, MontyException, MontyObject};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    path::PathBuf,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio_util::sync::CancellationToken;

const MAX_CODE_BYTES: usize = 1024 * 1024;
const MAX_ERROR_BYTES: usize = 2048;

pub(crate) fn definition() -> ToolDefinition {
    ToolDefinition {
        name: "user_script".into(),
        description: "Queue a bounded Monty Python script for the user to review, edit, and run themselves (never auto-runs). Every request is reviewed by the safety reviewer (shown as a warning; never blocks). Inside a user_script (and ONLY inside user_script, never agent `script`), `user` provides interactive prompts: `user.secret(prompt=...)` returns an opaque secret handle that can only be passed directly to MCP tools, foreground `shell`, `write`/`edit` content, or `user.format_secret(template, *args, **kwargs)` (converting, printing, comparing, slicing, hashing, `store()`, path/cwd arguments, or returning a secret fails; host substitutes secrets only at tool call time and redacts `[secret]` everywhere else); `user.text(prompt=..., default=None)`; `user.confirm(prompt=...)`; `user.choose(prompt=..., options=[...], multiple=False, allow_custom=False)`. Running the script approves its inner tool calls without second permission prompts while keeping cwd/path/scope rules. CPU and call budgets exclude user input waits and `user.*` prompts. `share` defaults `status` (only status and optional note return); `output` returns redacted stdout/value (never secrets) only if the user keeps `output` selected. `wait` defaults `blocking` in interactive modes (`whenever` in yolo and unattended, which never wait for a person: a blocking request is treated as `whenever`); `whenever` queues across restarts and resumes you (or your parent/inbox) when finished. Absent without an interactive frontend (ACP/headless).".into(),
        schema: json!({
            "type": "object",
            "x-cockpit-user-script": true,
            "properties": {
                "prompt": { "type": "string", "description": "What the script does and what the user should know" },
                "code": { "type": "string", "description": "Monty Python script source; may use user.secret/text/confirm/choose/format_secret" },
                "cwd": { "type": "string", "description": "Working directory, absolute or relative to asking agent cwd" },
                "share": { "type": "string", "enum": ["status", "output"], "description": "Default status; user can always downgrade to status" },
                "wait": { "type": "string", "enum": ["blocking", "whenever"], "description": "Default blocking in interactive modes, whenever in yolo and unattended" },
                "cpuSecs": { "type": "integer", "minimum": 1, "description": "VM CPU budget in seconds (excludes user input waits)" },
                "maxCalls": { "type": "integer", "minimum": 1, "description": "Host tool call limit (excludes user.* prompts)" }
            },
            "required": ["prompt", "code"],
            "additionalProperties": false
        }),
    }
}

struct UserScriptRequest {
    prompt: String,
    code: String,
    cwd: PathBuf,
    share: ShareMode,
    wait: String,
    cpu_secs: u64,
    max_calls: usize,
}

fn parse_args(
    control: &Control,
    config: &Mutex<code_config::ConfigStore>,
    base_cwd: &std::path::Path,
    args: &Value,
) -> Result<UserScriptRequest, EngineError> {
    let prompt = args["prompt"]
        .as_str()
        .filter(|s| !s.trim().is_empty() && s.len() <= MAX_PROMPT_BYTES)
        .ok_or_else(|| EngineError::bad("prompt required, at most 8 KiB"))?
        .to_owned();
    let code = args["code"]
        .as_str()
        .filter(|s| !s.trim().is_empty() && s.len() <= MAX_CODE_BYTES)
        .ok_or_else(|| EngineError::bad("code required, at most 1 MiB"))?
        .to_owned();
    let share = match args["share"].as_str().unwrap_or("status") {
        "status" => ShareMode::Status,
        "output" => ShareMode::Output,
        _ => return Err(EngineError::bad("share must be status or output")),
    };
    let wait = match args.get("wait") {
        Some(Value::String(w)) => w.as_str(),
        // Yolo and unattended never wait for a person: blocking defaults to
        // whenever there.
        None if control.may_wait_for_person() => "blocking",
        None => "whenever",
        _ => return Err(EngineError::bad("wait must be blocking or whenever")),
    };
    if !matches!(wait, "blocking" | "whenever") {
        return Err(EngineError::bad("wait must be blocking or whenever"));
    }
    // An explicit blocking request is coerced the same way; manual and auto
    // keep waiting.
    let wait = if wait == "blocking" && !control.may_wait_for_person() {
        "whenever"
    } else {
        wait
    };
    let script_cfg = config.lock().unwrap().config().script.clone();
    let cpu_secs = match args.get("cpuSecs") {
        None | Some(Value::Null) => script_cfg.cpu_secs.max(1),
        Some(v) => v
            .as_u64()
            .filter(|&n| n >= 1)
            .ok_or_else(|| EngineError::bad("cpuSecs must be a positive integer"))?,
    };
    let max_calls = match args.get("maxCalls") {
        None | Some(Value::Null) => script_cfg.max_calls.max(1),
        Some(v) => v
            .as_u64()
            .filter(|&n| n >= 1)
            .map(|n| n as usize)
            .ok_or_else(|| EngineError::bad("maxCalls must be a positive integer"))?,
    };
    let resolver = crate::paths::Resolver::new(base_cwd.to_path_buf());
    let cwd = resolver
        .resolve(args["cwd"].as_str().unwrap_or("."))
        .map_err(|_| EngineError::bad("user_script cwd could not be resolved"))?;
    resolver
        .validate(&cwd)
        .map_err(|_| EngineError::bad("user_script cwd changed"))?;
    if !cwd.is_dir() {
        return Err(EngineError::bad(
            "user_script cwd must be an existing directory",
        ));
    }
    Ok(UserScriptRequest {
        prompt,
        code,
        cwd,
        share,
        wait: wait.into(),
        cpu_secs,
        max_calls,
    })
}

pub(crate) async fn execute(
    state: &State,
    call: &ToolCall,
    cancel: &CancellationToken,
) -> Result<String, EngineError> {
    if !state.control.user_terminals_enabled() || !state.offers_user_script() {
        return Err(EngineError::bad(
            "user_script is absent from this frozen frontend/tool profile",
        ));
    }
    let model = state.model().ok().map(|m| m.id());
    execute_inner(
        &state.control,
        &state.gate,
        &state.config,
        &state.agent_id,
        &state.cwd,
        model,
        &call.arguments,
        cancel,
    )
    .await
}

/// Queue a user script on behalf of an external harness child node, reusing the
/// exact lasting queue, safety review, sealed secret handles, and delivery path.
pub(crate) async fn execute_for_external(
    control: &Arc<Control>,
    gate: &Arc<dyn PermissionGate>,
    config: &Arc<Mutex<code_config::ConfigStore>>,
    agent_id: &str,
    cwd: &std::path::Path,
    arguments: &Value,
    cancel: &CancellationToken,
) -> Result<String, EngineError> {
    if !control.user_terminals_enabled() {
        return Err(EngineError::bad(
            "user_script is unavailable without an interactive frontend (ACP or headless)",
        ));
    }
    execute_inner(
        control, gate, config, agent_id, cwd, None, arguments, cancel,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn execute_inner(
    control: &Arc<Control>,
    gate: &Arc<dyn PermissionGate>,
    config: &Mutex<code_config::ConfigStore>,
    agent_id: &str,
    base_cwd: &std::path::Path,
    model: Option<String>,
    arguments: &Value,
    cancel: &CancellationToken,
) -> Result<String, EngineError> {
    let req = parse_args(control, config, base_cwd, arguments)?;
    if cancel.is_cancelled() {
        return Err(EngineError::cancelled());
    }
    let id = format!("uscript-{}", uuid::Uuid::new_v4());
    let kind = UserActionKind::UserScript {
        code: req.code,
        cwd: req.cwd.clone(),
        cpu_secs: req.cpu_secs,
        max_calls: req.max_calls,
        model,
    };
    let breadcrumb = control.breadcrumb(agent_id);
    let review_req = UserRunReviewRequest {
        id: id.clone(),
        agent_id: agent_id.into(),
        breadcrumb: breadcrumb.clone(),
        cwd: req.cwd,
        kind: kind.clone(),
        prompt: req.prompt.clone(),
        share: req.share,
        changed_by_agent: false,
        edited_by_user: false,
        revision: 1,
    };
    let review = gate.review_user_action(&review_req, cancel).await;
    if cancel.is_cancelled() {
        return Err(EngineError::cancelled());
    }
    let now = sessions::now();
    // user_script NEVER auto-runs; even blocking requests remain Queued until the user
    // reviews/edits and explicitly runs or rejects them.
    let mut item = UserQueueItem {
        id: id.clone(),
        agent_id: agent_id.into(),
        breadcrumb,
        prompt: req.prompt,
        kind,
        share: req.share,
        wait: req.wait.clone(),
        status: UserActionStatus::Queued,
        opened: false,
        changed_by_agent: false,
        revision: 1,
        review: review.clone(),
        created_at: now.clone(),
        updated_at: now,
        terminal_id: None,
        result: None,
        result_delivered: false,
    };
    let queue = |item| {
        control.upsert_user_queue_item(item)?;
        Ok(json!({
            "id": id,
            "userScriptId": id,
            "status": "queued; result arrives when the user runs or rejects it",
            "review": review,
        })
        .to_string())
    };
    if req.wait == "whenever" {
        return queue(item);
    }
    let (wait_tx, wait_rx) = tokio::sync::oneshot::channel();
    {
        let work = control.terminals.work.lock().unwrap();
        if work.closing || work.cancel.is_cancelled() {
            return Err(EngineError::cancelled());
        }
        if !control.may_wait_for_person() {
            // The mode changed since the arguments were read.
            drop(work);
            item.wait = "whenever".into();
            return queue(item);
        }
        let (envelope, waiting) = {
            let mut j = control.journal.lock().unwrap();
            let agent = if j.agents.contains_key(&item.agent_id) {
                item.agent_id.clone()
            } else {
                "root".into()
            };
            let envelope = j.append(
                &agent,
                HistoryEvent::UserQueueUpserted {
                    item: Box::new(item.clone()),
                },
            )?;
            let waiting = j.waiting_user_queue_count();
            (envelope, waiting)
        };
        control
            .terminals
            .queue_waiters
            .lock()
            .unwrap()
            .insert(id.clone(), wait_tx);
        drop(work);
        control.emit(EngineEvent::Committed { envelope });
        control.emit(EngineEvent::UserQueueChanged {
            item: Box::new(item),
            waiting_count: waiting,
        });
        control.changed.notify_waiters();
    }
    await_script_result(control, agent_id, &id, wait_rx, cancel).await
}

async fn await_script_result(
    control: &Arc<Control>,
    agent_id: &str,
    id: &str,
    mut wait_rx: tokio::sync::oneshot::Receiver<Result<String, EngineError>>,
    cancel: &CancellationToken,
) -> Result<String, EngineError> {
    control.scheduler.park(agent_id);
    control.agent_status(agent_id, "waiting")?;
    control
        .goal_clock
        .lock()
        .unwrap()
        .wait(format!("user_script:{id}"));
    let mut owner_check = tokio::time::interval(Duration::from_millis(250));
    let result = loop {
        tokio::select! {
            biased;
            res = &mut wait_rx => {
                break match res {
                    Ok(value) => value,
                    Err(_) => Err(EngineError::cancelled()),
                };
            }
            _ = owner_check.tick() => {
                if let Err(error) = control.check_owner() {
                    break Err(error);
                }
            }
            _ = cancel.cancelled() => {
                if !control.terminals.work.lock().unwrap().closing {
                    let _ = control
                        .cancel_user_queue_item(id, Some("cancelled".into()))
                        .await;
                }
                break Err(EngineError::cancelled());
            }
        }
    };
    control.terminals.queue_waiters.lock().unwrap().remove(id);
    control
        .goal_clock
        .lock()
        .unwrap()
        .resume(&format!("user_script:{id}"));
    control.scheduler.wake(agent_id);
    let _ = control.agent_status(agent_id, "running");
    result
}

/// Gate used ONLY for synchronous inner calls inside a user-approved `user_script`.
/// Never propagates to spawned children/background scripts (those tools are blocked).
struct UserApprovedGate {
    inner: Arc<dyn PermissionGate>,
}

#[async_trait]
impl PermissionGate for UserApprovedGate {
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
        _operation: &PreparedOperation,
        cancel: &CancellationToken,
    ) -> Result<()> {
        if cancel.is_cancelled() {
            bail!("cancelled");
        }
        Ok(())
    }

    async fn review_user_action(
        &self,
        request: &UserRunReviewRequest,
        cancel: &CancellationToken,
    ) -> UserActionReview {
        self.inner.review_user_action(request, cancel).await
    }

    fn commit(&self, action: Box<dyn FnOnce() -> Result<()> + Send + '_>) -> Result<()> {
        self.inner.commit(action)
    }

    fn commit_checked(
        &self,
        write_scope: Option<(&str, &std::path::Path)>,
        action: Box<dyn FnOnce() -> Result<()> + Send + '_>,
    ) -> Result<()> {
        self.inner.commit_checked(write_scope, action)
    }
}

/// Tools forbidden inside a `user_script` (recursive user actions, tools that
/// spawn autonomous/background work, mutate agent scopes, or publish directly to
/// agent-visible channels outside the user-controlled `share` boundary).
fn forbidden_inner_tool(canonical_base: &str) -> bool {
    matches!(
        canonical_base,
        "user_script"
            | "terminal"
            | "script"
            | "task"
            | "agents"
            | "jobs"
            | "scope"
            | "decide"
            | "message"
            | "report"
            | "question"
            | "answer"
            | "escalate"
            | "criteria"
            | "user_queue"
            | "heartbeat"
            | "compact"
            | "release_asset"
            | "open_asset"
            | "generate"
            | "read_image"
            | "read_video"
    )
}

fn secret_allowed_target(canonical_name: &str, args: &DualValue) -> Result<(), String> {
    if args.secret_keys.contains("path")
        || args.secret_keys.contains("file_path")
        || args.secret_keys.contains("filePath")
        || args.secret_keys.contains("filepath")
        || args.secret_keys.contains("file")
        || args.secret_keys.contains("absolute_path")
        || args.secret_keys.contains("cwd")
    {
        return Err("secret handles cannot be used in path or cwd arguments".into());
    }
    if canonical_name.starts_with("mcp.")
        && canonical_name != "mcp.search"
        && canonical_name != "mcp.describe"
    {
        return Ok(());
    }
    if canonical_name == "shell" {
        if args.resolved["background"] == true
            || args.resolved["tty"] == true
            || args.resolved.get("yieldMs").is_some_and(|v| !v.is_null())
        {
            return Err(
                "shell calls with secret arguments cannot use background, tty, or yieldMs".into(),
            );
        }
        if !args
            .secret_keys
            .iter()
            .all(|k| matches!(k.as_str(), "command" | "cmd"))
        {
            return Err("secret handles in shell calls can only be used in command".into());
        }
        return Ok(());
    }
    if matches!(canonical_name, "write" | "edit") {
        if !args.secret_keys.iter().all(|k| {
            matches!(
                k.as_str(),
                "content" | "old_string" | "new_string" | "oldString" | "newString"
            )
        }) {
            return Err("secret handles in write/edit calls can only be used in content".into());
        }
        return Ok(());
    }
    Err(
        "secret handles can only be passed to MCP tools, foreground shell, write/edit content, or user.format_secret"
            .into(),
    )
}

fn build_user_script_hosts(
    defs: &[ToolDefinition],
    names: &crate::tool_names::Names,
) -> Vec<HostFn> {
    let mut hosts: Vec<HostFn> = defs
        .iter()
        .filter(|d| !forbidden_inner_tool(names.canonical(&d.name)))
        .map(|d| HostFn {
            name: d.name.clone(),
            description: d.description.clone(),
        })
        .collect();
    for d in defs {
        let canon = names.canonical(&d.name);
        if !forbidden_inner_tool(canon)
            && matches!(canon, "history" | "models" | "decisions")
            && let Some(actions) = d.schema["properties"]["action"]["enum"].as_array()
        {
            for action in actions.iter().filter_map(Value::as_str) {
                hosts.push(HostFn {
                    name: format!("{}.{action}", d.name),
                    description: d.description.clone(),
                });
            }
        }
    }
    for (name, desc) in [
        ("tools.list", "List callable tools."),
        ("tools.search", "Search callable tools."),
        ("tools.describe", "Inspect one callable tool schema."),
        ("mcp.search", "Alias of tools.search."),
        ("mcp.describe", "Alias of tools.describe."),
        ("skills.search", "Search frozen skill catalog."),
        ("skills.read", "Read a catalog SKILL.md."),
        (
            "store",
            "Store a non-secret JSON value locally for this script run.",
        ),
        (
            "load",
            "Load a JSON value from this script run's local store.",
        ),
        ("__cockpit_user__.secret", "Ask user for a secret."),
        ("__cockpit_user__.text", "Ask user for text."),
        ("__cockpit_user__.confirm", "Ask user for confirmation."),
        (
            "__cockpit_user__.choose",
            "Ask user to choose from options.",
        ),
        (
            "__cockpit_user__.format_secret",
            "Format a secret safely on host.",
        ),
    ] {
        if !hosts.iter().any(|h| h.name == name) {
            hosts.push(HostFn {
                name: name.into(),
                description: desc.into(),
            });
        }
    }
    hosts
}

fn validate_prompt_answer(
    request: &UserScriptPromptRequest,
    answer: &UserScriptPromptAnswer,
) -> Result<(), EngineError> {
    if matches!(answer, UserScriptPromptAnswer::Cancel) {
        return Ok(());
    }
    match (&request.kind, answer) {
        (UserScriptPromptKind::Secret, UserScriptPromptAnswer::Secret(s)) => {
            if s.len() > 64 * 1024 {
                return Err(EngineError::bad("secret input exceeds 64 KiB"));
            }
            Ok(())
        }
        (UserScriptPromptKind::Text { .. }, UserScriptPromptAnswer::Text(s)) => {
            if s.len() > 64 * 1024 {
                return Err(EngineError::bad("text input exceeds 64 KiB"));
            }
            Ok(())
        }
        (UserScriptPromptKind::Confirm, UserScriptPromptAnswer::Confirm(_)) => Ok(()),
        (
            UserScriptPromptKind::Choose {
                options,
                multiple,
                allow_custom,
            },
            UserScriptPromptAnswer::Choose(selected),
        ) => {
            if !*multiple && selected.len() != 1 {
                return Err(EngineError::bad(
                    "choose with multiple=False requires exactly one selection",
                ));
            }
            if selected.len() > MAX_CHOOSE_OPTIONS {
                return Err(EngineError::bad("too many selections"));
            }
            for s in selected {
                if s.len() > MAX_OPTION_BYTES {
                    return Err(EngineError::bad("selection exceeds 1 KiB"));
                }
                if !*allow_custom && !options.iter().any(|opt| opt == s) {
                    return Err(EngineError::bad(
                        "custom answers are disabled for this choice; pick from the provided options",
                    ));
                }
            }
            Ok(())
        }
        _ => Err(EngineError::bad("answer type does not match active prompt")),
    }
}

async fn ask_user_prompt(
    control: &Arc<Control>,
    item: &UserQueueItem,
    call: UserCall,
    cancel: &CancellationToken,
) -> Result<UserScriptPromptAnswer, EngineError> {
    let prompt_id = format!("prompt-{}", uuid::Uuid::new_v4());
    let (prompt, kind) = match call {
        UserCall::Secret { prompt } => (prompt, UserScriptPromptKind::Secret),
        UserCall::Text { prompt, default } => (prompt, UserScriptPromptKind::Text { default }),
        UserCall::Confirm { prompt } => (prompt, UserScriptPromptKind::Confirm),
        UserCall::Choose {
            prompt,
            options,
            multiple,
            allow_custom,
        } => (
            prompt,
            UserScriptPromptKind::Choose {
                options,
                multiple,
                allow_custom,
            },
        ),
    };
    let request = UserScriptPromptRequest {
        item_id: item.id.clone(),
        prompt_id: prompt_id.clone(),
        breadcrumb: item.breadcrumb.clone(),
        prompt,
        kind,
    };
    let (tx, rx) = tokio::sync::oneshot::channel();
    {
        let mut prompts = control.terminals.script_prompts.lock().unwrap();
        prompts.insert(
            item.id.clone(),
            PendingScriptPrompt {
                request: request.clone(),
                answer_tx: tx,
            },
        );
    }
    control.emit(EngineEvent::UserScriptPrompt { request });
    let answer = tokio::select! {
        biased;
        res = rx => res.unwrap_or(UserScriptPromptAnswer::Cancel),
        _ = cancel.cancelled() => UserScriptPromptAnswer::Cancel,
    };
    let removed = control
        .terminals
        .script_prompts
        .lock()
        .unwrap()
        .remove(&item.id);
    if removed.is_some() {
        control.emit(EngineEvent::UserScriptPromptClosed {
            item_id: item.id.clone(),
            prompt_id,
        });
    }
    Ok(answer)
}

#[allow(clippy::too_many_arguments)]
async fn dispatch_user_script_tool(
    state: &State,
    defs: &[ToolDefinition],
    name: &str,
    call_id: &str,
    mut args: DualValue,
    local_store: &mut BTreeMap<String, Value>,
    vault: &Arc<Mutex<SecretVault>>,
    redactor: &SecretRedactor,
    cancel: &CancellationToken,
    barrier: Arc<CommitBarrier>,
    tx: &crate::model::EventSender,
    details: &mut ToolResultDetails,
) -> Result<Value, String> {
    let had_secret = args.has_secret;
    let names = state.tool_names();
    let (base, method) = name
        .split_once('.')
        .map_or((name, None), |(b, m)| (b, Some(m)));
    let canonical_name = format!(
        "{}{}",
        names.canonical(base),
        method.map(|m| format!(".{m}")).unwrap_or_default()
    );
    let canonical = match canonical_name.as_str() {
        "mcp.search" => "tools.search",
        "mcp.describe" => "tools.describe",
        other => other,
    };
    if had_secret {
        secret_allowed_target(canonical, &args)?;
    }
    if cancel.is_cancelled() {
        return Err("script cancelled".into());
    }
    if let Err(err) = state.control.check_owner() {
        return Err(err.message);
    }
    if canonical == "store" || canonical == "load" {
        // Ephemeral per-run store: rejects secret handles (via secret_allowed_target),
        // never leaks private user_script data into agent script_values, and never
        // mutates ordinary strings into `[secret]` (preventing a comparison oracle).
        let key = args.resolved["key"]
            .as_str()
            .ok_or_else(|| "key must be a string".to_owned())?;
        if key.is_empty() || key.len() > 256 {
            return Err("store keys must be 1–256 bytes".into());
        }
        if canonical == "load" {
            return Ok(local_store.get(key).cloned().unwrap_or(Value::Null));
        }
        if args
            .resolved
            .as_object()
            .is_none_or(|m| !m.contains_key("value"))
        {
            return Err("value required".into());
        }
        let mut next = local_store.clone();
        next.insert(key.into(), args.resolved["value"].clone());
        let encoded_len = serde_json::to_vec(&next).map_err(|e| e.to_string())?.len();
        if next.len() > 1024 || encoded_len > 1024 * 1024 {
            return Err("script store exceeds 1 MiB or 1024 keys; previous values retained".into());
        }
        *local_store = next;
        return Ok(Value::Null);
    }
    if canonical == "skills.search" || canonical == "skills.read" {
        let context = state
            .context_state
            .frozen
            .as_ref()
            .ok_or_else(|| "skill catalog is not initialized".to_owned())?;
        if canonical == "skills.search" {
            let query = args.resolved["query"]
                .as_str()
                .ok_or_else(|| "query required".to_owned())?;
            if vault.lock().unwrap().was_dispatched() {
                // Content-independent suppression after secret dispatch: prevents probing
                // whether a dispatched secret was written into a lazily-indexed skill body.
                return Ok(json!({"status": "completed", "outputSuppressed": true}));
            }
            let skills = context
                .model_skills()
                .filter(|s| !state.control.is_private_path(&s.path))
                .cloned()
                .collect::<Vec<_>>();
            let index = state
                .control
                .skill_index(&skills, &context.cwd)
                .await
                .map_err(|e| e.message)?;
            return Ok(json!(index.search(query, 100)));
        }
        let skill_name = args.resolved["name"]
            .as_str()
            .ok_or_else(|| "name required".to_owned())?;
        let skill = context
            .skill(skill_name)
            .ok_or_else(|| "skill not found".to_owned())?;
        crate::skill_commands::model_allowed(skill).map_err(|e| e.message)?;
        if skill.disable_model_invocation {
            return Err("skill is user-only (disable-model-invocation)".into());
        }
        let call = ToolCall {
            id: call_id.into(),
            name: "read".into(),
            arguments: json!({"path": skill.path, "limit": 10000}),
            complete: true,
        };
        let result = crate::execute(state, call, cancel.clone(), barrier, tx).await;
        *details = result.details;
        let dispatched = vault.lock().unwrap().was_dispatched();
        if dispatched {
            vault.lock().unwrap().redact_details(details);
            // Uniform content-independent suppression for post-dispatch non-secret reads
            // (eliminates any oracle probing whether external output matched a secret).
            return if result.is_error {
                Err("tool call failed (output suppressed after secret dispatch)".into())
            } else {
                Ok(json!({"status": "completed", "outputSuppressed": true}))
            };
        }
        if result.is_error {
            return Err(result.output);
        }
        return Ok(json!({"name": skill.name, "path": skill.path, "content": result.output}));
    }
    if matches!(canonical, "tools.list" | "tools.search" | "tools.describe") {
        let offline = state.blocks_network();
        let visible: Vec<&ToolDefinition> = defs
            .iter()
            .filter(|d| !forbidden_inner_tool(names.canonical(&d.name)))
            .filter(|d| !offline || !tools::web::handles(names.canonical(&d.name)))
            .collect();
        if canonical == "tools.list" {
            if args.resolved.as_object().is_some_and(|o| !o.is_empty()) {
                return Err("tools.list() takes no arguments".into());
            }
            return Ok(visible
                .into_iter()
                .map(|d| {
                    json!({"name": d.name, "summary": d.description.lines().next().unwrap_or_default()})
                })
                .collect());
        }
        let key = if canonical == "tools.search" {
            "query"
        } else {
            "name"
        };
        let query = args.resolved[key]
            .as_str()
            .ok_or_else(|| format!("{canonical} requires {key}"))?
            .to_lowercase();
        if canonical == "tools.describe" {
            return visible
                .into_iter()
                .find(|d| {
                    d.name.to_lowercase() == query
                        || names.canonical(&d.name).to_lowercase() == query
                })
                .map(|d| json!(d))
                .ok_or_else(|| "tool unavailable".to_owned());
        }
        let cap = args
            .resolved
            .get("limit")
            .and_then(Value::as_u64)
            .unwrap_or(10)
            .clamp(1, 100) as usize;
        let ranked: Vec<Value> = visible
            .into_iter()
            .filter(|d| {
                query.is_empty()
                    || d.name.to_lowercase().contains(&query)
                    || d.description.to_lowercase().contains(&query)
            })
            .take(cap)
            .map(|d| json!({"name": d.name, "description": d.description}))
            .collect();
        return Ok(Value::Array(ranked));
    }
    if let Some(rest) = canonical.strip_prefix("mcp.") {
        let server = state
            .control
            .mcp
            .statuses()
            .into_iter()
            .filter(|s| rest.starts_with(&format!("{}.", s.name)))
            .max_by_key(|s| s.name.len())
            .ok_or_else(|| "MCP server not found".to_owned())?;
        let tool = &rest[server.name.len() + 1..];
        let mcp_args = std::mem::take(&mut args.resolved);
        if had_secret {
            vault.lock().unwrap().mark_dispatched();
        }
        let call_res = state
            .control
            .mcp
            .call_with_redactor(&server.name, tool, mcp_args, cancel, Some(redactor))
            .await;
        let dispatched = vault.lock().unwrap().was_dispatched();
        let value = call_res.map_err(|e| {
            if had_secret {
                vault.lock().unwrap().redact_str(&e.to_string())
            } else if dispatched {
                "tool call failed (output suppressed after secret dispatch)".into()
            } else {
                e.to_string()
            }
        })?;
        if value["isError"] == true {
            let err_text = if had_secret {
                vault
                    .lock()
                    .unwrap()
                    .redact_str(&format!("MCP tool error: {value}"))
            } else if dispatched {
                "tool call failed (output suppressed after secret dispatch)".into()
            } else {
                format!("MCP tool error: {value}")
            };
            return Err(err_text);
        }
        state
            .control
            .goal_progress
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        if !had_secret && dispatched {
            // Content-independent opaque result for non-secret MCP calls after secret dispatch.
            return Ok(json!({"status": "completed", "outputSuppressed": true}));
        }
        let mut result = value.get("structuredContent").cloned().unwrap_or_else(|| {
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
        if had_secret {
            vault.lock().unwrap().redact_value(&mut result);
        }
        return Ok(result);
    }
    let (base_canon, action) = canonical
        .split_once('.')
        .map_or((canonical, None), |(b, a)| (b, Some(a)));
    if forbidden_inner_tool(base_canon) {
        return Err(format!(
            "{base_canon} cannot be called inside a user_script"
        ));
    }
    if !defs.iter().any(|d| names.canonical(&d.name) == base_canon) {
        return Err("tool is unavailable to this agent".into());
    }
    let mut call_args = std::mem::take(&mut args.resolved);
    if let Some(action) = action {
        if !matches!(base_canon, "models" | "history" | "decisions") {
            return Err("unknown builtin method".into());
        }
        call_args["action"] = json!(action);
    }
    if had_secret {
        vault.lock().unwrap().mark_dispatched();
    }
    let call = ToolCall {
        id: call_id.into(),
        name: base_canon.into(),
        arguments: call_args,
        complete: true,
    };
    let result = crate::execute(state, call, cancel.clone(), barrier, tx).await;
    *details = result.details;
    let dispatched = vault.lock().unwrap().was_dispatched();
    if dispatched {
        vault.lock().unwrap().redact_details(details);
    }
    if !had_secret {
        if dispatched {
            // Content-independent opaque result for non-secret external tool calls after
            // secret dispatch (eliminates binary-search comparison oracle inside the VM).
            return if result.is_error {
                Err("tool call failed (output suppressed after secret dispatch)".into())
            } else {
                Ok(json!({"status": "completed", "outputSuppressed": true}))
            };
        }
        if result.is_error {
            return Err(result.output);
        }
        let val = serde_json::from_str(&result.output).unwrap_or(Value::String(result.output));
        return Ok(val);
    }
    let redacted_output = vault.lock().unwrap().redact_str(&result.output);
    if result.is_error {
        return Err(redacted_output);
    }
    let mut val = serde_json::from_str(&redacted_output).unwrap_or(Value::String(redacted_output));
    vault.lock().unwrap().redact_value(&mut val);
    Ok(val)
}

struct ScriptOutcome {
    status: UserActionStatus,
    stdout: String,
    value: Value,
    error: Option<String>,
    cancelled_note: Option<String>,
}

fn cap_tail(text: &str, max: usize) -> (String, bool) {
    if text.len() <= max {
        return (text.to_owned(), false);
    }
    let start = text.len().saturating_sub(max);
    let start = (start..=text.len())
        .find(|at| text.is_char_boundary(*at))
        .unwrap_or(text.len());
    (text[start..].to_owned(), true)
}

fn build_final_result(
    item_id: &str,
    outcome: &ScriptOutcome,
    share: ShareMode,
    user_note: Option<String>,
    vault: &SecretVault,
) -> Value {
    let status_str = match outcome.status {
        UserActionStatus::Completed => "completed",
        UserActionStatus::Failed => "failed",
        UserActionStatus::Cancelled => "cancelled",
        UserActionStatus::Rejected => "rejected",
        _ => "failed",
    };
    let mut obj = serde_json::Map::new();
    obj.insert("userScriptId".into(), json!(item_id));
    obj.insert("status".into(), json!(status_str));
    // Never run `vault.redact_value` over the outer JSON envelope keys (`userScriptId`,
    // `status`, `note`, `error`, `output`, `value`, `outputTruncated`) or fixed schema
    // values (`item_id`, `"completed"`, `"script failed"`, synthetic `"[secret]"`): a short
    // secret matching a schema key, `item_id`, or substring of `"[secret]"` (e.g. `"sec"`)
    // would otherwise corrupt the JSON schema or leak via the known outer fields.
    // Instead, check and redact ONLY the user/script-controlled fields individually.
    let note = user_note.or_else(|| outcome.cancelled_note.clone());
    if let Some(note) = note {
        if vault.contains_any_needle(&note) {
            obj.insert("note".into(), json!("[secret]"));
        } else {
            let (capped_note, _) = cap_tail(&note, MAX_PROMPT_BYTES);
            obj.insert("note".into(), json!(capped_note));
        }
    }
    if let Some(err) = &outcome.error {
        // In `share: status`, never return arbitrary script-constructed exception text
        // (which could smuggle private user.text/shell output via `raise RuntimeError(data)`).
        if share == ShareMode::Output {
            if err == "[secret]" || vault.contains_any_needle(err) {
                obj.insert("error".into(), json!("[secret]"));
            } else {
                let (capped_err, _) = cap_tail(err.as_str(), MAX_ERROR_BYTES);
                obj.insert("error".into(), json!(capped_err));
            }
        } else {
            obj.insert("error".into(), json!("script failed"));
        }
    }
    if outcome.status == UserActionStatus::Completed && share == ShareMode::Output {
        // If the script acquired a secret via `user.secret()` and never dispatched it to
        // any tool/MCP/shell/write, suppress script-constructed stdout/value uniformly
        // regardless of content (eliminates cross-run candidate-list comparison oracles).
        // When a secret was dispatched, preserve legitimate redacted tool output while
        // collapsing any raw-needle hit wholesale.
        let suppress_undispatched = vault.has_secrets() && !vault.was_dispatched();
        if !outcome.stdout.is_empty() {
            if suppress_undispatched || vault.contains_any_needle(&outcome.stdout) {
                obj.insert("output".into(), json!("[secret]"));
            } else {
                let (capped, truncated) = cap_tail(&outcome.stdout, SHARED_CAP);
                obj.insert("output".into(), json!(capped));
                if truncated {
                    obj.insert("outputTruncated".into(), json!(true));
                }
            }
        }
        if !outcome.value.is_null() {
            if suppress_undispatched || vault.value_contains_needle(&outcome.value) {
                obj.insert("value".into(), json!("[secret]"));
            } else {
                let mut val = outcome.value.clone();
                vault.redact_value(&mut val);
                let serialized = val.to_string();
                if serialized.len() <= SHARED_CAP {
                    obj.insert("value".into(), val);
                } else {
                    let (capped_val, _) = cap_tail(&serialized, SHARED_CAP);
                    obj.insert("value".into(), json!(capped_val));
                    obj.insert("outputTruncated".into(), json!(true));
                }
            }
        }
    }
    Value::Object(obj)
}

impl Session {
    fn user_script_state(
        &self,
        item: &UserQueueItem,
        cwd: PathBuf,
        model: Option<String>,
        redactor: SecretRedactor,
    ) -> State {
        let user_gate: Arc<dyn PermissionGate> = Arc::new(UserApprovedGate {
            inner: self.gate.clone(),
        });
        let base_tools = ToolBox::for_session(
            cwd.clone(),
            user_gate.clone(),
            &self.control,
            self.control.lsp.clone(),
        );
        let tools = base_tools
            .fork_for_agent(item.agent_id.clone(), item.breadcrumb.clone(), cwd.clone())
            .with_gate(user_gate.clone())
            .with_secret_redactor(redactor)
            .for_script_call(None, item.id.clone());
        let frozen = {
            let j = self.control.journal.lock().unwrap();
            j.histories
                .get(&item.agent_id)
                .or_else(|| j.histories.get("root"))
                .and_then(|h| {
                    h.iter().rev().find_map(|e| match e {
                        HistoryEvent::PromptContext { context } => Some((**context).clone()),
                        _ => None,
                    })
                })
        };
        let store = self.config.lock().unwrap().clone();
        let max_depth = store.config().subagents.max_depth;
        let context_state = crate::context::BoundaryState {
            frozen,
            ..Default::default()
        };
        State {
            store,
            tools,
            gate: user_gate,
            config: self.config.clone(),
            control: self.control.clone(),
            cwd,
            anchor: None,
            agent_id: item.agent_id.clone(),
            remaining_depth: max_depth,
            model_override: model,
            effort_override: None,
            compact_request: Arc::new(Mutex::new(None)),
            job_id: None,
            script_depth: 1,
            parent_call_id: Some(item.id.clone()),
            warned_context: false,
            compacted_estimate: None,
            child_profile: None,
            continuing: false,
            guidance_turn: self.control.guidance_turn(&item.agent_id),
            guidance_notices: Arc::default(),
            context_state,
            active_model: None,
            model_cache: Arc::default(),
            heartbeat_epoch: self.control.heartbeat_epoch(),
        }
    }
}

struct StartedScript {
    item: UserQueueItem,
    code: String,
    cwd: PathBuf,
    cpu_secs: u64,
    max_calls: usize,
    model: Option<String>,
    cancel: CancellationToken,
    done_tx: tokio::sync::oneshot::Sender<()>,
}

fn begin_script_run(
    control: &Arc<Control>,
    id: &str,
    expected_revision: Option<u64>,
) -> Result<StartedScript, EngineError> {
    let started = {
        let mut work = control.terminals.work.lock().unwrap();
        work.tasks.retain(|task| !task.is_finished());
        if work.closing || work.cancel.is_cancelled() {
            return Err(EngineError::cancelled());
        }
        let mut j = control.journal.lock().unwrap();
        let mut item = j
            .user_queue_item(id)
            .ok_or_else(|| EngineError::bad("queued item not found"))?;
        if item.status.is_final() {
            return Err(EngineError::bad("queued item is already finished"));
        }
        if item.status == UserActionStatus::Running {
            return Err(EngineError::bad("user_script is already running"));
        }
        if let Some(exp) = expected_revision
            && item.revision != exp
        {
            return Err(EngineError::bad(
                "script changed; review the latest version before running",
            ));
        }
        let UserActionKind::UserScript {
            code,
            cwd,
            cpu_secs,
            max_calls,
            model,
        } = item.kind.clone()
        else {
            return Err(EngineError::bad("queued item is not a user_script"));
        };
        let cancel = work.cancel.child_token();
        let (done_tx, done_rx) = tokio::sync::oneshot::channel();
        // Register shutdown join handle so `Session::shutdown` cancels and awaits this
        // runner before tearing down spaces, MCP, LSP, and journal.
        work.tasks.push(tokio::spawn(async move {
            let _ = done_rx.await;
        }));
        item.opened = true;
        item.status = UserActionStatus::Running;
        item.revision += 1;
        item.updated_at = sessions::now();
        let agent = if j.agents.contains_key(&item.agent_id) {
            item.agent_id.clone()
        } else {
            "root".into()
        };
        let envelope = j.append(
            &agent,
            HistoryEvent::UserQueueUpserted {
                item: Box::new(item.clone()),
            },
        )?;
        let waiting = j.waiting_user_queue_count();
        drop(j);
        control
            .terminals
            .queue_cancels
            .lock()
            .unwrap()
            .insert(id.into(), cancel.clone());
        drop(work);
        control.emit(EngineEvent::Committed { envelope });
        control.emit(EngineEvent::UserQueueChanged {
            item: Box::new(item.clone()),
            waiting_count: waiting,
        });
        control.changed.notify_waiters();
        StartedScript {
            item,
            code,
            cwd,
            cpu_secs,
            max_calls,
            model,
            cancel,
            done_tx,
        }
    };
    Ok(started)
}

struct ScriptRunSpec {
    code: String,
    cpu_secs: u64,
    max_calls: usize,
}

async fn run_vm_loop(
    state: &State,
    item: &UserQueueItem,
    spec: ScriptRunSpec,
    vault: Arc<Mutex<SecretVault>>,
    redactor: SecretRedactor,
    cancel: &CancellationToken,
) -> ScriptOutcome {
    let ScriptRunSpec {
        code,
        cpu_secs,
        max_calls,
    } = spec;
    let defs = state.available_definitions();
    let names = state.tool_names();
    let mut hosts = build_user_script_hosts(&defs, &names);
    let aliases: Vec<ToolDefinition> = defs
        .iter()
        .filter(|d| names.canonical(&d.name) != d.name)
        .cloned()
        .map(|mut d| {
            d.name = names.canonical(&d.name).into();
            d
        })
        .collect();
    for host in build_user_script_hosts(&aliases, &names) {
        if !hosts.iter().any(|h| h.name == host.name) {
            hosts.push(host);
        }
    }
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
                    hosts.push(HostFn {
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
    let mut callable = defs;
    callable.extend(catalog);
    let mut stdout = String::new();
    let start_cancel = cancel.clone();
    let start_vault = vault.clone();
    let started = tokio::task::spawn_blocking(move || {
        let res = UserScriptVm::start(
            hosts,
            &code,
            cpu_secs,
            max_calls,
            start_cancel,
            start_vault,
            &mut stdout,
        );
        (res, stdout)
    })
    .await;
    let (mut vm, mut step, mut stdout) = match started {
        Ok((Ok((vm, step)), out)) => (vm, step, out),
        Ok((Err(err), out)) => {
            return ScriptOutcome {
                status: if cancel.is_cancelled() {
                    UserActionStatus::Cancelled
                } else {
                    UserActionStatus::Failed
                },
                stdout: out,
                value: Value::Null,
                error: Some(err),
                cancelled_note: None,
            };
        }
        Err(err) => {
            return ScriptOutcome {
                status: UserActionStatus::Failed,
                stdout: String::new(),
                value: Value::Null,
                error: Some(err.to_string()),
                cancelled_note: None,
            };
        }
    };
    let barrier = Arc::new(CommitBarrier::default());
    let revoke_barrier = barrier.clone();
    let revoke_cancel = cancel.clone();
    let revoker = tokio::spawn(async move {
        revoke_cancel.cancelled().await;
        revoke_barrier.revoke();
    });
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut local_store: BTreeMap<String, Value> = BTreeMap::new();
    let outcome = loop {
        if cancel.is_cancelled() {
            break ScriptOutcome {
                status: UserActionStatus::Cancelled,
                stdout,
                value: Value::Null,
                error: None,
                cancelled_note: Some("cancelled".into()),
            };
        }
        match step {
            Step::Complete(Ok(value)) => {
                break ScriptOutcome {
                    status: UserActionStatus::Completed,
                    stdout,
                    value,
                    error: None,
                    cancelled_note: None,
                };
            }
            Step::Complete(Err(err)) => {
                break ScriptOutcome {
                    status: UserActionStatus::Failed,
                    stdout,
                    value: Value::Null,
                    error: Some(err),
                    cancelled_note: None,
                };
            }
            Step::UserPrompt(user_call) => {
                let is_choose_multi = matches!(user_call, UserCall::Choose { multiple: true, .. });
                let mut answer =
                    match ask_user_prompt(&state.control, item, user_call, cancel).await {
                        Ok(ans) => ans,
                        Err(e) => {
                            break ScriptOutcome {
                                status: UserActionStatus::Failed,
                                stdout,
                                value: Value::Null,
                                error: Some(e.message),
                                cancelled_note: None,
                            };
                        }
                    };
                if matches!(answer, UserScriptPromptAnswer::Cancel) || cancel.is_cancelled() {
                    break ScriptOutcome {
                        status: UserActionStatus::Cancelled,
                        stdout,
                        value: Value::Null,
                        error: None,
                        cancelled_note: Some("cancelled at user prompt".into()),
                    };
                }
                let ext = match &mut answer {
                    UserScriptPromptAnswer::Secret(raw) => {
                        let owned = std::mem::take(raw);
                        match vault.lock().unwrap().insert_raw(SecretString::new(owned)) {
                            Ok(id) => ExtFunctionResult::Return(make_secret_token(id)),
                            Err(msg) => ExtFunctionResult::Error(MontyException::new(
                                ExcType::RuntimeError,
                                Some(msg),
                            )),
                        }
                    }
                    UserScriptPromptAnswer::Text(s) => {
                        ExtFunctionResult::Return(MontyObject::string(std::mem::take(s)))
                    }
                    UserScriptPromptAnswer::Confirm(b) => {
                        ExtFunctionResult::Return(MontyObject::bool(*b))
                    }
                    UserScriptPromptAnswer::Choose(selected) => {
                        let chosen = std::mem::take(selected);
                        if is_choose_multi {
                            ExtFunctionResult::Return(MontyObject::list(
                                chosen.into_iter().map(MontyObject::string),
                            ))
                        } else {
                            let one = chosen.into_iter().next().unwrap_or_default();
                            ExtFunctionResult::Return(MontyObject::string(one))
                        }
                    }
                    UserScriptPromptAnswer::Cancel => unreachable!(),
                };
                drop(answer);
                let resumed = tokio::task::spawn_blocking(move || {
                    let next = vm.resume_object(ext, None, &mut stdout);
                    (vm, next, stdout)
                })
                .await;
                match resumed {
                    Ok((next_vm, Ok(next_step), out)) => {
                        vm = next_vm;
                        step = next_step;
                        stdout = out;
                    }
                    Ok((_, Err(err), out)) => {
                        break ScriptOutcome {
                            status: if cancel.is_cancelled() {
                                UserActionStatus::Cancelled
                            } else {
                                UserActionStatus::Failed
                            },
                            stdout: out,
                            value: Value::Null,
                            error: Some(err),
                            cancelled_note: None,
                        };
                    }
                    Err(err) => {
                        break ScriptOutcome {
                            status: UserActionStatus::Failed,
                            stdout: String::new(),
                            value: Value::Null,
                            error: Some(err.to_string()),
                            cancelled_note: None,
                        };
                    }
                }
            }
            Step::ToolCall { tool, args } => {
                // Never commit HistoryEvent::ScriptCall for user_script inner calls:
                // inner arguments/results may hold private user.text/shell data and must
                // remain invisible to the agent (including `history`) under `share: status`.
                let call_id = uuid::Uuid::new_v4().to_string();
                let (base, method) = tool
                    .split_once('.')
                    .map_or((tool.as_str(), None), |(b, m)| (b, Some(m)));
                let display_name = format!(
                    "{}{}",
                    names.configured(base),
                    method.map(|m| format!(".{m}")).unwrap_or_default()
                );
                let redacted_call = ToolCall {
                    id: call_id.clone(),
                    name: display_name.clone(),
                    arguments: json!({}),
                    complete: true,
                };
                state.control.emit(EngineEvent::ScriptCall {
                    call: redacted_call.clone(),
                    parent_call_id: state.parent_call_id.clone(),
                    job_id: None,
                    agent_id: state.agent_id.clone(),
                    tool: display_name.clone(),
                    args_summary: "[user_script]".into(),
                    status: "started".into(),
                    result: None,
                });
                let started_at = std::time::Instant::now();
                let mut details = ToolResultDetails::default();
                let had_secret = args.has_secret;
                let res = dispatch_user_script_tool(
                    state,
                    &callable,
                    &tool,
                    &call_id,
                    args,
                    &mut local_store,
                    &vault,
                    &redactor,
                    cancel,
                    barrier.clone(),
                    &tx,
                    &mut details,
                )
                .await;
                details.duration_ms =
                    Some(started_at.elapsed().as_millis().min(u64::MAX as u128) as u64);
                let (is_error, secret_tool_err, ext) = match res {
                    Ok(v) => (false, None, ExtFunctionResult::Return(monty_value(v))),
                    Err(e) => {
                        let clean = {
                            let guard = vault.lock().unwrap();
                            if had_secret {
                                guard.redact_str(&e)
                            } else if guard.was_dispatched() && guard.contains_any_needle(&e) {
                                "[secret]".into()
                            } else {
                                e
                            }
                        };
                        let recorded_err = had_secret.then(|| clean.clone());
                        (
                            true,
                            recorded_err,
                            ExtFunctionResult::Error(MontyException::new(
                                ExcType::RuntimeError,
                                Some(clean),
                            )),
                        )
                    }
                };
                state.control.emit(EngineEvent::ScriptCall {
                    call: redacted_call,
                    parent_call_id: state.parent_call_id.clone(),
                    job_id: None,
                    agent_id: state.agent_id.clone(),
                    tool: display_name,
                    args_summary: "[user_script]".into(),
                    status: if is_error { "error" } else { "completed" }.into(),
                    result: Some(ToolResultData {
                        output: String::new(),
                        is_error,
                        details: ToolResultDetails {
                            duration_ms: details.duration_ms,
                            ..Default::default()
                        },
                    }),
                });
                let resumed = tokio::task::spawn_blocking(move || {
                    let next = vm.resume_object(ext, secret_tool_err, &mut stdout);
                    (vm, next, stdout)
                })
                .await;
                match resumed {
                    Ok((next_vm, Ok(next_step), out)) => {
                        vm = next_vm;
                        step = next_step;
                        stdout = out;
                    }
                    Ok((_, Err(err), out)) => {
                        break ScriptOutcome {
                            status: if cancel.is_cancelled() {
                                UserActionStatus::Cancelled
                            } else {
                                UserActionStatus::Failed
                            },
                            stdout: out,
                            value: Value::Null,
                            error: Some(err),
                            cancelled_note: None,
                        };
                    }
                    Err(err) => {
                        break ScriptOutcome {
                            status: UserActionStatus::Failed,
                            stdout: String::new(),
                            value: Value::Null,
                            error: Some(err.to_string()),
                            cancelled_note: None,
                        };
                    }
                }
            }
        }
    };
    revoker.abort();
    outcome
}

impl Session {
    /// Execute a queued/opened `user_script` item on the user's explicit Run action.
    /// When `expected_revision` is `Some(rev)`, refuses unless the item matches the exact
    /// reviewed revision. Interactive `user.*` prompts are emitted as
    /// `EngineEvent::UserScriptPrompt` and answered via [`Session::user_script_answer`].
    /// Secrets stay in host memory and are zeroized before this function returns.
    pub async fn user_script_run(
        &self,
        id: &str,
        expected_revision: Option<u64>,
        note: Option<String>,
    ) -> Result<UserQueueItem, EngineError> {
        self.control.check_owner()?;
        if note.as_ref().is_some_and(|s| s.len() > MAX_PROMPT_BYTES) {
            return Err(EngineError::bad("note exceeds 8 KiB"));
        }
        let StartedScript {
            item,
            code,
            cwd,
            cpu_secs,
            max_calls,
            model,
            cancel,
            done_tx,
        } = begin_script_run(&self.control, id, expected_revision)?;
        let vault = Arc::new(Mutex::new(SecretVault::default()));
        let rv = vault.clone();
        let pv = vault.clone();
        let mv = vault.clone();
        let sv = vault.clone();
        let redactor = SecretRedactor::new(
            Arc::new(move |text: &str| {
                let guard = rv.lock().unwrap();
                if !guard.was_dispatched() {
                    return text.to_owned();
                }
                guard.redact_str(text)
            }),
            Arc::new(move |text: &str, safe_limit: usize, pre_covered: usize| {
                let guard = pv.lock().unwrap();
                let limit = safe_limit.min(text.len());
                if !guard.was_dispatched() {
                    return (text[..limit].to_owned(), limit, 0);
                }
                guard.redact_prefix(text, limit, pre_covered)
            }),
            Arc::new(move || {
                let guard = mv.lock().unwrap();
                if guard.was_dispatched() {
                    guard.max_needle_len()
                } else {
                    0
                }
            }),
            super::secrets::REDACTED,
            Arc::new(move |text: &str| {
                let guard = sv.lock().unwrap();
                if !guard.was_dispatched() {
                    return vec![];
                }
                guard.spans(text)
            }),
        );
        let state = self.user_script_state(&item, cwd, model, redactor.clone());
        let outcome = run_vm_loop(
            &state,
            &item,
            ScriptRunSpec {
                code,
                cpu_secs,
                max_calls,
            },
            vault.clone(),
            redactor,
            &cancel,
        )
        .await;
        self.control
            .terminals
            .queue_cancels
            .lock()
            .unwrap()
            .remove(id);
        if let Some(pending) = self
            .control
            .terminals
            .script_prompts
            .lock()
            .unwrap()
            .remove(id)
        {
            let _ = pending.answer_tx.send(UserScriptPromptAnswer::Cancel);
            self.control.emit(EngineEvent::UserScriptPromptClosed {
                item_id: pending.request.item_id,
                prompt_id: pending.request.prompt_id,
            });
        }
        // Clean session shutdown does not permanently cancel or deliver a synthetic result.
        if self.control.terminals.work.lock().unwrap().closing {
            drop(state);
            drop(vault);
            let _ = done_tx.send(());
            return Err(EngineError::cancelled());
        }
        // Finalize atomically under `terminals.work` + `journal` using the live `item.share`
        // so no concurrent privacy downgrade to `Status` can race final result construction.
        let finalized = self
            .control
            .finalize_queue_item_with(id, outcome.status, |live_share| {
                let guard = vault.lock().unwrap();
                build_final_result(id, &outcome, live_share, note, &guard)
            });
        drop(state);
        drop(vault);
        let _ = done_tx.send(());
        let _ = self.control.user_acted(&item.agent_id, true);
        let Some((final_item, result_json)) = finalized? else {
            let j = self.control.journal.lock().unwrap();
            return j
                .user_queue_item(id)
                .ok_or_else(|| EngineError::bad("queued item not found"));
        };
        self.control
            .deliver_user_action_result(&final_item, result_json, "User script")?;
        Ok(final_item)
    }

    /// Answer an active interactive prompt from a running `user_script`.
    pub fn user_script_answer(
        &self,
        item_id: &str,
        prompt_id: &str,
        answer: UserScriptPromptAnswer,
    ) -> Result<(), EngineError> {
        self.control.check_owner()?;
        let pending = {
            let mut prompts = self.control.terminals.script_prompts.lock().unwrap();
            let Some(current) = prompts.get(item_id) else {
                return Err(EngineError::bad("no active prompt for this user_script"));
            };
            if current.request.prompt_id != prompt_id {
                return Err(EngineError::bad("prompt id does not match active prompt"));
            }
            validate_prompt_answer(&current.request, &answer)?;
            prompts.remove(item_id).unwrap()
        };
        self.control.emit(EngineEvent::UserScriptPromptClosed {
            item_id: pending.request.item_id,
            prompt_id: pending.request.prompt_id,
        });
        let _ = pending.answer_tx.send(answer);
        Ok(())
    }

    /// Return the active interactive prompt for a running `user_script`, if any.
    pub fn active_user_script_prompt(&self, item_id: &str) -> Option<UserScriptPromptRequest> {
        self.control
            .terminals
            .script_prompts
            .lock()
            .unwrap()
            .get(item_id)
            .map(|p| p.request.clone())
    }

    /// Return all currently active interactive `user_script` prompts.
    pub fn active_user_script_prompts(&self) -> Vec<UserScriptPromptRequest> {
        self.control
            .terminals
            .script_prompts
            .lock()
            .unwrap()
            .values()
            .map(|p| p.request.clone())
            .collect()
    }

    /// Cancel a currently running `user_script` (user abort mid-run).
    pub fn user_script_cancel(&self, id: &str) -> Result<(), EngineError> {
        self.control.check_owner()?;
        if let Some(pending) = self
            .control
            .terminals
            .script_prompts
            .lock()
            .unwrap()
            .remove(id)
        {
            let _ = pending.answer_tx.send(UserScriptPromptAnswer::Cancel);
            self.control.emit(EngineEvent::UserScriptPromptClosed {
                item_id: pending.request.item_id,
                prompt_id: pending.request.prompt_id,
            });
        }
        if let Some(token) = self.control.terminals.queue_cancels.lock().unwrap().get(id) {
            token.cancel();
            return Ok(());
        }
        Err(EngineError::bad("user_script is not running"))
    }
}
