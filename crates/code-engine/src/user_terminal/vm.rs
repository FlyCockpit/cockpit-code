//! Isolated Monty VM driver for `user_script`. Pure leaf module with zero
//! `Control`/`State` dependencies so VM suspension, sealed secret handling, and
//! `user.*` argument parsing stay decoupled from session lifecycle.

use super::secrets::{
    DualValue, ExtractBudget, MAX_FORMAT_ARGS_LIMIT, SecretVault, USER_SCRIPT_PRELUDE,
    ZeroizingValueGuard, extract_dual_value, extract_secret_id, make_secret_token,
    reject_if_secret,
};
use monty::{FunctionCall, MontyRun, RunProgress};
use monty_types::{
    CompileOptions, ExcType, ExtFunctionResult, MontyException, MontyObject, MontyUuid,
    NameLookupResult, ObjectRef, PrintWriter, PrintWriterCallback, ResourceLimits, ResourceTracker,
    unstable::{MontyNode, child, node},
};
use serde_json::Value;
use std::{
    borrow::Cow,
    collections::{BTreeMap, BTreeSet},
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio_util::sync::CancellationToken;

pub(super) const MAX_PROMPT_BYTES: usize = 8 * 1024;
pub(super) const MAX_CHOOSE_OPTIONS: usize = 200;
pub(super) const MAX_OPTION_BYTES: usize = 1024;
const MAX_STDOUT_BYTES: usize = 10 * 1024 * 1024;
const MAX_USER_PROMPTS: usize = 128;

#[derive(Clone)]
pub(super) struct HostFn {
    pub(super) name: String,
    pub(super) description: String,
}

pub(super) enum UserCall {
    Secret {
        prompt: String,
    },
    Text {
        prompt: String,
        default: Option<String>,
    },
    Confirm {
        prompt: String,
    },
    Choose {
        prompt: String,
        options: Vec<String>,
        multiple: bool,
        allow_custom: bool,
    },
}

pub(super) enum Step {
    UserPrompt(UserCall),
    ToolCall { tool: String, args: DualValue },
    Complete(Result<Value, String>),
}

struct Printer<'a> {
    output: &'a mut String,
    cancel: &'a CancellationToken,
}

impl PrintWriterCallback for Printer<'_> {
    fn stdout_write(&mut self, value: Cow<'_, str>) -> Result<(), MontyException> {
        self.poll_flush()?;
        if self.output.len() + value.len() > MAX_STDOUT_BYTES {
            return Err(MontyException::new(
                ExcType::RuntimeError,
                Some("script print output exceeds 10 MiB".into()),
            ));
        }
        self.output.push_str(&value);
        Ok(())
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

#[derive(Default)]
struct Namespace {
    function: Option<HostFn>,
    children: BTreeMap<String, Namespace>,
}

impl Namespace {
    fn object(self, name: &str, callable: &mut BTreeMap<MontyUuid, String>) -> MontyObject {
        if self.children.is_empty()
            && let Some(f) = self.function
        {
            return MontyObject::function(f.name, Some(f.description));
        }
        let mut attrs = self
            .children
            .into_iter()
            .map(|(n, child)| {
                let object = child.object(&n, callable);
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

pub(super) fn monty_value(value: Value) -> MontyObject {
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

pub(super) struct UserScriptVm {
    pending: Option<FunctionCall>,
    cancel: CancellationToken,
    callable: BTreeMap<MontyUuid, String>,
    vault: Arc<Mutex<SecretVault>>,
    remaining_tool_calls: usize,
    remaining_user_prompts: usize,
    last_secret_tool_err: Option<String>,
}

impl UserScriptVm {
    pub(super) fn start(
        hosts: Vec<HostFn>,
        code: &str,
        cpu_secs: u64,
        max_calls: usize,
        cancel: CancellationToken,
        vault: Arc<Mutex<SecretVault>>,
        stdout: &mut String,
    ) -> Result<(Self, Step), String> {
        let mut vm = Self {
            pending: None,
            cancel,
            callable: BTreeMap::new(),
            vault,
            remaining_tool_calls: max_calls,
            remaining_user_prompts: MAX_USER_PROMPTS,
            last_secret_tool_err: None,
        };
        let mut root = Namespace::default();
        for f in hosts {
            let mut node = &mut root;
            for part in f.name.split('.') {
                node = node.children.entry(part.into()).or_default();
            }
            node.function = Some(f);
        }
        let mut names = vec![];
        let mut values = vec![];
        for (name, node) in root.children {
            values.push(node.object(&name, &mut vm.callable));
            names.push(name);
        }
        let full_code = format!("{USER_SCRIPT_PRELUDE}\n{code}");
        let runner = MontyRun::new(
            full_code,
            "user_script.py",
            names,
            CompileOptions::default(),
        )
        .map_err(|e| vm.collapse_if_secret(&e.to_string()))?;
        let limits = ResourceLimits::default()
            .max_feed_duration(Duration::from_secs(cpu_secs.max(1)))
            .max_turn_duration(Duration::from_secs(cpu_secs.max(1)));
        let mut printer = Printer {
            output: stdout,
            cancel: &vm.cancel,
        };
        let progress = runner
            .start(
                values,
                ResourceTracker::new(limits),
                PrintWriter::Callback(&mut printer),
            )
            .map_err(|e| vm.collapse_if_secret(&e.to_string()))?;
        let step = vm.drive(progress, stdout)?;
        Ok((vm, step))
    }

    pub(super) fn resume_object(
        &mut self,
        result: ExtFunctionResult,
        secret_tool_err: Option<String>,
        stdout: &mut String,
    ) -> Result<Step, String> {
        let call = self
            .pending
            .take()
            .ok_or_else(|| "user_script is not suspended".to_owned())?;
        self.last_secret_tool_err = secret_tool_err;
        let mut printer = Printer {
            output: stdout,
            cancel: &self.cancel,
        };
        let progress = call
            .resume(result, PrintWriter::Callback(&mut printer))
            .map_err(|e| self.collapse_if_secret(&e.to_string()))?;
        self.last_secret_tool_err = None;
        self.drive(progress, stdout)
    }

    /// Whole-message collapse for VM exceptions. Once any secret has been acquired,
    /// return `[secret]` uniformly independent of exception text BOTH before and after
    /// secret dispatch — preserving ONLY an unhandled error returned directly by a
    /// `had_secret` tool call (already redacted). Eliminates single-run and cross-run
    /// script-constructed exception comparison oracles.
    fn collapse_if_secret(&self, text: &str) -> String {
        let guard = self.vault.lock().unwrap();
        if guard.has_secrets() {
            if let Some(tool_err) = &self.last_secret_tool_err
                && !tool_err.is_empty()
                && text.contains(tool_err.as_str())
            {
                return tool_err.clone();
            }
            return super::secrets::REDACTED.to_owned();
        }
        text.to_owned()
    }

    fn drive(&mut self, mut progress: RunProgress, stdout: &mut String) -> Result<Step, String> {
        loop {
            match progress {
                RunProgress::Complete(value) => {
                    let res = {
                        let vault = self.vault.lock().unwrap();
                        let mut reject_budget = ExtractBudget::new();
                        if let Err(err) = reject_if_secret(
                            value.as_ref(),
                            &vault,
                            0,
                            &mut reject_budget,
                            &self.cancel,
                        ) {
                            Err(err)
                        } else {
                            let mut budget = ExtractBudget::new();
                            extract_dual_value(value.as_ref(), &vault, 0, &mut budget, &self.cancel)
                                .map(|mut d| std::mem::take(&mut d.redacted))
                        }
                    };
                    return Ok(Step::Complete(res.map_err(|e| self.collapse_if_secret(&e))));
                }
                RunProgress::FunctionCall(call) => {
                    let mut tool = call.function_name.clone();
                    if tool == "__call__"
                        && let Some(name) = call.object_id.and_then(|id| self.callable.get(&id))
                    {
                        tool = name.clone();
                    }
                    if tool == "dir" {
                        let mut printer = Printer {
                            output: stdout,
                            cancel: &self.cancel,
                        };
                        progress = call
                            .resume(
                                ExtFunctionResult::Error(MontyException::new(
                                    ExcType::NameError,
                                    Some("dir() is unavailable in script; use tools.list() or tools.search(query='...')".into()),
                                )),
                                PrintWriter::Callback(&mut printer),
                            )
                            .map_err(|e| self.collapse_if_secret(&e.to_string()))?;
                        continue;
                    }
                    if let Some(method) = tool.strip_prefix("__cockpit_user__.") {
                        if method == "format_secret" {
                            let res = self.handle_format_secret(&call);
                            // Static error messages from format_secret never contain secret bytes;
                            // do not run vault.redact_str on them (prevents error-message oracle).
                            let ext = match res {
                                Ok(id) => ExtFunctionResult::Return(make_secret_token(id)),
                                Err(msg) => ExtFunctionResult::Error(MontyException::new(
                                    ExcType::ValueError,
                                    Some(msg),
                                )),
                            };
                            let mut printer = Printer {
                                output: stdout,
                                cancel: &self.cancel,
                            };
                            progress = call
                                .resume(ext, PrintWriter::Callback(&mut printer))
                                .map_err(|e| self.collapse_if_secret(&e.to_string()))?;
                            continue;
                        }
                        if self.remaining_user_prompts == 0 {
                            return Err("user prompt limit exceeded for this user_script".into());
                        }
                        self.remaining_user_prompts -= 1;
                        let user_call = match self.parse_user_call(method, &call) {
                            Ok(uc) => uc,
                            Err(msg) => {
                                let mut printer = Printer {
                                    output: stdout,
                                    cancel: &self.cancel,
                                };
                                progress = call
                                    .resume(
                                        ExtFunctionResult::Error(MontyException::new(
                                            ExcType::ValueError,
                                            Some(msg),
                                        )),
                                        PrintWriter::Callback(&mut printer),
                                    )
                                    .map_err(|e| self.collapse_if_secret(&e.to_string()))?;
                                continue;
                            }
                        };
                        self.pending = Some(call);
                        return Ok(Step::UserPrompt(user_call));
                    }
                    if self.remaining_tool_calls == 0 {
                        return Err("script host-call limit exceeded".into());
                    }
                    self.remaining_tool_calls -= 1;
                    let dual = self
                        .extract_tool_args(&tool, &call)
                        .map_err(|e| self.collapse_if_secret(&e))?;
                    self.pending = Some(call);
                    return Ok(Step::ToolCall { tool, args: dual });
                }
                RunProgress::NameLookup(lookup) => {
                    let result = if lookup.object_id().is_none() && lookup.name == "dir" {
                        NameLookupResult::Error(MontyException::new(
                            ExcType::NameError,
                            Some("dir() is unavailable in script; use tools.list() or tools.search(query='...')".into()),
                        ))
                    } else {
                        NameLookupResult::Undefined
                    };
                    let mut printer = Printer {
                        output: stdout,
                        cancel: &self.cancel,
                    };
                    progress = lookup
                        .resume(result, PrintWriter::Callback(&mut printer))
                        .map_err(|e| self.collapse_if_secret(&e.to_string()))?;
                }
                RunProgress::OsCall(call) => {
                    let mut printer = Printer {
                        output: stdout,
                        cancel: &self.cancel,
                    };
                    progress = call
                        .resume(
                            ExtFunctionResult::Error(MontyException::new(
                                ExcType::RuntimeError,
                                Some("script OS access requires builtin tools such as read(path=...) or shell(command=...)".into()),
                            )),
                            PrintWriter::Callback(&mut printer),
                        )
                        .map_err(|e| self.collapse_if_secret(&e.to_string()))?;
                }
                RunProgress::ResolveFutures(_) => {
                    return Err("pending futures unsupported; use sequential host calls".into());
                }
            }
        }
    }

    fn handle_format_secret(&self, call: &FunctionCall) -> Result<MontyUuid, String> {
        let mut vault = self.vault.lock().unwrap();
        let mut template_ref = None;
        let mut args_ref = None;
        let mut kwargs_ref = None;
        for (k, v) in call.args.kwargs() {
            match k.as_str() {
                Some("template") => template_ref = Some(v),
                Some("args") => args_ref = Some(v),
                Some("kwargs") => kwargs_ref = Some(v),
                _ => return Err("unexpected argument to user.format_secret".into()),
            }
        }
        let template_obj =
            template_ref.ok_or_else(|| "user.format_secret requires template".to_owned())?;
        let mut check_budget = ExtractBudget::new();
        reject_if_secret(template_obj, &vault, 0, &mut check_budget, &self.cancel)?;
        let template = template_obj
            .as_str()
            .ok_or_else(|| "user.format_secret template must be a string".to_owned())?;
        // Inspect borrowed `MontyNode` slices BEFORE allocating any `Vec` so `[0] * 10_000_000`
        // is rejected immediately without materializing millions of `ObjectRef` entries.
        let pos_ids: &[monty_types::unstable::NodeId] = match args_ref {
            Some(obj) => match node(obj) {
                MontyNode::List(ids) | MontyNode::Tuple(ids) => ids,
                _ => return Err("user.format_secret args must be a list".to_owned()),
            },
            None => &[],
        };
        let kw_pairs: &[(monty_types::unstable::NodeId, monty_types::unstable::NodeId)] =
            match kwargs_ref {
                Some(obj) => match node(obj) {
                    MontyNode::Dict(pairs) => pairs,
                    _ => return Err("user.format_secret kwargs must be a dict".to_owned()),
                },
                None => &[],
            };
        if pos_ids.len().saturating_add(kw_pairs.len()) > MAX_FORMAT_ARGS_LIMIT {
            return Err("user.format_secret argument limit exceeded".into());
        }
        let pos_args: Vec<ObjectRef<'_>> = match args_ref {
            Some(obj) => pos_ids.iter().map(|id| child(obj, *id)).collect(),
            None => vec![],
        };
        let mut kw_args: Vec<(&str, ObjectRef<'_>)> = Vec::with_capacity(kw_pairs.len());
        if let Some(obj) = kwargs_ref {
            for (k_id, v_id) in kw_pairs {
                let k = child(obj, *k_id);
                let v = child(obj, *v_id);
                reject_if_secret(k, &vault, 0, &mut check_budget, &self.cancel)?;
                let key = k
                    .as_str()
                    .ok_or_else(|| "user.format_secret keyword names must be strings".to_owned())?;
                kw_args.push((key, v));
            }
        }
        vault.format_secret(template, &pos_args, &kw_args, &self.cancel)
    }

    fn parse_user_call(&self, method: &str, call: &FunctionCall) -> Result<UserCall, String> {
        let vault = self.vault.lock().unwrap();
        let mut check_budget = ExtractBudget::new();
        for (_, v) in call.args.kwargs() {
            reject_if_secret(v, &vault, 0, &mut check_budget, &self.cancel)?;
        }
        for v in call.args.args() {
            reject_if_secret(v, &vault, 0, &mut check_budget, &self.cancel)?;
        }
        let mut map = BTreeMap::new();
        let mut budget = ExtractBudget::new();
        for (k, v) in call.args.kwargs() {
            let key = k
                .as_str()
                .ok_or_else(|| "keyword argument name must be a string".to_owned())?;
            let mut dual = extract_dual_value(v, &vault, 0, &mut budget, &self.cancel)?;
            map.insert(key.to_owned(), std::mem::take(&mut dual.redacted));
        }
        let prompt = map
            .get("prompt")
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty() && s.len() <= MAX_PROMPT_BYTES)
            .ok_or_else(|| format!("user.{method} requires a non-empty string prompt (<= 8 KiB)"))?
            .to_owned();
        match method {
            "secret" => Ok(UserCall::Secret { prompt }),
            "text" => {
                let default = match map.get("default") {
                    None | Some(Value::Null) => None,
                    Some(Value::String(s)) if s.len() <= MAX_PROMPT_BYTES => Some(s.clone()),
                    _ => return Err("user.text default must be a string or None".into()),
                };
                Ok(UserCall::Text { prompt, default })
            }
            "confirm" => Ok(UserCall::Confirm { prompt }),
            "choose" => {
                let options_val =
                    map.get("options")
                        .and_then(Value::as_array)
                        .ok_or_else(|| {
                            "user.choose requires a non-empty list of string options".to_owned()
                        })?;
                if options_val.is_empty() || options_val.len() > MAX_CHOOSE_OPTIONS {
                    return Err(format!(
                        "user.choose options must have 1..={MAX_CHOOSE_OPTIONS} entries"
                    ));
                }
                let mut options = Vec::with_capacity(options_val.len());
                for item in options_val {
                    let s = item
                        .as_str()
                        .filter(|s| !s.is_empty() && s.len() <= MAX_OPTION_BYTES)
                        .ok_or_else(|| {
                            "each user.choose option must be a non-empty string (<= 1 KiB)"
                                .to_owned()
                        })?;
                    options.push(s.to_owned());
                }
                let multiple = match map.get("multiple") {
                    None | Some(Value::Null) => false,
                    Some(Value::Bool(b)) => *b,
                    _ => return Err("user.choose multiple must be a bool".into()),
                };
                let allow_custom = match map.get("allow_custom") {
                    None | Some(Value::Null) => false,
                    Some(Value::Bool(b)) => *b,
                    _ => return Err("user.choose allow_custom must be a bool".into()),
                };
                Ok(UserCall::Choose {
                    prompt,
                    options,
                    multiple,
                    allow_custom,
                })
            }
            _ => Err(format!("unknown user helper: user.{method}")),
        }
    }

    fn extract_tool_args(&self, tool: &str, call: &FunctionCall) -> Result<DualValue, String> {
        let vault = self.vault.lock().unwrap();
        let mut budget = ExtractBudget::new();
        let mut redacted = serde_json::Map::new();
        let mut resolved_guard = ZeroizingValueGuard::new_object();
        let mut secret_keys = BTreeSet::new();
        for (k, v) in call.args.kwargs() {
            if extract_secret_id(k, &vault).is_some() {
                return Err("secret handles cannot be used as keyword names".into());
            }
            let key = k
                .as_str()
                .ok_or_else(|| "keyword name must be a string".to_owned())?;
            let mut dv = extract_dual_value(v, &vault, 0, &mut budget, &self.cancel)?;
            if dv.has_secret {
                resolved_guard.has_secret = true;
                secret_keys.insert(key.to_owned());
            }
            redacted.insert(key.to_owned(), std::mem::take(&mut dv.redacted));
            resolved_guard
                .value
                .as_object_mut()
                .unwrap()
                .insert(key.to_owned(), std::mem::take(&mut dv.resolved));
            dv.has_secret = false;
        }
        let mut pos_redacted = vec![];
        let mut pos_resolved_guard = ZeroizingValueGuard::new_array(0);
        let mut pos_has_secret = vec![];
        for v in call.args.args() {
            let mut dv = extract_dual_value(v, &vault, 0, &mut budget, &self.cancel)?;
            pos_resolved_guard.has_secret |= dv.has_secret;
            pos_has_secret.push(dv.has_secret);
            pos_redacted.push(std::mem::take(&mut dv.redacted));
            pos_resolved_guard
                .value
                .as_array_mut()
                .unwrap()
                .push(std::mem::take(&mut dv.resolved));
            dv.has_secret = false;
        }
        let pos_len = pos_resolved_guard.value.as_array().unwrap().len();
        if pos_len > 0 {
            let keys: &[&str] = match tool {
                "tools.list" => &[],
                "tools.search" | "mcp.search" => &["query"],
                "tools.describe" | "mcp.describe" => &["name"],
                "store" => &["key", "value"],
                "load" => &["key"],
                _ => return Err(format!("{tool} requires keyword arguments")),
            };
            if pos_len > keys.len() {
                return Err(format!(
                    "{tool} takes at most {} positional arguments",
                    keys.len()
                ));
            }
            // Preflight duplicate keys BEFORE disarming `pos_resolved_guard` so any error
            // drops resolved secret values through `ZeroizingValueGuard::drop`.
            {
                let res_map = resolved_guard.value.as_object().unwrap();
                for key in keys.iter().take(pos_len) {
                    if res_map.contains_key(*key) {
                        return Err(format!("{tool} received {key} twice"));
                    }
                }
            }
            let pos_resolved = match pos_resolved_guard.take_inner() {
                Value::Array(arr) => arr,
                _ => unreachable!(),
            };
            resolved_guard.has_secret |= pos_has_secret.iter().any(|&b| b);
            let res_map = resolved_guard.value.as_object_mut().unwrap();
            for (((key, r_val), s_val), sec) in keys
                .iter()
                .zip(pos_redacted)
                .zip(pos_resolved)
                .zip(pos_has_secret)
            {
                if sec {
                    secret_keys.insert((*key).into());
                }
                redacted.insert((*key).into(), r_val);
                res_map.insert((*key).into(), s_val);
            }
        }
        let has_secret = resolved_guard.has_secret;
        Ok(DualValue {
            redacted: Value::Object(redacted),
            resolved: resolved_guard.take_inner(),
            has_secret,
            secret_keys,
        })
    }
}
