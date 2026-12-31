//! Non-blocking startup capability probe & persistent per-harness cache.
//!
//! Checks whether each enabled harness is installed and logged in, and which
//! models it offers (`agy`/`grok`/`opencode`/`claude`/`copilot`/custom via ACP
//! `initialize` + `session/new`, `codex` via `app-server` `model/list`).
//! Never sends a user prompt, never downloads adapters silently, enforces strict
//! per-harness timeouts with full process-group teardown, and caches results
//! with timestamps in `<cache_dir>/harnesses-capabilities.json`.

use crate::{
    acp_client::parse::{parse_initialize_result_for_plan, parse_new_session_result},
    adapter::{AdapterManager, claude_adapter_for_host},
    codex_client::protocol::initialize_params,
    process::HarnessProcess,
    spec::{
        ExecutableLookupError, HarnessTransport, LaunchPlan, apply_configured_env,
        build_claude_launch_plan, build_custom_acp_launch_plan, build_native_launch_plan,
        default_binary_name, resolve_executable, resolve_explicit_binary,
        session_new_meta_with_options,
    },
    types::{HarnessError, MAX_UNTRUSTED_TEXT_BYTES, Result, clip_untrusted_text},
};
use code_acp::codec::LineReader;
use code_config::{HarnessKind, ResolvedHarnessConfig};
use code_engine::harness_api::{ExternalHarnessCapability, ExternalHarnessModelInfo};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    fs,
    io::Write,
    path::{Path, PathBuf},
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tokio_util::sync::CancellationToken;

/// Default fresh TTL (seconds) before cached harness probe entries are refreshed
/// automatically in the background.
pub const DEFAULT_PROBE_TTL_SECS: u64 = 300;

/// Default hard deadline for probing a single harness process.
pub const DEFAULT_PROBE_TIMEOUT: Duration = Duration::from_secs(10);

/// Maximum unsolicited frames skipped while waiting for a JSON-RPC reply during probe.
const MAX_PROBE_FRAMES: usize = 256;

/// Maximum number of models retained per harness from a probe response.
const MAX_PROBED_MODELS: usize = 256;

/// Maximum length of short untrusted metadata fields (model IDs, names, versions).
const MAX_PROBE_FIELD_BYTES: usize = 256;

fn is_fresh(
    record: &ExternalHarnessCapability,
    now_unix: u64,
    ttl_secs: u64,
    fingerprint: &str,
) -> bool {
    record.config_fingerprint == fingerprint
        && now_unix.saturating_sub(record.checked_at_unix) < ttl_secs
}

/// Persistent on-disk cache document (`<cache_dir>/harnesses-capabilities.json`).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HarnessProbeCache {
    #[serde(default = "cache_schema_version")]
    pub version: u32,
    #[serde(default)]
    entries: BTreeMap<String, ExternalHarnessCapability>,
}

fn cache_schema_version() -> u32 {
    1
}

impl HarnessProbeCache {
    pub fn cache_path(cache_dir: &Path) -> PathBuf {
        cache_dir.join("harnesses-capabilities.json")
    }

    pub fn load(cache_dir: &Path) -> Self {
        let path = Self::cache_path(cache_dir);
        let Ok(raw) = fs::read_to_string(&path) else {
            return Self {
                version: 1,
                entries: BTreeMap::new(),
            };
        };
        serde_json::from_str::<Self>(&raw).unwrap_or_else(|_| Self {
            version: 1,
            entries: BTreeMap::new(),
        })
    }

    pub fn save(&self, cache_dir: &Path) -> std::io::Result<()> {
        fs::create_dir_all(cache_dir)?;
        let path = Self::cache_path(cache_dir);
        let tmp = cache_dir.join(format!(
            ".harnesses-capabilities.{}.tmp",
            uuid::Uuid::new_v4()
        ));
        let bytes = serde_json::to_vec_pretty(self)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
        let mut f = fs::File::create(&tmp)?;
        let res = (|| -> std::io::Result<()> {
            f.write_all(&bytes)?;
            f.sync_all()?;
            drop(f);
            fs::rename(&tmp, &path)
        })();
        if res.is_err() {
            let _ = fs::remove_file(&tmp);
        }
        res
    }

    pub fn upsert(&mut self, record: ExternalHarnessCapability) {
        self.entries.insert(record.harness.clone(), record);
    }

    pub fn get(&self, name: &str) -> Option<&ExternalHarnessCapability> {
        self.entries.get(&name.trim().to_ascii_lowercase())
    }

    pub fn iter(&self) -> impl Iterator<Item = (&str, &ExternalHarnessCapability)> {
        self.entries.iter().map(|(k, v)| (k.as_str(), v))
    }

    pub fn into_iter_records(self) -> impl Iterator<Item = (String, ExternalHarnessCapability)> {
        self.entries.into_iter()
    }

    /// Atomically load, mutate, and save the shared probe cache file under both
    /// an in-process mutex and a cross-process advisory file lock so concurrent
    /// sessions and probe tasks never clobber newer entries.
    pub fn update_locked<F>(cache_dir: &Path, mutate: F) -> std::io::Result<Self>
    where
        F: FnOnce(&mut Self),
    {
        static IN_PROCESS_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
        let _mem_guard = IN_PROCESS_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        fs::create_dir_all(cache_dir)?;
        let lock_path = cache_dir.join(".harnesses-capabilities.lock");
        let lock_file = fs::OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(&lock_path)?;
        #[cfg(unix)]
        {
            use std::os::unix::io::AsRawFd;
            loop {
                let rc = unsafe { libc::flock(lock_file.as_raw_fd(), libc::LOCK_EX) };
                if rc == 0 {
                    break;
                }
                let err = std::io::Error::last_os_error();
                if err.kind() != std::io::ErrorKind::Interrupted {
                    return Err(err);
                }
            }
        }
        #[cfg(windows)]
        lock_file.lock()?;
        let mut cache = Self::load(cache_dir);
        mutate(&mut cache);
        let save_res = cache.save(cache_dir);
        #[cfg(unix)]
        {
            use std::os::unix::io::AsRawFd;
            unsafe {
                libc::flock(lock_file.as_raw_fd(), libc::LOCK_UN);
            }
        }
        drop(lock_file);
        save_res?;
        Ok(cache)
    }
}

pub fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Stable fingerprint of a harness's launch-relevant config so changing its
/// binary/command/args/env/registry/models invalidates cached probe results immediately.
pub fn config_fingerprint(cfg: &ResolvedHarnessConfig) -> String {
    let env_digest = {
        let mut h = Sha256::new();
        for (k, v) in cfg.env() {
            h.update(k.as_bytes());
            h.update(b"=");
            h.update(v.as_bytes());
            h.update(b"\0");
        }
        let d = h.finalize();
        let mut s = String::with_capacity(64);
        for b in d {
            use std::fmt::Write;
            let _ = write!(&mut s, "{b:02x}");
        }
        s
    };
    let payload = json!({
        "name": cfg.name(),
        "path": cfg.path().map(|p| p.to_string_lossy().into_owned()),
        "adapterPath": cfg.adapter_path().map(|p| p.to_string_lossy().into_owned()),
        "command": cfg.command(),
        "args": cfg.args(),
        "envHash": env_digest,
        "registry": cfg.registry(),
        "models": cfg.models(),
        "midTurnSteer": cfg.mid_turn_steer(),
        "askPermissionOption": cfg.ask_permission_option(),
    });
    let digest = Sha256::digest(payload.to_string().as_bytes());
    let mut out = String::with_capacity(16);
    for b in &digest[..8] {
        use std::fmt::Write;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

/// Resolve a non-interactive probe launch plan (never downloads adapters or
/// runs `npx` silently).
///
/// Returns [`HarnessError::BinaryNotFound`] only when the harness binary itself
/// is genuinely absent. Actionable launch-plan failures (artifact checksum
/// mismatch, installed Claude CLI without an available adapter, non-executable
/// explicit binary path, etc.) return non-`BinaryNotFound` error variants so
/// callers still surface them as installed-harness failures.
pub fn resolve_probe_plan(cfg: &ResolvedHarnessConfig, data_dir: &Path) -> Result<LaunchPlan> {
    match cfg.kind() {
        None => {
            crate::verify_managed_custom_artifact(data_dir, cfg)?;
            build_custom_acp_launch_plan(cfg)
        }
        Some(HarnessKind::Copilot) => {
            if let Some(explicit) = cfg.path() {
                let bin = resolve_explicit_binary(
                    explicit,
                    default_binary_name(HarnessKind::Copilot),
                    "harnesses.copilot.path",
                )?;
                return Ok(build_native_launch_plan(cfg, bin));
            }
            if let Ok(bin) = resolve_executable(None, default_binary_name(HarnessKind::Copilot)) {
                return Ok(build_native_launch_plan(cfg, bin));
            }
            if let Some(adapter_path) = cfg.adapter_path() {
                let bin = resolve_explicit_binary(
                    adapter_path,
                    default_binary_name(HarnessKind::Copilot),
                    "harnesses.copilot.adapterPath",
                )?;
                return Ok(build_native_launch_plan(cfg, bin));
            }
            Err(HarnessError::BinaryNotFound(
                "'copilot' not found on PATH (or configured harnesses.copilot.path / adapterPath)"
                    .into(),
            ))
        }
        Some(HarnessKind::Claude) => {
            let claude_bin = if let Some(explicit) = cfg.path() {
                resolve_explicit_binary(
                    explicit,
                    default_binary_name(HarnessKind::Claude),
                    "harnesses.claude.path",
                )?
            } else {
                resolve_executable(None, default_binary_name(HarnessKind::Claude)).map_err(
                    |_| HarnessError::BinaryNotFound("'claude' not found on PATH".into()),
                )?
            };
            // Claude CLI is installed (`claude_bin` resolved). Only use an already-installed
            // adapter override or managed binary during background probe; any adapter failure
            // below is an actionable installed-harness error, not "not installed".
            let adapter_bin = if let Some(explicit) = cfg.adapter_path() {
                match resolve_executable(Some(explicit), "claude-agent-acp") {
                    Ok(bin) => bin,
                    Err(ExecutableLookupError::NotFound) => {
                        return Err(HarnessError::AdapterUnavailable(format!(
                            "configured harnesses.claude.adapterPath '{}' not found",
                            explicit.display()
                        )));
                    }
                    Err(ExecutableLookupError::NotExecutable(detail)) => {
                        return Err(HarnessError::Startup(format!(
                            "configured harnesses.claude.adapterPath {detail}"
                        )));
                    }
                }
            } else if let Some(artifact) = claude_adapter_for_host() {
                let mgr = AdapterManager::new(data_dir.to_path_buf())?;
                let candidate = mgr.binary_path(&artifact);
                match resolve_executable(Some(&candidate), artifact.binary_name()) {
                    Ok(bin) => bin,
                    Err(ExecutableLookupError::NotFound) => {
                        return Err(HarnessError::AdapterUnavailable(format!(
                            "claude-agent-acp v{} not yet installed (will prompt on first use)",
                            artifact.version()
                        )));
                    }
                    Err(ExecutableLookupError::NotExecutable(detail)) => {
                        return Err(HarnessError::Startup(format!(
                            "managed claude-agent-acp adapter {detail}"
                        )));
                    }
                }
            } else {
                return Err(HarnessError::AdapterUnavailable(
                    "no prebuilt claude-agent-acp adapter for this platform".into(),
                ));
            };
            Ok(apply_configured_env(
                build_claude_launch_plan(adapter_bin, Vec::new(), Some(claude_bin.as_path())),
                cfg.env(),
            ))
        }
        Some(kind) => {
            let bin = if let Some(explicit) = cfg.path() {
                resolve_explicit_binary(
                    explicit,
                    default_binary_name(kind),
                    &format!("harnesses.{kind}.path"),
                )?
            } else {
                resolve_executable(None, default_binary_name(kind)).map_err(|_| {
                    HarnessError::BinaryNotFound(format!(
                        "'{}' not found on PATH (or configured harnesses.{}.path)",
                        default_binary_name(kind),
                        kind
                    ))
                })?
            };
            Ok(build_native_launch_plan(cfg, bin))
        }
    }
}

/// Probe one harness (installed, logged in, and available models) with a hard
/// timeout and guaranteed child process-group teardown.
pub async fn probe_harness(
    cfg: &ResolvedHarnessConfig,
    data_dir: &Path,
    cwd: &Path,
    timeout: Duration,
    cancel: &CancellationToken,
) -> ExternalHarnessCapability {
    let now = now_unix_secs();
    let fp = config_fingerprint(cfg);
    let plan = match resolve_probe_plan(cfg, data_dir) {
        Ok(plan) => plan,
        Err(err) => {
            let mut rec = ExternalHarnessCapability {
                harness: cfg.name().to_owned(),
                checked_at_unix: now,
                installed: !matches!(err, HarnessError::BinaryNotFound(_)),
                logged_in: false,
                models: Vec::new(),
                default_model: None,
                agent_name: None,
                agent_version: None,
                steer_mode: None,
                error: Some(err.to_string()),
                config_fingerprint: fp,
            };
            merge_static_models(&mut rec, cfg.models());
            return rec;
        }
    };
    probe_with_plan(&plan, cfg.models(), cwd, timeout, &fp, cancel).await
}

/// Probe a harness using an explicit [`LaunchPlan`] (also used directly in tests).
pub async fn probe_with_plan(
    plan: &LaunchPlan,
    static_models: &[String],
    cwd: &Path,
    timeout: Duration,
    fingerprint: &str,
    cancel: &CancellationToken,
) -> ExternalHarnessCapability {
    let now = now_unix_secs();
    let harness_name = plan.name().to_owned();
    let plan_owned = plan.clone();
    let cwd_owned = cwd.to_path_buf();
    let static_owned = static_models.to_vec();
    let fp_owned = fingerprint.to_owned();

    // Run blocking stdio handshake on a dedicated thread so a hanging/hostile
    // subprocess can be forcibly killed on timeout/cancellation without leaking
    // tokio worker threads.
    let (done_tx, done_rx) = tokio::sync::oneshot::channel::<ExternalHarnessCapability>();
    let killer_slot: std::sync::Arc<std::sync::Mutex<ProbeProcessSlot>> =
        std::sync::Arc::new(std::sync::Mutex::new(ProbeProcessSlot::default()));
    let killer_for_thread = std::sync::Arc::clone(&killer_slot);

    let spawn_res = std::thread::Builder::new()
        .name(format!("harness-probe-{harness_name}"))
        .spawn(move || {
            let rec = run_blocking_probe(
                &plan_owned,
                &static_owned,
                &cwd_owned,
                now,
                &fp_owned,
                &killer_for_thread,
            );
            let _ = done_tx.send(rec);
        });

    if let Err(err) = spawn_res {
        let mut rec = ExternalHarnessCapability {
            harness: harness_name,
            checked_at_unix: now,
            installed: true,
            logged_in: false,
            error: Some(format!("failed to spawn probe thread: {err}")),
            config_fingerprint: fingerprint.to_owned(),
            ..ExternalHarnessCapability::default()
        };
        merge_static_models(&mut rec, static_models);
        return rec;
    }

    let result = tokio::select! {
        biased;
        _ = cancel.cancelled() => {
            kill_probe_process(&killer_slot).await;
            Err("probe cancelled".to_owned())
        }
        res = tokio::time::timeout(timeout, done_rx) => match res {
            Ok(Ok(rec)) => Ok(rec),
            Ok(Err(_)) => Err("probe worker exited unexpectedly".to_owned()),
            Err(_) => {
                kill_probe_process(&killer_slot).await;
                Err(format!("probe timed out after {}s", timeout.as_secs()))
            }
        }
    };

    match result {
        Ok(rec) => rec,
        Err(reason) => {
            let mut rec = ExternalHarnessCapability {
                harness: plan.name().to_owned(),
                checked_at_unix: now,
                installed: true,
                logged_in: false,
                error: Some(reason),
                config_fingerprint: fingerprint.to_owned(),
                ..ExternalHarnessCapability::default()
            };
            merge_static_models(&mut rec, static_models);
            rec
        }
    }
}

#[derive(Default)]
struct ProbeProcessSlot {
    cancelled: bool,
    proc: Option<HarnessProcess>,
}

async fn kill_probe_process(slot: &std::sync::Arc<std::sync::Mutex<ProbeProcessSlot>>) {
    let proc = {
        let mut guard = slot.lock().unwrap_or_else(|e| e.into_inner());
        guard.cancelled = true;
        guard.proc.take()
    };
    if let Some(mut p) = proc {
        let _ = tokio::time::timeout(
            Duration::from_millis(500),
            tokio::task::spawn_blocking(move || {
                p.kill_now_bounded(Duration::from_millis(250));
            }),
        )
        .await;
    }
}

fn run_blocking_probe(
    plan: &LaunchPlan,
    static_models: &[String],
    cwd: &Path,
    now: u64,
    fingerprint: &str,
    proc_slot: &std::sync::Arc<std::sync::Mutex<ProbeProcessSlot>>,
) -> ExternalHarnessCapability {
    let mut rec = ExternalHarnessCapability {
        harness: plan.name().to_owned(),
        checked_at_unix: now,
        installed: true,
        logged_in: false,
        config_fingerprint: fingerprint.to_owned(),
        ..ExternalHarnessCapability::default()
    };

    if proc_slot
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .cancelled
    {
        rec.error = Some("probe cancelled".to_owned());
        merge_static_models(&mut rec, static_models);
        return rec;
    }

    let (mut process, io) = match HarnessProcess::spawn(plan, cwd, &[], None) {
        Ok(pair) => pair,
        Err(err) => {
            rec.installed = !matches!(err, HarnessError::BinaryNotFound(_));
            rec.error = Some(err.to_string());
            merge_static_models(&mut rec, static_models);
            return rec;
        }
    };
    {
        let mut guard = proc_slot.lock().unwrap_or_else(|e| e.into_inner());
        if guard.cancelled {
            drop(guard);
            drop(io);
            process.kill_now_bounded(Duration::from_millis(250));
            rec.error = Some("probe cancelled".to_owned());
            merge_static_models(&mut rec, static_models);
            return rec;
        }
        guard.proc = Some(process);
    }

    let (mut stdin, stdout) = io.into_parts();
    let mut reader = LineReader::with_client_limits(stdout);

    let probe_err = match plan.transport() {
        HarnessTransport::CodexAppServer => {
            probe_codex_stdio(plan, &mut stdin, &mut reader, &mut rec)
        }
        HarnessTransport::Acp => probe_acp_stdio(plan, cwd, &mut stdin, &mut reader, &mut rec),
    };

    drop(stdin);
    drop(reader);
    let stderr_tail = {
        let proc = proc_slot
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .proc
            .take();
        if let Some(mut p) = proc {
            p.kill_now_bounded(Duration::from_millis(250));
            p.stderr_tail()
        } else {
            String::new()
        }
    };

    if let Err(err) = probe_err {
        let mut msg = err;
        if !stderr_tail.trim().is_empty() && !msg.contains("stderr:") {
            let tail = clip_untrusted_text(stderr_tail.trim(), 512);
            msg = format!("{msg} (stderr: {tail})");
        }
        rec.error = Some(msg);
    }

    merge_static_models(&mut rec, static_models);
    sanitize_probe_record(&mut rec);
    if rec.default_model.is_none() {
        rec.default_model = rec
            .models
            .iter()
            .find(|m| m.is_default)
            .or_else(|| rec.models.first())
            .map(|m| m.id.clone());
    }
    rec
}

fn send_json_line(
    stdin: &mut std::process::ChildStdin,
    value: &Value,
) -> std::result::Result<(), String> {
    let mut line = serde_json::to_string(value).map_err(|e| format!("serialize probe RPC: {e}"))?;
    line.push('\n');
    stdin
        .write_all(line.as_bytes())
        .and_then(|_| stdin.flush())
        .map_err(|e| format!("write probe RPC: {e}"))
}

fn read_rpc_response(
    reader: &mut LineReader<std::process::ChildStdout>,
    expected_id: i64,
) -> std::result::Result<Value, String> {
    for _ in 0..MAX_PROBE_FRAMES {
        let raw = reader
            .read_frame()
            .map_err(|e| format!("probe frame error: {e}"))?
            .ok_or_else(|| "harness closed stdout before responding to probe".to_owned())?;
        let val: Value = serde_json::from_str(&raw)
            .map_err(|e| format!("malformed JSON frame during probe: {e}"))?;
        if !val.is_object() {
            return Err("non-object JSON frame during probe".into());
        }
        if val.get("method").is_none() && val.get("id").and_then(Value::as_i64) == Some(expected_id)
        {
            return Ok(val);
        }
        // Ignore unsolicited notifications/events while waiting for our RPC reply.
    }
    Err("harness emitted too many frames without answering probe".into())
}

fn probe_acp_stdio(
    plan: &LaunchPlan,
    cwd: &Path,
    stdin: &mut std::process::ChildStdin,
    reader: &mut LineReader<std::process::ChildStdout>,
    rec: &mut ExternalHarnessCapability,
) -> std::result::Result<(), String> {
    send_json_line(
        stdin,
        &json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": 1,
                "clientCapabilities": {
                    "fs": { "readTextFile": false, "writeTextFile": false },
                    "terminal": false,
                },
                "clientInfo": {
                    "name": "cockpit-code-probe",
                    "version": env!("CARGO_PKG_VERSION"),
                }
            }
        }),
    )?;
    let init_frame = read_rpc_response(reader, 1)?;
    if let Some(err) = init_frame.get("error") {
        return Err(format_rpc_error("initialize", err));
    }
    let init_result = init_frame
        .get("result")
        .ok_or_else(|| "ACP initialize response missing result".to_owned())?;
    let init_info = parse_initialize_result_for_plan(plan, init_result);
    rec.agent_name = Some(clip_untrusted_text(
        init_info.capabilities().agent_name(),
        MAX_PROBE_FIELD_BYTES,
    ));
    rec.agent_version = init_info
        .capabilities()
        .agent_version()
        .map(|v| clip_untrusted_text(v, MAX_PROBE_FIELD_BYTES));
    rec.steer_mode = serde_json::to_value(init_info.capabilities().steer_mode())
        .ok()
        .and_then(|v| v.as_str().map(ToOwned::to_owned));

    let mut new_params = json!({
        "cwd": cwd.to_string_lossy(),
        "mcpServers": [],
    });
    if let Some(meta) = session_new_meta_with_options(plan.kind(), false, false) {
        new_params["_meta"] = meta;
    }
    send_json_line(
        stdin,
        &json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "session/new",
            "params": new_params
        }),
    )?;
    let new_frame = read_rpc_response(reader, 2)?;
    if let Some(err) = new_frame.get("error") {
        let msg = format_rpc_error("session/new", err);
        if is_auth_error(err, &msg) {
            rec.logged_in = false;
            return Err(format!("not logged in ({msg})"));
        }
        return Err(msg);
    }
    let new_result = new_frame
        .get("result")
        .ok_or_else(|| "ACP session/new response missing result".to_owned())?;
    let sess = parse_new_session_result(new_result)
        .ok_or_else(|| "ACP session/new response missing sessionId".to_owned())?;

    rec.logged_in = true;
    rec.default_model = sess.current_model().map(ToOwned::to_owned);
    let efforts = sess.available_efforts().to_vec();
    let default_effort = sess.default_effort().map(ToOwned::to_owned);
    for m in sess.available_models() {
        rec.models.push(ExternalHarnessModelInfo {
            id: m.id.clone(),
            name: m.name.clone(),
            description: clip_untrusted_text(&m.description, MAX_UNTRUSTED_TEXT_BYTES.min(1024)),
            efforts: efforts.clone(),
            default_effort: default_effort.clone(),
            is_default: m.is_default || rec.default_model.as_deref() == Some(m.id.as_str()),
        });
    }
    Ok(())
}

fn probe_codex_stdio(
    plan: &LaunchPlan,
    stdin: &mut std::process::ChildStdin,
    reader: &mut LineReader<std::process::ChildStdout>,
    rec: &mut ExternalHarnessCapability,
) -> std::result::Result<(), String> {
    send_json_line(
        stdin,
        &json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": initialize_params(),
        }),
    )?;
    let init_frame = read_rpc_response(reader, 1)?;
    if let Some(err) = init_frame.get("error") {
        return Err(format_rpc_error("initialize", err));
    }
    if let Some(ua) = init_frame
        .pointer("/result/userAgent")
        .and_then(Value::as_str)
    {
        rec.agent_version = Some(ua.to_owned());
    }
    rec.agent_name = Some("codex app-server".into());
    rec.steer_mode = Some(if plan.mid_turn_steer_override() == Some(false) {
        "end_of_turn_queue".into()
    } else {
        "codex_turn_steer".into()
    });

    send_json_line(
        stdin,
        &json!({ "jsonrpc": "2.0", "method": "initialized", "params": {} }),
    )?;
    send_json_line(
        stdin,
        &json!({ "jsonrpc": "2.0", "id": 2, "method": "model/list", "params": {} }),
    )?;
    let list_frame = read_rpc_response(reader, 2)?;
    if let Some(err) = list_frame.get("error") {
        let msg = format_rpc_error("model/list", err);
        if is_auth_error(err, &msg) {
            rec.logged_in = false;
            return Err(format!("not logged in ({msg})"));
        }
        return Err(msg);
    }

    let items = list_frame
        .pointer("/result/data")
        .or_else(|| list_frame.pointer("/result/models"))
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    rec.logged_in = true;
    let has_visible = items
        .iter()
        .any(|m| !m.get("hidden").and_then(Value::as_bool).unwrap_or(false));
    for item in items {
        if has_visible && item.get("hidden").and_then(Value::as_bool).unwrap_or(false) {
            continue;
        }
        let Some(id) = item
            .get("id")
            .or_else(|| item.get("model"))
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty() && !s.contains('/'))
        else {
            continue;
        };
        let name = item
            .get("displayName")
            .or_else(|| item.get("name"))
            .and_then(Value::as_str)
            .unwrap_or(id)
            .to_owned();
        let description = item
            .get("description")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let is_default = item
            .get("isDefault")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let default_effort = item
            .get("defaultReasoningEffort")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned);
        let efforts: Vec<String> = item
            .get("supportedReasoningEfforts")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(|e| {
                        e.get("reasoningEffort")
                            .or_else(|| e.get("effort"))
                            .and_then(Value::as_str)
                            .or_else(|| e.as_str())
                            .map(ToOwned::to_owned)
                    })
                    .collect()
            })
            .unwrap_or_default();
        if is_default {
            rec.default_model = Some(id.to_owned());
        }
        rec.models.push(ExternalHarnessModelInfo {
            id: id.to_owned(),
            name,
            description: clip_untrusted_text(&description, 1024),
            efforts,
            default_effort,
            is_default,
        });
    }
    Ok(())
}

fn merge_static_models(rec: &mut ExternalHarnessCapability, static_models: &[String]) {
    for raw in static_models {
        let id = raw.trim();
        if id.is_empty() || id.contains('/') || rec.models.iter().any(|m| m.id == id) {
            continue;
        }
        rec.models.push(ExternalHarnessModelInfo {
            id: id.to_owned(),
            name: id.to_owned(),
            description: String::new(),
            efforts: Vec::new(),
            default_effort: None,
            is_default: rec.models.is_empty(),
        });
    }
}

fn sanitize_probe_record(rec: &mut ExternalHarnessCapability) {
    rec.models.truncate(MAX_PROBED_MODELS);
    for m in &mut rec.models {
        m.id = clip_untrusted_text(&m.id, MAX_PROBE_FIELD_BYTES);
        m.name = clip_untrusted_text(&m.name, MAX_PROBE_FIELD_BYTES);
        m.description = clip_untrusted_text(&m.description, 1024);
        m.efforts.truncate(16);
        for e in &mut m.efforts {
            *e = clip_untrusted_text(e, 64);
        }
        m.default_effort = m
            .default_effort
            .as_deref()
            .map(|e| clip_untrusted_text(e, 64));
    }
    rec.default_model = rec
        .default_model
        .as_deref()
        .map(|s| clip_untrusted_text(s, MAX_PROBE_FIELD_BYTES));
    rec.agent_name = rec
        .agent_name
        .as_deref()
        .map(|s| clip_untrusted_text(s, MAX_PROBE_FIELD_BYTES));
    rec.agent_version = rec
        .agent_version
        .as_deref()
        .map(|s| clip_untrusted_text(s, MAX_PROBE_FIELD_BYTES));
    rec.error = rec
        .error
        .as_deref()
        .map(|s| clip_untrusted_text(s, MAX_UNTRUSTED_TEXT_BYTES.min(2048)));
}

fn format_rpc_error(method: &str, err: &Value) -> String {
    let code = err.get("code").and_then(Value::as_i64).unwrap_or(-1);
    let msg = clip_untrusted_text(
        err.get("message")
            .and_then(Value::as_str)
            .unwrap_or("unknown error"),
        1024,
    );
    format!("{method} failed ({code}): {msg}")
}

fn is_auth_error(err: &Value, msg: &str) -> bool {
    let code = err.get("code").and_then(Value::as_i64);
    if code == Some(-32000) {
        return true;
    }
    let lower = msg.to_ascii_lowercase();
    lower.contains("auth")
        || lower.contains("login")
        || lower.contains("log in")
        || lower.contains("unauthorized")
        || lower.contains("api key")
        || lower.contains("token")
}

/// Probe every enabled harness in `harnesses` (concurrently) that is missing or stale
/// in `cache`, updating and persisting `cache`.
pub async fn refresh_probe_cache(
    harnesses: &[ResolvedHarnessConfig],
    data_dir: &Path,
    cache_dir: &Path,
    cwd: &Path,
    force: bool,
    timeout: Duration,
    cancel: &CancellationToken,
) -> HarnessProbeCache {
    let cache = HarnessProbeCache::load(cache_dir);
    let now = now_unix_secs();
    let mut join = tokio::task::JoinSet::new();

    for resolved in harnesses {
        if !resolved.is_enabled() {
            continue;
        }
        let fp = config_fingerprint(resolved);
        if !force
            && cache
                .get(resolved.name())
                .is_some_and(|r| is_fresh(r, now, DEFAULT_PROBE_TTL_SECS, &fp))
        {
            continue;
        }
        let resolved_owned = resolved.clone();
        let data_d = data_dir.to_path_buf();
        let cwd_d = cwd.to_path_buf();
        let c = cancel.clone();
        join.spawn(
            async move { probe_harness(&resolved_owned, &data_d, &cwd_d, timeout, &c).await },
        );
    }

    let mut probed_records = Vec::new();
    while let Some(res) = join.join_next().await {
        if let Ok(record) = res {
            probed_records.push(record);
        }
    }
    if probed_records.is_empty() {
        return cache;
    }
    HarnessProbeCache::update_locked(cache_dir, |disk| {
        for rec in probed_records {
            if disk
                .get(&rec.harness)
                .is_some_and(|existing| existing.checked_at_unix > rec.checked_at_unix)
            {
                continue;
            }
            disk.upsert(rec);
        }
    })
    .unwrap_or(cache)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn probe_cache_persists_and_checks_staleness() {
        let tmp = tempfile::tempdir().unwrap();
        let mut cache = HarnessProbeCache::load(tmp.path());
        assert!(cache.entries.is_empty());

        let rec = ExternalHarnessCapability {
            harness: "agy".into(),
            checked_at_unix: 1000,
            installed: true,
            logged_in: true,
            models: vec![ExternalHarnessModelInfo {
                id: "gemini-4-neon-high".into(),
                name: "Gemini 4 Neon High".into(),
                description: "fast".into(),
                efforts: vec!["low".into(), "high".into()],
                default_effort: Some("high".into()),
                is_default: true,
            }],
            default_model: Some("gemini-4-neon-high".into()),
            agent_name: Some("Antigravity".into()),
            agent_version: Some("1.5.25".into()),
            steer_mode: Some("acp_concurrent_prompt".into()),
            error: None,
            config_fingerprint: "abcd1234".into(),
        };
        cache.upsert(rec.clone());
        cache.save(tmp.path()).unwrap();

        let loaded = HarnessProbeCache::load(tmp.path());
        let got = loaded.get("agy").unwrap();
        assert_eq!(got, &rec);
        assert!(is_fresh(got, 1100, 300, "abcd1234"));
        assert!(!is_fresh(got, 1400, 300, "abcd1234"));
        assert!(!is_fresh(got, 1100, 300, "changed"));
    }

    #[tokio::test]
    async fn probe_handles_hostile_bad_frame_huge_frame_and_sigterm_ignoring_agent() {
        let tmp = tempfile::tempdir().unwrap();
        let cancel = CancellationToken::new();

        // 1. Malformed JSON frame
        let bad_script = tmp.path().join("bad_json.sh");
        fs::write(
            &bad_script,
            "#!/bin/sh\nIFS= read -r _line\necho 'NOT VALID JSON {{'\n",
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&bad_script, fs::Permissions::from_mode(0o755)).unwrap();
        }
        let plan = LaunchPlan::new_custom("bad-json", bad_script, vec![]);
        let rec = probe_with_plan(
            &plan,
            &[],
            tmp.path(),
            Duration::from_secs(3),
            "fp1",
            &cancel,
        )
        .await;
        assert!(rec.installed);
        assert!(!rec.logged_in);
        assert!(
            rec.error
                .as_deref()
                .is_some_and(|e| e.contains("malformed JSON") || e.contains("probe frame error")),
            "{:?}",
            rec.error
        );

        // 2. Oversized frame (> 16 MiB client frame cap)
        let huge_script = tmp.path().join("huge_frame.sh");
        fs::write(
            &huge_script,
            "#!/bin/sh\nIFS= read -r _line\nprintf '{\"x\":\"'\nhead -c 17000000 /dev/zero | tr '\\0' 'A'\nprintf '\"}\\n'\n",
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&huge_script, fs::Permissions::from_mode(0o755)).unwrap();
        }
        let plan_huge = LaunchPlan::new_custom("huge-frame", huge_script, vec![]);
        let rec_huge = probe_with_plan(
            &plan_huge,
            &[],
            tmp.path(),
            Duration::from_secs(5),
            "fp2",
            &cancel,
        )
        .await;
        assert!(!rec_huge.logged_in);
        assert!(rec_huge.error.is_some());

        // 3. Hostile agent trapping SIGTERM and refusing to exit -> killed on timeout
        let stub_script = tmp.path().join("ignore_term.sh");
        fs::write(
            &stub_script,
            "#!/bin/sh\ntrap '' TERM\nwhile true; do sleep 1; done\n",
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&stub_script, fs::Permissions::from_mode(0o755)).unwrap();
        }
        let plan_hang = LaunchPlan::new_custom("hang-agent", stub_script, vec![]);
        let rec_hang = tokio::time::timeout(
            Duration::from_secs(6),
            probe_with_plan(
                &plan_hang,
                &["fallback-model".into()],
                tmp.path(),
                Duration::from_secs(1),
                "fp3",
                &cancel,
            ),
        )
        .await
        .expect("probe must return soon after its own deadline");
        assert!(!rec_hang.logged_in);
        assert!(
            rec_hang
                .error
                .as_deref()
                .is_some_and(|e| e.contains("timed out")),
            "{:?}",
            rec_hang.error
        );
        // Static model hints are preserved even on probe timeout.
        assert_eq!(rec_hang.models.len(), 1);
        assert_eq!(rec_hang.models[0].id, "fallback-model");
    }

    #[tokio::test]
    async fn probe_harness_classifies_missing_binaries_vs_actionable_resolution_failures() {
        use code_config::{HarnessOverride, HarnessRegistryMeta, HarnessesConfig};

        let tmp = tempfile::tempdir().unwrap();
        let data_dir = tmp.path().join("data");
        fs::create_dir_all(&data_dir).unwrap();
        let cancel = CancellationToken::new();

        // 1. Genuinely missing built-in binary -> BinaryNotFound, installed = false.
        let mut missing_cfg = HarnessesConfig::default();
        missing_cfg.set_override(
            "agy",
            HarnessOverride {
                path: Some(tmp.path().join("no-such-agy")),
                ..Default::default()
            },
        );
        let agy_resolved = missing_cfg.resolve(HarnessKind::Agy);
        assert!(matches!(
            resolve_probe_plan(&agy_resolved, &data_dir),
            Err(HarnessError::BinaryNotFound(_))
        ));
        let agy_rec = probe_harness(
            &agy_resolved,
            &data_dir,
            tmp.path(),
            Duration::from_secs(2),
            &cancel,
        )
        .await;
        assert!(!agy_rec.installed);
        assert!(!agy_rec.logged_in);

        // 2. Genuinely missing custom binary (both bare PATH lookup and explicit path) -> installed = false.
        let mut missing_custom = HarnessesConfig::default();
        missing_custom.set_override(
            "missing-custom",
            HarnessOverride {
                protocol: Some("acp".into()),
                command: Some("definitely-nonexistent-cockpit-harness-bin-9f8e7d6c".into()),
                ..Default::default()
            },
        );
        let missing_custom_res = missing_custom.resolve_name("missing-custom").unwrap();
        assert!(matches!(
            resolve_probe_plan(&missing_custom_res, &data_dir),
            Err(HarnessError::BinaryNotFound(_))
        ));
        let missing_custom_rec = probe_harness(
            &missing_custom_res,
            &data_dir,
            tmp.path(),
            Duration::from_secs(2),
            &cancel,
        )
        .await;
        assert!(!missing_custom_rec.installed);

        // 3. Managed custom harness failing artifact SHA-256 verification -> AdapterVerification, installed = true.
        let managed_dir = data_dir.join("harnesses").join("tampered-acp");
        fs::create_dir_all(&managed_dir).unwrap();
        let artifact_path = managed_dir.join("pkg.tgz");
        fs::write(&artifact_path, b"corrupted payload").unwrap();
        let mut checksum_cfg = HarnessesConfig::default();
        checksum_cfg.set_override(
            "tampered-acp",
            HarnessOverride {
                protocol: Some("acp".into()),
                command: Some("npx".into()),
                args: Some(vec![
                    "-y".into(),
                    "--package".into(),
                    artifact_path.to_string_lossy().into_owned(),
                    "--".into(),
                    "tampered-acp".into(),
                ]),
                registry: Some(HarnessRegistryMeta {
                    id: "tampered-acp".into(),
                    version: "1.0.0".into(),
                    distribution: "npx".into(),
                    sha256: Some("0".repeat(64)),
                    package: Some("tampered-acp@1.0.0".into()),
                    url: None,
                }),
                ..Default::default()
            },
        );
        let checksum_res = checksum_cfg.resolve_name("tampered-acp").unwrap();
        assert!(matches!(
            resolve_probe_plan(&checksum_res, &data_dir),
            Err(HarnessError::AdapterVerification(_))
        ));
        let checksum_rec = probe_harness(
            &checksum_res,
            &data_dir,
            tmp.path(),
            Duration::from_secs(2),
            &cancel,
        )
        .await;
        assert!(
            checksum_rec.installed,
            "checksum verification failure must not be marked not installed: {checksum_rec:?}"
        );
        assert!(
            checksum_rec
                .error
                .as_deref()
                .is_some_and(|e| e.contains("SHA-256 mismatch")),
            "{:?}",
            checksum_rec.error
        );

        // 4. Installed Claude CLI with unavailable managed adapter and missing adapterPath -> installed = true.
        let fake_claude = tmp.path().join("fake-claude");
        fs::write(&fake_claude, "#!/bin/sh\nexit 0\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&fake_claude, fs::Permissions::from_mode(0o755)).unwrap();
        }
        let mut claude_cfg = HarnessesConfig::default();
        claude_cfg.set_override(
            "claude",
            HarnessOverride {
                path: Some(fake_claude.clone()),
                ..Default::default()
            },
        );
        let claude_res = claude_cfg.resolve(HarnessKind::Claude);
        assert!(matches!(
            resolve_probe_plan(&claude_res, &data_dir),
            Err(HarnessError::AdapterUnavailable(_))
        ));
        let claude_rec = probe_harness(
            &claude_res,
            &data_dir,
            tmp.path(),
            Duration::from_secs(2),
            &cancel,
        )
        .await;
        assert!(
            claude_rec.installed,
            "installed Claude CLI with unavailable adapter must not be marked not installed: {claude_rec:?}"
        );
        assert!(
            claude_rec
                .error
                .as_deref()
                .is_some_and(|e| e.contains("claude-agent-acp")),
            "{:?}",
            claude_rec.error
        );

        let mut claude_bad_adapter_cfg = HarnessesConfig::default();
        claude_bad_adapter_cfg.set_override(
            "claude",
            HarnessOverride {
                path: Some(fake_claude),
                adapter_path: Some(tmp.path().join("missing-claude-adapter")),
                ..Default::default()
            },
        );
        let claude_bad_adapter_res = claude_bad_adapter_cfg.resolve(HarnessKind::Claude);
        assert!(matches!(
            resolve_probe_plan(&claude_bad_adapter_res, &data_dir),
            Err(HarnessError::AdapterUnavailable(_))
        ));
        let claude_bad_adapter_rec = probe_harness(
            &claude_bad_adapter_res,
            &data_dir,
            tmp.path(),
            Duration::from_secs(2),
            &cancel,
        )
        .await;
        assert!(claude_bad_adapter_rec.installed);

        // 5. Explicit Unix binary path whose executable permission was removed -> Startup, installed = true.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;

            let non_exec_codex = tmp.path().join("codex-non-exec");
            fs::write(&non_exec_codex, "#!/bin/sh\nexit 0\n").unwrap();
            fs::set_permissions(&non_exec_codex, fs::Permissions::from_mode(0o644)).unwrap();

            let mut codex_cfg = HarnessesConfig::default();
            codex_cfg.set_override(
                "codex",
                HarnessOverride {
                    path: Some(non_exec_codex.clone()),
                    ..Default::default()
                },
            );
            let codex_res = codex_cfg.resolve(HarnessKind::Codex);
            assert!(matches!(
                resolve_probe_plan(&codex_res, &data_dir),
                Err(HarnessError::Startup(_))
            ));
            let codex_rec = probe_harness(
                &codex_res,
                &data_dir,
                tmp.path(),
                Duration::from_secs(2),
                &cancel,
            )
            .await;
            assert!(
                codex_rec.installed,
                "non-executable explicit binary path must not be marked not installed: {codex_rec:?}"
            );
            assert!(
                codex_rec
                    .error
                    .as_deref()
                    .is_some_and(|e| e.contains("not executable")),
                "{:?}",
                codex_rec.error
            );

            // Same for a custom ACP harness with explicit non-executable command path.
            let mut custom_noexec = HarnessesConfig::default();
            custom_noexec.set_override(
                "custom-noexec",
                HarnessOverride {
                    protocol: Some("acp".into()),
                    command: Some(non_exec_codex.to_string_lossy().into_owned()),
                    ..Default::default()
                },
            );
            let custom_noexec_res = custom_noexec.resolve_name("custom-noexec").unwrap();
            assert!(matches!(
                resolve_probe_plan(&custom_noexec_res, &data_dir),
                Err(HarnessError::Startup(_))
            ));
            let custom_noexec_rec = probe_harness(
                &custom_noexec_res,
                &data_dir,
                tmp.path(),
                Duration::from_secs(2),
                &cancel,
            )
            .await;
            assert!(custom_noexec_rec.installed);
            assert!(
                custom_noexec_rec
                    .error
                    .as_deref()
                    .is_some_and(|e| e.contains("not executable")),
                "{:?}",
                custom_noexec_rec.error
            );

            // And for Copilot with a non-executable explicit path.
            let mut copilot_noexec = HarnessesConfig::default();
            copilot_noexec.set_override(
                "copilot",
                HarnessOverride {
                    path: Some(non_exec_codex),
                    ..Default::default()
                },
            );
            let copilot_noexec_res = copilot_noexec.resolve(HarnessKind::Copilot);
            assert!(matches!(
                resolve_probe_plan(&copilot_noexec_res, &data_dir),
                Err(HarnessError::Startup(_))
            ));
            let copilot_noexec_rec = probe_harness(
                &copilot_noexec_res,
                &data_dir,
                tmp.path(),
                Duration::from_secs(2),
                &cancel,
            )
            .await;
            assert!(copilot_noexec_rec.installed);
        }
    }
}
