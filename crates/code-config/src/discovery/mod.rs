//! Bounded, argv-only discovery. Cached data is public model metadata, never credentials.
use super::*;
use std::time::{Duration, UNIX_EPOCH};

use crate::discovery_process::{self as process, Captured};

pub const PROTOCOL: &str = "cockpit-code.provider/1";
pub const FAILURE_TTL_SECS: u64 = 300;
/// How long a discover command may run. Nothing but a request for one of its
/// models waits for it, so a cold first start gets generous time.
pub const DEADLINE: Duration = Duration::from_secs(60);
const STDERR_SHOWN: usize = 2 * 1024;

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum DiscoveryErrorKind {
    Configuration,
    Spawn,
    Timeout,
    Wait,
    Exit,
    Output,
    Json,
    Protocol,
    Schema,
    Cache,
    Cancelled,
    Changed,
}
impl DiscoveryErrorKind {
    fn message(self) -> &'static str {
        match self {
            Self::Configuration => "invalid discovery command configuration",
            Self::Spawn => "discovery spawn failed",
            Self::Timeout => "discovery timed out",
            Self::Wait => "discovery wait failed",
            Self::Exit => "discovery exited unsuccessfully",
            Self::Output => "discovery output exceeded limit or could not be read",
            Self::Json => "invalid discovery JSON",
            Self::Protocol => "unsupported discovery protocol or missing models",
            Self::Schema => "discovery model schema invalid",
            Self::Cache => "could not read or write discovery cache",
            Self::Cancelled => "discovery cancelled",
            Self::Changed => "the provider file changed during discovery",
        }
    }
}
/// Safe to display: `message` never contains argv, command output or
/// credentials, and the diagnosis only redacted ones.
#[derive(Clone, Debug, Serialize, Deserialize, Error)]
#[serde(rename_all = "camelCase")]
#[error("{message}")]
pub struct DiscoveryError {
    pub kind: DiscoveryErrorKind,
    pub message: String,
    pub cached: bool,
    /// Unix seconds; cached failures expire at this time. Refresh bypasses it.
    pub retry_at: u64,
    /// What the run that just failed looked like; a cached failure has none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    diagnosis: Option<Box<Diagnosis>>,
}
/// Environment values, configured headers and credentials are replaced in
/// every field, and it is never written to disk.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Diagnosis {
    /// `discover.argv[0]`.
    program: String,
    /// It is a bare name, looked up on PATH.
    on_path: bool,
    /// The executable that name resolves to, if any.
    found: Option<String>,
    /// How the process ended, or why it could not start.
    status: Option<String>,
    /// The end of what it wrote to stderr.
    stderr: Option<String>,
}
impl DiscoveryError {
    fn new(kind: DiscoveryErrorKind) -> Self {
        Self {
            kind,
            message: kind.message().into(),
            cached: false,
            retry_at: now().saturating_add(FAILURE_TTL_SECS),
            diagnosis: None,
        }
    }
    /// The end of the second it happened in.
    fn failed_at(&self) -> SystemTime {
        UNIX_EPOCH + Duration::from_secs((self.retry_at + 1).saturating_sub(FAILURE_TTL_SECS))
    }
    /// The whole reason: the message, which program ran (or was not found),
    /// how it ended and the end of its stderr.
    pub fn explain(&self) -> String {
        let mut out = self.message.clone();
        let Some(d) = &self.diagnosis else {
            return out;
        };
        out.push_str(&match &d.found {
            Some(path) if d.on_path => format!(": `{}` was found on PATH at {path}", d.program),
            Some(_) => format!(": `{}` exists", d.program),
            None if d.on_path => format!(": `{}` was not found on PATH", d.program),
            None => format!(": `{}` does not exist or is not executable", d.program),
        });
        if let Some(status) = &d.status {
            out.push_str(&format!("; {status}"));
        }
        if let Some(stderr) = &d.stderr {
            out.push_str(&format!("; its stderr ended with:\n{stderr}"));
        }
        out
    }
}
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Failure {
    kind: DiscoveryErrorKind,
    failed_at: u64,
    command_key: String,
}
/// What the cache says about a provider, without running anything.
struct Cached {
    /// The provider with its last discovered models, however old.
    provider: Option<Provider>,
    fresh: bool,
    /// A failure still inside its retry delay.
    failure: Option<DiscoveryError>,
}
impl Cached {
    fn read(of: &Provider, cache: &Path, source: &Path, at: SystemTime) -> Self {
        let ttl = of.discovery().and_then(|d| d.ttl_secs).unwrap_or(86400);
        // An edit of the provider file bypasses both TTLs.
        let newer_than_file = |path: &Path| {
            modified(path)
                .filter(|written| modified(source).is_none_or(|edited| edited <= *written))
        };
        let provider = parse::<serde_json::Value>(cache)
            .ok()
            .filter(|value| value["protocol"] == PROTOCOL && value[COMMAND_KEY] == of.command_key())
            .and_then(|value| Provider::with_discovered_models(source, &value).ok());
        // A success removes the failure file, so a failure is the later outcome.
        let path = failure_path(cache);
        let failed = newer_than_file(&path)
            .and_then(|_| parse::<Failure>(&path).ok())
            .filter(|f| f.command_key == of.command_key() && f.failed_at <= unix_secs(at));
        let fresh = provider.is_some()
            && failed.is_none()
            && newer_than_file(cache)
                .and_then(|written| at.duration_since(written).ok())
                .is_some_and(|age| age.as_secs() < ttl);
        let failure = failed
            .map(|f| DiscoveryError {
                cached: true,
                retry_at: f.failed_at.saturating_add(FAILURE_TTL_SECS),
                ..DiscoveryError::new(f.kind)
            })
            .filter(|error| unix_secs(at) < error.retry_at);
        Self {
            provider,
            fresh,
            failure,
        }
    }
    fn due(&self) -> bool {
        !self.fresh && self.failure.is_none()
    }
}
/// A stable (FNV-1a) hash for cache keys.
fn fingerprint(value: &impl Serialize) -> String {
    let hash = serde_json::to_vec(value)
        .unwrap_or_default()
        .iter()
        .fold(0xcbf2_9ce4_8422_2325_u64, |hash, byte| {
            (hash ^ u64::from(*byte)).wrapping_mul(0x0100_0000_01b3)
        });
    format!("{hash:016x}")
}
/// Field of a cached document holding the key of the command that wrote it.
const COMMAND_KEY: &str = "commandKey";
fn now() -> u64 {
    unix_secs(SystemTime::now())
}
fn unix_secs(at: SystemTime) -> u64 {
    at.duration_since(UNIX_EPOCH).unwrap_or_default().as_secs()
}
fn failure_path(cache: &Path) -> PathBuf {
    cache.with_extension("error.json")
}
fn atomic_write(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let tmp = path.with_extension(format!(
        "{}-{}.tmp",
        std::process::id(),
        NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ));
    let result = fs::write(&tmp, bytes).and_then(|_| fs::rename(&tmp, path));
    if result.is_err() {
        let _ = fs::remove_file(tmp);
    }
    result
}
impl Provider {
    /// Hash of what decides the discover command's output: a cached outcome
    /// is never used for a different command. Credentials count by reference
    /// only, so a rotated token keeps the list and no hash of it is stored.
    fn command_key(&self) -> String {
        let expand = |template: &String| {
            expand_with(template, |name| {
                Ok(env::var(name)
                    .ok()
                    .filter(|_| !is_credential_name(name))
                    .unwrap_or_else(|| format!("${{{name}}}")))
            })
            .unwrap_or_else(|_| template.clone())
        };
        let c = self.command.as_ref();
        let env = c.map(|c| &c.env).into_iter().flatten();
        let argv = c.and_then(|c| c.discover.as_ref()).map(|d| &d.argv);
        fingerprint(&(
            argv.into_iter().flatten().map(expand).collect::<Vec<_>>(),
            env.map(|(name, value)| {
                let value = if is_credential_name(name) {
                    references(value).join(" ")
                } else {
                    expand(value)
                };
                (name, value)
            })
            .collect::<Vec<_>>(),
            c.and_then(|c| c.cwd.as_ref()).map(expand),
        ))
    }
    fn cache_failure(&self, cache: &Path, error: &DiscoveryError) {
        let failure = Failure {
            kind: error.kind,
            failed_at: error.retry_at.saturating_sub(FAILURE_TTL_SECS),
            command_key: self.command_key(),
        };
        if let Ok(bytes) = serde_json::to_vec(&failure) {
            let _ = atomic_write(&failure_path(cache), &bytes);
        }
    }
    /// Run the discover command and cache its outcome. A failure leaves the
    /// last good list in place.
    fn discover(
        &self,
        cache: &Path,
        source: &Path,
        cancelled: &dyn Fn() -> bool,
    ) -> std::result::Result<Provider, DiscoveryError> {
        let result = self.run_discovery(source, cancelled);
        if parse::<Provider>(source).is_ok_and(|now| now.command_key() != self.command_key()) {
            return Err(DiscoveryError::new(DiscoveryErrorKind::Changed));
        }
        let result = result.and_then(|(mut value, next)| {
            value[COMMAND_KEY] = self.command_key().into();
            atomic_write(cache, &serde_json::to_vec(&value).unwrap())
                .map_err(|_| DiscoveryError::new(DiscoveryErrorKind::Cache))?;
            Ok(next)
        });
        match &result {
            Ok(_) => {
                let _ = fs::remove_file(failure_path(cache));
            }
            Err(error) if error.kind == DiscoveryErrorKind::Cancelled => {}
            Err(error) => self.cache_failure(cache, error),
        }
        result
    }
    /// The discovered document, and this provider with its models.
    fn run_discovery(
        &self,
        source: &Path,
        cancelled: &dyn Fn() -> bool,
    ) -> std::result::Result<(serde_json::Value, Provider), DiscoveryError> {
        use DiscoveryErrorKind as Kind;
        let configuration = || DiscoveryError::new(Kind::Configuration);
        let resolved = self.resolved_command.as_ref().ok_or_else(configuration)?;
        let argv = resolved
            .discover_argv
            .as_ref()
            .filter(|a| !a.is_empty())
            .ok_or_else(configuration)?;
        let here = env::current_dir().map_err(|_| configuration())?;
        let cwd = resolved
            .cwd
            .as_ref()
            .map(|cwd| PathBuf::from(cwd.replace("{cwd}", &here.to_string_lossy())));
        let failed = |kind, status: Option<String>, stderr: Option<Captured>| DiscoveryError {
            diagnosis: Some(Box::new(self.diagnose(
                &argv[0],
                &here.join(cwd.as_deref().unwrap_or(Path::new(""))),
                status,
                stderr,
            ))),
            ..DiscoveryError::new(kind)
        };
        let process::Output {
            status,
            stdout,
            stderr,
            read_failed,
        } = process::run(argv, &resolved.env, cwd.as_deref(), DEADLINE, cancelled).map_err(
            |e| {
                let status = match &cwd {
                    Some(cwd) if !cwd.is_dir() => "its working directory does not exist".into(),
                    _ => e.to_string(),
                };
                failed(Kind::Spawn, Some(status), None)
            },
        )?;
        let status = match status {
            Ok(status) => status,
            Err(stop) => {
                let (kind, why) = match stop {
                    process::Stop::Wait(error) => (Kind::Wait, error.to_string()),
                    process::Stop::Cancelled => (Kind::Cancelled, String::new()),
                    process::Stop::Timeout => (
                        Kind::Timeout,
                        format!("stopped after {} seconds", DEADLINE.as_secs()),
                    ),
                };
                return Err(failed(kind, Some(why), Some(stderr)));
            }
        };
        if !status.success() {
            return Err(failed(Kind::Exit, Some(status.to_string()), Some(stderr)));
        }
        let failed = |kind| failed(kind, Some(status.to_string()), Some(stderr.clone()));
        if read_failed {
            return Err(failed(Kind::Output));
        }
        if stdout.over_limit {
            return Err(failed(Kind::Output));
        }
        let value: serde_json::Value =
            serde_json::from_slice(&stdout.bytes).map_err(|_| failed(Kind::Json))?;
        if value["protocol"] != PROTOCOL || !value["models"].is_object() {
            return Err(failed(Kind::Protocol));
        }
        let next =
            Self::with_discovered_models(source, &value).map_err(|_| failed(Kind::Schema))?;
        Ok((value, next))
    }
    fn diagnose(
        &self,
        program: &str,
        cwd: &Path,
        status: Option<String>,
        stderr: Option<Captured>,
    ) -> Diagnosis {
        let overrides = self.resolved_command.as_ref().map(|c| &c.env);
        let hidden = self.hidden_values();
        let hide = |text: String| {
            hidden
                .iter()
                .fold(printable(&text), |text, (value, shown)| {
                    replace(&text, value, shown)
                })
        };
        let (on_path, found) = process::location(program, overrides, cwd);
        Diagnosis {
            on_path,
            found: found.map(|p| hide(p.display().to_string())),
            program: hide(program.into()),
            status,
            stderr: stderr
                .map(|captured| tail(&hide(captured.text()), STDERR_SHOWN))
                .filter(|text| !text.is_empty()),
        }
    }
    /// Values never to show, with their stand-ins, longest first: expanded
    /// environment references, configured env and header values, and the
    /// inherited environment.
    fn hidden_values(&self) -> Vec<(String, String)> {
        let c = self.command.as_ref();
        let templates = c
            .into_iter()
            .flat_map(|c| {
                let discover = c.discover.iter().flat_map(|d| &d.argv);
                c.argv
                    .iter()
                    .chain(discover)
                    .chain(&c.cwd)
                    .chain(c.env.values())
            })
            .chain(self.headers.values());
        let mut hidden = BTreeMap::new();
        for name in templates.flat_map(|template| references(template)) {
            if let Ok(value) = env::var(&name) {
                hidden.insert(value, format!("${{{name}}}"));
            }
        }
        let configured = self
            .resolved_command
            .iter()
            .flat_map(|c| c.env.values())
            .chain(self.resolved_headers.values())
            // `Bearer <token>` hides the token alone too.
            .flat_map(|value| std::iter::once(value.as_str()).chain(value.split_whitespace()))
            .map(str::to_owned);
        for value in configured {
            hidden.entry(value).or_insert_with(|| "[redacted]".into());
        }
        for (name, value) in env::vars_os() {
            let (Ok(name), Ok(value)) = (name.into_string(), value.into_string()) else {
                continue;
            };
            if is_credential_name(&name) {
                hidden.entry(value).or_insert_with(|| "[redacted]".into());
            } else if value.len() >= 4 {
                hidden
                    .entry(value)
                    .or_insert_with(|| format!("${{{name}}}"));
            }
        }
        // Compared with printable text, and line by line too: the shown tail
        // may start inside a value.
        let mut hidden: Vec<_> = hidden
            .into_iter()
            .flat_map(|(value, shown)| {
                let value = printable(&value);
                let lines: Vec<_> = value
                    .lines()
                    .map(str::trim)
                    .filter(|line| *line != value)
                    .map(|line| (line.to_owned(), shown.clone()))
                    .collect();
                lines.into_iter().chain([(value, shown)])
            })
            .filter(|(value, _)| !value.is_empty())
            .collect();
        hidden.sort_by_key(|(value, _)| std::cmp::Reverse(value.len()));
        hidden
    }
}
/// The environment variables a template names.
fn references(template: &str) -> Vec<String> {
    let mut names = vec![];
    let _ = expand_with(template, |name| {
        names.push(name.into());
        Ok(String::new())
    });
    names
}
/// `text` without control characters, but with its lines and tabs.
fn printable(text: &str) -> String {
    text.chars()
        .filter(|c| matches!(c, '\n' | '\t') || !c.is_control())
        .collect()
}
/// `text` with `value` replaced; a short value only where it stands alone, or
/// a `1` would blank every number.
fn replace(text: &str, value: &str, shown: &str) -> String {
    if value.len() >= 8 {
        return text.replace(value, shown);
    }
    let mut out = String::new();
    let mut copied = 0;
    for (at, _) in text.match_indices(value) {
        let end = at + value.len();
        let alone = !text[..at].ends_with(char::is_alphanumeric)
            && !text[end..].starts_with(char::is_alphanumeric);
        if alone {
            out.push_str(&text[copied..at]);
            out.push_str(shown);
            copied = end;
        }
    }
    out + &text[copied..]
}
/// The last `max` bytes of `text`, whole characters only.
fn tail(text: &str, max: usize) -> String {
    let start = text.ceil_char_boundary(text.len().saturating_sub(max));
    text[start..].trim().into()
}
impl Captured {
    /// Printable text. The first line of a cut tail is dropped: it may hold
    /// part of a value that has to be hidden.
    fn text(&self) -> String {
        let text = printable(&String::from_utf8_lossy(&self.bytes));
        if !self.over_limit {
            return text;
        }
        text.split_once('\n')
            .map_or(String::new(), |(_, rest)| rest.into())
    }
}
fn modified(path: &Path) -> Option<SystemTime> {
    fs::metadata(path).ok().and_then(|m| m.modified().ok())
}

impl ConfigStore {
    /// Enabled discovering providers whose cache is missing, past its TTL,
    /// older than the provider file or from another command, unless a recent
    /// failure is still inside its retry delay.
    pub fn discovery_due(&self) -> BTreeSet<String> {
        let dirs = &self.directories;
        self.snapshot
            .providers
            .iter()
            .filter(|(_, p)| p.enabled && p.discovery().is_some())
            .filter(|(id, _)| !self.discovery_waiting(id))
            .filter(|(id, p)| {
                let (cache, source) = (cache_path(dirs, id), source_path(dirs, id));
                Cached::read(p, &cache, &source, SystemTime::now()).due()
            })
            .map(|(id, _)| id.clone())
            .collect()
    }
    /// A failure the cache directory could not keep is still inside its
    /// retry delay, and the provider file was not edited since.
    pub fn discovery_waiting(&self, id: &str) -> bool {
        self.snapshot.discovery_errors.get(id).is_some_and(|error| {
            let edited = modified(&source_path(&self.directories, id));
            !error.cached && now() < error.retry_at && edited <= Some(error.failed_at())
        })
    }
    /// Take over the failures in `other` that its cache directory could not
    /// keep, unless the command or the outcome changed since.
    pub fn adopt_failures(&mut self, other: &ConfigStore) {
        for (id, error) in &other.snapshot.discovery_errors {
            let command =
                |store: &ConfigStore| store.snapshot.providers.get(id).map(Provider::command_key);
            let succeeded = modified(&cache_path(&self.directories, id));
            if other.discovery_waiting(id)
                && command(self) == command(other)
                && succeeded <= Some(error.failed_at())
                && self
                    .snapshot
                    .discovery_errors
                    .get(id)
                    .is_none_or(|old| old.retry_at < error.retry_at)
            {
                Arc::make_mut(&mut self.snapshot)
                    .discovery_errors
                    .insert(id.clone(), error.clone());
            }
        }
    }
    /// Forget failures whose retry time has come; returns their providers.
    pub fn take_expired_failures(&mut self) -> BTreeSet<String> {
        let errors = &mut Arc::make_mut(&mut self.snapshot).discovery_errors;
        let expired = errors
            .extract_if(.., |_, error| now() >= error.retry_at)
            .map(|(id, _)| id);
        expired.collect()
    }
}
fn cache_path(dirs: &Directories, id: &str) -> PathBuf {
    dirs.cache.join("discover").join(format!("{id}.json"))
}
fn source_path(dirs: &Directories, id: &str) -> PathBuf {
    dirs.config.join("providers").join(format!("{id}.json"))
}
pub(super) fn enrich(
    snapshot: &mut Snapshot,
    dirs: &Directories,
    refresh: &BTreeSet<String>,
    execute: bool,
) {
    enrich_selected(snapshot, dirs, refresh, execute, None, &|| false);
}

/// Add the discovered models to each provider: the last good list at once,
/// or with `execute` a new one where it is due or in `refresh`.
pub(super) fn enrich_selected(
    snapshot: &mut Snapshot,
    dirs: &Directories,
    refresh: &BTreeSet<String>,
    execute: bool,
    selected: Option<&str>,
    cancelled: &dyn Fn() -> bool,
) {
    for (id, provider) in &mut snapshot.providers {
        if selected.is_some_and(|selected| selected != id)
            || !provider.enabled
            || provider.discovery().is_none()
        {
            continue;
        }
        let (cache, source) = (cache_path(dirs, id), source_path(dirs, id));
        let cached = Cached::read(provider, &cache, &source, SystemTime::now());
        let (next, error) = if execute && (refresh.contains(id) || cached.due()) {
            match provider.discover(&cache, &source, cancelled) {
                Ok(next) => (Some(next), None),
                Err(error) => (cached.provider, Some(error)),
            }
        } else {
            (cached.provider, cached.failure)
        };
        if let Some(error) = error {
            let kept = if next.is_some() {
                "the last known models"
            } else {
                "static models"
            };
            snapshot.errors.push(format!("{id}: {error}; using {kept}"));
            snapshot.discovery_errors.insert(id.clone(), error);
        }
        if let Some(next) = next {
            *provider = next;
        }
    }
    for (id, provider) in &mut snapshot.providers {
        for mid in provider.warn_latest_history() {
            snapshot
                .errors
                .push(format!("{id}/{mid}: {LATEST_HISTORY_WARNING}"));
        }
        if let Some(warning) = provider.undelivered_forks() {
            snapshot.errors.push(format!("{id}: {warning}"));
        }
    }
}
const LATEST_HISTORY_WARNING: &str = "Warning: history: latest disables hidden forks and selfEvaluateWrites; context usage requires provider reporting.";
impl Provider {
    /// A fork the provider file declares but its templates never tell the
    /// helper about would be kept as a real turn: no fork, and a warning.
    /// (A helper's own declaration only counts once a file passes both, so
    /// it never warns about configs that predate it.)
    fn undelivered_forks(&self) -> Option<String> {
        let declared = self.command.as_ref()?.features.as_ref()?;
        let forks = |f: &&str| declared.iter().any(|d| d == f);
        if !crate::FORK_FEATURES.iter().all(forks) {
            return None;
        }
        let missing = self.connection_command()?.missing_fork_values();
        let missing: Vec<_> = missing.iter().map(|f| format!("{{{f}}}")).collect();
        (!missing.is_empty()).then(|| {
            format!(
                "command.features declares compaction forks, but no template passes {}; compaction uses the transcript",
                missing.join(" or ")
            )
        })
    }
    /// Note the `history: latest` limits in each affected model's description;
    /// returns the IDs of those models.
    fn warn_latest_history(&mut self) -> Vec<String> {
        let latest = self
            .command
            .as_ref()
            .is_some_and(|c| c.history.as_deref() == Some("latest"));
        let mut warned = Vec::new();
        for (mid, model) in &mut self.models {
            if latest && model.kind.unwrap_or(self.kind) == ProviderType::Command {
                model
                    .description
                    .push_str(&format!("\n{LATEST_HISTORY_WARNING}"));
                warned.push(mid.clone());
            }
        }
        warned
    }
}

#[cfg(test)]
mod tests;
