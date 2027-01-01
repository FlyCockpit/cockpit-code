//! Append-only session journal and token ownership. No database or prune ledger.
use crate::schema::*;
use code_config::{ConfigStore, PermissionMode};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    fs::{self, File, OpenOptions},
    io::{self, BufRead, BufReader, Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    time::Duration,
};
use uuid::Uuid;
type Result<T> = std::result::Result<T, EngineError>;
pub fn now() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Micros, true)
}
fn bad(e: impl std::fmt::Display) -> EngineError {
    EngineError::bad(format!("session storage: {e}"))
}
/// Session directories hold verbatim tool output (which can include secrets
/// the agent read), so they are private to the owner.
/// Key for conversations of any agent; no agent has it as its ID.
const ANY_AGENT: &str = "";

/// Time since boot, including sleep: unlike the wall clock, nobody sets it.
fn boot_time() -> Option<Duration> {
    #[cfg(unix)]
    {
        #[cfg(target_os = "linux")]
        let clock = libc::CLOCK_BOOTTIME;
        #[cfg(not(target_os = "linux"))]
        let clock = libc::CLOCK_MONOTONIC;
        let mut time = libc::timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        // SAFETY: `time` is a valid timespec to write to.
        if unsafe { libc::clock_gettime(clock, &mut time) } == 0 {
            return Some(Duration::new(time.tv_sec as u64, time.tv_nsec as u32));
        }
    }
    #[cfg(unix)]
    {
        None
    }
    #[cfg(windows)]
    {
        // SAFETY: GetTickCount64 takes no arguments.
        Some(Duration::from_millis(unsafe {
            windows_sys::Win32::System::SystemInformation::GetTickCount64()
        }))
    }
}

#[cfg(unix)]
fn create_private_dir(path: &Path) -> Result<()> {
    use std::os::unix::fs::DirBuilderExt;
    fs::DirBuilder::new().mode(0o700).create(path).map_err(bad)
}
#[cfg(windows)]
fn create_private_dir(path: &Path) -> Result<()> {
    crate::windows_fs::create_private_dir(path).map_err(bad)
}
fn valid_id(id: &str) -> Result<()> {
    if id.is_empty()
        || !id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        return Err(EngineError::bad("invalid session/agent id"));
    }
    Ok(())
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ForkPoint {
    pub session_id: String,
    pub agent_id: String,
    pub context: u32,
    pub line: usize,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionHeader {
    pub id: String,
    pub cwd: PathBuf,
    pub created_at: String,
    pub title: String,
    pub title_source: TitleSource,
    pub title_turns: u64,
    pub title_generation: u64,
    pub fork_of: Option<ForkPoint>,
    #[serde(default)]
    pub goal: Option<crate::goal_controller::GoalRun>,
}
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct SessionSettings {
    pub subagents: code_config::SubagentMode,
    pub exclusive: Option<crate::Exclusive>,
    pub model: Option<String>,
    pub effort: Option<String>,
    pub mode: Option<PermissionMode>,
    /// Shared safety reviewer for the complete tree, defaulted from permissions.autoModel.
    pub safety_model: Option<String>,
    pub mcps: Option<BTreeSet<String>>,
    /// Session-scoped override for global `harnesses.enabled`.
    pub harnesses_enabled: Option<bool>,
    /// Session-scoped per-harness enable/disable overrides (`<harness>` -> bool).
    pub harness_toggles: BTreeMap<String, bool>,
    pub disabled_models: BTreeSet<String>,
    pub disabled_providers: BTreeSet<String>,
    pub compact_at: BTreeMap<String, f64>,
    pub strict_tools: BTreeMap<String, bool>,
    /// Server resolution, including empty results, frozen for the session.
    pub lsp_servers: Option<BTreeMap<String, code_config::lsp::LspServer>>,
    /// Shells of the shell tool, frozen for the session.
    pub shells: Option<crate::tools::Shells>,
    /// Client instructions, set at creation and fixed for the session.
    pub system_prompt: Option<crate::context::ClientPrompt>,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentRecord {
    pub agent_id: String,
    pub parent_id: Option<String>,
    pub agent: String,
    pub model: Option<String>,
    pub status: String,
    pub created_at: String,
    pub stable_prompt: String,
}
impl AgentRecord {
    pub(crate) fn hidden(&self) -> bool {
        matches!(self.agent.as_str(), "auto-title" | "goal review")
    }
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LockRecord {
    pub pid: u32,
    pub host: String,
    pub started_at: String,
    pub token: String,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LockStatus {
    #[serde(default)]
    pub title: String,
    pub holder: Option<LockRecord>,
    pub owned: bool,
    pub read_only: bool,
    pub pid_alive: Option<bool>,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionInfo {
    pub title: String,
    pub model: Option<String>,
    pub cost: String,
    pub totals: SessionTotals,
    pub header: SessionHeader,
    pub lock: LockStatus,
    pub updated_at: String,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionSnapshot {
    pub version: u32,
    pub header: SessionHeader,
    pub settings: SessionSettings,
    pub agents: BTreeMap<String, AgentRecord>,
    pub contexts: BTreeMap<String, BTreeMap<u32, Vec<EventEnvelope>>>,
}
/// Stable advisory inode closes token-check/append/claim races across processes.
struct Guard {
    _file: File,
    #[cfg(windows)]
    _directory: crate::windows_fs::PrivateDirectory,
}
impl Guard {
    fn acquire(dir: &Path) -> Result<Self> {
        #[cfg(windows)]
        let directory = crate::windows_fs::private_dir(dir).map_err(bad)?;
        let mut options = OpenOptions::new();
        options.create(true).truncate(false).read(true).write(true);
        #[cfg(windows)]
        crate::windows_fs::lock_options(&mut options);
        let file = options.open(dir.join(".guard")).map_err(bad)?;
        #[cfg(windows)]
        crate::windows_fs::check_lock(&file).map_err(bad)?;
        #[cfg(unix)]
        if unsafe { libc::flock(std::os::fd::AsRawFd::as_raw_fd(&file), libc::LOCK_EX) } != 0 {
            return Err(bad(std::io::Error::last_os_error()));
        }
        #[cfg(windows)]
        file.lock().map_err(bad)?;
        Ok(Self {
            _file: file,
            #[cfg(windows)]
            _directory: directory,
        })
    }
}
#[cfg(unix)]
impl Drop for Guard {
    fn drop(&mut self) {
        unsafe {
            libc::flock(std::os::fd::AsRawFd::as_raw_fd(&self._file), libc::LOCK_UN);
        }
    }
}
#[cfg(unix)]
fn host() -> String {
    let mut bytes = [0u8; 256];
    if unsafe { libc::gethostname(bytes.as_mut_ptr().cast(), bytes.len()) } == 0 {
        String::from_utf8_lossy(&bytes[..bytes.iter().position(|b| *b == 0).unwrap_or(bytes.len())])
            .into_owned()
    } else {
        "unknown-host".into()
    }
}
#[cfg(windows)]
use crate::windows_process::{host, pid_alive};

#[cfg(unix)]
fn pid_alive(pid: u32) -> Option<bool> {
    let rc = unsafe { libc::kill(pid as i32, 0) };
    Some(rc == 0 || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM))
}
fn status(dir: &Path, token: Option<&str>, read_only: bool) -> Result<LockStatus> {
    let holder: Option<LockRecord> = match fs::read(dir.join("lock.json")) {
        Ok(bytes) => Some(serde_json::from_slice(&bytes).map_err(bad)?),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(bad(e)),
    };
    let alive = holder
        .as_ref()
        .filter(|h| h.host == host())
        .and_then(|h| pid_alive(h.pid));
    Ok(LockStatus {
        title: read_json::<SessionHeader>(&dir.join("session.json"))?.title,
        owned: holder
            .as_ref()
            .is_some_and(|h| Some(h.token.as_str()) == token),
        holder,
        read_only,
        pid_alive: alive,
    })
}
pub fn lock_status(data: &Path, id: &str) -> Result<LockStatus> {
    valid_id(id)?;
    status(&data.join("sessions").join(id), None, false)
}
/// The client instructions stored with session `id`, read without opening it.
pub fn stored_system_prompt(data: &Path, id: &str) -> Result<Option<crate::context::ClientPrompt>> {
    valid_id(id)?;
    let settings: SessionSettings =
        read_json(&data.join("sessions").join(id).join("settings.json"))?;
    Ok(settings.system_prompt)
}
pub fn list(cwd: &Path) -> Result<Vec<SessionInfo>> {
    list_in(
        &code_config::Directories::resolve().map_err(bad)?.data,
        Some(cwd),
    )
}
/// A damaged session is visible here without preventing healthy picker rows.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionListProblem {
    pub path: PathBuf,
    pub error: EngineError,
}
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct SessionListing {
    pub sessions: Vec<SessionInfo>,
    pub problems: Vec<SessionListProblem>,
}
pub fn list_in(data: &Path, cwd: Option<&Path>) -> Result<Vec<SessionInfo>> {
    Ok(list_with_problems_in(data, cwd)?.sessions)
}
pub fn list_with_problems_in(data: &Path, cwd: Option<&Path>) -> Result<SessionListing> {
    let root = data.join("sessions");
    let mut listing = SessionListing::default();
    let entries = match fs::read_dir(&root) {
        Ok(e) => e,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(listing),
        Err(e) => return Err(bad(e)),
    };
    let cwd = cwd.map(fs::canonicalize).transpose().map_err(bad)?;
    for entry in entries {
        let mut path = root.clone();
        let result = (|| {
            let entry = entry.map_err(bad)?;
            path = entry.path();
            if !entry.file_type().map_err(bad)?.is_dir() {
                return Ok(None);
            }
            let header: SessionHeader = read_json(&path.join("session.json"))?;
            if cwd.as_ref().is_some_and(|cwd| *cwd != header.cwd) {
                return Ok(None);
            }
            let settings: SessionSettings = read_json(&path.join("settings.json"))?;
            let root_agent: AgentRecord = read_json(&path.join("agents/root/agent.json"))?;
            let mut updated = header.created_at.clone();
            let mut totals = SessionTotals::default();
            let mut calls = BTreeSet::new();
            for files in read_contexts(&path)?.values() {
                for events in files.values() {
                    for envelope in events {
                        updated = updated.max(envelope.ts.clone());
                        if let HistoryEvent::Usage { usage } = &envelope.event
                            && calls.insert(usage.call_id.clone())
                        {
                            totals.add(usage);
                        }
                    }
                }
            }
            Ok(Some(SessionInfo {
                title: header.title.clone(),
                header,
                model: settings.model.or(root_agent.model),
                cost: totals.cost_display(),
                totals,
                lock: status(&path, None, false)?,
                updated_at: updated,
            }))
        })();
        match result {
            Ok(Some(row)) => listing.sessions.push(row),
            Ok(None) => {}
            Err(error) => listing.problems.push(SessionListProblem { path, error }),
        }
    }
    listing
        .sessions
        .sort_by(|a, b| b.updated_at.cmp(&a.updated_at));
    Ok(listing)
}
/// Rename a session that is not open here (the TUI `/resume` picker): a
/// user title, recorded like `/rename`. Fails while another process holds it.
pub fn rename_session(store: &ConfigStore, id: &str, title: &str) -> Result<()> {
    // A stale lock (its process is gone) is not a hold.
    let stale = lock_status(&store.directories().data, id)
        .is_ok_and(|l| l.holder.is_some() && l.pid_alive == Some(false));
    let mut journal = Journal::load(store, id, stale)?;
    let result = journal
        .set_title(title.trim().to_string(), TitleSource::User, None)
        .map(|_| ());
    let closed = journal.close();
    result.and(closed)
}
/// Delete a session directory. Refused while the session is locked by a
/// process that may be alive (a stale lock of a dead process is not a hold).
pub fn delete_session(data: &Path, id: &str) -> Result<()> {
    valid_id(id)?;
    let dir = data.join("sessions").join(id);
    {
        let _guard = Guard::acquire(&dir)?;
        let lock = status(&dir, None, false)?;
        if lock.holder.is_some() && lock.pid_alive != Some(false) {
            return Err(EngineError {
                kind: ErrorKind::LockConflict,
                message: format!("session {id} is open in another process; not deleted"),
                retryable: false,
                retry_after_secs: None,
                context_limit: None,
            });
        }
    }
    fs::remove_dir_all(&dir).map_err(bad)
}
/// The last `limit` user and assistant messages of a session's root agent
/// (newest context only), oldest first, for a picker preview.
pub fn recent_messages(data: &Path, id: &str, limit: usize) -> Result<Vec<(String, String)>> {
    valid_id(id)?;
    let dir = data.join("sessions").join(id).join("agents/root/contexts");
    let newest = fs::read_dir(&dir)
        .map_err(bad)?
        .flatten()
        .filter_map(|e| {
            let p = e.path();
            let n = p.file_stem()?.to_str()?.parse::<u32>().ok()?;
            (p.extension()? == "jsonl").then_some((n, p))
        })
        .max_by_key(|(n, _)| *n);
    let Some((_, path)) = newest else {
        return Ok(vec![]);
    };
    let mut out: Vec<(String, String)> = vec![];
    for line in BufReader::new(File::open(&path).map_err(bad)?).lines() {
        let Ok(envelope) = serde_json::from_str::<EventEnvelope>(&line.map_err(bad)?) else {
            continue;
        };
        match envelope.event {
            HistoryEvent::User { text, .. }
                if !text.trim_start().starts_with("<system-message") =>
            {
                out.push(("user".into(), text))
            }
            HistoryEvent::Assistant { text, .. } if !text.trim().is_empty() => {
                out.push(("assistant".into(), text))
            }
            _ => {}
        }
    }
    let skip = out.len().saturating_sub(limit);
    Ok(out.split_off(skip))
}
pub(crate) fn read_json<T: serde::de::DeserializeOwned>(path: &Path) -> Result<T> {
    serde_json::from_slice(&fs::read(path).map_err(bad)?).map_err(bad)
}
pub(crate) fn write_json(path: &Path, value: &impl Serialize) -> Result<()> {
    let mut temp = tempfile::NamedTempFile::new_in(path.parent().ok_or_else(|| bad("no parent"))?)
        .map_err(bad)?;
    serde_json::to_writer_pretty(&mut temp, value).map_err(bad)?;
    temp.write_all(b"\n").map_err(bad)?;
    temp.as_file().sync_all().map_err(bad)?;
    temp.persist(path).map_err(bad)?;
    Ok(())
}
fn context_path(dir: &Path, agent: &str, context: u32) -> PathBuf {
    dir.join("agents")
        .join(agent)
        .join("contexts")
        .join(format!("{context:04}.jsonl"))
}
/// Run an append under the caller's journal guard, rolling back partial writes
/// and failed syncs before another append can observe them.
fn with_append_rollback(
    file: &mut File,
    append: impl FnOnce(&mut File) -> io::Result<()>,
) -> io::Result<()> {
    let original_len = file.metadata()?.len();
    if let Err(error) = append(file) {
        if let Err(rollback) = file.set_len(original_len).and_then(|()| file.sync_all()) {
            return Err(io::Error::new(
                error.kind(),
                format!("append failed ({error}); rollback failed ({rollback})"),
            ));
        }
        return Err(error);
    }
    Ok(())
}

/// Discard only a torn, unterminated final record. Return whether a valid
/// final record needs a newline before appending. Usually just the last byte
/// needs checking; scan backwards in chunks only when the newline is missing.
fn repair_context_tail(file: &mut File) -> io::Result<bool> {
    let len = file.metadata()?.len();
    if len == 0 {
        return Ok(false);
    }
    file.seek(SeekFrom::End(-1))?;
    let mut last = [0];
    file.read_exact(&mut last)?;
    if last[0] == b'\n' {
        return Ok(false);
    }
    let mut end = len;
    let mut chunk = [0; 8192];
    let tail_start = loop {
        let start = end.saturating_sub(chunk.len() as u64);
        let size = (end - start) as usize;
        file.seek(SeekFrom::Start(start))?;
        file.read_exact(&mut chunk[..size])?;
        if let Some(index) = chunk[..size].iter().rposition(|b| *b == b'\n') {
            break start + index as u64 + 1;
        }
        if start == 0 {
            break 0;
        }
        end = start;
    };
    file.seek(SeekFrom::Start(tail_start))?;
    let mut tail = Vec::new();
    file.read_to_end(&mut tail)?;
    if serde_json::from_slice::<EventEnvelope>(&tail).is_ok() {
        return Ok(true);
    }
    if serde_json::from_slice::<Value>(&tail).is_ok() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid final event; refusing to alter canonical history",
        ));
    }
    file.set_len(tail_start)?;
    file.sync_all()?;
    Ok(false)
}

fn append_context(file: &mut File, bytes: &[u8]) -> io::Result<()> {
    let needs_newline = repair_context_tail(file)?;
    with_append_rollback(file, |file| {
        if needs_newline {
            file.write_all(b"\n")?;
        }
        file.write_all(bytes)?;
        file.sync_all()
    })
}

/// Complete records are strict; a crash may leave a torn final byte tail.
/// Read bytes so a split UTF-8 character in that tail is recoverable too.
pub(crate) fn context_events(
    path: &Path,
) -> Result<impl Iterator<Item = Result<EventEnvelope>> + '_> {
    context_events_containing(path, None)
}

/// Like [`context_events`], but only parses lines that contain `needle`
/// (other lines are skipped unparsed), so callers that need a few event
/// kinds do not materialize whole transcripts.
pub(crate) fn context_events_containing<'a>(
    path: &'a Path,
    needle: Option<&'a [u8]>,
) -> Result<impl Iterator<Item = Result<EventEnvelope>> + 'a> {
    let mut reader = BufReader::new(File::open(path).map_err(bad)?);
    let mut line = Vec::new();
    let mut line_number = 0;
    Ok(std::iter::from_fn(move || {
        loop {
            line.clear();
            match reader.read_until(b'\n', &mut line) {
                Ok(0) => return None,
                Err(error) => return Some(Err(bad(error))),
                Ok(_) => line_number += 1,
            }
            match needle {
                Some(needle) if !line.windows(needle.len()).any(|w| w == needle) => continue,
                _ => break,
            }
        }
        let event: EventEnvelope = match serde_json::from_slice(&line) {
            Ok(event) => event,
            Err(_) if !line.ends_with(b"\n") && serde_json::from_slice::<Value>(&line).is_err() => {
                return None;
            }
            Err(_) => {
                return Some(Err(bad(format!(
                    "invalid event at {}:{}; refusing to alter canonical history",
                    path.display(),
                    line_number
                ))));
            }
        };
        Some(if event.version == 1 {
            Ok(event)
        } else {
            Err(bad("unsupported session event version"))
        })
    }))
}

pub(crate) fn read_contexts(
    dir: &Path,
) -> Result<BTreeMap<String, BTreeMap<u32, Vec<EventEnvelope>>>> {
    let mut all = BTreeMap::new();
    for agent in fs::read_dir(dir.join("agents")).map_err(bad)? {
        let agent = agent.map_err(bad)?;
        if !agent.file_type().map_err(bad)?.is_dir() {
            continue;
        }
        let id = agent
            .file_name()
            .to_str()
            .ok_or_else(|| bad("invalid agent id"))?
            .to_owned();
        valid_id(&id)?;
        let mut contexts = BTreeMap::new();
        for entry in fs::read_dir(agent.path().join("contexts")).map_err(bad)? {
            let path = entry.map_err(bad)?.path();
            if path.extension().is_none_or(|e| e != "jsonl") {
                continue;
            }
            let n = path
                .file_stem()
                .and_then(|s| s.to_str())
                .and_then(|s| s.parse::<u32>().ok())
                .ok_or_else(|| bad("invalid context filename"))?;
            let events = context_events(&path)?.collect::<Result<Vec<_>>>()?;
            contexts.insert(n, events);
        }
        all.insert(id, contexts);
    }
    Ok(all)
}
pub(crate) struct Journal {
    skill_suggestions: BTreeMap<String, SkillSuggestion>,
    /// First envelope per suggestion id, solely for deduping paged frontend replay.
    skill_suggestion_events: BTreeMap<String, String>,
    loaded_skills: BTreeMap<String, BTreeSet<String>>,
    pending_skill_calls: BTreeMap<String, BTreeMap<String, String>>,
    skill_tool_names: BTreeMap<String, BTreeMap<String, crate::tool_names::Names>>,
    /// Lazily resolved aliases for the preceding request, including fallback models.
    skill_request_names: BTreeMap<String, Option<crate::tool_names::Names>>,
    #[cfg(test)]
    skill_request_body_parses: usize,
    pub guidance_selections: BTreeMap<String, crate::guidance_selector::GuidanceSelection>,
    pub subscriptions: BTreeMap<String, Vec<PathBuf>>,
    pub subscription_pending: BTreeMap<String, crate::subscriptions::Pending>,
    /// Local command notices not yet delivered, per agent.
    pub local_commands: BTreeMap<String, VecDeque<String>>,
    pub wait_edges: BTreeMap<String, (String, String)>,
    pub scopes: BTreeMap<String, crate::scopes::AgentScope>,
    scope_epoch: u64,
    pub scope_requests: BTreeMap<String, crate::scopes::ScopeRequest>,
    /// Latest revision journaled for each request's owner.
    pub scope_owner_records: BTreeMap<String, String>,
    /// User resolutions already queued once; rebuilt from durable owner events.
    pub scope_resolution_notices: BTreeSet<String>,
    /// What the user typed, oldest first.
    user_words: Vec<crate::user_words::UserWords>,
    /// Every message the user sent, with words or without.
    deliveries: crate::user_words::Deliveries,
    ledger: crate::approval_ledger::Ledger,
    pub model_turns: BTreeMap<String, u64>,
    pub model_reminders: BTreeMap<(String, String), u64>,
    pub dir: PathBuf,
    pub header: SessionHeader,
    pub settings: SessionSettings,
    pub agents: BTreeMap<String, AgentRecord>,
    pub histories: BTreeMap<String, Vec<HistoryEvent>>,
    pub contexts: BTreeMap<String, u32>,
    pub totals: SessionTotals,
    usage_calls_seen: BTreeSet<String>,
    pub agent_totals: BTreeMap<String, SessionTotals>,
    pub contracts: BTreeMap<String, crate::goal::GoalContract>,
    pub questions: BTreeMap<String, QuestionRecord>,
    pub mailbox: BTreeMap<String, VecDeque<String>>,
    pub root_mail_suspended: bool,
    token: String,
    pub read_only: bool,
    closed: bool,
    persisted: bool,
    pub release_on_drop: bool,
    /// Each agent's last request checkpoint, bound to this session as it
    /// enters (`bind`); read through `checkpoint`.
    requests: BTreeMap<String, crate::model::ChildRequest>,
    pub agent_updated: BTreeMap<String, String>,
    pub agent_activity: BTreeMap<String, String>,
    pub last_actions: BTreeMap<String, String>,
    pub last_tools: BTreeMap<String, String>,
    pub agent_reports: BTreeMap<String, String>,
    latest_reports: BTreeMap<String, (u64, String)>,
    pub partial_reports: BTreeMap<String, String>,
    pub finalizing: BTreeSet<String>,
    pub growth_pending: BTreeMap<String, Vec<crate::reporting::GrowthNotice>>,
    user_queue: BTreeMap<String, UserQueueItem>,
    user_inbox: Vec<SessionInboxItem>,
    user_action_delivered: BTreeSet<String>,
    heartbeats: BTreeMap<String, HeartbeatRecord>,
    goal_generation: u64,
    pending_heartbeat_ends: BTreeMap<String, (HeartbeatStatus, String)>,
    #[cfg(test)]
    pub(crate) fail_next_heartbeat_appends: usize,
    #[cfg(test)]
    pub(crate) fail_next_root_steer_appends: usize,
    #[cfg(test)]
    pub(crate) fail_next_usage_appends: usize,
    root_steers: BTreeMap<String, RootSteerRecord>,
    latest_root_history_message_seq: u64,
    pending_write_calls: BTreeMap<String, BTreeMap<String, PathBuf>>,
    changed_files: BTreeMap<String, Vec<(String, PathBuf)>>,
    pub decisions: BTreeMap<String, crate::DecisionRecord>,
    /// What images show, by asset path.
    descriptions: BTreeMap<String, String>,
    /// Agents whose media was dropped since their last request.
    shed: BTreeSet<String>,
    /// Per agent, the assets released since its last request, with what stands for them.
    released: BTreeMap<String, BTreeMap<String, String>>,
    /// When each agent's conversation was last sent.
    used: BTreeMap<String, (String, Option<Duration>)>,
    sequence: u64,
    pub turn_id: Option<String>,
    pub attempt_id: Option<String>,
    pub activities: BTreeMap<String, (String, Option<String>)>,
    pub jobs: BTreeMap<String, JobRecord>,
    pub executions: BTreeMap<String, AgentExecution>,
    pub descendant_launches: BTreeMap<String, u64>,
    launches_seen: BTreeSet<String>,
    task_call_agents: BTreeMap<String, String>,
    message_sequences: BTreeMap<(String, String), u64>,
    /// The effective setting values each agent already knows.
    settings_told: BTreeMap<String, BTreeMap<String, Value>>,
}
#[derive(Clone, Debug)]
struct RootSteerRecord {
    steer_id: String,
    text: String,
    harness: String,
    status: RootSteerStatus,
    reason: Option<String>,
    sequence: u64,
    dispatched_sequence: u64,
}

impl Journal {
    /// Enrich an error/cancellation `task` tool output with the launched child's
    /// `agentId` (when `AgentStarted` already occurred for `task_call_id`) so
    /// `/resume` re-linking restores the clickable child row.
    pub(crate) fn attach_launched_agent_id(&self, task_call_id: &str, output: String) -> String {
        let Some(child_id) = self.task_call_agents.get(task_call_id) else {
            return output;
        };
        let already_has_agent_id = serde_json::from_str::<Value>(&output)
            .ok()
            .and_then(|v| v.get("agentId").and_then(Value::as_str).map(str::to_owned))
            .is_some();
        if already_has_agent_id {
            return output;
        }
        serde_json::json!({
            "agentId": child_id,
            "status": if output == "cancelled" { "cancelled" } else { "failed" },
            "error": output,
        })
        .to_string()
    }

    /// Whether `steer_id` was already durably recorded as dispatched/active/accepted/indeterminate
    /// (excluding confirmed zero-execution `Refused` records).
    pub(crate) fn has_dispatched_steer(&self, steer_id: &str) -> bool {
        self.root_steers.get(steer_id).is_some_and(|rec| {
            matches!(
                rec.status,
                RootSteerStatus::Dispatched
                    | RootSteerStatus::Accepted
                    | RootSteerStatus::Indeterminate
            )
        })
    }

    /// Durable root steers awaiting next-turn delivery (`Refused` or `ResolvedResend`
    /// that have not yet been committed as `Delivered` or `ResolvedDismiss`), ordered
    /// by original dispatch sequence so restart/resume never loses them.
    pub(crate) fn pending_root_steer_deliveries(&self) -> Vec<(String, String)> {
        let mut out: Vec<(u64, String, String)> = self
            .root_steers
            .values()
            .filter(|rec| {
                matches!(
                    rec.status,
                    RootSteerStatus::Refused | RootSteerStatus::ResolvedResend
                ) && !rec.text.is_empty()
            })
            .map(|rec| {
                (
                    rec.dispatched_sequence,
                    rec.steer_id.clone(),
                    rec.text.clone(),
                )
            })
            .collect();
        out.sort_by_key(|(seq, _, _)| *seq);
        out.into_iter().map(|(_, id, text)| (id, text)).collect()
    }

    /// All unresolved root live steers (explicitly `Indeterminate`, or left
    /// `Dispatched` across a crash/resume) excluding any `steer_id` currently
    /// in flight in the live turn loop.
    pub(crate) fn indeterminate_steers(
        &self,
        is_in_flight: impl Fn(&str) -> bool,
    ) -> Vec<IndeterminateSteer> {
        let mut out: Vec<(u64, IndeterminateSteer)> = self
            .root_steers
            .values()
            .filter(|rec| match rec.status {
                RootSteerStatus::Indeterminate => true,
                RootSteerStatus::Dispatched => !is_in_flight(&rec.steer_id),
                _ => false,
            })
            .map(|rec| {
                let reason = rec.reason.clone().unwrap_or_else(|| {
                    "session ended while mid-turn steer delivery was in flight".into()
                });
                (
                    rec.sequence,
                    IndeterminateSteer {
                        steer_id: rec.steer_id.clone(),
                        text: rec.text.clone(),
                        harness: rec.harness.clone(),
                        reason,
                        queue_id: None,
                    },
                )
            })
            .collect();
        out.sort_by_key(|(seq, _)| *seq);
        out.into_iter().map(|(_, s)| s).collect()
    }

    /// Look up one unresolved indeterminate steer by exact `steer_id` (or unique prefix).
    pub(crate) fn resolve_indeterminate_target(
        &self,
        steer_id_or_prefix: &str,
        is_in_flight: impl Fn(&str) -> bool,
    ) -> std::result::Result<IndeterminateSteer, EngineError> {
        let needle = steer_id_or_prefix.trim();
        let all = self.indeterminate_steers(is_in_flight);
        if all.is_empty() {
            return Err(EngineError::bad("no indeterminate steers are waiting"));
        }
        if needle.is_empty() {
            if all.len() == 1 {
                return Ok(all.into_iter().next().unwrap());
            }
            return Err(EngineError::bad(format!(
                "{} indeterminate steers are waiting; pass a steer id prefix",
                all.len()
            )));
        }
        if let Some(exact) = all.iter().find(|s| s.steer_id == needle) {
            return Ok(exact.clone());
        }
        let matches: Vec<_> = all
            .into_iter()
            .filter(|s| s.steer_id.starts_with(needle))
            .collect();
        match matches.len() {
            0 => Err(EngineError::bad(format!(
                "steer '{needle}' is not pending resolution"
            ))),
            1 => Ok(matches.into_iter().next().unwrap()),
            n => Err(EngineError::bad(format!(
                "steer prefix '{needle}' matches {n} pending steers; provide more characters"
            ))),
        }
    }

    /// Shown user words for the newest admitted root user input (such as a
    /// pre-dispatch live steer) that is chronologically newer than the latest
    /// root `HistoryEvent::User` / `Message` in history.
    pub(crate) fn dispatched_root_steer_words(&self) -> Option<String> {
        let words = self.user_words.iter().rev().find(|w| w.agent == "root")?;
        (words.sequence > self.latest_root_history_message_seq).then(|| self.shown_words(words))
    }

    /// The value of `key` that `agent` was last told or started from.
    pub(crate) fn setting_known(&self, agent: &str, key: &str) -> Option<&Value> {
        self.settings_told.get(agent)?.get(key)
    }
    /// The settings that `changed` (given the value `agent` knows) finds a new
    /// effective value for.
    pub(crate) fn setting_notices(
        &self,
        agent: &str,
        changed: impl Fn(&SessionSettings, &str, &Value) -> Option<Value>,
    ) -> Vec<(String, Value)> {
        self.settings_told
            .get(agent)
            .into_iter()
            .flatten()
            .filter_map(|(key, known)| Some((key.clone(), changed(&self.settings, key, known)?)))
            .collect()
    }
    /// The recent messages to root, as reviews see them.
    pub(crate) fn recent_words(&self) -> Value {
        crate::user_words::recent(&self.user_words, |words| self.shown_words(words))
    }
    /// A message the user typed as reviews and the ledger's models see it: without
    /// its words once a rule written from it ended, and marked where it allows
    /// nothing by itself.
    pub(crate) fn shown_words(&self, words: &crate::user_words::UserWords) -> String {
        use crate::approval_ledger::{Shown, marks};
        match self.ledger.shown(&words.message) {
            Shown::Whole => words.text.clone(),
            Shown::Withdrawn => marks::WITHDRAWN.into(),
            Shown::Unread => format!("{} {}", marks::UNREAD, words.text),
            Shown::Once { used: false } => format!("{} {}", marks::ONCE, words.text),
            Shown::Once { used: true } => format!("{} {}", marks::USED, words.text),
            Shown::Awaiting => format!("{} {}", marks::AWAITING, words.text),
            Shown::KeptWhole => format!("{} {}", marks::KEPT_WHOLE, words.text),
        }
    }
    /// The latest message `agent` got, as reviews of it see it, and whether the user
    /// typed it. `trusted`: only the user or the harness can have written it; another
    /// agent could, and then only the user's latest words to `agent` are theirs (a
    /// copy of those says nothing new). The user's message is shown as the ledger has
    /// it, without anything else the text carries. Other text is [`Self::shown_copy`].
    pub(crate) fn shown_latest(&self, agent: &str, text: &str, trusted: bool) -> (String, bool) {
        let typed = crate::user_words::typed(text).unwrap_or_default();
        let mut said = self.user_words.iter().rev().filter(|w| w.agent == agent);
        let said = if trusted {
            said.collect()
        } else {
            said.next().into_iter().collect::<Vec<_>>()
        };
        // The engine adds a tag to the text it delivers.
        let words = said.into_iter().find(|w| {
            let tag = typed.strip_prefix(&w.text).map(str::trim_start);
            tag.is_some_and(|t| t.is_empty() || t.starts_with("<ctxPercentage"))
        });
        match words {
            Some(words) => (self.shown_words(words), true),
            None => (self.shown_copy(agent, text), false),
        }
    }
    /// Text an agent or the engine wrote, as reviews of `agent` see it: the user's
    /// words inside it as the ledger has them, wherever they were copied.
    pub(crate) fn shown_copy(&self, agent: &str, text: &str) -> String {
        self.scrub(&self.unvoided_inside(agent, text), agent)
    }
    /// `text` with every message of the user's copied into it as the ledger has it,
    /// unless the user said the same words again to `agent` (or to root, which
    /// speaks for the whole session) and they count: an agent's or the engine's
    /// text never carries withdrawn words on as standing.
    fn scrub(&self, text: &str, agent: &str) -> String {
        let counts = |typed: &str| {
            self.user_words.iter().any(|w| {
                w.text == typed
                    && (w.agent == agent || w.agent == "root")
                    && self.shown_words(w) == w.text
            })
        };
        let mut changed: Vec<(&str, String)> = self
            .user_words
            .iter()
            .filter(|w| !w.text.trim().is_empty() && !counts(&w.text))
            .filter_map(|w| {
                let shown = self.shown_words(w);
                (shown != w.text).then_some((w.text.as_str(), shown))
            })
            .collect();
        changed.sort_by_key(|(typed, _)| std::cmp::Reverse(typed.len()));
        let mut out = text.to_owned();
        for (typed, shown) in changed {
            if !out.contains(typed) {
                continue;
            }
            // Where it is marked already, once is enough.
            if shown.contains(typed) {
                out = out.replace(&shown, typed);
            }
            out = out.replace(typed, &shown);
        }
        out
    }
    /// Words the engine delivers inside other text, such as a notice with a goal or
    /// a roadblock note: shown as typed, as the ledger has them, if the ledger
    /// changes how they show.
    fn unvoided_inside(&self, agent: &str, text: &str) -> String {
        // The engine adds a tag to the text it delivers.
        let delivered = text
            .rsplit_once("\n<ctxPercentage")
            .map_or(text, |(t, _)| t);
        let inner = crate::injection::body(delivered).unwrap_or(delivered);
        let typed = crate::user_words::typed(inner).unwrap_or_default();
        // Each message of the user's in it, the longest first.
        let mut inside: Vec<_> = self
            .user_words
            .iter()
            .filter(|w| w.agent == agent && !w.text.trim().is_empty() && typed.contains(&w.text))
            .collect();
        inside.sort_by_key(|w| std::cmp::Reverse(w.text.len()));
        let mut shown = typed.clone();
        for w in inside {
            let redacted = self.shown_words(w);
            if redacted != w.text {
                shown = shown.replace(&w.text, &redacted);
            }
        }
        if shown == typed { text.into() } else { shown }
    }
    /// The approval ledger as reviews of `agent` see it.
    /// `once`: the review may be shown what `agent` may use for one time.
    pub(crate) fn approval_context(
        &self,
        agent: &str,
        once: bool,
    ) -> std::result::Result<Value, crate::approval_ledger::LedgerError> {
        let usable = if once {
            self.usable_once(agent)
        } else {
            vec![]
        };
        self.ledger.context(agent, &usable)
    }
    /// The one-time permissions an action of `agent` may use, as reviews are shown
    /// them: only until the user writes to it again, and only from a message delivered
    /// in this session, never one a fork copied.
    pub(crate) fn usable_once(&self, agent: &str) -> Vec<&crate::LedgerEntry> {
        let usable = self.ledger.once_for(agent).filter(|e| {
            self.deliveries.own(&e.source.message)
                && !self.deliveries.since(agent, e.source.sequence)
        });
        usable
            .take(crate::approval_ledger::ONE_TIME_SHOWN)
            .collect()
    }
    /// The user acted on `agent`'s work but it could not be recorded: what they allowed
    /// it for one time ends all the same, as far as this session goes.
    pub(crate) fn user_acted_unrecorded(&mut self, agent: &str) {
        self.deliveries.expire(agent, self.sequence);
    }
    /// The ids of the live standing permissions, at every level.
    pub(crate) fn standing_permissions(&self) -> Vec<String> {
        self.ledger.standing()
    }
    fn note_agent_scope_activity(&mut self, agent_id: &str, new_status: &str) {
        let has_exclusive = self
            .scopes
            .get(agent_id)
            .is_some_and(|s| s.exclusive && !s.paths.is_empty());
        if !has_exclusive {
            return;
        }
        let is_active = |s: &str| {
            !matches!(
                s,
                "done" | "failed" | "roadblocked" | "killed" | "interrupted"
            )
        };
        let prev_active = self
            .agents
            .get(agent_id)
            .is_some_and(|a| !a.hidden() && is_active(&a.status));
        let next_active = is_active(new_status);
        if prev_active != next_active {
            self.scope_epoch = self.scope_epoch.wrapping_add(1);
        }
    }

    /// The changes of the ledger, the messages the user typed, and the active
    /// scope/ownership epoch. A one-time permission or safety review is checked
    /// against every change when it is used.
    pub(crate) fn approval_stamp(&self) -> (u64, u64, u64) {
        (
            self.ledger.changes(),
            self.user_words.len() as u64,
            self.scope_epoch,
        )
    }
    /// The project and global rules, as just loaded. `None` if nothing changed;
    /// else why a level newly cannot be read, if one newly cannot.
    pub(crate) fn set_ledger_levels(
        &mut self,
        levels: crate::approval_ledger::Levels,
    ) -> Option<Option<String>> {
        self.ledger.set_levels(levels)
    }
    /// Hands `forget` the messages whose words stopped counting since the last
    /// call, each with the session it was sent in.
    pub(crate) fn forget_withdrawn(&mut self, forget: impl FnOnce(&[(String, String)])) {
        self.ledger.forget_withdrawn(forget);
    }
    /// Hands `messages` out again next time: they could not be forgotten.
    pub(crate) fn withdrawn_again(&mut self, messages: Vec<(String, String)>) {
        self.ledger.withdrawn_again(messages);
    }
    /// Why the project or the global rules cannot be read, if one cannot.
    pub(crate) fn ledger_error(&self) -> Option<String> {
        self.ledger.error().map(str::to_owned)
    }
    /// The rules of every level, with those that ended.
    pub(crate) fn approvals(&self) -> Vec<crate::LedgerEntry> {
        self.ledger.all()
    }
    /// The live rules of every level.
    pub(crate) fn live_rules(&self) -> Vec<crate::LedgerEntry> {
        self.ledger.live().cloned().collect()
    }
    /// Whether the words of the message `message` count for nothing.
    pub(crate) fn withdrawn_message(&self, message: &str) -> bool {
        self.ledger.shown(message) == crate::approval_ledger::Shown::Withdrawn
    }
    /// The live session rule `id`.
    pub(crate) fn session_rule(&self, id: &str) -> Option<crate::LedgerEntry> {
        self.ledger.session_rule(id).cloned()
    }
    /// The requests of the ledger the user has not answered.
    pub(crate) fn ledger_requests(&self) -> Vec<crate::LedgerRequest> {
        self.ledger.requests().cloned().collect()
    }
    pub(crate) fn ledger_request(&self, id: &str) -> Option<crate::LedgerRequest> {
        self.ledger.request(id).cloned()
    }
    /// What the user typed in a message a rule links to, as the ledger shows it:
    /// from this session's journal, or as a stored rule keeps it.
    pub(crate) fn linked_words(&self, session: &str, message: &str) -> Option<String> {
        // Withdrawn wherever that happened, as in the session it was sent in.
        if self.ledger.stored_withdrawn(session, message) {
            return None;
        }
        match self.words(message) {
            Some(words) => Some(self.shown_words(words)),
            None => self.ledger.stored_words(session, message),
        }
    }
    pub(crate) fn approvals_speak(&self) -> bool {
        self.ledger.speaks()
    }
    /// The oldest message not written into the ledger yet.
    pub(crate) fn unread_words(&self) -> Option<&crate::user_words::UserWords> {
        self.ledger.next()
    }
    /// Bounded newest unread user messages (in chronological order) not yet written
    /// into the approval ledger, plus whether any content was omitted.
    pub(crate) fn unread_user_words_bounded(&self, max_bytes: usize) -> (Vec<String>, bool) {
        self.ledger
            .unread_tail_bounded(max_bytes, |w| self.shown_words(w))
    }
    pub(crate) fn shown_message_words(&self, message: &str) -> Option<String> {
        self.words(message).map(|words| self.shown_words(words))
    }
    fn words(&self, message: &str) -> Option<&crate::user_words::UserWords> {
        self.user_words.iter().find(|w| w.message == message)
    }
    #[cfg(all(test, unix))]
    pub(crate) fn skill_request_body_parses(&self) -> usize {
        self.skill_request_body_parses
    }
    #[cfg(test)]
    pub(crate) fn user_words(&self) -> &[crate::user_words::UserWords] {
        &self.user_words
    }
    /// Latest task-job or agent report by durable event order (also rebuilt on replay).
    pub(crate) fn latest_report(&self, id: &str) -> Option<&str> {
        self.latest_reports
            .get(id)
            .map(|(_, report)| report.as_str())
    }
    /// Project report order and user words from newly committed or replayed events.
    fn heard(&mut self, envelope: &EventEnvelope) {
        if let HistoryEvent::SkillSuggestion { suggestion } = &envelope.event {
            self.skill_suggestion_events
                .entry(suggestion.id.clone())
                .or_insert_with(|| envelope.id.clone());
        }
        let report = match &envelope.event {
            HistoryEvent::AgentReport { report, .. } => Some((envelope.agent_id.as_str(), report)),
            HistoryEvent::JobUpdate { job } if job.kind == "task" => {
                job.agent_id.as_deref().zip(job.report.as_ref())
            }
            _ => None,
        };
        if let Some((agent, report)) = report
            && self
                .latest_reports
                .get(agent)
                .is_none_or(|(sequence, _)| *sequence < envelope.sequence)
        {
            self.latest_reports
                .insert(agent.into(), (envelope.sequence, report.clone()));
        }
        if let HistoryEvent::User { text, .. } = &envelope.event
            && envelope.words.is_some()
        {
            static FRAME: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
                regex::Regex::new(r#"^<skill id="([a-zA-Z0-9_-]{1,64})" name="([^"]*)">"#).unwrap()
            });
            for frame in crate::user_words::outer_frames(text) {
                if let Some(captures) = FRAME.captures(frame)
                    && frame.ends_with(&format!("</skill id=\"{}\">", &captures[1]))
                {
                    self.loaded_skills
                        .entry(envelope.agent_id.clone())
                        .or_default()
                        .insert(
                            captures[2]
                                .replace("&quot;", "\"")
                                .replace("&lt;", "<")
                                .replace("&gt;", ">")
                                .replace("&amp;", "&"),
                        );
                }
            }
        }
        if envelope.words.is_some() {
            // A fork keeps the session id of what it copied.
            let own = envelope.session_id == self.header.id;
            let e = envelope;
            self.deliveries.heard(&e.agent_id, &e.id, e.sequence, own);
        }
        if let Some(text) = envelope.words.as_ref().filter(|t| !t.trim().is_empty()) {
            let words = crate::user_words::UserWords {
                message: envelope.id.clone(),
                sequence: envelope.sequence,
                agent: envelope.agent_id.clone(),
                time: envelope.ts.clone(),
                text: text.clone(),
            };
            self.ledger.said(&words);
            self.user_words.push(words);
        }
        if envelope.agent_id == "root"
            && (matches!(&envelope.event, HistoryEvent::User { .. })
                || matches!(
                    &envelope.event,
                    HistoryEvent::Message { from, to, .. } if to == "root" && from != "harness"
                ))
        {
            self.latest_root_history_message_seq =
                self.latest_root_history_message_seq.max(envelope.sequence);
        }
        if let Some(tr) = &envelope.root_steer_transition {
            let entry = self
                .root_steers
                .entry(tr.steer_id.clone())
                .or_insert_with(|| RootSteerRecord {
                    steer_id: tr.steer_id.clone(),
                    text: String::new(),
                    harness: String::new(),
                    status: tr.status,
                    reason: tr.reason.clone(),
                    sequence: envelope.sequence,
                    dispatched_sequence: envelope.sequence,
                });
            entry.status = tr.status;
            if tr.reason.is_some() {
                entry.reason = tr.reason.clone();
            }
            entry.sequence = envelope.sequence;
        }
        if let HistoryEvent::RootSteer {
            steer_id,
            status,
            text,
            harness,
            reason,
        } = &envelope.event
        {
            let entry =
                self.root_steers
                    .entry(steer_id.clone())
                    .or_insert_with(|| RootSteerRecord {
                        steer_id: steer_id.clone(),
                        text: text.clone(),
                        harness: harness.clone(),
                        status: *status,
                        reason: reason.clone(),
                        sequence: envelope.sequence,
                        dispatched_sequence: envelope.sequence,
                    });
            if *status == RootSteerStatus::Dispatched && envelope.words.is_some() {
                entry.dispatched_sequence = envelope.sequence;
            }
            entry.status = *status;
            if !text.is_empty() {
                entry.text = text.clone();
            }
            if !harness.is_empty() {
                entry.harness = harness.clone();
            }
            if reason.is_some() {
                entry.reason = reason.clone();
            }
            entry.sequence = envelope.sequence;
        }
        if let HistoryEvent::ApprovalLedger { change } = &envelope.event {
            let at = (envelope.sequence, envelope.session_id.as_str());
            self.ledger.apply(change, at, &self.header.id);
        }
    }
    /// The recorded parent chain above `id`, nearest first (excluding `id`).
    pub(crate) fn ancestors<'a>(&'a self, id: &'a str) -> impl Iterator<Item = &'a str> {
        std::iter::successors(Some(id), |id| {
            self.agents.get(*id).and_then(|a| a.parent_id.as_deref())
        })
        .skip(1)
    }
    /// How many recorded ancestors `id` has (the root is depth 0).
    pub(crate) fn depth(&self, id: &str) -> usize {
        self.ancestors(id).count()
    }
    pub(crate) fn is_persisted(&self) -> bool {
        self.persisted
    }
    pub fn is_closed(&self) -> bool {
        self.closed
    }
    pub fn sequence_number(&self) -> u64 {
        self.sequence
    }
    pub fn latest_message_sequence(&self, to: &str, from: &str) -> u64 {
        self.message_sequences
            .get(&(to.into(), from.into()))
            .copied()
            .unwrap_or(0)
    }

    pub fn create(store: &ConfigStore, cwd: PathBuf, settings: SessionSettings) -> Result<Self> {
        let root = store.directories().data.join("sessions");
        let id = Uuid::new_v4().to_string();
        let dir = root.join(&id);
        let header = SessionHeader {
            id,
            cwd,
            created_at: now(),
            title: String::new(),
            title_source: TitleSource::Auto,
            title_turns: 0,
            title_generation: 0,
            fork_of: None,
            goal: None,
        };
        let agent = AgentRecord {
            agent_id: "root".into(),
            parent_id: None,
            agent: "build".into(),
            model: settings
                .model
                .clone()
                .or(store.config().default_model.clone()),
            status: "waiting".into(),
            created_at: now(),
            stable_prompt: crate::BUILD_PROMPT.into(),
        };
        Ok(Self {
            dir,
            header,
            settings,
            agents: BTreeMap::from([("root".into(), agent)]),
            histories: BTreeMap::new(),
            contexts: BTreeMap::from([("root".into(), 1)]),
            totals: SessionTotals::default(),
            usage_calls_seen: BTreeSet::new(),
            agent_totals: BTreeMap::new(),
            contracts: BTreeMap::new(),
            questions: BTreeMap::new(),
            mailbox: BTreeMap::new(),
            root_mail_suspended: false,
            token: Uuid::new_v4().to_string(),
            read_only: false,
            closed: false,
            persisted: false,
            release_on_drop: true,
            requests: BTreeMap::new(),
            agent_updated: BTreeMap::new(),
            agent_activity: BTreeMap::new(),
            last_actions: BTreeMap::new(),
            last_tools: BTreeMap::new(),
            agent_reports: BTreeMap::new(),
            latest_reports: BTreeMap::new(),
            partial_reports: BTreeMap::new(),
            finalizing: BTreeSet::new(),
            growth_pending: BTreeMap::new(),
            user_queue: BTreeMap::new(),
            user_inbox: Vec::new(),
            user_action_delivered: BTreeSet::new(),
            heartbeats: BTreeMap::new(),
            goal_generation: 0,
            pending_heartbeat_ends: BTreeMap::new(),
            #[cfg(test)]
            fail_next_heartbeat_appends: 0,
            #[cfg(test)]
            fail_next_root_steer_appends: 0,
            #[cfg(test)]
            fail_next_usage_appends: 0,
            root_steers: BTreeMap::new(),
            latest_root_history_message_seq: 0,
            pending_write_calls: BTreeMap::new(),
            changed_files: BTreeMap::new(),
            decisions: BTreeMap::new(),
            descriptions: BTreeMap::new(),
            used: BTreeMap::new(),
            shed: BTreeSet::new(),
            released: BTreeMap::new(),
            sequence: 0,
            turn_id: None,
            attempt_id: None,
            activities: BTreeMap::new(),
            jobs: BTreeMap::new(),
            executions: BTreeMap::new(),
            descendant_launches: BTreeMap::new(),
            launches_seen: BTreeSet::new(),
            task_call_agents: BTreeMap::new(),
            message_sequences: BTreeMap::new(),
            settings_told: BTreeMap::new(),
            skill_suggestions: BTreeMap::new(),
            skill_suggestion_events: BTreeMap::new(),
            loaded_skills: BTreeMap::new(),
            pending_skill_calls: BTreeMap::new(),
            skill_tool_names: BTreeMap::new(),
            skill_request_names: BTreeMap::new(),
            #[cfg(test)]
            skill_request_body_parses: 0,
            guidance_selections: BTreeMap::new(),
            subscriptions: BTreeMap::new(),
            subscription_pending: BTreeMap::new(),
            local_commands: BTreeMap::new(),
            wait_edges: BTreeMap::new(),
            scopes: BTreeMap::new(),
            scope_epoch: 0,
            scope_requests: BTreeMap::new(),
            scope_owner_records: BTreeMap::new(),
            scope_resolution_notices: BTreeSet::new(),
            user_words: Vec::new(),
            deliveries: Default::default(),
            ledger: Default::default(),
            model_turns: BTreeMap::new(),
            model_reminders: BTreeMap::new(),
        })
    }
    /// Materialize and lock only when an operation needs durable state.
    pub fn ensure_persisted(&mut self) -> Result<()> {
        if self.closed {
            return Err(bad("session is closed"));
        }
        if self.persisted {
            return Ok(());
        }
        fs::create_dir_all(self.dir.parent().unwrap()).map_err(bad)?;
        create_private_dir(&self.dir)?;
        let result = (|| {
            let _guard = Guard::acquire(&self.dir)?;
            let lock = LockRecord {
                pid: std::process::id(),
                host: host(),
                started_at: now(),
                token: self.token.clone(),
            };
            let mut file = OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(self.dir.join("lock.json"))
                .map_err(bad)?;
            serde_json::to_writer(&mut file, &lock).map_err(bad)?;
            file.sync_all().map_err(bad)?;
            fs::create_dir(self.dir.join("assets")).map_err(bad)?;
            for agent in self.agents.values() {
                let path = self.dir.join("agents").join(&agent.agent_id);
                fs::create_dir_all(path.join("contexts")).map_err(bad)?;
                write_json(&path.join("agent.json"), agent)?;
                File::create(context_path(
                    &self.dir,
                    &agent.agent_id,
                    self.contexts[&agent.agent_id],
                ))
                .map_err(bad)?;
            }
            write_json(&self.dir.join("settings.json"), &self.settings)?;
            write_json(&self.dir.join("session.json"), &self.header)
        })();
        if result.is_err() {
            let _ = fs::remove_dir_all(&self.dir);
        }
        result?;
        self.persisted = true;
        Ok(())
    }
    pub fn load(store: &ConfigStore, id: &str, claim: bool) -> Result<Self> {
        valid_id(id)?;
        let dir = store.directories().data.join("sessions").join(id);
        let _guard = Guard::acquire(&dir)?;
        let header: SessionHeader = read_json(&dir.join("session.json"))?;
        if header.id != id {
            return Err(bad("session header id does not match requested id"));
        }
        let existing = status(&dir, None, false)?;
        if let Some(h) = existing.holder
            && !claim
        {
            return Err(EngineError {
                kind: ErrorKind::LockConflict,
                message: format!(
                    "session {id} locked by pid {} on {} since {} (pid alive here: {:?}); use --fork {id} or --resume {id} --claim-lock",
                    h.pid, h.host, h.started_at, existing.pid_alive
                ),
                retryable: false,
                retry_after_secs: None,
                context_limit: None,
            });
        }
        let lock = LockRecord {
            pid: std::process::id(),
            host: host(),
            started_at: now(),
            token: Uuid::new_v4().to_string(),
        };
        if claim {
            // The stable .guard serializes claim with every writer's check+append.
            write_json(&dir.join("lock.json"), &lock)?;
        } else {
            let mut file = OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(dir.join("lock.json"))
                .map_err(bad)?;
            serde_json::to_writer(&mut file, &lock).map_err(bad)?;
            file.sync_all().map_err(bad)?;
        }
        let mut restarted_goal = None;
        let result = (|| {
            let settings = read_json(&dir.join("settings.json"))?;
            let all = read_contexts(&dir)?;
            let mut agents = BTreeMap::new();
            for id in all.keys() {
                let record: AgentRecord =
                    read_json(&dir.join("agents").join(id).join("agent.json"))?;
                agents.insert(id.clone(), record);
            }
            let mut journal = Self {
                dir: dir.clone(),
                header,
                settings,
                agents,
                histories: BTreeMap::new(),
                contexts: BTreeMap::new(),
                totals: SessionTotals::default(),
                usage_calls_seen: BTreeSet::new(),
                agent_totals: BTreeMap::new(),
                contracts: BTreeMap::new(),
                questions: BTreeMap::new(),
                mailbox: BTreeMap::new(),
                root_mail_suspended: false,
                token: lock.token.clone(),
                read_only: false,
                closed: false,
                persisted: true,
                release_on_drop: true,
                requests: BTreeMap::new(),
                agent_updated: BTreeMap::new(),
                agent_activity: BTreeMap::new(),
                last_actions: BTreeMap::new(),
                last_tools: BTreeMap::new(),
                agent_reports: BTreeMap::new(),
                latest_reports: BTreeMap::new(),
                partial_reports: BTreeMap::new(),
                finalizing: BTreeSet::new(),
                growth_pending: BTreeMap::new(),
                user_queue: BTreeMap::new(),
                user_inbox: Vec::new(),
                user_action_delivered: BTreeSet::new(),
                heartbeats: BTreeMap::new(),
                goal_generation: 0,
                pending_heartbeat_ends: BTreeMap::new(),
                #[cfg(test)]
                fail_next_heartbeat_appends: 0,
                #[cfg(test)]
                fail_next_root_steer_appends: 0,
                #[cfg(test)]
                fail_next_usage_appends: 0,
                root_steers: BTreeMap::new(),
                latest_root_history_message_seq: 0,
                pending_write_calls: BTreeMap::new(),
                changed_files: BTreeMap::new(),
                decisions: BTreeMap::new(),
                descriptions: BTreeMap::new(),
                used: BTreeMap::new(),
                shed: BTreeSet::new(),
                released: BTreeMap::new(),
                sequence: 0,
                turn_id: None,
                attempt_id: None,
                activities: BTreeMap::new(),
                jobs: BTreeMap::new(),
                executions: BTreeMap::new(),
                descendant_launches: BTreeMap::new(),
                launches_seen: BTreeSet::new(),
                task_call_agents: BTreeMap::new(),
                message_sequences: BTreeMap::new(),
                settings_told: BTreeMap::new(),
                skill_suggestions: BTreeMap::new(),
                skill_suggestion_events: BTreeMap::new(),
                loaded_skills: BTreeMap::new(),
                pending_skill_calls: BTreeMap::new(),
                skill_tool_names: BTreeMap::new(),
                skill_request_names: BTreeMap::new(),
                #[cfg(test)]
                skill_request_body_parses: 0,
                guidance_selections: BTreeMap::new(),
                subscriptions: BTreeMap::new(),
                subscription_pending: BTreeMap::new(),
                local_commands: BTreeMap::new(),
                wait_edges: BTreeMap::new(),
                scopes: BTreeMap::new(),
                scope_epoch: 0,
                scope_requests: BTreeMap::new(),
                scope_owner_records: BTreeMap::new(),
                scope_resolution_notices: BTreeSet::new(),
                user_words: Vec::new(),
                deliveries: Default::default(),
                ledger: Default::default(),
                model_turns: BTreeMap::new(),
                model_reminders: BTreeMap::new(),
            };
            let mut metadata_events = vec![];
            for (id, contexts) in all {
                let newest = contexts.keys().next_back().copied().unwrap_or(1);
                journal.contexts.insert(id.clone(), newest);
                for (n, events) in contexts {
                    for envelope in events {
                        journal.sequence = journal.sequence.max(envelope.sequence);
                        metadata_events.push((id.clone(), envelope.clone()));
                        if n == newest {
                            reduce(
                                journal.histories.entry(id.clone()).or_default(),
                                &envelope.event,
                            );
                        }
                    }
                }
            }
            metadata_events.sort_by(|(_, a), (_, b)| {
                a.sequence.cmp(&b.sequence).then_with(|| a.ts.cmp(&b.ts))
            });
            for (id, envelope) in metadata_events {
                // A fork owns new title state; copied ancestor events retain their session ID.
                if !matches!(envelope.event, HistoryEvent::TitleChange { .. })
                    || envelope.session_id == journal.header.id
                {
                    if let Some(record) = crate::decisions::automatic(&envelope) {
                        journal.decisions.entry(record.id.clone()).or_insert(record);
                    }
                    journal.heard(&envelope);
                    journal.metadata(&id, &envelope.event);
                    journal.note_changed_files(&id, &envelope.event, &envelope.ts);
                    journal.note_use(&id, &envelope, None);
                    journal
                        .agent_activity
                        .insert(id.clone(), envelope.ts.clone());
                }
                if matches!(envelope.event, HistoryEvent::AgentState { .. }) {
                    journal.agent_updated.insert(id.clone(), envelope.ts);
                }
            }
            for item in journal.user_queue.values_mut() {
                if item.terminal_id.is_some() {
                    item.terminal_id = None;
                }
                if item.status == UserActionStatus::Running {
                    item.status = UserActionStatus::Opened;
                }
            }
            if let Some(run) = &mut journal.header.goal {
                if run.disposition == "running" {
                    run.transition("paused", Some("restart".into()));
                    restarted_goal = Some(run.clone());
                }
                write_json(&journal.dir.join("session.json"), &journal.header)?;
            }
            // Metadata replay already consumed delivered reminders in sequence order.
            Ok(journal)
        })();
        if result.is_err() {
            let _ = fs::remove_file(dir.join("lock.json"));
        }
        drop(_guard);
        let mut journal = result?;
        if let Some(state) = restarted_goal {
            journal.append(
                "root",
                HistoryEvent::GoalState {
                    state: Box::new(state),
                },
            )?;
        }
        Ok(journal)
    }
    pub fn fork(store: &ConfigStore, id: &str, point: Option<ForkPoint>) -> Result<Self> {
        valid_id(id)?;
        let dir = store.directories().data.join("sessions").join(id);
        let _guard = Guard::acquire(&dir)?;
        let header: SessionHeader = read_json(&dir.join("session.json"))?;
        if header.id != id {
            return Err(bad("source session header id does not match requested id"));
        }
        let settings = read_json(&dir.join("settings.json"))?;
        let contexts = read_contexts(&dir)?;
        let mut agents = BTreeMap::new();
        for id in contexts.keys() {
            agents.insert(
                id.clone(),
                read_json(&dir.join("agents").join(id).join("agent.json"))?,
            );
        }
        let snapshot = SessionSnapshot {
            version: 1,
            header,
            settings,
            agents,
            contexts,
        };
        Self::restore(store, snapshot, point)
    }
    pub fn restore(
        store: &ConfigStore,
        mut snapshot: SessionSnapshot,
        point: Option<ForkPoint>,
    ) -> Result<Self> {
        if snapshot.version != 1 {
            return Err(bad("unsupported snapshot version"));
        }
        let source = snapshot.header.id.clone();
        valid_id(&source)?;
        let explicit_point = point.is_some();
        let point = point.unwrap_or_else(|| {
            let (context, events) = snapshot
                .contexts
                .get("root")
                .and_then(|c| c.last_key_value())
                .map(|(n, e)| (*n, e.len()))
                .unwrap_or((1, 0));
            ForkPoint {
                session_id: source.clone(),
                agent_id: "root".into(),
                context,
                line: events,
            }
        });
        valid_id(&point.agent_id)?;
        let events = snapshot
            .contexts
            .get(&point.agent_id)
            .and_then(|c| c.get(&point.context))
            .ok_or_else(|| bad("fork context not found"))?;
        if point.line > events.len() {
            return Err(bad("fork line is past end of context"));
        }
        let boundary = if !explicit_point {
            now()
        } else if point.line == 0 {
            snapshot
                .contexts
                .get(&point.agent_id)
                .and_then(|contexts| contexts.range(..point.context).next_back())
                .and_then(|(_, events)| events.last())
                .map(|e| e.ts.clone())
                .or_else(|| {
                    snapshot
                        .agents
                        .get(&point.agent_id)
                        .map(|a| a.created_at.clone())
                })
                .unwrap_or_else(|| snapshot.header.created_at.clone())
        } else {
            events[point.line - 1].ts.clone()
        };
        let id = Uuid::new_v4().to_string();
        let root = store.directories().data.join("sessions");
        fs::create_dir_all(&root).map_err(bad)?;
        let dir = root.join(&id);
        create_private_dir(&dir)?;
        snapshot.header.id = id.clone();
        snapshot.header.created_at = now();
        snapshot.header.title.clear();
        snapshot.header.title_source = TitleSource::Auto;
        snapshot.header.title_turns = 0;
        snapshot.header.title_generation = 0;
        snapshot.header.goal = None;
        snapshot.header.fork_of = Some(ForkPoint {
            session_id: source,
            ..point.clone()
        });
        write_json(&dir.join("session.json"), &snapshot.header)?;
        write_json(&dir.join("settings.json"), &snapshot.settings)?;
        fs::create_dir(dir.join("assets")).map_err(bad)?;
        // What the user revoked stays revoked, whichever point the fork starts at.
        let mut revoked: Vec<EventEnvelope> = snapshot
            .contexts
            .get("root")
            .into_iter()
            .flat_map(|contexts| contexts.values().flatten())
            .filter(|e| {
                let HistoryEvent::ApprovalLedger { change } = &e.event else {
                    return false;
                };
                matches!(change, crate::LedgerChange::Revoke { .. })
            })
            .cloned()
            .collect();
        let last_root = snapshot.contexts.get("root").and_then(|contexts| {
            contexts
                .iter()
                .filter(|(n, events)| {
                    if point.agent_id == "root" {
                        **n <= point.context
                    } else {
                        **n == 1 || events.first().is_none_or(|e| e.ts <= boundary)
                    }
                })
                .map(|(n, _)| *n)
                .next_back()
        });
        for (agent, record) in &snapshot.agents {
            if (agent != "root" && record.created_at > boundary)
                || !record
                    .parent_id
                    .as_ref()
                    .is_none_or(|p| retained_parent(&snapshot.agents, p, &boundary))
            {
                continue;
            }
            valid_id(agent)?;
            let path = dir.join("agents").join(agent);
            fs::create_dir_all(path.join("contexts")).map_err(bad)?;
            write_json(&path.join("agent.json"), record)?;
            if let Some(contexts) = snapshot.contexts.get(agent) {
                for (n, events) in contexts {
                    if agent == &point.agent_id && *n > point.context {
                        continue;
                    }
                    if agent != &point.agent_id
                        && *n > 1
                        && events.first().is_some_and(|e| e.ts > boundary)
                    {
                        continue;
                    }
                    let mut file = File::create(context_path(&dir, agent, *n)).map_err(bad)?;
                    for (i, envelope) in events.iter().enumerate() {
                        if agent == &point.agent_id && *n == point.context && i >= point.line {
                            break;
                        }
                        // A tree fork is one point in time, including siblings already alive then.
                        if envelope.ts > boundary {
                            break;
                        }
                        serde_json::to_writer(&mut file, envelope).map_err(bad)?;
                        file.write_all(b"\n").map_err(bad)?;
                        revoked.retain(|e| e.id != envelope.id);
                    }
                    if agent == "root" && Some(*n) == last_root {
                        for envelope in &revoked {
                            serde_json::to_writer(&mut file, envelope).map_err(bad)?;
                            file.write_all(b"\n").map_err(bad)?;
                        }
                    }
                    file.sync_all().map_err(bad)?;
                }
            }
        }
        // Assets are immutable attachments; copy without following symlink directories.
        let source_assets = store
            .directories()
            .data
            .join("sessions")
            .join(&snapshot.header.fork_of.as_ref().unwrap().session_id)
            .join("assets");
        if source_assets.is_dir() {
            copy_assets(&source_assets, &dir.join("assets"))?;
        }
        let source_jobs = store
            .directories()
            .data
            .join("sessions")
            .join(&snapshot.header.fork_of.as_ref().unwrap().session_id)
            .join("jobs");
        if source_jobs.is_dir() {
            copy_assets(&source_jobs, &dir.join("jobs"))?;
        }
        let source_outputs = store
            .directories()
            .data
            .join("sessions")
            .join(&snapshot.header.fork_of.as_ref().unwrap().session_id)
            .join("outputs");
        if source_outputs.is_dir() {
            copy_assets(&source_outputs, &dir.join("outputs"))?;
        }
        Self::load(store, &id, false)
    }
    pub fn snapshot(&self) -> Result<SessionSnapshot> {
        let _guard = if self.persisted {
            Some(Guard::acquire(&self.dir)?)
        } else {
            None
        };
        Ok(SessionSnapshot {
            version: 1,
            header: self.header.clone(),
            settings: self.settings.clone(),
            agents: self.agents.clone(),
            contexts: if self.persisted {
                read_contexts(&self.dir)?
            } else {
                BTreeMap::from([("root".into(), BTreeMap::from([(1, vec![])]))])
            },
        })
    }
    pub fn lock_status(&self) -> Result<LockStatus> {
        if !self.persisted {
            return Ok(LockStatus {
                title: self.header.title.clone(),
                holder: None,
                owned: false,
                read_only: self.read_only,
                pid_alive: None,
            });
        }
        let _guard = Guard::acquire(&self.dir)?;
        status(&self.dir, Some(&self.token), self.read_only)
    }
    fn verify(&mut self) -> Result<()> {
        if self.closed {
            return Err(EngineError::bad("session is closed"));
        }
        if self.read_only || !status(&self.dir, Some(&self.token), self.read_only)?.owned {
            self.read_only = true;
            return Err(EngineError {
                kind: ErrorKind::ReadOnly,
                message: "session claimed by another process".into(),
                retryable: false,
                retry_after_secs: None,
                context_limit: None,
            });
        }
        Ok(())
    }
    pub fn with_owner<T>(
        &mut self,
        action: impl FnOnce() -> anyhow::Result<T>,
    ) -> anyhow::Result<T> {
        self.ensure_persisted()?;
        let _guard = Guard::acquire(&self.dir)?;
        self.verify()?;
        action()
    }
    pub fn check_owner(&mut self) -> Result<()> {
        if !self.persisted {
            return if self.closed {
                Err(bad("session is closed"))
            } else {
                Ok(())
            };
        }
        let _guard = Guard::acquire(&self.dir)?;
        self.verify()
    }
    pub fn append(&mut self, agent: &str, event: HistoryEvent) -> Result<EventEnvelope> {
        self.append_typed(agent, event, None)
    }
    /// Appends two events to `agent`'s context file in a single write so they
    /// either both commit on disk or neither does.
    pub(crate) fn append_pair(
        &mut self,
        agent: &str,
        first: HistoryEvent,
        second: HistoryEvent,
    ) -> Result<(EventEnvelope, EventEnvelope)> {
        self.ensure_persisted()?;
        let _guard = Guard::acquire(&self.dir)?;
        self.verify()?;
        #[cfg(test)]
        if (matches!(first, HistoryEvent::HeartbeatUpserted { .. })
            || matches!(second, HistoryEvent::HeartbeatUpserted { .. }))
            && self.fail_next_heartbeat_appends > 0
        {
            self.fail_next_heartbeat_appends -= 1;
            return Err(bad("injected heartbeat write failure"));
        }
        #[cfg(test)]
        if (matches!(first, HistoryEvent::RootSteer { .. })
            || matches!(second, HistoryEvent::RootSteer { .. }))
            && self.fail_next_root_steer_appends > 0
        {
            self.fail_next_root_steer_appends -= 1;
            return Err(bad("injected root_steer write failure"));
        }
        let context = *self
            .contexts
            .get(agent)
            .ok_or_else(|| bad("agent is not registered"))?;
        let ts = now();
        let make_envelope = |seq: u64, mut event: HistoryEvent| -> EventEnvelope {
            let attempt_id = match &event {
                HistoryEvent::Usage { usage } => Some(usage.call_id.clone()),
                HistoryEvent::User { .. }
                | HistoryEvent::SystemReminder { .. }
                | HistoryEvent::SettingChange { .. }
                | HistoryEvent::Message { .. }
                | HistoryEvent::QuestionsAnswered { .. } => None,
                _ => self.activities.get(agent).and_then(|a| a.1.clone()),
            };
            let event_id = Uuid::new_v4().to_string();
            crate::injection::canonicalize_fresh(&mut event, &event_id);
            EventEnvelope {
                version: 1,
                id: event_id,
                session_id: self.header.id.clone(),
                agent_id: agent.into(),
                turn_id: self.activities.get(agent).map(|a| a.0.clone()),
                attempt_id,
                sequence: seq,
                ts: ts.clone(),
                words: None,
                root_steer_transition: None,
                event,
            }
        };
        let env1 = make_envelope(self.sequence + 1, first);
        let env2 = make_envelope(self.sequence + 2, second);
        let mut bytes = serde_json::to_vec(&env1).map_err(bad)?;
        bytes.push(b'\n');
        serde_json::to_writer(&mut bytes, &env2).map_err(bad)?;
        bytes.push(b'\n');
        let mut file = OpenOptions::new()
            .create(true)
            .read(true)
            .append(true)
            .open(context_path(&self.dir, agent, context))
            .map_err(bad)?;
        append_context(&mut file, &bytes).map_err(bad)?;
        self.sequence += 2;
        for env in [&env1, &env2] {
            self.heard(env);
            self.metadata(agent, &env.event);
            self.note_changed_files(agent, &env.event, &env.ts);
            self.note_use(agent, env, boot_time());
            self.agent_activity.insert(agent.into(), env.ts.clone());
            if matches!(env.event, HistoryEvent::GoalState { .. })
                || (agent == "root" && matches!(env.event, HistoryEvent::Goal { .. }))
            {
                write_json(&self.dir.join("session.json"), &self.header)?;
            }
            if matches!(env.event, HistoryEvent::AgentState { .. }) {
                self.agent_updated.insert(agent.into(), env.ts.clone());
            }
            reduce(self.histories.entry(agent.into()).or_default(), &env.event);
        }
        Ok((env1, env2))
    }
    /// [`Self::append`] for an event that delivers `words` the user typed.
    pub fn append_typed(
        &mut self,
        agent: &str,
        event: HistoryEvent,
        words: Option<String>,
    ) -> Result<EventEnvelope> {
        self.append_with_meta(agent, event, words, None)
    }
    /// Single-line crash-atomic append carrying optional `words` and/or an
    /// embedded [`RootSteerTransition`] on the same JSONL record.
    pub(crate) fn append_with_meta(
        &mut self,
        agent: &str,
        mut event: HistoryEvent,
        words: Option<String>,
        root_steer_transition: Option<RootSteerTransition>,
    ) -> Result<EventEnvelope> {
        self.ensure_persisted()?;
        let _guard = Guard::acquire(&self.dir)?;
        self.verify()?;
        #[cfg(test)]
        if matches!(event, HistoryEvent::HeartbeatUpserted { .. })
            && self.fail_next_heartbeat_appends > 0
        {
            self.fail_next_heartbeat_appends -= 1;
            return Err(bad("injected heartbeat write failure"));
        }
        #[cfg(test)]
        if matches!(event, HistoryEvent::Usage { .. }) && self.fail_next_usage_appends > 0 {
            self.fail_next_usage_appends -= 1;
            return Err(bad("injected usage write failure"));
        }
        #[cfg(test)]
        if (matches!(event, HistoryEvent::RootSteer { .. }) || root_steer_transition.is_some())
            && self.fail_next_root_steer_appends > 0
        {
            self.fail_next_root_steer_appends -= 1;
            return Err(bad("injected root steer journal failure"));
        }
        self.sequence += 1;
        let attempt_id = match &event {
            HistoryEvent::Usage { usage } => Some(usage.call_id.clone()),
            HistoryEvent::User { .. }
            | HistoryEvent::SystemReminder { .. }
            | HistoryEvent::SettingChange { .. }
            | HistoryEvent::Message { .. }
            | HistoryEvent::QuestionsAnswered { .. } => None,
            _ => self.activities.get(agent).and_then(|a| a.1.clone()),
        };
        let event_id = Uuid::new_v4().to_string();
        crate::injection::canonicalize_fresh(&mut event, &event_id);
        let envelope = EventEnvelope {
            version: 1,
            id: event_id,
            session_id: self.header.id.clone(),
            agent_id: agent.into(),
            turn_id: self.activities.get(agent).map(|a| a.0.clone()),
            attempt_id,
            sequence: self.sequence,
            ts: now(),
            words,
            root_steer_transition: root_steer_transition.map(Box::new),
            event,
        };
        let context = *self
            .contexts
            .get(agent)
            .ok_or_else(|| bad("agent is not registered"))?;
        let mut file = OpenOptions::new()
            .create(true)
            .read(true)
            .append(true)
            .open(context_path(&self.dir, agent, context))
            .map_err(bad)?;
        let mut bytes = serde_json::to_vec(&envelope).map_err(bad)?;
        bytes.push(b'\n');
        append_context(&mut file, &bytes).map_err(bad)?;
        self.heard(&envelope);
        self.metadata(agent, &envelope.event);
        self.note_changed_files(agent, &envelope.event, &envelope.ts);
        self.note_use(agent, &envelope, boot_time());
        self.agent_activity
            .insert(agent.into(), envelope.ts.clone());
        if matches!(envelope.event, HistoryEvent::GoalState { .. })
            || (agent == "root" && matches!(envelope.event, HistoryEvent::Goal { .. }))
        {
            write_json(&self.dir.join("session.json"), &self.header)?;
        }
        if matches!(envelope.event, HistoryEvent::AgentState { .. }) {
            self.agent_updated.insert(agent.into(), envelope.ts.clone());
        }
        reduce(
            self.histories.entry(agent.into()).or_default(),
            &envelope.event,
        );
        Ok(envelope)
    }
    /// Notes what may have put `agent`'s conversation in its provider's prompt cache, at
    /// `uptime` if it happens now.
    fn note_use(&mut self, agent: &str, envelope: &EventEnvelope, uptime: Option<Duration>) {
        let HistoryEvent::Usage { usage } = &envelope.event else {
            return;
        };
        if usage.kind == "agent" && !usage.partial {
            self.shed.remove(agent);
        }
        let agent = match usage.kind.as_str() {
            "agent" => agent,
            // Requests of their own.
            "safety" | "compaction" | "thinking_summary" | "describe" | "helper" | "generate" => {
                return;
            }
            // A fork repeats the conversation of an agent that it does not always name.
            _ => ANY_AGENT,
        };
        self.used
            .insert(agent.into(), (envelope.ts.clone(), uptime));
    }
    /// Whether nothing has sent `agent`'s conversation, as far as it goes, for `secs`.
    pub fn idle_for(&self, agent: &str, secs: u64) -> bool {
        self.idle_at(agent, secs, chrono::Utc::now(), boot_time())
    }
    /// [`Self::idle_for`] at the time `now`, `uptime` after boot.
    fn idle_at(
        &self,
        agent: &str,
        secs: u64,
        now: chrono::DateTime<chrono::Utc>,
        uptime: Option<Duration>,
    ) -> bool {
        let limit = Duration::from_secs(secs);
        let idle = |agent| {
            let (last, used) = self.used.get(agent)?;
            let last = chrono::DateTime::parse_from_rfc3339(last).ok()?;
            let idle = now - last.with_timezone(&chrono::Utc);
            let idle = idle.to_std().unwrap_or_default();
            // The wall clock may have been set meanwhile.
            Some(match (used, uptime) {
                (Some(then), Some(now)) => idle.min(now.saturating_sub(*then)),
                _ => idle,
            })
        };
        idle(agent).is_some_and(|idle| idle > limit)
            && idle(ANY_AGENT).is_none_or(|idle| idle > limit)
            && self
                .related_idle(now.into())
                .is_none_or(|idle| idle > limit)
    }
    /// Deterministically age recorded prompt-cache usage timestamps (in memory, in
    /// persisted journal context logs, and via context file `mtime`) so cache-expiry
    /// tests never depend on wall-clock sleeps.
    #[cfg(all(test, unix))]
    pub(crate) fn backdate_use_for_test(&mut self, elapsed: Duration) {
        let delta = chrono::Duration::from_std(elapsed).expect("valid backdate duration");
        let shift_ts = |raw: &str| -> String {
            let dt =
                chrono::DateTime::parse_from_rfc3339(raw).expect("valid RFC3339 journal timestamp");
            (dt.with_timezone(&chrono::Utc) - delta)
                .to_rfc3339_opts(chrono::SecondsFormat::Micros, true)
        };
        for (ts, uptime) in self.used.values_mut() {
            *ts = shift_ts(ts);
            // Preserve monotonic `boot_time()` coverage whenever host uptime >= elapsed;
            // fall back to `None` (same as `Session::resume`) on newly booted VMs.
            *uptime = uptime.and_then(|then| then.checked_sub(elapsed));
        }
        let agents_dir = self.dir.join("agents");
        let agents = fs::read_dir(&agents_dir).expect("read session agents directory");
        for agent in agents {
            let agent = agent.expect("read agent dir entry");
            let contexts_dir = agent.path().join("contexts");
            if !contexts_dir.exists() {
                continue;
            }
            for file in fs::read_dir(&contexts_dir).expect("read contexts directory") {
                let path = file.expect("read context file entry").path();
                if path.extension().and_then(|e| e.to_str()) != Some("jsonl") {
                    continue;
                }
                let written = fs::metadata(&path).and_then(|meta| meta.modified());
                let written = written.expect("read context jsonl mtime");
                let raw = fs::read_to_string(&path).expect("read context jsonl");
                let mut out = String::with_capacity(raw.len());
                for line in raw.lines() {
                    if line.trim().is_empty() {
                        continue;
                    }
                    let mut env: EventEnvelope =
                        serde_json::from_str(line).expect("parse journal envelope");
                    // Shift every envelope uniformly so monotonic `ts` ordering
                    // (used by explicit ForkPoint and replay sorting) stays intact.
                    env.ts = shift_ts(&env.ts);
                    out.push_str(&serde_json::to_string(&env).expect("encode journal envelope"));
                    out.push('\n');
                }
                fs::write(&path, out).expect("write backdated context jsonl");
                fs::OpenOptions::new()
                    .write(true)
                    .open(&path)
                    .expect("open context jsonl for mtime update")
                    .set_modified(written - elapsed)
                    .expect("backdate context jsonl mtime");
            }
        }
    }
    /// Time since a session that shares history with this one, through session forks, was
    /// last written.
    fn related_idle(&self, now: std::time::SystemTime) -> Option<Duration> {
        let root = self.dir.parent()?;
        let source: BTreeMap<String, String> = fs::read_dir(root)
            .ok()?
            .filter_map(|entry| {
                let path = entry.ok()?.path().join("session.json");
                let header: SessionHeader = read_json(&path).ok()?;
                Some((header.id, header.fork_of?.session_id))
            })
            .collect();
        let origin = |id: &str| {
            let mut id = id;
            for _ in 0..source.len() {
                match source.get(id) {
                    Some(from) => id = from,
                    None => break,
                }
            }
            id.to_owned()
        };
        let own = origin(&self.header.id);
        source
            .keys()
            .chain(source.values())
            .filter(|id| **id != self.header.id && origin(id) == own)
            .flat_map(|id| fs::read_dir(root.join(id).join("agents")))
            .flatten()
            .filter_map(|agent| fs::read_dir(agent.ok()?.path().join("contexts")).ok())
            .flatten()
            .filter_map(|file| file.ok()?.metadata().ok()?.modified().ok())
            .max()
            .map(|last| now.duration_since(last).unwrap_or_default())
    }
    /// Whether `agent`'s last request no longer tells how large its context is.
    pub fn shed_since_request(&self, agent: &str) -> bool {
        self.shed.contains(agent)
    }
    /// What `agent` released and no request left out yet.
    pub fn released(&self, agent: &str) -> BTreeMap<String, String> {
        self.released.get(agent).cloned().unwrap_or_default()
    }
    /// What the image at this asset path shows, once described.
    pub fn description(&self, path: &str) -> Option<String> {
        self.descriptions.get(path).cloned()
    }
    fn deliver_answer(&mut self, id: &str, text: String, answers: Option<Vec<QuestionAnswer>>) {
        if let Some(q) = self.questions.get_mut(id) {
            q.answer = Some(text.clone());
            q.answers = answers;
            let finished = self
                .agents
                .get(&q.asker)
                .is_some_and(|a| matches!(a.status.as_str(), "done" | "failed" | "killed"));
            let recipient = if finished {
                self.agents
                    .get(&q.asker)
                    .and_then(|a| a.parent_id.clone())
                    .unwrap_or_else(|| q.asker.clone())
            } else {
                q.asker.clone()
            };
            if !q.blocking || finished {
                self.mailbox
                    .entry(recipient)
                    .or_default()
                    .push_back(format!("Answer to question {id}: {text}"));
            }
        }
    }
    pub(crate) fn user_queue(&self) -> Vec<UserQueueItem> {
        let mut items: Vec<_> = self.user_queue.values().cloned().collect();
        items.sort_by(|a, b| a.created_at.cmp(&b.created_at).then(a.id.cmp(&b.id)));
        items
    }
    pub(crate) fn user_queue_item(&self, id: &str) -> Option<UserQueueItem> {
        self.user_queue.get(id).cloned()
    }
    pub(crate) fn waiting_user_queue_count(&self) -> usize {
        self.user_queue
            .values()
            .filter(|item| item.status.is_waiting())
            .count()
    }
    pub(crate) fn user_inbox(&self) -> Vec<SessionInboxItem> {
        self.user_inbox.clone()
    }
    pub(crate) fn unread_user_inbox_count(&self) -> usize {
        self.user_inbox.iter().filter(|item| !item.read).count()
    }
    pub(crate) fn heartbeats(&self) -> Vec<HeartbeatRecord> {
        let mut items: Vec<_> = self.heartbeats.values().cloned().collect();
        items.sort_by(|a, b| a.created_at.cmp(&b.created_at).then(a.id.cmp(&b.id)));
        items
    }
    pub(crate) fn heartbeat(&self, id: &str) -> Option<HeartbeatRecord> {
        self.heartbeats.get(id).cloned()
    }
    pub(crate) fn goal_generation(&self) -> u64 {
        self.goal_generation
    }
    /// Records in-memory terminal intent for every active heartbeat before durable
    /// persistence succeeds. First terminal reason wins so a later bulk cleanup never
    /// overwrites a preserved earlier reason (e.g. `"previous session ended"`).
    pub(crate) fn mark_all_active_heartbeats_ended(
        &mut self,
        status: HeartbeatStatus,
        reason: &str,
    ) -> bool {
        let mut marked = false;
        for hb in self.heartbeats.values() {
            if hb.status.is_active() && !self.pending_heartbeat_ends.contains_key(&hb.id) {
                self.pending_heartbeat_ends
                    .insert(hb.id.clone(), (status, reason.to_owned()));
                marked = true;
            }
        }
        marked | self.drop_all_pending_heartbeat_mail()
    }
    pub(crate) fn mark_agent_heartbeats_ended(
        &mut self,
        agent_id: &str,
        status: HeartbeatStatus,
        reason: &str,
    ) -> bool {
        let mut marked = false;
        for hb in self.heartbeats.values() {
            if hb.status.is_active()
                && hb.agent_id == agent_id
                && !self.pending_heartbeat_ends.contains_key(&hb.id)
            {
                self.pending_heartbeat_ends
                    .insert(hb.id.clone(), (status, reason.to_owned()));
                marked = true;
            }
        }
        marked | self.drop_heartbeat_mail_for(agent_id, None)
    }
    pub(crate) fn pending_heartbeat_end(&self, id: &str) -> Option<(HeartbeatStatus, &str)> {
        self.heartbeats.get(id).filter(|hb| hb.status.is_active())?;
        self.pending_heartbeat_ends
            .get(id)
            .map(|(st, reason)| (*st, reason.as_str()))
    }
    pub(crate) fn has_pending_heartbeat_end(&self, id: &str) -> bool {
        self.pending_heartbeat_end(id).is_some()
    }
    pub(crate) fn heartbeat_is_live(&self, id: &str) -> bool {
        self.heartbeats
            .get(id)
            .is_some_and(|hb| hb.status.is_active())
            && !self.pending_heartbeat_ends.contains_key(id)
    }
    /// Projects in-memory terminal intent (ended previous session, superseded goal,
    /// or finalizing/stopped agent) onto a heartbeat record for read-only views so
    /// UI/list counts stay consistent even if a durable ending write transiently failed.
    pub(crate) fn effective_heartbeat(&self, hb: &HeartbeatRecord) -> HeartbeatRecord {
        let mut out = hb.clone();
        if let Some((status, reason)) = self.pending_heartbeat_end(&hb.id) {
            out.status = status;
            out.end_reason = Some(reason.to_owned());
        }
        out
    }
    pub(crate) fn active_heartbeat_count(&self) -> usize {
        self.heartbeats
            .values()
            .filter(|hb| self.heartbeat_is_live(&hb.id))
            .count()
    }
    pub(crate) fn active_heartbeat_count_for(&self, agent_id: &str) -> usize {
        self.heartbeats
            .values()
            .filter(|hb| hb.agent_id == agent_id && self.heartbeat_is_live(&hb.id))
            .count()
    }
    pub(crate) fn changed_files_since(&self, agent_id: &str, since_ts: &str) -> Vec<PathBuf> {
        let Some(entries) = self.changed_files.get(agent_id) else {
            return Vec::new();
        };
        let since = chrono::DateTime::parse_from_rfc3339(since_ts).ok();
        let mut out = Vec::new();
        let mut seen = BTreeSet::new();
        for (ts, path) in entries.iter().rev() {
            let after = match (since, chrono::DateTime::parse_from_rfc3339(ts).ok()) {
                (Some(s), Some(t)) => t >= s,
                _ => ts.as_str() >= since_ts,
            };
            if after && seen.insert(path.clone()) {
                out.push(path.clone());
            }
        }
        out
    }
    pub(crate) fn has_pending_heartbeat_mail(&self, agent_id: &str) -> bool {
        self.mailbox
            .get(agent_id)
            .is_some_and(|queue| queue.iter().any(|entry| is_heartbeat_mail_entry(entry)))
    }
    pub(crate) fn drop_all_pending_heartbeat_mail(&mut self) -> bool {
        let mut dropped = false;
        for queue in self.mailbox.values_mut() {
            let before = queue.len();
            queue.retain(|entry| !is_heartbeat_mail_entry(entry));
            if queue.len() != before {
                dropped = true;
            }
        }
        dropped
    }
    pub(crate) fn drop_heartbeat_mail_for(&mut self, agent_id: &str, hb_id: Option<&str>) -> bool {
        if let Some(queue) = self.mailbox.get_mut(agent_id) {
            let before = queue.len();
            queue.retain(|entry| !matches_heartbeat_mail_entry(entry, hb_id));
            return queue.len() != before;
        }
        false
    }
}

pub(crate) fn is_heartbeat_mail_entry(entry: &str) -> bool {
    entry.starts_with("Message from jobs: Heartbeat check-in")
        || entry.starts_with("Heartbeat check-in")
}

pub(crate) fn heartbeat_mail_id(entry: &str) -> Option<&str> {
    if !is_heartbeat_mail_entry(entry) {
        return None;
    }
    let body = entry.strip_prefix("Message from jobs: ").unwrap_or(entry);
    let rest = body.strip_prefix("Heartbeat check-in (")?;
    let end = rest.find([',', ')'])?;
    let id = &rest[..end];
    (!id.is_empty()).then_some(id)
}

fn matches_heartbeat_mail_entry(entry: &str, hb_id: Option<&str>) -> bool {
    if !is_heartbeat_mail_entry(entry) {
        return false;
    }
    let body = entry.strip_prefix("Message from jobs: ").unwrap_or(entry);
    match hb_id {
        None => true,
        Some(id) => {
            let tag = format!("Heartbeat check-in ({id},");
            let tag_end = format!("Heartbeat check-in ({id})");
            body.starts_with(&tag) || body.starts_with(&tag_end)
        }
    }
}

pub(crate) fn normalize_lexical(path: &Path) -> PathBuf {
    use std::path::Component;
    let mut stack: Vec<Component<'_>> = Vec::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => match stack.last() {
                Some(Component::Normal(_)) => {
                    stack.pop();
                }
                Some(Component::RootDir | Component::Prefix(_)) => {}
                None | Some(Component::ParentDir | Component::CurDir) => stack.push(comp),
            },
            other => stack.push(other),
        }
    }
    stack.into_iter().collect()
}

/// Parse a direct blocking `terminal` or `user_script` tool result (after stripping any
/// trailing `<ctxPercentage>` tag) and return its item ID ONLY if it is an authoritative
/// final result — never a `wait: "whenever"` queued receipt or a scripted mail-redirect
/// placeholder.
pub(crate) fn direct_final_user_action_id(raw: &str) -> Option<String> {
    let clean = crate::pressure::untagged(raw).trim();
    let v: serde_json::Value = serde_json::from_str(clean).ok()?;
    if v.get("output").and_then(serde_json::Value::as_str)
        == Some("delivered as a message at the next model boundary")
    {
        return None;
    }
    if let Some(id) = v.get("terminalId").and_then(serde_json::Value::as_str)
        && v.get("ended").is_some()
    {
        return Some(id.to_owned());
    }
    if let Some(id) = v.get("userScriptId").and_then(serde_json::Value::as_str)
        && matches!(
            v.get("status").and_then(serde_json::Value::as_str),
            Some("completed" | "failed" | "rejected" | "cancelled")
        )
    {
        return Some(id.to_owned());
    }
    None
}

fn job_mail_user_action_id(text: &str) -> Option<String> {
    if !(text.starts_with("User terminal result for ")
        || text.starts_with("User script result for ")
        || text.starts_with("User action result for "))
    {
        return None;
    }
    text.split_once("): ")
        .and_then(|(_, payload)| direct_final_user_action_id(payload))
}

impl Journal {
    #[cfg(unix)]
    pub(crate) fn user_queue_pending_deliveries(&self) -> Vec<UserQueueItem> {
        let mut items: Vec<_> = self
            .user_queue
            .values()
            .filter(|item| {
                item.status.is_final() && !item.result_delivered && item.result.is_some()
            })
            .cloned()
            .collect();
        items.sort_by(|a, b| a.created_at.cmp(&b.created_at).then(a.id.cmp(&b.id)));
        items
    }
    #[cfg(unix)]
    pub(crate) fn user_action_already_delivered(&self, item_id: &str) -> bool {
        if self.user_action_delivered.contains(item_id)
            || self
                .user_inbox
                .iter()
                .any(|item| item.source_item_id == item_id)
        {
            return true;
        }
        self.mailbox.values().any(|msgs| {
            msgs.iter().any(|m| {
                let body = m.strip_prefix("Message from jobs: ").unwrap_or(m);
                job_mail_user_action_id(body).as_deref() == Some(item_id)
            })
        })
    }
}

impl crate::Session {
    /// Name used by interactive frontends to render a tool call.
    pub fn display_tool_name<'a>(&self, agent: &str, name: &'a str) -> &'a str {
        let journal = self.control.journal.lock().unwrap();
        if let Some(checkpoint) = journal.requests.get(agent) {
            return checkpoint.request.display_tool_name(name);
        }
        journal
            .histories
            .get(agent)
            .and_then(|history| {
                history.iter().rev().find_map(|event| match event {
                    HistoryEvent::PromptContext { context } => Some(context.as_ref()),
                    _ => None,
                })
            })
            .map_or(name, |context| context.display_tool_name(name))
    }
}

impl Journal {
    pub(crate) fn loaded_skills(&self, agent: &str) -> BTreeSet<String> {
        self.loaded_skills.get(agent).cloned().unwrap_or_default()
    }
    pub(crate) fn skill_suggestions(&self, agent: Option<&str>) -> Vec<SkillSuggestion> {
        let mut rows: Vec<_> = self
            .skill_suggestions
            .values()
            .filter(|s| agent.is_none_or(|id| id == s.agent_id))
            .cloned()
            .collect();
        rows.sort_by(|a, b| a.created.cmp(&b.created).then(a.id.cmp(&b.id)));
        rows
    }
    pub(crate) fn original_skill_suggestion(&self, envelope: &EventEnvelope) -> bool {
        match &envelope.event {
            HistoryEvent::SkillSuggestion { suggestion } => self
                .skill_suggestion_events
                .get(&suggestion.id)
                .is_none_or(|id| *id == envelope.id),
            _ => true,
        }
    }
    fn resolve_request_names(&mut self, agent: &str) -> Option<&crate::tool_names::Names> {
        if !self.skill_request_names.contains_key(agent) {
            // Activities are live-only; the durable request also identifies fallback
            // aliases during replay. Parse it only when a possible aliased call arrives.
            let actual = self.requests.get(agent).and_then(|p| {
                #[cfg(test)]
                {
                    self.skill_request_body_parses += 1;
                }
                let body: Value = serde_json::from_slice(&p.request.body).ok()?;
                Some(format!("{}/{}", p.provider_id, body["model"].as_str()?))
            });
            let model = actual
                .as_deref()
                .or_else(|| {
                    self.agents
                        .get(agent)
                        .and_then(|a| a.model.as_deref())
                        .or(self.settings.model.as_deref())
                })
                .unwrap_or("");
            let names = self
                .skill_tool_names
                .get(agent)
                .and_then(|names| {
                    names
                        .get(model)
                        .or_else(|| {
                            model
                                .split_once('/')
                                .and_then(|(provider, _)| names.get(&format!("{provider}/")))
                        })
                        .or_else(|| names.get(""))
                })
                .cloned();
            self.skill_request_names.insert(agent.into(), names);
        }
        self.skill_request_names.get(agent).and_then(Option::as_ref)
    }

    fn note_user_action_delivery(&mut self, agent: &str, event: &HistoryEvent) {
        match event {
            HistoryEvent::HistoryReplace { history, .. } => {
                // Only record unambiguous job-mail/inbox markers from replaced history;
                // never reinterpret historical ToolResult/ScriptCall aliases under a newer model.
                for nested in history {
                    match nested {
                        HistoryEvent::UserInboxAdded { item } => {
                            self.user_action_delivered
                                .insert(item.source_item_id.clone());
                        }
                        HistoryEvent::Message { from, text, .. } if from == "jobs" => {
                            if let Some(id) = job_mail_user_action_id(text) {
                                self.user_action_delivered.insert(id);
                            }
                        }
                        _ => {}
                    }
                }
            }
            HistoryEvent::UserInboxAdded { item } => {
                self.user_action_delivered
                    .insert(item.source_item_id.clone());
            }
            HistoryEvent::Message { from, text, .. } if from == "jobs" => {
                if let Some(id) = job_mail_user_action_id(text) {
                    self.user_action_delivered.insert(id);
                }
            }
            HistoryEvent::ToolResult {
                name,
                output,
                is_error,
                ..
            } if !is_error => {
                if let Some(id) = direct_final_user_action_id(output) {
                    let base = name.split('.').next().unwrap_or(name.as_str());
                    let canonical = self
                        .resolve_request_names(agent)
                        .map_or(base, |n| n.canonical(base));
                    if matches!(canonical, "terminal" | "user_script") {
                        self.user_action_delivered.insert(id);
                    }
                }
            }
            HistoryEvent::ScriptCall {
                call,
                result: Some(res),
                ..
            } if !res.is_error => {
                if let Some(id) = direct_final_user_action_id(&res.output) {
                    let base = call.name.split('.').next().unwrap_or(call.name.as_str());
                    let canonical = self
                        .resolve_request_names(agent)
                        .map_or(base, |n| n.canonical(base));
                    if matches!(canonical, "terminal" | "user_script") {
                        self.user_action_delivered.insert(id);
                    }
                }
            }
            _ => {}
        }
    }

    fn note_loaded_skills(&mut self, agent: &str, event: &HistoryEvent) {
        if let HistoryEvent::HistoryReplace { history, .. } = event {
            // A fork inherits before receiving its own PromptContext or request.
            // Snapshot the parent's durable successful loads at this journal point;
            // replay observes the same parent state, including aliased calls and
            // loads whose calls have already been compacted away.
            if !self.skill_tool_names.contains_key(agent)
                && let Some(parent) = self.agents.get(agent).and_then(|a| a.parent_id.as_deref())
            {
                let inherited = self.loaded_skills(parent);
                self.loaded_skills
                    .entry(agent.into())
                    .or_default()
                    .extend(inherited);
            }
            for nested in history {
                self.note_loaded_skills(agent, nested);
            }
            return;
        }
        if let HistoryEvent::ToolResult { id, is_error, .. } = event {
            if let Some(name) = self
                .pending_skill_calls
                .entry(agent.into())
                .or_default()
                .remove(id)
                && !is_error
            {
                self.loaded_skills
                    .entry(agent.into())
                    .or_default()
                    .insert(name);
            }
            return;
        }
        if let HistoryEvent::PromptContext { context } = event {
            self.skill_tool_names
                .insert(agent.into(), context.tool_name_sets());
            if !self.requests.contains_key(agent) {
                self.skill_request_names.remove(agent);
            }
            return;
        }
        let calls = match event {
            HistoryEvent::Assistant { tool_calls, .. } => tool_calls.as_slice(),
            HistoryEvent::ToolCall { call } | HistoryEvent::ScriptCall { call, .. } => {
                std::slice::from_ref(call)
            }
            _ => &[],
        };
        if !calls.iter().any(|call| {
            call.name == "skill"
                || self.skill_tool_names.get(agent).is_some_and(|sets| {
                    sets.values()
                        .any(|names| names.configured("skill") == call.name)
                })
        }) {
            return;
        }
        let names = self.resolve_request_names(agent).cloned();
        let names = names.as_ref();
        let loaded = self.loaded_skills.entry(agent.into()).or_default();
        for call in calls {
            if names.map_or(call.name.as_str(), |n| n.canonical(&call.name)) == "skill"
                && let Some(name) = call.arguments["name"].as_str()
            {
                match event {
                    HistoryEvent::ScriptCall {
                        result: Some(result),
                        ..
                    } => {
                        self.pending_skill_calls
                            .entry(agent.into())
                            .or_default()
                            .remove(&call.id);
                        if !result.is_error {
                            loaded.insert(name.into());
                        }
                    }
                    _ => {
                        self.pending_skill_calls
                            .entry(agent.into())
                            .or_default()
                            .insert(call.id.clone(), name.into());
                    }
                }
            }
        }
    }

    fn note_changed_files(&mut self, agent: &str, event: &HistoryEvent, ts: &str) {
        if let HistoryEvent::ToolResult { id, is_error, .. } = event {
            if let Some(path) = self
                .pending_write_calls
                .entry(agent.into())
                .or_default()
                .remove(id)
                && !*is_error
            {
                let list = self.changed_files.entry(agent.into()).or_default();
                list.push((ts.to_owned(), path));
                if list.len() > 256 {
                    let drop_n = list.len() - 256;
                    list.drain(..drop_n);
                }
            }
            return;
        }
        let calls: &[ToolCall] = match event {
            HistoryEvent::Assistant { tool_calls, .. } => tool_calls,
            HistoryEvent::ToolCall { call }
            | HistoryEvent::CallUpdate { call, .. }
            | HistoryEvent::ScriptCall { call, .. } => std::slice::from_ref(call),
            _ => return,
        };
        if calls.is_empty() {
            return;
        }
        // Only parse request tool-name aliases when a call could be `write` or `edit`,
        // preserving lazy parsing for non-write tool calls.
        let may_be_write = |call: &ToolCall| -> bool {
            matches!(call.name.as_str(), "write" | "edit")
                || self.skill_tool_names.get(agent).is_some_and(|sets| {
                    sets.values().any(|names| {
                        names.configured("write") == call.name
                            || names.configured("edit") == call.name
                    })
                })
        };
        if !calls.iter().any(may_be_write) {
            if let HistoryEvent::ScriptCall {
                call,
                result: Some(_),
                ..
            } = event
                && let Some(pending) = self.pending_write_calls.get_mut(agent)
            {
                pending.remove(&call.id);
            }
            return;
        }
        let base_cwd = self
            .executions
            .get(agent)
            .map(|e| e.cwd.clone())
            .unwrap_or_else(|| self.header.cwd.clone());
        let names = self.resolve_request_names(agent).cloned();
        let resolve_write_path = |call: &ToolCall| -> Option<PathBuf> {
            let canon = names
                .as_ref()
                .map_or(call.name.as_str(), |n| n.canonical(&call.name));
            if !matches!(canon, "write" | "edit") {
                return None;
            }
            let raw = call.arguments["path"].as_str()?;
            let p = PathBuf::from(raw);
            let joined = if p.is_absolute() { p } else { base_cwd.join(p) };
            Some(normalize_lexical(&joined))
        };
        let mut record = |path: PathBuf| {
            let list = self.changed_files.entry(agent.into()).or_default();
            list.push((ts.to_owned(), path));
            if list.len() > 256 {
                let drop_n = list.len() - 256;
                list.drain(..drop_n);
            }
        };
        match event {
            HistoryEvent::Assistant { tool_calls, .. } => {
                let pending = self.pending_write_calls.entry(agent.into()).or_default();
                for call in tool_calls {
                    if let Some(path) = resolve_write_path(call) {
                        pending.insert(call.id.clone(), path);
                    }
                }
            }
            HistoryEvent::ToolCall { call } | HistoryEvent::CallUpdate { call, .. } => {
                if let Some(path) = resolve_write_path(call) {
                    self.pending_write_calls
                        .entry(agent.into())
                        .or_default()
                        .insert(call.id.clone(), path);
                }
            }
            HistoryEvent::ScriptCall { call, result, .. } => {
                if let Some(r) = result {
                    self.pending_write_calls
                        .entry(agent.into())
                        .or_default()
                        .remove(&call.id);
                    if !r.is_error
                        && let Some(path) = resolve_write_path(call)
                    {
                        record(path);
                    }
                } else if let Some(path) = resolve_write_path(call) {
                    self.pending_write_calls
                        .entry(agent.into())
                        .or_default()
                        .insert(call.id.clone(), path);
                }
            }
            _ => {}
        }
    }

    /// `agent`'s last request checkpoint, this session's (`bind`).
    pub(crate) fn checkpoint(&self, agent: &str) -> Option<&crate::model::ChildRequest> {
        self.requests.get(agent)
    }
    #[cfg(test)]
    pub(crate) fn checkpoints(&self) -> &BTreeMap<String, crate::model::ChildRequest> {
        &self.requests
    }
    #[cfg(test)]
    pub(crate) fn checkpoint_mut(
        &mut self,
        agent: &str,
    ) -> Option<&mut crate::model::ChildRequest> {
        self.requests.get_mut(agent)
    }
    /// Makes `request`, made by `agent` in this session or an ancestor it was
    /// forked from (whose events a fork replays verbatim), this session's:
    /// its usage, exclusive policy, attachments and command conversations.
    /// None of it is in the bytes sent, so a provider's cache still serves it.
    /// Every checkpoint is bound as it enters `requests`, so each fork of
    /// one, whatever reads it, is this session's.
    pub(crate) fn bind(&self, request: &mut crate::model::PreparedRequest, agent: &str) {
        request.session_id = self.header.id.clone();
        request.agent_id = agent.into();
        request.conversation_id = format!("{}:{agent}", self.header.id);
        request.assets_dir = Some(self.dir.join("assets"));
        // A command provider's request names its parent's conversation too.
        if !request.command_context.parent_conversation_id.is_empty() {
            request.command_context.parent_conversation_id = self
                .agents
                .get(agent)
                .and_then(|a| a.parent_id.as_ref())
                .map(|parent| format!("{}:{parent}", self.header.id))
                .unwrap_or_default();
        }
    }
    fn metadata(&mut self, agent: &str, event: &HistoryEvent) {
        self.note_loaded_skills(agent, event);
        self.note_user_action_delivery(agent, event);
        match event {
            HistoryEvent::DecisionRecorded { record }
            | HistoryEvent::DecisionReviewed { record } => {
                self.decisions.insert(record.id.clone(), record.clone());
            }
            HistoryEvent::UserQueueUpserted { item } => {
                self.user_queue.insert(item.id.clone(), (**item).clone());
            }
            HistoryEvent::UserInboxAdded { item } => {
                if !self
                    .user_inbox
                    .iter()
                    .any(|existing| existing.id == item.id)
                {
                    self.user_inbox.push(item.clone());
                }
            }
            HistoryEvent::UserInboxRead { id } => {
                if let Some(item) = self.user_inbox.iter_mut().find(|i| i.id == *id) {
                    item.read = true;
                }
            }
            HistoryEvent::HeartbeatUpserted { heartbeat } => {
                let hb = (**heartbeat).clone();
                if matches!(
                    hb.status,
                    HeartbeatStatus::Stopped | HeartbeatStatus::Cancelled | HeartbeatStatus::Ended
                ) {
                    // Durably invalidate any pending unread check-in from a terminated
                    // or cancelled heartbeat (both live and on replay), keeping the audit log.
                    self.drop_heartbeat_mail_for(&hb.agent_id, Some(&hb.id));
                }
                if !hb.status.is_active() {
                    self.pending_heartbeat_ends.remove(&hb.id);
                }
                self.heartbeats.insert(hb.id.clone(), hb);
            }
            HistoryEvent::MediaDescribed { path, description } => {
                self.descriptions.insert(path.clone(), description.clone());
            }
            HistoryEvent::AssetReleased { path, placeholder } => {
                let released = self.released.entry(agent.into()).or_default();
                released.insert(path.clone(), placeholder.clone());
            }
            HistoryEvent::MediaShed { placeholders } => {
                self.shed.insert(agent.into());
                if let Some(released) = self.released.get_mut(agent) {
                    released.retain(|path, text| placeholders.get(path) != Some(text));
                }
            }
            HistoryEvent::ToolCall { call } => {
                self.last_actions
                    .insert(agent.into(), format!("{} started", call.name));
                self.last_tools.insert(agent.into(), call.name.clone());
            }
            HistoryEvent::ScriptCall { call, result, .. }
            | HistoryEvent::HarnessTaskCall { call, result } => {
                let state = result.as_ref().map_or("started", |result| {
                    if result.is_error {
                        "failed"
                    } else {
                        "completed"
                    }
                });
                self.last_actions
                    .insert(agent.into(), format!("{} {state}", call.name));
                self.last_tools.insert(agent.into(), call.name.clone());
            }
            HistoryEvent::ToolResult { name, is_error, .. } => {
                self.last_actions.insert(
                    agent.into(),
                    format!("{name} {}", if *is_error { "failed" } else { "completed" }),
                );
                self.last_tools.insert(agent.into(), name.clone());
            }
            HistoryEvent::HarnessToolCall {
                title,
                action_kind,
                status,
                is_error,
                ..
            } => {
                let tool = format!("harness.{action_kind}");
                let state = if *is_error {
                    "failed"
                } else if matches!(status.as_str(), "pending" | "in_progress") {
                    "started"
                } else {
                    status.as_str()
                };
                let short_title: String = title.chars().take(60).collect();
                self.last_actions
                    .insert(agent.into(), format!("{tool} {state}: {short_title}"));
                self.last_tools.insert(agent.into(), tool);
            }
            HistoryEvent::HarnessPermission {
                action_kind,
                title,
                decision,
                ..
            } if decision == "reject" => {
                let short_title: String = title.chars().take(60).collect();
                self.last_actions
                    .insert(agent.into(), format!("denied {action_kind}: {short_title}"));
            }
            HistoryEvent::RootMailSuspended => {
                self.root_mail_suspended = true;
            }
            HistoryEvent::User { .. } if agent == "root" => {
                self.root_mail_suspended = false;
            }
            HistoryEvent::AgentFinalizeRequested { target, agents } => {
                self.finalizing.extend(agents.iter().cloned());
                let subtree: Vec<String> = self
                    .agents
                    .keys()
                    .filter(|id| *id == target || self.ancestors(id).any(|a| a == target))
                    .cloned()
                    .collect();
                for id in subtree {
                    self.mark_agent_heartbeats_ended(
                        &id,
                        HeartbeatStatus::Ended,
                        "agent finalizing",
                    );
                }
            }
            HistoryEvent::AgentFinalized => {
                self.finalizing.remove(agent);
            }
            HistoryEvent::AgentPartialReport { agent_id, text } => {
                self.partial_reports.insert(agent_id.clone(), text.clone());
                if agent == agent_id
                    && let Some(parent) =
                        self.agents.get(agent_id).and_then(|a| a.parent_id.clone())
                {
                    let prefix = crate::reporting::partial_prefix(agent_id);
                    let mail = self.mailbox.entry(parent).or_default();
                    mail.retain(|message| !message.starts_with(&prefix));
                    mail.push_back(format!("{prefix}{text}"));
                }
            }
            HistoryEvent::SubtreeGrowthDelivered { launches } => {
                if let Some(pending) = self.growth_pending.get_mut(agent) {
                    pending.retain(|notice| !launches.contains(&notice.launch_id));
                }
            }
            HistoryEvent::AgentReport { report, .. } => {
                self.agent_reports.insert(agent.into(), report.clone());
            }
            HistoryEvent::Assistant { .. } => {
                *self.model_turns.entry(agent.into()).or_default() += 1;
            }
            HistoryEvent::ModelReminder { model, turn } => {
                self.model_reminders
                    .insert((agent.into(), model.clone()), *turn);
            }
            HistoryEvent::TitleChange { title, source } => {
                self.header.title = title.clone();
                self.header.title_source = *source;
            }
            HistoryEvent::Pruned { report, .. } if report.cache_break => {
                self.requests.remove(agent);
                self.skill_request_names.remove(agent);
            }
            HistoryEvent::AgentRequest { checkpoint } => {
                self.skill_request_names.remove(agent);
                let mut checkpoint = *checkpoint.clone();
                self.bind(&mut checkpoint.request, agent);
                self.requests.insert(agent.into(), checkpoint);
            }
            HistoryEvent::Usage { usage }
                if self.usage_calls_seen.insert(usage.call_id.clone()) =>
            {
                self.totals.add(usage);
                self.agent_totals
                    .entry(agent.into())
                    .or_default()
                    .add(usage);
            }
            HistoryEvent::JobUpdate { job } => {
                if job.kind == "task"
                    && job.running()
                    && let Some(execution) = job
                        .agent_id
                        .as_ref()
                        .and_then(|id| self.executions.get_mut(id))
                {
                    execution.background = true;
                }
                self.jobs.insert(job.id.clone(), job.clone());
            }
            HistoryEvent::AgentStarted {
                agent,
                execution,
                task_call_id,
            } => {
                if let Some(cid) = task_call_id {
                    self.task_call_agents
                        .insert(cid.clone(), agent.agent_id.clone());
                }
                let launch = execution.launch_id.clone();
                if self.launches_seen.insert(launch.clone()) {
                    self.partial_reports.remove(&agent.agent_id);
                    self.finalizing.remove(&agent.agent_id);
                    let new_node = !self.executions.contains_key(&agent.agent_id);
                    let notice = crate::reporting::GrowthNotice {
                        launch_id: launch,
                        agent_id: agent.agent_id.clone(),
                        title: execution.title.clone(),
                        model: agent.model.clone(),
                        started_by: agent.parent_id.clone().unwrap_or_default(),
                        depth: self.depth(&agent.agent_id),
                    };
                    let mut next = agent.parent_id.clone();
                    while let Some(parent) = next {
                        *self.descendant_launches.entry(parent.clone()).or_default() += 1;
                        if new_node
                            && self.settings.subagents == code_config::SubagentMode::Tree
                            && notice.started_by != parent
                        {
                            self.growth_pending
                                .entry(parent.clone())
                                .or_default()
                                .push(notice.clone());
                        }
                        next = self.agents.get(&parent).and_then(|a| a.parent_id.clone());
                    }
                }
                self.note_agent_scope_activity(&agent.agent_id, &agent.status);
                self.agents.insert(agent.agent_id.clone(), agent.clone());
                self.executions
                    .insert(agent.agent_id.clone(), execution.clone());
            }
            HistoryEvent::SkillSuggestion { suggestion } => {
                self.skill_suggestions
                    .insert(suggestion.id.clone(), suggestion.clone());
            }
            HistoryEvent::GuidanceSelected { selection } => {
                self.guidance_selections
                    .insert(selection.id.clone(), selection.clone());
            }
            HistoryEvent::Subscriptions { paths } => {
                self.subscriptions.insert(agent.into(), paths.clone());
            }
            HistoryEvent::SubscriptionChanged { change }
                if change.source.as_deref() == Some(agent) =>
            {
                if let Some(pending) = self.subscription_pending.get_mut(agent) {
                    pending.changes.remove(&change.path);
                }
            }
            HistoryEvent::SubscriptionChanged { change } => crate::subscriptions::apply_pending(
                self.subscription_pending.entry(agent.into()).or_default(),
                change.clone(),
            ),
            HistoryEvent::SubscriptionOverflow => {
                self.subscription_pending
                    .entry(agent.into())
                    .or_default()
                    .overflow = true;
            }
            HistoryEvent::SubscriptionNotice { .. } => {
                self.subscription_pending.remove(agent);
            }
            HistoryEvent::LocalCommand {
                command,
                exit_code,
                duration_ms,
                output_bytes,
            } => {
                self.local_commands
                    .entry(agent.into())
                    .or_default()
                    .push_back(crate::local_command::notice_text(
                        command,
                        *exit_code,
                        *duration_ms,
                        *output_bytes,
                    ));
            }
            HistoryEvent::AgentScope { scope } => {
                let hidden = self.agents.get(agent).is_some_and(AgentRecord::hidden);
                self.scopes.insert(agent.into(), scope.clone());
                if !hidden {
                    self.scope_epoch = self.scope_epoch.wrapping_add(1);
                }
            }
            HistoryEvent::ScopeRequest { request } => {
                if agent == request.owner {
                    self.scope_owner_records
                        .insert(request.id.clone(), request.updated.clone());
                    if request.resolved_by.as_deref() == Some("user")
                        && !matches!(request.status.as_str(), "pending" | "applying")
                        && self.scope_resolution_notices.insert(request.id.clone())
                    {
                        self.mailbox
                            .entry(agent.into())
                            .or_default()
                            .push_back(format!(
                                "The user resolved scope request {} from {} for {}: {}.{}",
                                request.id,
                                request.requester,
                                request.path.display(),
                                request.status,
                                request
                                    .reason
                                    .as_ref()
                                    .map(|r| format!(" {r}"))
                                    .unwrap_or_default()
                            ));
                    }
                }
                self.scope_requests
                    .insert(request.id.clone(), request.clone());
            }
            HistoryEvent::AgentState { agent } => {
                if agent.agent_id != "root" {
                    match agent.status.as_str() {
                        "killed" => {
                            self.mark_agent_heartbeats_ended(
                                &agent.agent_id,
                                HeartbeatStatus::Stopped,
                                "agent killed",
                            );
                        }
                        "stopped" => {
                            self.mark_agent_heartbeats_ended(
                                &agent.agent_id,
                                HeartbeatStatus::Stopped,
                                "agent stopped",
                            );
                        }
                        "roadblocked" => {
                            self.mark_agent_heartbeats_ended(
                                &agent.agent_id,
                                HeartbeatStatus::Ended,
                                "agent roadblocked",
                            );
                        }
                        _ => {}
                    }
                }
                self.note_agent_scope_activity(&agent.agent_id, &agent.status);
                self.agents.insert(agent.agent_id.clone(), agent.clone());
            }
            HistoryEvent::Goal { contract } => {
                self.contracts.insert(agent.into(), contract.clone());
                if agent == "root"
                    && let Some(run) = &mut self.header.goal
                {
                    run.contract = contract.clone();
                }
            }
            HistoryEvent::GoalState { state } if agent == "root" => {
                let is_new_terminal = matches!(state.disposition.as_str(), "complete" | "cleared")
                    && !self.header.goal.as_ref().is_some_and(|prev| {
                        prev.id == state.id
                            && prev.disposition == state.disposition
                            && prev.history.len() == state.history.len()
                    });
                if is_new_terminal {
                    self.goal_generation = self.goal_generation.saturating_add(1);
                    self.mark_all_active_heartbeats_ended(HeartbeatStatus::Ended, "goal finished");
                }
                self.header.goal = Some(*state.clone());
            }
            HistoryEvent::Question { question } => {
                self.questions.insert(question.id.clone(), question.clone());
            }
            HistoryEvent::QuestionsAnswered { id, answers } => {
                self.deliver_answer(
                    id,
                    serde_json::to_string(answers).unwrap(),
                    Some(answers.clone()),
                );
            }
            HistoryEvent::QuestionForkAnswered {
                id,
                answers,
                summary,
            } => {
                self.deliver_answer(
                    id,
                    serde_json::json!({"answers":answers,"summary":summary}).to_string(),
                    Some(answers.clone()),
                );
            }
            HistoryEvent::QuestionDiscussed { id } => {
                if let Some(q) = self.questions.get_mut(id) {
                    q.answer = Some("discuss: waiting for the user's next message".into());
                    q.discussing = true;
                }
            }
            HistoryEvent::DiscussionResumed { asker } => {
                for q in self.questions.values_mut().filter(|q| q.asker == *asker) {
                    q.discussing = false;
                }
            }
            HistoryEvent::Message { from, to, text } if to == agent && from != "harness" => {
                self.message_sequences
                    .insert((to.clone(), from.clone()), self.sequence);
                self.mailbox
                    .entry(to.clone())
                    .or_default()
                    .push_back(format!("Message from {from}: {text}"));
            }
            HistoryEvent::SettingChange { key, value, before } => {
                let mut settings = serde_json::to_value(&self.settings).unwrap();
                settings[key] = value.clone();
                if let Ok(settings) = serde_json::from_value(settings) {
                    self.settings = settings;
                    if key == "model" {
                        if let Some(root) = self.agents.get_mut("root") {
                            root.model = self.settings.model.clone();
                        }
                        self.skill_request_names.remove("root");
                    }
                }
                if let Some(before) = before {
                    // Capability policy is shared by the whole tree. Replay loads
                    // every agent record up front, so recipients are the agents
                    // already active here; later ones start from the new value.
                    let shared = matches!(
                        key.as_str(),
                        "mode"
                            | "safetyModel"
                            | "mcps"
                            | "exclusive"
                            | "harnessesEnabled"
                            | "harnessToggles"
                    );
                    for agent in self.agents.values().filter(|a| {
                        a.agent_id == "root"
                            || (shared
                                && !a.hidden()
                                && self.agent_activity.contains_key(&a.agent_id))
                    }) {
                        self.settings_told
                            .entry(agent.agent_id.clone())
                            .or_default()
                            .entry(key.clone())
                            .or_insert_with(|| before.clone());
                    }
                }
            }
            HistoryEvent::SettingNoticed { key, value } => {
                self.settings_told
                    .entry(agent.into())
                    .or_default()
                    .insert(key.clone(), value.clone());
            }
            HistoryEvent::SystemReminder { text } => {
                if let Some(queue) = self.local_commands.get_mut(agent)
                    && let Some(index) = queue
                        .iter()
                        .position(|s| s == text || Some(s.as_str()) == crate::injection::body(text))
                {
                    queue.remove(index);
                }
                if let Some(queue) = self.mailbox.get_mut(agent)
                    && let Some(index) = queue
                        .iter()
                        .position(|s| s == text || Some(s.as_str()) == crate::injection::body(text))
                {
                    queue.remove(index);
                }
            }
            _ => {}
        }
    }
    /// `before` gives a setting's value as agents know it from the current
    /// settings; None keeps the key out of their notices.
    pub fn change_settings(
        &mut self,
        changes: Vec<(String, Value)>,
        before: impl Fn(&SessionSettings, &str) -> Option<Value>,
    ) -> Result<Vec<EventEnvelope>> {
        let mut proposed = serde_json::to_value(&self.settings).map_err(bad)?;
        for (key, value) in &changes {
            if key == "systemPrompt" {
                return Err(bad("the system prompt is fixed when a session is created"));
            }
            if proposed.get(key).is_none() {
                return Err(bad("unknown session setting"));
            }
            proposed[key] = value.clone();
        }
        let _: SessionSettings = serde_json::from_value(proposed).map_err(bad)?;
        self.ensure_persisted()?;
        let _guard = Guard::acquire(&self.dir)?;
        self.verify()?;
        let mut envelopes = vec![];
        let mut bytes = vec![];
        for (key, value) in changes {
            let before = before(&self.settings, &key);
            self.sequence += 1;
            let envelope = EventEnvelope {
                version: 1,
                id: Uuid::new_v4().to_string(),
                session_id: self.header.id.clone(),
                agent_id: "root".into(),
                turn_id: self.turn_id.clone(),
                attempt_id: self.attempt_id.clone(),
                sequence: self.sequence,
                ts: now(),
                words: None,
                root_steer_transition: None,
                event: HistoryEvent::SettingChange { key, value, before },
            };
            serde_json::to_writer(&mut bytes, &envelope).map_err(bad)?;
            bytes.push(b'\n');
            envelopes.push(envelope);
        }
        let mut file = OpenOptions::new()
            .read(true)
            .append(true)
            .open(context_path(&self.dir, "root", self.contexts["root"]))
            .map_err(bad)?;
        append_context(&mut file, &bytes).map_err(bad)?;
        for envelope in &envelopes {
            self.metadata("root", &envelope.event);
            self.note_changed_files("root", &envelope.event, &envelope.ts);
            reduce(
                self.histories.entry("root".into()).or_default(),
                &envelope.event,
            );
        }
        write_json(&self.dir.join("settings.json"), &self.settings)?;
        if envelopes
            .iter()
            .any(|e| matches!(&e.event,HistoryEvent::SettingChange{key,..}if key=="model"))
            && let Some(root) = self.agents.get_mut("root")
        {
            root.model = self.settings.model.clone();
            write_json(&self.dir.join("agents/root/agent.json"), root)?;
        }
        Ok(envelopes)
    }
    pub fn update_agent(&mut self, agent: AgentRecord) -> Result<()> {
        if !self.agents.contains_key(&agent.agent_id) {
            return Err(bad("agent not found"));
        }
        if self.agents[&agent.agent_id].parent_id != agent.parent_id {
            return Err(bad("agent parent is immutable"));
        }
        self.ensure_persisted()?;
        let _guard = Guard::acquire(&self.dir)?;
        self.verify()?;
        write_json(
            &self
                .dir
                .join("agents")
                .join(&agent.agent_id)
                .join("agent.json"),
            &agent,
        )?;
        self.note_agent_scope_activity(&agent.agent_id, &agent.status);
        self.agents.insert(agent.agent_id.clone(), agent);
        Ok(())
    }
    /// Claim the bounded post-turn slots durably, before starting background I/O.
    pub fn title_turn_finished(&mut self) -> Result<Option<u64>> {
        self.ensure_persisted()?;
        let _guard = Guard::acquire(&self.dir)?;
        self.verify()?;
        self.header.title_turns = self.header.title_turns.saturating_add(1);
        let eligible = self.header.title_source != TitleSource::User
            && matches!(self.header.title_turns, 1 | 4 | 12);
        if eligible {
            self.header.title_generation = self.header.title_generation.saturating_add(1);
        }
        write_json(&self.dir.join("session.json"), &self.header)?;
        Ok(eligible.then_some(self.header.title_generation))
    }
    pub fn set_title(
        &mut self,
        title: String,
        source: TitleSource,
        generation: Option<u64>,
    ) -> Result<Option<EventEnvelope>> {
        if title.trim().is_empty()
            || title.chars().any(char::is_control)
            || (source == TitleSource::Auto && title.chars().count() > 60)
        {
            return Err(EngineError::bad(
                "title must contain readable text (auto titles: at most 60 characters)",
            ));
        }
        if source == TitleSource::Auto
            && (self.header.title_source == TitleSource::User
                || generation != Some(self.header.title_generation))
        {
            return Ok(None);
        }
        let envelope = self.append("root", HistoryEvent::TitleChange { title, source })?;
        // Replay of the durable event repairs an interrupted header write on resume.
        let _guard = Guard::acquire(&self.dir)?;
        self.verify()?;
        if source == TitleSource::User {
            self.header.title_generation = self.header.title_generation.saturating_add(1);
        }
        write_json(&self.dir.join("session.json"), &self.header)?;
        Ok(Some(envelope))
    }
    pub fn rotate(&mut self, agent: &str, events: Vec<HistoryEvent>) -> Result<Vec<EventEnvelope>> {
        self.ensure_persisted()?;
        let _guard = Guard::acquire(&self.dir)?;
        self.verify()?;
        let n = self
            .contexts
            .get(agent)
            .copied()
            .ok_or_else(|| bad("agent missing"))?
            + 1;
        let path = context_path(&self.dir, agent, n);
        let mut temp = tempfile::NamedTempFile::new_in(path.parent().unwrap()).map_err(bad)?;
        let mut envelopes = vec![];
        for mut event in events {
            self.sequence += 1;
            let event_id = Uuid::new_v4().to_string();
            crate::injection::canonicalize_fresh(&mut event, &event_id);
            let envelope = EventEnvelope {
                version: 1,
                id: event_id,
                session_id: self.header.id.clone(),
                agent_id: agent.into(),
                turn_id: self.activities.get(agent).map(|a| a.0.clone()),
                attempt_id: None,
                sequence: self.sequence,
                ts: now(),
                words: None,
                root_steer_transition: None,
                event,
            };
            serde_json::to_writer(&mut temp, &envelope).map_err(bad)?;
            temp.write_all(b"\n").map_err(bad)?;
            envelopes.push(envelope);
        }
        temp.as_file().sync_all().map_err(bad)?;
        temp.persist_noclobber(path).map_err(bad)?;
        self.contexts.insert(agent.into(), n);
        self.histories.insert(agent.into(), vec![]);
        for envelope in &envelopes {
            self.metadata(agent, &envelope.event);
            self.note_changed_files(agent, &envelope.event, &envelope.ts);
            self.agent_activity
                .insert(agent.into(), envelope.ts.clone());
            if matches!(envelope.event, HistoryEvent::AgentState { .. }) {
                self.agent_updated.insert(agent.into(), envelope.ts.clone());
            }
            reduce(self.histories.get_mut(agent).unwrap(), &envelope.event);
        }
        Ok(envelopes)
    }
    pub fn register(&mut self, agent: AgentRecord) -> Result<()> {
        valid_id(&agent.agent_id)?;
        if self.agents.contains_key(&agent.agent_id) {
            return Err(bad("agent already exists"));
        }
        if agent
            .parent_id
            .as_ref()
            .is_some_and(|p| !self.agents.contains_key(p))
        {
            return Err(bad("parent is not registered"));
        }
        self.ensure_persisted()?;
        let _guard = Guard::acquire(&self.dir)?;
        self.verify()?;
        let path = self.dir.join("agents").join(&agent.agent_id);
        fs::create_dir_all(path.join("contexts")).map_err(bad)?;
        write_json(&path.join("agent.json"), &agent)?;
        File::create(context_path(&self.dir, &agent.agent_id, 1)).map_err(bad)?;
        self.contexts.insert(agent.agent_id.clone(), 1);
        self.histories.insert(agent.agent_id.clone(), vec![]);
        self.agents.insert(agent.agent_id.clone(), agent);
        Ok(())
    }
    pub fn close(&mut self) -> Result<()> {
        if self.closed {
            return Ok(());
        }
        if !self.persisted {
            self.closed = true;
            self.read_only = true;
            return Ok(());
        }
        let _guard = Guard::acquire(&self.dir)?;
        if status(&self.dir, Some(&self.token), self.read_only)?.owned {
            fs::remove_file(self.dir.join("lock.json")).map_err(bad)?;
        }
        self.read_only = true;
        self.closed = true;
        Ok(())
    }
}
fn retained_parent(agents: &BTreeMap<String, AgentRecord>, parent: &str, boundary: &str) -> bool {
    agents.get(parent).is_some_and(|a| {
        a.agent_id == "root"
            || (a.created_at.as_str() <= boundary
                && a.parent_id
                    .as_ref()
                    .is_none_or(|p| retained_parent(agents, p, boundary)))
    })
}
fn copy_assets(source: &Path, dest: &Path) -> Result<()> {
    fs::create_dir_all(dest).map_err(bad)?;
    for e in fs::read_dir(source).map_err(bad)? {
        let e = e.map_err(bad)?;
        let ty = e.file_type().map_err(bad)?;
        if ty.is_file() {
            fs::copy(e.path(), dest.join(e.file_name())).map_err(bad)?;
        } else if ty.is_dir() {
            let path = dest.join(e.file_name());
            fs::create_dir(&path).map_err(bad)?;
            copy_assets(&e.path(), &path)?;
        }
    }
    Ok(())
}
impl Drop for Journal {
    fn drop(&mut self) {
        if self.release_on_drop {
            let _ = self.close();
        }
    }
}

/// Best-effort account-wide cost recovery. Forked call IDs are deduplicated by the cache.
pub(crate) fn usage_records(data: &Path) -> Vec<(String, UsageRecord)> {
    let mut records = Vec::new();
    for entry in fs::read_dir(data.join("sessions"))
        .into_iter()
        .flatten()
        .flatten()
    {
        if let Ok(contexts) = read_contexts(&entry.path()) {
            for events in contexts.values().flat_map(|c| c.values()) {
                for envelope in events {
                    if let HistoryEvent::Usage { usage } = &envelope.event {
                        records.push((envelope.ts.clone(), usage.clone()));
                    }
                }
            }
        }
    }
    records
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;

    fn fixture() -> (tempfile::TempDir, ConfigStore, Journal) {
        let temp = tempfile::tempdir().unwrap();
        let store = ConfigStore::load(code_config::Directories {
            config: temp.path().join("config"),
            data: temp.path().join("data"),
            cache: temp.path().join("cache"),
        })
        .unwrap();
        let journal =
            Journal::create(&store, temp.path().to_owned(), SessionSettings::default()).unwrap();
        (temp, store, journal)
    }

    #[test]
    fn current_session_headers_require_title_metadata() {
        let (_temp, _store, journal) = fixture();
        let saved = serde_json::to_value(&journal.header).unwrap();
        let restored: SessionHeader = serde_json::from_value(saved.clone()).unwrap();
        assert_eq!(serde_json::to_value(restored).unwrap(), saved);
        for field in ["titleSource", "titleTurns", "titleGeneration"] {
            let mut missing = saved.clone();
            missing.as_object_mut().unwrap().remove(field);
            let error = serde_json::from_value::<SessionHeader>(missing).unwrap_err();
            assert!(error.to_string().contains(field), "{field}: {error}");
        }
    }

    fn user(text: &str) -> HistoryEvent {
        HistoryEvent::User {
            text: text.into(),
            attachments: vec![],
        }
    }

    fn append_raw(path: &Path, bytes: &[u8]) {
        OpenOptions::new()
            .append(true)
            .open(path)
            .unwrap()
            .write_all(bytes)
            .unwrap();
    }

    fn usage(journal: &Journal) -> HistoryEvent {
        let usage = serde_json::from_value(serde_json::json!({
            "callId":"call-1", "model":"m", "kind":"agent",
            "sessionId":journal.header.id, "agentId":"root", "provider":"p", "endpoint":"p:command", "attempt":0,
            "tokens":{"inputTokens":100,"outputTokens":20},
            "costUsd":0.25, "partial":false
        }))
        .unwrap();
        HistoryEvent::Usage { usage }
    }

    #[test]
    fn a_conversation_is_idle_only_after_the_whole_cache_lifetime() {
        let (_temp, _store, mut journal) = fixture();
        let event = usage(&journal);
        let sent = journal.append("root", event).unwrap();
        let at = chrono::DateTime::parse_from_rfc3339(&sent.ts)
            .unwrap()
            .with_timezone(&chrono::Utc);
        let limit = Duration::from_secs(300);
        let nanosecond = Duration::from_nanos(1);
        let booted = Duration::from_secs(1000);
        // Loaded from disk, only the wall clock tells.
        journal.note_use("root", &sent, None);
        for (age, idle) in [
            (limit - nanosecond, false),
            (limit, false),
            (limit + nanosecond, true),
        ] {
            assert_eq!(journal.idle_at("root", 300, at + age, Some(booted)), idle);
        }
        // Else the shorter time of the two counts: the wall clock may have been set.
        journal.note_use("root", &sent, Some(booted));
        let later = at + limit * 10;
        for (age, idle) in [(limit, false), (limit + nanosecond, true)] {
            let uptime = Some(booted + age);
            assert_eq!(journal.idle_at("root", 300, later, uptime), idle);
            assert!(!journal.idle_at("root", 300, at + limit, uptime));
        }
    }

    #[test]
    fn usage_is_counted_once_across_rotation_and_replay() {
        let (_temp, store, mut journal) = fixture();
        let event = usage(&journal);
        journal.append("root", event.clone()).unwrap();
        journal.rotate("root", vec![event]).unwrap();
        assert_eq!(journal.totals.calls, 1);
        assert_eq!(journal.totals.input_tokens, 100);
        assert_eq!(journal.totals.output_tokens, 20);
        assert_eq!(journal.totals.known_cost_usd, 0.25);
        assert_eq!(journal.agent_totals["root"].calls, 1);
        let id = journal.header.id.clone();
        journal.close().unwrap();
        let loaded = Journal::load(&store, &id, false).unwrap();
        assert_eq!(loaded.contexts["root"], 2);
        assert_eq!(loaded.totals.calls, 1);
        assert_eq!(loaded.totals.input_tokens, 100);
        assert_eq!(loaded.totals.output_tokens, 20);
        assert_eq!(loaded.totals.known_cost_usd, 0.25);
        assert_eq!(loaded.agent_totals["root"].calls, 1);
        assert_eq!(
            list_in(&store.directories().data, None).unwrap()[0]
                .totals
                .calls,
            1
        );
    }

    #[test]
    fn fork_skips_sibling_contexts_that_start_after_the_boundary() {
        let (_temp, store, mut journal) = fixture();
        journal.append("root", user("boundary")).unwrap();
        let mut sibling = journal.agents["root"].clone();
        sibling.agent_id = "build-child".into();
        sibling.parent_id = Some("root".into());
        sibling.created_at = "2026-01-01T00:00:00Z".into();
        journal.register(sibling).unwrap();
        journal.append("build-child", user("before")).unwrap();
        journal.rotate("build-child", vec![user("after")]).unwrap();
        let mut snapshot = journal.snapshot().unwrap();
        snapshot
            .contexts
            .get_mut("root")
            .unwrap()
            .get_mut(&1)
            .unwrap()[0]
            .ts = "2026-01-02T00:00:00Z".into();
        snapshot
            .contexts
            .get_mut("build-child")
            .unwrap()
            .get_mut(&1)
            .unwrap()[0]
            .ts = "2026-01-01T12:00:00Z".into();
        snapshot
            .contexts
            .get_mut("build-child")
            .unwrap()
            .get_mut(&2)
            .unwrap()[0]
            .ts = "2026-01-03T00:00:00Z".into();
        let fork = Journal::restore(
            &store,
            snapshot,
            Some(ForkPoint {
                session_id: journal.header.id.clone(),
                agent_id: "root".into(),
                context: 1,
                line: 1,
            }),
        )
        .unwrap();
        assert_eq!(fork.contexts["build-child"], 1);
        assert!(
            matches!(&fork.histories["build-child"][0], HistoryEvent::User { text, .. } if text == "before")
        );
        assert!(!context_path(&fork.dir, "build-child", 2).exists());
    }

    #[test]
    fn restore_rejects_invalid_source_ids_before_creating_files() {
        let (_temp, store, journal) = fixture();
        let snapshot = journal.snapshot().unwrap();
        for id in ["/tmp/foreign", "../foreign", ""] {
            let mut snapshot = snapshot.clone();
            snapshot.header.id = id.into();
            let error = Journal::restore(&store, snapshot, None).err().unwrap();
            assert!(error.message.contains("invalid session/agent id"));
            assert!(!store.directories().data.join("sessions").exists());
        }
    }

    #[test]
    fn load_rejects_a_mismatched_header() {
        let (_temp, store, mut journal) = fixture();
        journal.ensure_persisted().unwrap();
        let id = journal.header.id.clone();
        journal.close().unwrap();
        let path = journal.dir.join("session.json");
        let mut header: SessionHeader = read_json(&path).unwrap();
        header.id = "/elsewhere".into();
        write_json(&path, &header).unwrap();
        assert!(Journal::load(&store, &id, false).is_err());
        assert!(!journal.dir.join("lock.json").exists());
    }
    #[test]
    fn fork_rejects_a_mismatched_source_header() {
        let (_temp, store, mut journal) = fixture();
        journal.append("root", user("one")).unwrap();
        let mut header = journal.header.clone();
        header.id = "another-valid-id".into();
        write_json(&journal.dir.join("session.json"), &header).unwrap();
        let error = Journal::fork(&store, &journal.header.id, None)
            .err()
            .unwrap();
        assert!(error.message.contains("header id does not match"));
        assert_eq!(
            fs::read_dir(store.directories().data.join("sessions"))
                .unwrap()
                .count(),
            1
        );
    }

    #[test]
    fn session_load_ignores_only_a_torn_final_record() {
        for tail in [b"{\"version\":1,".as_slice(), b"{\"text\":\"\xf0\x9f"] {
            let (_temp, store, mut journal) = fixture();
            let first = journal.append("root", user("one")).unwrap();
            let second = journal.append("root", user("two")).unwrap();
            let path = context_path(&journal.dir, "root", 1);
            append_raw(&path, tail);
            let original_len = fs::metadata(&path).unwrap().len();
            let id = journal.header.id.clone();
            journal.close().unwrap();

            let loaded = Journal::load(&store, &id, false).unwrap();
            let snapshot = loaded.snapshot().unwrap();
            let events = &snapshot.contexts["root"][&1];
            assert_eq!(events.len(), 2);
            assert_eq!(events[0].id, first.id);
            assert_eq!(events[1].id, second.id);
            assert_eq!(loaded.histories["root"].len(), 2);
            // Reading does not mutate canonical history.
            assert_eq!(fs::metadata(path).unwrap().len(), original_len);
        }
    }

    #[test]
    fn append_after_torn_tail_repairs_the_file() {
        let (_temp, store, mut journal) = fixture();
        let first = journal.append("root", user("one")).unwrap();
        let path = context_path(&journal.dir, "root", 1);
        append_raw(&path, b"{\"version\":1,");
        let id = journal.header.id.clone();
        journal.close().unwrap();
        let mut loaded = Journal::load(&store, &id, false).unwrap();

        let second = loaded.append("root", user("two")).unwrap();
        let bytes = fs::read(path).unwrap();
        assert!(bytes.ends_with(b"\n"));
        let events: Vec<EventEnvelope> = bytes
            .split(|b| *b == b'\n')
            .filter(|line| !line.is_empty())
            .map(|line| serde_json::from_slice(line).unwrap())
            .collect();
        assert_eq!(events.len(), 2);
        assert_eq!(events[0].id, first.id);
        assert_eq!(events[1].id, second.id);
        assert_eq!(second.sequence, first.sequence + 1);
    }

    #[test]
    fn settings_append_also_repairs_a_torn_tail() {
        let (_temp, store, mut journal) = fixture();
        journal.append("root", user("one")).unwrap();
        let path = context_path(&journal.dir, "root", 1);
        append_raw(&path, b"{\"version\":");
        let id = journal.header.id.clone();
        journal.close().unwrap();
        let mut loaded = Journal::load(&store, &id, false).unwrap();

        loaded
            .change_settings(
                vec![
                    ("model".into(), Value::String("test/model".into())),
                    ("effort".into(), Value::String("high".into())),
                ],
                |_, _| None,
            )
            .unwrap();
        let contexts = read_contexts(&loaded.dir).unwrap();
        assert_eq!(contexts["root"][&1].len(), 3);
        assert_eq!(loaded.settings.model.as_deref(), Some("test/model"));
        assert_eq!(loaded.settings.effort.as_deref(), Some("high"));
        assert!(fs::read(path).unwrap().ends_with(b"\n"));
    }

    #[test]
    fn corrupt_complete_records_still_fail_to_load() {
        for corrupt_middle in [false, true] {
            let (_temp, store, mut journal) = fixture();
            journal.append("root", user("one")).unwrap();
            let path = context_path(&journal.dir, "root", 1);
            let complete = fs::read(&path).unwrap();
            append_raw(&path, b"not JSON\n");
            if corrupt_middle {
                append_raw(&path, &complete);
            }
            let original = fs::read(&path).unwrap();
            let id = journal.header.id.clone();
            journal.close().unwrap();

            let error = Journal::load(&store, &id, false).err().unwrap();
            assert!(error.message.contains("invalid event at"));
            assert!(error.message.contains(":2;"));
            assert_eq!(fs::read(path).unwrap(), original);
        }
    }

    #[test]
    fn an_unsupported_ledger_record_fails_to_load_and_cannot_be_truncated() {
        for newline in [false, true] {
            let (_temp, store, mut journal) = fixture();
            let first = journal.append("root", user("one")).unwrap();
            let path = context_path(&journal.dir, "root", 1);
            let mut record = serde_json::to_value(first).unwrap();
            record["kind"] = "approval_ledger".into();
            record["change"] = serde_json::json!({
                "type": "read",
                "message": "a message with a restriction",
                "entries": []
            });
            let mut bytes = serde_json::to_vec(&record).unwrap();
            if newline {
                bytes.push(b'\n');
            }
            append_raw(&path, &bytes);
            let original = fs::read(&path).unwrap();
            if !newline {
                assert!(journal.append("root", user("two")).is_err());
            }
            let id = journal.header.id.clone();
            journal.close().unwrap();

            let error = Journal::load(&store, &id, false).err().unwrap();
            assert!(error.message.contains("invalid event at"));
            assert_eq!(fs::read(path).unwrap(), original);
        }
    }

    #[test]
    fn valid_unterminated_final_record_is_preserved_on_append() {
        let (_temp, _store, mut journal) = fixture();
        // Exercise the backwards scan over more than one chunk, both with
        // and without an earlier newline to find.
        for text in ["a".repeat(20_000), "b".repeat(20_000)] {
            let before = journal.append("root", user(&text)).unwrap();
            let path = context_path(&journal.dir, "root", 1);
            let file = OpenOptions::new().write(true).open(&path).unwrap();
            file.set_len(file.metadata().unwrap().len() - 1).unwrap();
            let contexts = read_contexts(&journal.dir).unwrap();
            assert_eq!(contexts["root"][&1].last().unwrap().id, before.id);
            let after = journal.append("root", user("after")).unwrap();
            let contexts = read_contexts(&journal.dir).unwrap();
            let events = &contexts["root"][&1];
            assert_eq!(events[events.len() - 2].id, before.id);
            assert_eq!(events.last().unwrap().id, after.id);
            assert!(fs::read(path).unwrap().ends_with(b"\n"));
        }
    }

    #[test]
    fn unsupported_version_in_an_unterminated_record_is_still_an_error() {
        let (_temp, store, mut journal) = fixture();
        let mut event = journal.append("root", user("one")).unwrap();
        event.version = 2;
        let path = context_path(&journal.dir, "root", 1);
        fs::write(&path, serde_json::to_vec(&event).unwrap()).unwrap();
        let id = journal.header.id.clone();
        journal.close().unwrap();

        let error = Journal::load(&store, &id, false).err().unwrap();
        assert!(error.message.contains("unsupported session event version"));
    }

    #[test]
    fn entirely_torn_context_can_be_appended_to() {
        let (_temp, store, mut journal) = fixture();
        journal.ensure_persisted().unwrap();
        let path = context_path(&journal.dir, "root", 1);
        append_raw(&path, b"{\"version\":1");
        let id = journal.header.id.clone();
        journal.close().unwrap();
        let mut loaded = Journal::load(&store, &id, false).unwrap();
        assert!(loaded.snapshot().unwrap().contexts["root"][&1].is_empty());
        let appended = loaded.append("root", user("first complete")).unwrap();
        let contexts = read_contexts(&loaded.dir).unwrap();
        assert_eq!(contexts["root"][&1].len(), 1);
        assert_eq!(contexts["root"][&1][0].id, appended.id);
    }

    #[test]
    fn failed_append_restores_the_original_bytes_and_length() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("journal.jsonl");
        let original = b"complete record\n";
        fs::write(&path, original).unwrap();
        let mut file = OpenOptions::new().append(true).open(&path).unwrap();
        for (written, message) in [
            (b"partial".as_slice(), "injected write failure"),
            (b"complete new record\n".as_slice(), "injected sync failure"),
        ] {
            let error = with_append_rollback(&mut file, |file| {
                file.write_all(written)?;
                Err(io::Error::other(message))
            })
            .unwrap_err();
            assert_eq!(error.to_string(), message);
            assert_eq!(file.metadata().unwrap().len(), original.len() as u64);
            assert_eq!(fs::read(&path).unwrap(), original);
        }
        with_append_rollback(&mut file, |file| {
            file.write_all(b"next\n")?;
            file.sync_all()
        })
        .unwrap();
        assert_eq!(fs::read(path).unwrap(), b"complete record\nnext\n");
    }

    #[test]
    fn session_directories_are_private_including_forks() {
        let (_temp, store, mut journal) = fixture();
        journal.append("root", user("one")).unwrap();
        #[cfg(unix)]
        assert_eq!(
            fs::metadata(&journal.dir).unwrap().permissions().mode() & 0o777,
            0o700
        );
        let fork = Journal::fork(&store, &journal.header.id, None).unwrap();
        #[cfg(unix)]
        assert_eq!(
            fs::metadata(&fork.dir).unwrap().permissions().mode() & 0o777,
            0o700
        );
        #[cfg(windows)]
        for path in [&journal.dir, &fork.dir] {
            assert!(crate::windows_fs::private_dir(path).is_ok());
        }
    }

    #[test]
    fn stored_notice_bytes_are_preserved_during_replay() {
        let (_temp, store, mut journal) = fixture();
        let event = journal
            .append(
                "root",
                HistoryEvent::SystemReminder {
                    text: "current notice".into(),
                },
            )
            .unwrap();
        let id = journal.header.id.clone();
        journal.close().unwrap();
        let mut restored = Journal::load(&store, &id, false).unwrap();
        let actual = restored.histories["root"]
            .iter()
            .find(|e| matches!(e, HistoryEvent::SystemReminder { .. }))
            .unwrap();
        assert_eq!(
            serde_json::to_value(actual).unwrap(),
            serde_json::to_value(event.event).unwrap()
        );
        restored.close().unwrap();
    }

    #[test]
    fn current_launch_id_is_the_growth_notice_identity() {
        let (_temp, _store, mut journal) = fixture();
        let execution: AgentExecution = serde_json::from_value(serde_json::json!({
            "launchId":"launch-1", "agentId":"child", "cwd":journal.header.cwd,
            "title":"", "modelPolicy":[],
            "remainingDepth":null, "task":"task", "originalTask":"task", "background":false
        }))
        .unwrap();
        let agent = AgentRecord {
            agent_id: "child".into(),
            parent_id: Some("root".into()),
            agent: "build".into(),
            model: None,
            status: "running".into(),
            created_at: now(),
            stable_prompt: String::new(),
        };
        let event = HistoryEvent::AgentStarted {
            agent,
            execution,
            task_call_id: None,
        };
        journal.metadata("root", &event);
        journal.metadata("root", &event);
        assert_eq!(journal.launches_seen.len(), 1);
        assert!(journal.launches_seen.contains("launch-1"));
    }
}
