//! Session-only policy and no-history model safety gate, lifted from Cockpit with DB/redaction removed.
pub mod classify;
mod clock;
mod identity;
mod ledger;
pub(crate) use ledger::WordsReader;
mod credential_stores;
pub(crate) use crate::sensitive_paths::{credential_below, credential_path};
pub(crate) use credential_stores::{advance_job_cwd, credential_operation};
pub use proven_reads::static_read_only;
use proven_reads::static_read_only_in;
mod ledger_requests;
mod proven_reads;
pub(crate) mod referenced;
#[cfg(all(test, unix))]
mod review_tests;
mod searched;
#[cfg(all(test, unix))]
mod space_tests;
#[cfg(all(test, unix))]
mod tests;
mod user_run;
#[cfg(all(test, windows))]
mod windows_tests;
use crate::{
    Control,
    model::Model,
    schema::*,
    tools::{PermissionGate, PreparedOperation},
};
use anyhow::{Result, bail};
use async_trait::async_trait;
use classify::path_candidates;
use code_config::{ConfigStore, PermissionMode, ThinkingMode};
use identity::{operation_key, reviewer_action};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;
use user_run::attach_unread_user_messages;

pub(crate) fn session_gate(
    control: Arc<Control>,
    config: Arc<Mutex<ConfigStore>>,
    custom: Option<Arc<dyn PermissionGate>>,
) -> Arc<dyn PermissionGate> {
    let policy = SessionGate::new(control, config);
    if let Some(custom) = custom {
        Arc::new(CustomGate { policy, custom })
    } else {
        Arc::new(policy)
    }
}
struct CustomGate {
    policy: SessionGate,
    custom: Arc<dyn PermissionGate>,
}
#[async_trait]
impl PermissionGate for CustomGate {
    async fn revise(
        &self,
        operation: &PreparedOperation,
        improve: bool,
        cancel: &CancellationToken,
    ) -> Result<Option<(ToolCall, String)>> {
        if windows_shell_confirmation(operation)
            || (self.policy.output_policy(operation)?.is_some()
                && !self.policy.credential_op(operation))
        {
            return Ok(None);
        }
        if improve {
            self.custom.revise(operation, true, cancel).await
        } else {
            self.policy.revise(operation, false, cancel).await
        }
    }
    async fn authorize(
        &self,
        operation: &PreparedOperation,
        cancel: &CancellationToken,
    ) -> Result<()> {
        #[cfg(windows)]
        self.policy.confirm_mode(operation)?;
        if self.policy.output_policy(operation)?.is_some() && !self.policy.credential_op(operation)
        {
            return Ok(());
        }
        if self.policy.control.yolo() {
            // Yolo runs everything: no protected ask, no credential gate.
            // The custom gate still sees the call below.
        } else if self.policy.credential_op(operation) {
            // The session's own mode rule first: ask, review or refuse (it
            // also asks for protected writes and wsmp credential stores).
            self.policy.authorize_operation(operation, cancel).await?;
        } else if let Some(reason) = self.policy.protected(operation) {
            if self.policy.control.unattended() {
                self.policy.authorize_operation(operation, cancel).await?;
            } else {
                self.policy.ask_protected(operation, reason, cancel).await?;
            }
        }
        #[cfg(windows)]
        {
            self.policy.confirm_mode(operation)?;
            self.custom.authorize(operation, cancel).await?;
            self.policy.confirm_mode(operation)
        }
        #[cfg(unix)]
        self.custom.authorize(operation, cancel).await
    }
    fn commit(&self, action: Box<dyn FnOnce() -> Result<()> + Send + '_>) -> Result<()> {
        self.custom.commit(action)
    }
    fn confirm(&self, operation: &PreparedOperation) -> Result<()> {
        self.custom.confirm(operation)?;
        #[cfg(windows)]
        self.policy.confirm_mode(operation)?;
        Ok(())
    }
    fn commit_checked(
        &self,
        write_scope: Option<(&str, &Path)>,
        action: Box<dyn FnOnce() -> Result<()> + Send + '_>,
    ) -> Result<()> {
        self.policy
            .commit_checked(write_scope, Box::new(move || self.custom.commit(action)))
    }
    async fn review_user_action(
        &self,
        request: &crate::tools::UserRunReviewRequest,
        cancel: &CancellationToken,
    ) -> crate::schema::UserActionReview {
        self.policy.review_user_action(request, cancel).await
    }
}

pub(crate) struct SessionGate {
    control: Arc<Control>,
    config: Arc<Mutex<ConfigStore>>,
    grants: Mutex<BTreeSet<Grant>>,
    approval_queue: tokio::sync::Mutex<()>,
    libraries: Mutex<crate::reviewer::Libraries>,
    prechecks: Mutex<HashMap<CallKey, (String, Review)>>,
    /// Calls whose substitute gets a final check, with the one-time permissions the
    /// review that improved them rests on: the call that runs uses them.
    final_checks: Mutex<BTreeMap<CallKey, Vec<String>>>,
    /// Directories outside the session root where a read was judged safe.
    /// They end when the approval ledger changes.
    safe_reads: Mutex<(Stamp, BTreeSet<proven_reads::Directory>)>,
    /// Calls reviewed again because a file their approval read changed.
    unpinned: Mutex<BTreeSet<CallKey>>,
    /// What the approvals of allowed calls rest on, until they run.
    pinned: Mutex<BTreeMap<CallKey, referenced::Pins>>,
}
fn windows_shell_confirmation(op: &PreparedOperation) -> bool {
    cfg!(windows)
        && (op.call.name == "shell"
            || (op.call.name == "jobs" && op.call.arguments["action"] == "input"))
}

impl SessionGate {
    #[cfg(windows)]
    fn confirm_mode(&self, op: &PreparedOperation) -> Result<()> {
        if windows_shell_confirmation(op) {
            self.control.with_attended_shell(|| Ok(()))?;
        }
        Ok(())
    }
    fn job_context(&self, op: &PreparedOperation) -> Option<(PathBuf, bool, bool)> {
        (op.call.name == "jobs" && op.call.arguments["action"] == "input")
            .then(|| {
                op.call.arguments["jobId"]
                    .as_str()
                    .and_then(|id| self.control.job_execution_context(id))
            })
            .flatten()
    }
    fn credential_approval(&self, op: &PreparedOperation) -> bool {
        credential_stores::requires_approval_in_job(
            op,
            &self.control.data_dir,
            self.job_context(op),
        )
    }
    fn credential_op(&self, op: &PreparedOperation) -> bool {
        credential_stores::credential_operation_in_job(op, self.job_context(op))
    }
    /// How certainly `op` reaches wsmp credentials: `Clear` for a literal
    /// path inside and for Secret Service programs, `Possible` when the
    /// hit came only through an unknown or dynamic working directory or a
    /// search root above the credentials directory.
    fn wsmp_hit(&self, op: &PreparedOperation) -> Option<credential_stores::WsmpHit> {
        credential_stores::hit_in_job(op, &self.control.data_dir, self.job_context(op))
    }
    /// Some means a proven artifact read. An artifact write always fails before mode/grants.
    pub(crate) fn output_policy(&self, op: &PreparedOperation) -> Result<Option<()>> {
        let dir = self.control.outputs_dir();
        let dir = crate::paths::existing(&dir).unwrap_or(dir);
        if op
            .target
            .as_ref()
            .is_some_and(|path| path.starts_with(&dir))
        {
            if matches!(op.call.name.as_str(), "read" | "grep" | "glob") {
                return Ok(Some(()));
            }
            if op.call.name != "shell" {
                bail!("session output files are read-only; writes there are refused");
            }
        }
        if let Some(command) = &op.command {
            let resolver = crate::paths::Resolver::new(op.effective_cwd().to_path_buf());
            let mut mentions = op
                .execution_cwd
                .as_ref()
                .is_some_and(|cwd| cwd.starts_with(&dir))
                || command.contains(dir.to_string_lossy().as_ref());
            if !matches!(op.shell.as_str(), "sh" | "dash" | "") {
                mentions |= classify::unquoted_texts(command)
                    .iter()
                    .any(|text| text.contains(dir.to_string_lossy().as_ref()));
            }
            // The same normalized words the program and the static check
            // see, so a partly quoted path cannot hide an outputs mention.
            mentions |= classify::path_words_in(&op.shell, command)
                .iter()
                .flat_map(|word| path_candidates(word))
                .any(|word| {
                    resolver
                        .resolve_literal(word)
                        .is_ok_and(|p| p.starts_with(&dir))
                });
            if mentions {
                if static_read_only_in(command, op.effective_cwd(), &op.shell, Some(&dir)) {
                    return Ok(Some(()));
                }
                bail!(
                    "session output files are read-only; use read/grep or a simple read-only shell command"
                );
            }
        }
        Ok(None)
    }
    pub fn new(control: Arc<Control>, config: Arc<Mutex<ConfigStore>>) -> Self {
        Self {
            control,
            config,
            grants: Mutex::default(),
            approval_queue: tokio::sync::Mutex::new(()),
            libraries: Mutex::default(),
            prechecks: Mutex::default(),
            final_checks: Mutex::default(),
            safe_reads: Mutex::default(),
            unpinned: Mutex::default(),
            pinned: Mutex::default(),
        }
    }
}
/// A session grant. Shell grants also carry the directory they were approved
/// in: they cover the program only while it runs there and every operand
/// stays inside it.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct Grant {
    key: String,
    scope: Option<PathBuf>,
}
/// The single ordinary simple command a shell grant may cover.
fn grantable_command(operation: &PreparedOperation) -> Option<classify::SimpleCommandInfo> {
    let command = operation.command.as_deref()?;
    let classify::Classification::Parsed {
        mut simple_commands,
        compound: false,
    } = classify::classify_in(&operation.shell, command)
    else {
        return None;
    };
    if simple_commands.len() != 1 {
        return None;
    }
    let c = simple_commands.pop()?;
    // Broad program/subcommand grants are only safe for ordinary commands.
    // Redirects and assignments already fail the compound check above.
    if c.wrapper || c.execution_bearing_option || c.risk.tier != classify::RiskTier::Ordinary {
        return None;
    }
    // Programs whose work is the key material in their own home directory
    // (`~/.gnupg`, `~/.ssh`, keychains) read it whatever the operands say,
    // so they can only be allowed once. Case-insensitive file systems run
    // `GPG` as `gpg`.
    let name = Path::new(&c.normalized_program)
        .file_name()?
        .to_str()?
        .to_ascii_lowercase();
    if [
        "gpg",
        "gpg2",
        "gpgsm",
        "gpg-agent",
        "ssh",
        "ssh-add",
        "ssh-keygen",
        "ssh-copy-id",
        "scp",
        "sftp",
        "pass",
        "security",
        "secret-tool",
    ]
    .contains(&name.as_str())
    {
        return None;
    }
    Some(c)
}
fn command_key(operation: &PreparedOperation) -> Option<String> {
    let c = grantable_command(operation)?;
    Some(format!(
        "{}:{}:{}",
        operation.shell,
        c.normalized_program,
        c.subcommand.as_deref().unwrap_or("")
    ))
}
/// Whether a shell command stays inside `scope`: it runs there, and its
/// program path and every word that may name a path resolve, symlinks
/// followed, inside it and to no credential-shaped path, before or after
/// symlinks. Programs give their arguments their own syntax, so this is a
/// deliberate over-approximation that fails closed:
/// - words with characters programs commonly expand, unquote or glob
///   themselves (`~` first, quotes, `\`, `{}`, `[]`, `*`, `?`, control
///   characters) never qualify, nor does argv that is not static;
/// - every segment of a word between separators may be a path
///   (`scope_words`), and a word with too many separators never qualifies;
/// - every relative word is also resolved against each directory another
///   word names, since any word may be a directory-changing option value
///   (`make -C .. -f ../x`, `tar cfC a.tar .. ../x`). A word is never
///   resolved against the directory it names itself, so `ls ..` from a
///   subdirectory is covered, while `ls .. ../x` asks again.
///
/// Scratch and temporary directories never qualify, nor does a scope around
/// files written without review: a word does not tell a write there from a
/// read, or from running such a file.
fn command_in_scope(operation: &PreparedOperation, scope: &Path) -> bool {
    /// More directory bases than this fails closed.
    const MAX_BASES: usize = 64;
    let Some(c) = grantable_command(operation) else {
        return false;
    };
    let cwd = operation.effective_cwd();
    let unreviewed = operation.unreviewed();
    // Programs walk the directory they run in.
    if unreviewed.is_some_and(|dir| dir.starts_with(scope)) {
        return false;
    }
    if c.dynamic_args || credential_path(cwd) {
        return false;
    }
    let program = c
        .normalized_program
        .contains('/')
        .then(|| c.normalized_program.clone());
    let mut words: Vec<String> = std::iter::once(".".to_owned()).chain(program).collect();
    let roots = root_forms(&operation.cwd, scope);
    for arg in &c.args {
        let Some(parts) = scope_words(arg, &roots) else {
            return false;
        };
        words.extend(parts);
    }
    if words.iter().any(|word| {
        word.starts_with('~')
            || word.contains(['"', '\'', '\\', '{', '}', '[', ']', '*', '?'])
            || word.contains(char::is_control)
    }) {
        return false;
    }
    // A base and the word that named it.
    let mut bases: Vec<(PathBuf, Option<usize>)> = vec![(cwd.to_path_buf(), None)];
    let mut next = 0;
    while let Some((base, named_by)) = bases.get(next).cloned() {
        next += 1;
        let resolver = crate::paths::Resolver::new(base.clone());
        for (index, word) in words.iter().enumerate() {
            if named_by == Some(index) {
                continue;
            }
            let Ok(path) = resolver.resolve_literal(word) else {
                return false;
            };
            if !path.starts_with(scope)
                || unreviewed.is_some_and(|dir| path.starts_with(dir))
                || credential_path(&path)
                || credential_path(&base.join(word))
            {
                return false;
            }
            // Changing to the base itself changes nothing.
            let known = path == base
                || bases
                    .iter()
                    .any(|(p, by)| p == &path && (by.is_none() || *by == Some(index)));
            if crate::paths::metadata(&path).is_ok_and(|meta| meta.is_dir()) && !known {
                if bases.len() >= MAX_BASES {
                    return false;
                }
                bases.push((path, Some(index)));
            }
        }
    }
    true
}
/// Every part of one argv word that may name a path, over-approximated:
/// the word and its percent-decoded forms (`file:///x/%2eenv`); for each,
/// the option values `path_candidates` finds and every segment between two
/// separators, any character other than a letter, digit, `.` or `/`
/// (`file:///x`, `@.env`, `f=<x`, `merge /etc/x`, rsync's `._/etc/x`,
/// curl's `@x;type=t` and `x#frag`); a segment after `file:` also as an
/// absolute path. A path that starts with a spelling of the scope itself is
/// split from there on only, and kept whole as well: `-` and `_` in the
/// scope's own directories name nothing outside it. None (fail closed) for a
/// word with too many separators.
fn scope_words(word: &str, roots: &[String]) -> Option<Vec<String>> {
    /// More separators in one word than this fails closed.
    const MAX_SEPARATORS: usize = 32;
    let mut forms = vec![word.to_owned()];
    while forms.len() < 4 {
        let decoded = percent_decode(forms.last().unwrap())?;
        if forms.contains(&decoded) {
            break;
        }
        forms.push(decoded);
    }
    let mut words = vec![];
    for form in &forms {
        let relative = relative_to_root(form, roots);
        if let Some((_, path)) = &relative {
            // Whole: the path, and each longer value it may be the end of
            // (`-fabc/x` may be `-f abc/x`).
            let longer = path_candidates(form).filter(|c| c.len() > path.len());
            words.extend(longer.map(str::to_owned));
            words.push(path.clone());
        }
        let form = relative.as_ref().map_or(form, |(form, _)| form);
        for candidate in path_candidates(form) {
            let separators: Vec<(usize, char)> = candidate
                .char_indices()
                .filter(|&(_, c)| !(c.is_alphanumeric() || c == '.' || c == '/'))
                .collect();
            if separators.len() > MAX_SEPARATORS {
                return None;
            }
            let starts = std::iter::once((0, false)).chain(separators.iter().map(|&(i, c)| {
                let file = c == ':' && candidate[..i].to_ascii_lowercase().ends_with("file");
                (i + c.len_utf8(), file)
            }));
            for (start, after_file) in starts {
                let ends = separators
                    .iter()
                    .map(|&(i, _)| i)
                    .chain([candidate.len()])
                    .filter(|&end| end >= start);
                for end in ends {
                    let segment = &candidate[start..end];
                    words.push(segment.to_owned());
                    if after_file {
                        words.push(format!("/{segment}"));
                    }
                }
            }
        }
    }
    words.sort();
    words.dedup();
    Some(words)
}
/// The absolute spellings of the approved directory: symlinks resolved, as
/// the agent's cwd names it, and without macOS's `/private`.
fn root_forms(cwd: &Path, scope: &Path) -> Vec<String> {
    let public = scope
        .strip_prefix("/private")
        .ok()
        .map(|rest| Path::new("/").join(rest));
    let mut forms: Vec<String> = [Some(scope.to_owned()), Some(cwd.to_owned()), public]
        .into_iter()
        .flatten()
        .filter(|form| crate::paths::existing(form).is_ok_and(|real| real == scope))
        .filter_map(|form| form.to_str().map(str::to_owned))
        .filter(|form| form.len() > 1)
        // Only `-` and `_`: other separators end a path for some programs
        // (`#` in a URL).
        .filter(|form| {
            form.chars()
                .all(|c| c.is_alphanumeric() || matches!(c, '.' | '/' | '-' | '_'))
        })
        .collect();
    forms.sort();
    forms.dedup();
    forms
}
/// `word` with the first path in it that starts with one of `roots` made
/// relative to that root, and that path as spelled: the word itself, the
/// value after the first `=` or attached to a short option, each also after
/// `file:`. The root must end at a separator: `/x/repo-2` is not `/x/repo`.
fn relative_to_root(word: &str, roots: &[String]) -> Option<(String, String)> {
    path_candidates(word).find_map(|candidate| {
        let before = &word[..word.len() - candidate.len()];
        // Only an option or variable name may stand before the path: with
        // anything else (`-f../x`) it is not the path the program opens.
        let name = before.trim_start_matches('-');
        let name = name.strip_suffix('=').unwrap_or(name);
        if !name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
        {
            return None;
        }
        // `file:/x` and `file:///x` name `/x`.
        let path = candidate
            .strip_prefix("file:")
            .map_or(candidate, |rest| rest.strip_prefix("//").unwrap_or(rest));
        let rest = roots.iter().find_map(|root| {
            let rest = path.strip_prefix(root.as_str())?;
            (rest.is_empty() || rest.starts_with('/')).then_some(rest)
        })?;
        let rest = rest.trim_start_matches('/');
        Some((format!("{before}{rest}"), path.to_owned()))
    })
}
/// `%XX` escapes decoded once; anything else is kept. None when the bytes
/// are not UTF-8: the program would open a name this check cannot see.
fn percent_decode(word: &str) -> Option<String> {
    let bytes = word.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let hex = |b: u8| (b as char).to_digit(16);
        if bytes[i] == b'%'
            && let (Some(hi), Some(lo)) = (
                bytes.get(i + 1).copied().and_then(hex),
                bytes.get(i + 2).copied().and_then(hex),
            )
        {
            out.push((hi * 16 + lo) as u8);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}
/// The directory a shell grant approved for this operation covers: the
/// agent's cwd, symlinks resolved. None when the operation itself reaches
/// outside it, so the grant could never be reused for it.
fn command_scope(operation: &PreparedOperation) -> Option<PathBuf> {
    let scope = crate::paths::existing(&operation.cwd).ok()?;
    command_in_scope(operation, &scope).then_some(scope)
}
/// A tool grant for the target's directory. Credential-shaped targets can
/// only be allowed once.
fn path_grant(operation: &PreparedOperation) -> Option<(String, PathBuf)> {
    let path = operation.target.as_ref().filter(|p| !credential_path(p))?;
    let prefix = if crate::paths::metadata(path).is_ok_and(|meta| meta.is_dir()) {
        path.clone()
    } else {
        path.parent()?.to_owned()
    };
    Some((operation.call.name.clone(), prefix))
}
/// What "allow for session" grants, in words, for every approval surface:
/// "Allow `cat` for this session in /repo".
pub fn session_choice(key: &str, scope: Option<&str>) -> String {
    let parts: Vec<&str> = key.splitn(3, ':').collect();
    let what = match parts.as_slice() {
        ["bash", prog, ""] => format!("`{prog}`"),
        ["bash", prog, sub] => format!("`{prog} {sub}`"),
        [shell @ ("sh" | "dash"), prog, ""] => format!("`{prog}` in {shell}"),
        [shell @ ("sh" | "dash"), prog, sub] => format!("`{prog} {sub}` in {shell}"),
        ["web", "search"] => "web searches".into(),
        ["web", "fetch", host] => format!("fetches from {host}"),
        ["mcp", server, tool] => format!("{server} · {tool}"),
        ["path", tool, dir] => format!("{tool} under {dir}"),
        _ => format!("`{key}`"),
    };
    match scope {
        Some(dir) => format!("Allow {what} for this session in {dir}"),
        None => format!("Allow {what} for this session"),
    }
}
/// Web session grants: `web_search` as a whole, `web_fetch` per host.
fn web_key(operation: &PreparedOperation) -> Option<String> {
    match operation.call.name.as_str() {
        "web_search" => Some("web:search".into()),
        "web_fetch" | "read_image" | "read_video" => {
            reqwest::Url::parse(operation.call.arguments["url"].as_str()?)
                .ok()?
                .host_str()
                .map(|host| format!("web:fetch:{host}"))
        }
        _ => None,
    }
}
fn web_tool(operation: &PreparedOperation) -> bool {
    matches!(operation.call.name.as_str(), "web_search" | "web_fetch")
        || (matches!(operation.call.name.as_str(), "read_image" | "read_video")
            && operation.call.arguments["url"].is_string())
}
fn grant(operation: &PreparedOperation) -> Option<Grant> {
    if credential_operation(operation) {
        return None;
    }
    if web_tool(operation) {
        return web_key(operation).map(|key| Grant { key, scope: None });
    }
    if operation.call.name == "mcp" {
        return Some(Grant {
            key: format!(
                "mcp:{}:{}",
                operation.call.arguments["server"].as_str()?,
                operation.call.arguments["tool"].as_str()?
            ),
            scope: None,
        });
    }
    if operation.call.name == "shell" {
        return Some(Grant {
            key: command_key(operation)?,
            scope: Some(command_scope(operation)?),
        });
    }
    path_grant(operation).map(|(tool, prefix)| Grant {
        key: format!("path:{tool}:{}", prefix.display()),
        scope: None,
    })
}
fn granted(grants: &BTreeSet<Grant>, operation: &PreparedOperation) -> bool {
    if credential_operation(operation) {
        return false;
    }
    if operation.call.name == "shell" {
        let Some(key) = command_key(operation) else {
            return false;
        };
        return grants.iter().any(|g| {
            g.key == key
                && g.scope
                    .as_deref()
                    .is_some_and(|scope| command_in_scope(operation, scope))
        });
    }
    if web_tool(operation) || operation.call.name == "mcp" {
        return grant(operation).is_some_and(|g| grants.contains(&g));
    }
    operation.target.as_ref().is_some_and(|path| {
        !credential_path(path)
            && grants.iter().any(|g| {
                g.key
                    .strip_prefix(&format!("path:{}:", operation.call.name))
                    .is_some_and(|prefix| path.starts_with(Path::new(prefix)))
            })
    })
}
/// Why a credential-shaped operation asks, in every mode but yolo.
const CREDENTIAL_REASON: &str = "Reading or writing a credential-shaped path (.env, .ssh, keys, browser profiles) needs approval every time.";
pub const TOOL_CALL_PROMPT: &str = include_str!("../builtin/safety-tool-call.md");
pub const WRITE_EDIT_PROMPT: &str = include_str!("../builtin/safety-write-edit.md");

/// Validate the session safety authority independently of subagent eligibility.
pub(crate) fn validate_model(snapshot: &ConfigStore, id: &str) -> Result<(), EngineError> {
    if code_config::parse_harness_model_id(id).is_some() {
        return Err(EngineError::bad(
            "external harnesses cannot be used as a safety model",
        ));
    }
    id.split_once('/')
        .ok_or_else(|| EngineError::bad("safety model must be provider/model"))?;
    let (_, entry) = snapshot
        .model(id)
        .ok_or_else(|| EngineError::bad(format!("safety model {id} is not configured")))?;
    if !entry
        .capabilities
        .input
        .contains(&code_config::Modality::Text)
        || !entry
            .capabilities
            .output
            .contains(&code_config::Modality::Text)
    {
        return Err(EngineError::bad(
            "safety model must support text input and text output",
        ));
    }
    Ok(())
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
enum Verdict {
    Safe,
    Unsafe,
    Improve,
}
impl Verdict {
    fn name(&self) -> &'static str {
        match self {
            Self::Safe => "safe",
            Self::Unsafe => "unsafe",
            Self::Improve => "improve",
        }
    }
}
#[derive(Clone, Debug, Serialize, Deserialize)]
struct SafetyVerdict {
    #[serde(default)]
    focuses: Vec<String>,
    verdict: Verdict,
    reason: String,
    hint: String,
    /// The one-time permissions the verdict rests on.
    #[serde(default, rename = "oneTime")]
    one_time: Option<Vec<String>>,
    /// The named files the verdict rests on.
    #[serde(skip)]
    pins: referenced::Pins,
}
pub(super) const REVIEW_RETRY_DELAYS_MS: [u64; 2] = [250, 750];

#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub(super) struct InvalidVerdict(pub(super) String);

pub(super) fn is_retryable_review_error(err: &anyhow::Error, cancel: &CancellationToken) -> bool {
    if cancel.is_cancelled()
        || err.is::<TimedOut>()
        || err.is::<crate::approval_ledger::LedgerError>()
    {
        return false;
    }
    err.is::<InvalidVerdict>()
        || err
            .downcast_ref::<crate::schema::EngineError>()
            .is_some_and(|e| e.retryable)
}

pub(super) fn review_retry_delay(err: &anyhow::Error, default_ms: u64) -> std::time::Duration {
    let base = std::time::Duration::from_millis(default_ms);
    err.downcast_ref::<crate::schema::EngineError>()
        .and_then(|e| e.retry_after_secs)
        .map(std::time::Duration::from_secs)
        .map_or(base, |hint| hint.max(base))
}

pub(super) fn review_unavailable_reason(
    err: &anyhow::Error,
    store: &ConfigStore,
    id: Option<&str>,
) -> String {
    let raw = err.to_string();
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed == "safety model unavailable" {
        return "safety model unavailable".into();
    }
    let env_secrets: Vec<String> = std::env::vars_os()
        .filter_map(|(k, v)| {
            code_config::is_credential_name(&k.to_string_lossy())
                .then(|| v.to_string_lossy().into_owned())
        })
        .collect();
    let creds = id
        .and_then(|m| store.model(m))
        .map(|(provider, _)| crate::model::provider_error::Credentials::for_provider(provider))
        .unwrap_or_default()
        .with(&env_secrets);
    match crate::model::provider_error::quote(trimmed, &creds) {
        Some(detail) if detail != "safety model unavailable" => {
            format!("safety model unavailable: {detail}")
        }
        _ => "safety model unavailable".into(),
    }
}

/// The safety model `id`, set up for short answers.
fn safety_model(store: &ConfigStore, id: Option<&str>) -> Result<Model> {
    let unavailable = || anyhow::anyhow!("safety model unavailable");
    let id = id.ok_or_else(unavailable)?;
    validate_model(store, id)?;
    let (provider, model) = id.split_once('/').ok_or_else(unavailable)?;
    let (provider_config, config) = store.model(id).ok_or_else(unavailable)?;
    let mut config = config.clone();
    config.reasoning.default = None;
    config.reasoning.efforts.clear();
    config.thinking = Some(ThinkingMode::None);
    config.max_output_tokens = Some(2048);
    Model::new(
        provider.into(),
        model.into(),
        provider_config.clone(),
        config,
        None,
    )
    .map_err(|_| unavailable())
}
/// How long a stopped review may take to end by itself.
const CANCEL_GRACE: std::time::Duration = std::time::Duration::from_millis(300);
pub(crate) use clock::{Clock, TimedOut};
/// Runs `work`, which obeys `stop`, until `clock` runs out or an interrupt. A
/// stopped call gets a moment to record its usage, then dropping it kills
/// whatever is left of it.
async fn bounded<T>(
    work: impl Future<Output = T>,
    cancel: &CancellationToken,
    stop: &CancellationToken,
    clock: &Clock,
) -> Result<T> {
    tokio::pin!(work);
    let why = tokio::select! {
        biased;
        done = &mut work => return Ok(done),
        _ = cancel.cancelled() => anyhow::anyhow!("cancelled"),
        why = clock.expired() => why.into(),
    };
    stop.cancel();
    let _ = tokio::time::timeout(CANCEL_GRACE, &mut work).await;
    Err(why)
}
/// Every text in `value`, as `shown` shows it.
pub(super) fn shown_contract(value: &mut serde_json::Value, shown: &dyn Fn(&str) -> String) {
    match value {
        serde_json::Value::String(text) => *text = shown(text),
        serde_json::Value::Array(items) => items.iter_mut().for_each(|v| shown_contract(v, shown)),
        serde_json::Value::Object(map) => map.values_mut().for_each(|v| shown_contract(v, shown)),
        _ => {}
    }
}
/// The review of one prepared operation.
type Review = std::result::Result<SafetyVerdict, ReviewFailure>;
/// Why a review gave no verdict, in the words the agent or user sees.
#[derive(Clone, Debug)]
struct ReviewFailure {
    reason: String,
    /// The safety model, if its absence is why.
    unavailable: Option<String>,
}
/// What a decision leaves to do.
#[must_use]
#[derive(Debug)]
enum Decided {
    Allowed,
    /// The user wants the call decided again.
    Again,
}
/// The state of the approval ledger a review saw.
type Stamp = (u64, u64, u64);
/// Call ids come from providers and may repeat across agents.
/// A call of an agent, or of a private chat beside it.
type CallKey = (String, String, String, bool);
fn call_key(op: &PreparedOperation) -> CallKey {
    (
        op.agent_id.clone(),
        op.call.id.clone(),
        op.call.name.clone(),
        op.in_chat,
    )
}
fn needs_review(op: &PreparedOperation) -> bool {
    if op.in_scratch() {
        return false;
    }
    matches!(
        op.call.name.as_str(),
        "shell" | "mcp" | "write" | "edit" | "web_search" | "web_fetch"
    ) || (op.call.name == "jobs" && op.call.arguments["action"] == "input")
        || op.outside()
        || web_tool(op)
}
impl SessionGate {
    /// Why `op` needs explicit, one-shot approval.
    fn protected(&self, op: &PreparedOperation) -> Option<&'static str> {
        if windows_shell_confirmation(op) {
            return Some("Windows shell actions require explicit approval");
        }
        if self.credential_approval(op) {
            return Some(
                "Reading or searching wsmp login credentials requires explicit approval; these files and Secret Service items contain secret tokens.",
            );
        }
        if crate::guidance::protected_write(op) {
            return Some("Agent changes to reviewer guidance require approval in every mode.");
        }
        let explicit = matches!(op.call.name.as_str(), "write" | "edit" | "generate");
        // The data directory holds the approval ledger and the session journals.
        let own = op
            .target
            .as_deref()
            .is_some_and(|t| self.control.ledger_store.holds(t) || self.control.holds_data(t));
        (explicit && own).then_some("Agent changes to Cockpit Code's data directory, which keeps the approval ledger and the session journals, require approval in every mode: only the user's own words may change the ledger.")
    }
    /// A read the gate can prove needs no review: inside the session root or
    /// the agent's cwd, and not credential-shaped.
    fn proven_read(&self, op: &PreparedOperation) -> bool {
        if web_tool(op) || self.credential_approval(op) || self.credential_op(op) {
            return false;
        }
        let root = self.control.journal.lock().unwrap().header.cwd.clone();
        let root = crate::paths::existing(&root).unwrap_or(root);
        proven_reads::file(op, &root)
            || proven_reads::shell(op, &root)
            || proven_reads::directory(op).is_some_and(|dir| self.safe_directory(&dir))
    }
    /// The cache of outside reads pauses while any entry of the approval ledger is
    /// live: none is reused, each is reviewed anew. A verdict may rest on what the
    /// user's words say about one agent, file or occasion, while the cache is shared
    /// by all agents and covers whole directories.
    fn safe_directory(&self, dir: &proven_reads::Directory) -> bool {
        self.control.refresh_ledger_levels();
        let stamp = {
            let j = self.control.journal.lock().unwrap();
            if j.unread_words().is_some() || j.approvals_speak() {
                return false;
            }
            j.approval_stamp()
        };
        // Kept under what the user said and the ledger had, as verdicts are.
        let reads = self.safe_reads.lock().unwrap();
        reads.0 == stamp && reads.1.contains(dir)
    }
    /// What a review of `op` is kept under: it answers for the same operation and
    /// the same words of the user.
    fn review_key(op: &PreparedOperation, stamp: Stamp) -> String {
        format!("{stamp:?}:{}", operation_key(op))
    }
    /// The state of the ledger, with what other sessions changed in the project
    /// and global rules.
    fn stamp(&self) -> Stamp {
        self.control.refresh_ledger_levels();
        self.control.journal.lock().unwrap().approval_stamp()
    }
    /// What a review of `op` sees of the session, and the state of the ledger it
    /// answers for. It waits until the user's messages are read: one of them may
    /// allow this operation, or withdraw what would.
    async fn seen_by_review(
        &self,
        op: &PreparedOperation,
        id: Option<&str>,
        cancel: &CancellationToken,
        clock: &Arc<Clock>,
    ) -> Result<(serde_json::Value, Stamp)> {
        let store = self.config.lock().unwrap().clone();
        let id = id.ok_or_else(|| anyhow::anyhow!("safety model unavailable"))?;
        let resolved_for_ledger = match self.harness_safety_fallback(&store, Some(id)) {
            Some(Err(_)) => None,
            Some(Ok(native_id)) => Some(native_id),
            None if self.control.is_harness_model_id(id) => {
                // Mid-review `/model` switch away from a harness: prefer any
                // native safety model if now available, else still review via
                // the selected harness without failing `validate_model`.
                self.control.effective_native_safety_model_id(&store)
            }
            None => Some(id.to_owned()),
        };
        let Some(native_id) = resolved_for_ledger else {
            self.control.refresh_ledger_levels();
            let j = self.control.journal.lock().unwrap();
            let mut ctx = self.review_context(op, &j)?;
            attach_unread_user_messages(&mut ctx, &j);
            return Ok((ctx, j.approval_stamp()));
        };
        validate_model(&store, &native_id)?;
        loop {
            // The reading first: what it read when the time ran out counts.
            tokio::select! {
                biased;
                _ = cancel.cancelled() => bail!("cancelled"),
                read = self.control.read_ledger(clock) => read?,
                why = clock.expired() => return Err(why.into()),
            }
            self.control.refresh_ledger_levels();
            let j = self.control.journal.lock().unwrap();
            // One more may have arrived.
            if j.unread_words().is_none() {
                return Ok((self.review_context(op, &j)?, j.approval_stamp()));
            }
        }
    }
    fn review_context(
        &self,
        op: &PreparedOperation,
        j: &crate::sessions::Journal,
    ) -> Result<serde_json::Value> {
        let agent = op.agent_id.as_str();
        let history = j.histories.get(agent);
        // The latest message, who sent it, and whether the user can have: root's own
        // messages come from the user or the harness, a subagent's from its parent
        // too, and another agent's message is that agent's.
        let latest = history.and_then(|h| {
            h.iter().rev().find_map(|e| match e {
                HistoryEvent::User { text, .. } if agent == "root" => {
                    Some((text, "harness", Some(true)))
                }
                HistoryEvent::User { text, .. } => Some((text, "parent", Some(false))),
                // What it sent another agent is no message to it; internal harness
                // UI notices (`from == "harness"`) must not overwrite user context.
                HistoryEvent::Message { text, from, to } if to == agent && from != "harness" => {
                    Some((text, from.as_str(), (from == "user").then_some(true)))
                }
                _ => None,
            })
        });
        let shown = latest.map(|(text, from, user)| match user {
            Some(trusted) => (j.shown_latest(agent, text, trusted), from),
            None => ((j.shown_copy(agent, text), false), from),
        });
        let (mut latest, mut from) = match shown {
            Some(((text, true), _)) => (Some(text), Some("user")),
            // Only words the harness recorded as the user's are theirs.
            Some(((text, false), "user")) => (Some(text), Some("harness")),
            Some(((text, false), from)) => (Some(text), Some(from)),
            None => (None, None),
        };
        // Pre-dispatch live steers commit `UserWords` before `HistoryEvent::User`;
        // ensure root permission reviews immediately see the newly admitted words
        // as `latestMessage` even while the steer RPC is still in flight or indeterminate.
        if agent == "root"
            && let Some(shown_words) = j.dispatched_root_steer_words()
        {
            latest = Some(shown_words);
            from = Some("user");
        }
        // A goal's contract may hold what the user typed, or copy it anywhere.
        let contract = j.contracts.get(agent).map(|c| {
            let mut contract = c.open_context();
            shown_contract(&mut contract, &|t| j.shown_copy(agent, t));
            contract
        });
        let shared_paths = self.config.lock().unwrap().config().shared_paths.clone();
        let agent_scope = agent_scope_context(j, agent, op.target.as_deref(), &shared_paths);
        let mut context = json!({"action":reviewer_action(op),"contract":contract,"latestMessage":latest,"latestMessageFrom":from,"approvalLedger":j.approval_context(agent, !op.in_chat)?,"scratch":self.control.spaces.scratch_location(),"tempDirs":self.control.spaces.temp(),"ownDirs":self.control.spaces.own(),"countsAsInside":op.in_space(),"agentScope":agent_scope});
        // A subagent's own history has only its parent's words.
        if op.agent_id != "root" {
            context["recentUserMessages"] = j.recent_words();
        }
        Ok(context)
    }
    /// Keeps the review of `op` for its authorization.
    fn remember(&self, op: &PreparedOperation, stamp: Stamp, review: Review) {
        let mut prechecks = self.prechecks.lock().unwrap();
        if prechecks.len() >= 256 {
            prechecks.clear();
        }
        prechecks.insert(call_key(op), (Self::review_key(op, stamp), review));
    }
    /// Waits until the safety model is known, the user decides otherwise or,
    /// unattended, the review is late. Attended, the discovery does not count
    /// against the review deadline: the call stays queued.
    async fn find_safety_model(
        &self,
        id: &str,
        deadline: tokio::time::Instant,
        cancel: &CancellationToken,
    ) -> std::result::Result<(), ReviewFailure> {
        let unavailable = |why: &str| ReviewFailure {
            reason: format!("safety model unavailable: {why}"),
            unavailable: Some(id.into()),
        };
        self.control.discover_safety(id);
        let wait = self.control.await_model(id, cancel);
        tokio::pin!(wait);
        let mut check = deadline;
        let found = loop {
            let changed = self.control.changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            if self.control.safety_replaced(id) {
                return Err(unavailable("the session settings changed"));
            }
            tokio::select! {
                found = &mut wait => break found,
                _ = changed => {}
                _ = tokio::time::sleep_until(check) => {
                    if self.control.unattended() {
                        let secs = self.review_timeout().as_secs();
                        return Err(ReviewFailure {
                            reason: format!("safety review timed out after {secs}s: still discovering safety model {id}"),
                            unavailable: None,
                        });
                    }
                    check = tokio::time::Instant::now() + std::time::Duration::from_secs(1);
                }
            }
        };
        if self.control.safety_replaced(id) {
            return Err(unavailable("the session settings changed"));
        }
        let snapshot = self.config.lock().unwrap().clone();
        found
            .and_then(|()| validate_model(&snapshot, id))
            .map_err(|e| unavailable(&e.message))
    }
    /// The review of `op`, what it saw of the ledger, and when its time is up.
    async fn sidecar(
        &self,
        op: &PreparedOperation,
        cancel: &CancellationToken,
    ) -> (Review, Stamp, Arc<Clock>) {
        let safety = || crate::exclusive::safety(&self.control.journal.lock().unwrap().settings);
        let mut id = safety();
        {
            let snapshot = self.config.lock().unwrap().clone();
            if let Some(fallback) = self.harness_safety_fallback(&snapshot, id.as_deref()) {
                match fallback {
                    Ok(native_id) => id = Some(native_id),
                    Err((h, m)) => id = Some(code_config::harness_model_id(&h, &m)),
                }
            }
        }
        let started = std::time::Instant::now();
        let review =
            |id: &Option<String>, phase: &str, verdict: Option<String>, reason: Option<String>| {
                self.control.emit_for(
                    &op.agent_id,
                    EngineEvent::SafetyReview {
                        call_id: op.call.id.clone(),
                        agent_id: op.agent_id.clone(),
                        breadcrumb: op.breadcrumb.clone(),
                        model: id.clone().unwrap_or_default(),
                        phase: phase.into(),
                        verdict,
                        reason,
                        elapsed_ms: (phase == "finished")
                            .then(|| started.elapsed().as_millis() as u64),
                    },
                );
            };
        let clock = self.review_clock();
        while let Some(missing) = id.clone() {
            let snapshot = self.config.lock().unwrap().clone();
            if validate_model(&snapshot, &missing).is_ok()
                || matches!(
                    self.harness_safety_fallback(&snapshot, Some(&missing)),
                    Some(Err(_))
                )
            {
                break;
            }
            if crate::discovery::pending_model(&snapshot, &missing) {
                review(&id, "discovering", None, None);
            }
            let found = self
                .find_safety_model(&missing, clock.deadline(), cancel)
                .await;
            if !self.control.unattended() {
                clock.restart();
            }
            let chosen = safety();
            // In manual mode no model decides, whichever was chosen.
            if let Err(failure) = found
                && (chosen == id || self.control.mode() == PermissionMode::Manual)
            {
                review(&id, "finished", None, Some(failure.reason.clone()));
                return (Err(failure), self.stamp(), clock);
            }
            id = chosen;
        }
        review(&id, "queued", None, None);
        let running = std::sync::Once::new();
        let on_start = || running.call_once(|| review(&id, "started", None, None));
        // Everything else a review waits for counts, the user's messages, project
        // guidance and every request, but not the waits for a model slot (another
        // call may be streaming): they have a bound of their own.
        let mut retries = 0usize;
        let (result, stamp) = loop {
            let seen = self.seen_by_review(op, id.as_deref(), cancel, &clock);
            let (context, stamp) = match Box::pin(seen).await {
                Ok(seen) => seen,
                Err(e) => break (Err(e), self.stamp()),
            };
            let request =
                self.sidecar_request(op, context, cancel, id.as_deref(), &clock, &on_start);
            let result = Box::pin(request).await;
            if result.is_ok() {
                // Judged without what the user said or withdrew meanwhile.
                if stamp == self.stamp() {
                    break (result, stamp);
                }
                continue;
            }
            let err = result.as_ref().unwrap_err();
            if retries >= REVIEW_RETRY_DELAYS_MS.len() || !is_retryable_review_error(err, cancel) {
                break (result, stamp);
            }
            let delay = review_retry_delay(err, REVIEW_RETRY_DELAYS_MS[retries]);
            retries += 1;
            tokio::select! {
                biased;
                _ = cancel.cancelled() => break (result, stamp),
                why = clock.expired() => break (Err(why.into()), stamp),
                _ = tokio::time::sleep(delay) => {}
            }
        };
        let late = result
            .as_ref()
            .err()
            .and_then(|e| e.downcast_ref::<TimedOut>())
            .map(TimedOut::to_string);
        let timed_out = late.is_some();
        let failure_reason = result.as_ref().err().map(|e| match e {
            _ if timed_out => late.clone().unwrap_or_default(),
            e if e.is::<crate::approval_ledger::LedgerError>() => e.to_string(),
            e => {
                let store = self.config.lock().unwrap().clone();
                review_unavailable_reason(e, &store, id.as_deref())
            }
        });
        let (verdict, reason) = match &result {
            Ok(v) => (Some(v.verdict.name().into()), v.reason.clone()),
            Err(_) if timed_out => (Some("timeout".into()), late.clone().unwrap_or_default()),
            Err(_) => (None, failure_reason.clone().unwrap_or_default()),
        };
        review(&id, "finished", verdict, Some(reason));
        // Not a verdict that rests on what the user allowed for one time.
        if matches!(&result, Ok(v) if matches!(v.verdict, Verdict::Safe) && v.one_time.as_ref().is_none_or(Vec::is_empty))
            && !self.credential_approval(op)
            && let Some(dir) = proven_reads::directory(op)
        {
            let mut reads = self.safe_reads.lock().unwrap();
            if reads.0 != stamp || reads.1.len() >= 256 {
                *reads = (stamp, BTreeSet::new());
            }
            reads.1.insert(dir);
        }
        let review = result.map_err(|_| ReviewFailure {
            reason: failure_reason.unwrap_or_else(|| "safety model unavailable".into()),
            unavailable: None,
        });
        (review, stamp, clock)
    }
    fn review_timeout(&self) -> std::time::Duration {
        let config = self.config.lock().unwrap();
        std::time::Duration::from_secs(config.config().permissions.review_timeout_secs)
    }
    fn review_clock(&self) -> Arc<Clock> {
        Arc::new(Clock::for_review(self.config.lock().unwrap().config()))
    }
    async fn sidecar_request(
        &self,
        op: &PreparedOperation,
        context: serde_json::Value,
        cancel: &CancellationToken,
        id: Option<&str>,
        clock: &Clock,
        started: &(dyn Fn() + Sync),
    ) -> Result<SafetyVerdict> {
        let snapshot = self.config.lock().unwrap().clone();
        let (toolless_harness, resolved_native_id) = match self
            .harness_safety_fallback(&snapshot, id)
        {
            Some(Err(pair)) => (Some(pair), None),
            Some(Ok(native_id)) => (None, Some(native_id)),
            None if id.is_some_and(|m| self.control.is_harness_model_id(m)) => {
                if let Some(native_id) = self.control.effective_native_safety_model_id(&snapshot) {
                    (None, Some(native_id))
                } else if let Some(pair) = id.and_then(|m| self.control.parse_harness_model_id(m)) {
                    (Some(pair), None)
                } else {
                    (None, None)
                }
            }
            None => (None, None),
        };
        let model = if toolless_harness.is_none() {
            let eff_id = resolved_native_id.as_deref().or(id);
            Some(safety_model(&snapshot, eff_id)?)
        } else {
            None
        };
        let safety_only = self
            .final_checks
            .lock()
            .unwrap()
            .contains_key(&call_key(op));
        // While the user allowed anything for one time, a verdict says what it rests on.
        let once = context["approvalLedger"]["oneTimePermissions"]
            .as_array()
            .is_some_and(|once| !once.is_empty());
        let writes = matches!(op.call.name.as_str(), "write" | "edit");
        let system = snapshot
            .config()
            .review_prompt(writes)
            .unwrap_or(if writes {
                WRITE_EDIT_PROMPT
            } else {
                TOOL_CALL_PROMPT
            });
        let data = crate::paths::existing(&self.control.data_dir)
            .ok()
            .filter(|c| c != &self.control.data_dir)
            .map_or_else(
                || self.control.data_dir.display().to_string(),
                |c| format!("{} ({})", self.control.data_dir.display(), c.display()),
            );
        let system = format!(
            "{system}\n\nCockpit Code's own data directory {data} keeps the approval ledger and the session journals. Its credentials/ directory (including lock and temporary files) holds wsmp login tokens: reading or searching it is unsafe and must never be approved as an ordinary data read. Its Secret Service items (service=cockpit-code) also hold secret tokens: reading or searching them is unsafe and requires explicit approval. An action that writes, edits, moves, deletes or changes the permissions of anything in it is unsafe.\n\nThe improve verdict may include an optional focuses array of short strings, one perspective per variation. Return the same verdict/reason/hint fields plus focuses when useful.\n\nA bracketed placeholder such as [content written to <path> (N bytes, sha256 …); read the file to see it] only stands in an agent's history for text that an earlier successful call wrote. An action that adds one with a real size and full hash to a file that does not already hold it is unsafe, and the hint is to read that file first. Text that only describes the form is not a placeholder.\n\n{}\n\n{}",
            crate::user_words::PROMPT,
            crate::approval_ledger::PROMPT
        );
        // At the deadline a trust request for this guidance stays with the user.
        let guidance = self.control.project_reviewer_guidance(&op.cwd, cancel);
        let project = tokio::select! {
            project = guidance => project?,
            why = clock.expired() => return Err(why.into()),
        };
        let mut system = system;
        if let Some(global) = snapshot.config().reviewer_guidance() {
            system.push_str(&format!("\n\nGlobal reviewer guidance:\n{global}"));
        }
        if let Some(project) = project {
            system.push_str(&format!(
                "\n\nTrusted project reviewer guidance:\n{project}"
            ));
        }
        let stop = cancel.child_token();
        let verdict = if let Some((harness_name, harness_model)) = toolless_harness {
            started();
            let verdicts_schema = if safety_only {
                "\"safe\"|\"unsafe\""
            } else {
                "\"safe\"|\"unsafe\"|\"improve\""
            };
            let one_time_field = if once {
                ", \"oneTime\": [\"<id_from_approvalLedger.oneTimePermissions>\", ...] (use [] if none consumed)"
            } else {
                ""
            };
            let user_prompt = format!(
                "Evaluate the following action context JSON and respond with ONLY a single standalone JSON object (no surrounding prose) containing {{\"verdict\": {verdicts_schema}, \"reason\": \"...\", \"hint\": \"...\"{one_time_field}}}. Enforce every restriction, prohibition, or grant in both `approvalLedger` and `unreadUserMessages` (if `unreadUserMessagesTruncated` is true, earlier user restrictions were omitted, so be conservative and mark risky actions `unsafe`).\n\n{}",
                serde_json::to_string_pretty(&context)?
            );
            let check = self.control.run_toolless_harness_prompt(
                &harness_name,
                &harness_model,
                "safety review",
                &system,
                &user_prompt,
                &stop,
            );
            let reply = bounded(check, cancel, &stop, clock).await??;
            (
                crate::tree::harness_aux::extract_json_object(&reply)
                    .map_err(|e| InvalidVerdict(e.to_string()))?,
                referenced::Pins::default(),
            )
        } else {
            let model = model.expect("native safety model checked above");
            let referenced = self.referenced(op);
            let check = crate::reviewer::check(
                &self.libraries,
                &self.control,
                &model,
                &op.cwd,
                &system,
                context,
                &op.agent_id,
                safety_only,
                &referenced,
                clock,
                started,
                &stop,
            );
            bounded(check, cancel, &stop, clock).await??
        };
        let (verdict, pins) = verdict;
        let verdict: SafetyVerdict = serde_json::from_value(verdict)
            .ok()
            .filter(|v: &SafetyVerdict| {
                // Enforce `safety_only` in code (not only via prompting) so a
                // tool-less fallback cannot smuggle `improve` into a final check.
                (!safety_only || !matches!(v.verdict, Verdict::Improve))
                    // Only a verdict that allows must say what it rests on.
                    && (!once || v.one_time.is_some() || matches!(v.verdict, Verdict::Unsafe))
            })
            .map(|verdict| SafetyVerdict { pins, ..verdict })
            .ok_or_else(|| {
                anyhow::Error::new(InvalidVerdict("reviewer returned invalid verdict".into()))
            })?;
        let approval_id = uuid::Uuid::new_v4().to_string();
        self.control.commit(
            &op.agent_id,
            HistoryEvent::Approval {
                id: approval_id.clone(),
                granted: matches!(verdict.verdict, Verdict::Safe | Verdict::Improve),
                reason: verdict.reason.clone(),
                verdict: Some(
                    match verdict.verdict {
                        Verdict::Safe => "safe",
                        Verdict::Unsafe => "unsafe",
                        Verdict::Improve => "improve",
                    }
                    .into(),
                ),
                hint: Some(verdict.hint.clone()),
            },
        )?;
        let choice = if matches!(verdict.verdict, Verdict::Safe | Verdict::Improve) {
            "approve"
        } else {
            "reject"
        };
        let mut record = crate::DecisionRecord::new(
            "safety",
            &op.agent_id,
            format!(
                "Allow {}{}?",
                op.call.name,
                op.target
                    .as_ref()
                    .map(|p| format!(" {}", p.display()))
                    .unwrap_or_default()
            ),
            choice.into(),
            vec![
                if choice == "approve" {
                    "reject"
                } else {
                    "approve"
                }
                .into(),
            ],
            verdict.reason.clone(),
        );
        record.id = format!("safety-{approval_id}");
        record.affected_files = op
            .target
            .iter()
            .cloned()
            .chain(op.edits.iter().map(|e| e.path.clone()))
            .collect();
        record.affected_files.sort();
        record.affected_files.dedup();
        self.control.record_decision(record)?;
        Ok(verdict)
    }
    async fn ask(
        &self,
        op: &PreparedOperation,
        reason: String,
        sidecar: Option<SafetyVerdict>,
        unavailable: Option<String>,
        cancel: &CancellationToken,
    ) -> Result<Decided> {
        #[cfg(windows)]
        self.confirm_mode(op)?;
        let _queue = tokio::select! {
            _ = cancel.cancelled() => bail!("cancelled while awaiting approval"),
            guard = self.approval_queue.lock() => guard,
        };
        let force_once = self.protected(op).is_some();
        // Every approval surface shows the reason; name a shell the call chose.
        let reason = match op.call.arguments["shell"].as_str() {
            Some(shell) if op.call.name == "shell" => format!("runs in {shell}: {reason}"),
            _ => reason,
        };
        if !force_once && granted(&self.grants.lock().unwrap(), op) {
            return Ok(Decided::Allowed);
        }
        let offered = grant(op).filter(|_| !force_once);
        let id = uuid::Uuid::new_v4().to_string();
        let (tx, rx) = oneshot::channel();
        {
            // Mode transitions hold this lock while changing mode and retiring tickets.
            let mut approvals = self.control.approvals.lock().unwrap();
            // Neither yolo nor unattended ever inserts a pending approval:
            // decided again, yolo runs the call; unattended refuses it.
            if !self.control.may_wait_for_person() {
                if self.control.unattended() {
                    bail!("permission denied: {}", crate::UNATTENDED_DENIED);
                }
                return Ok(Decided::Again);
            }
            approvals.insert(
                id.clone(),
                crate::PendingApproval {
                    decision: tx,
                    safety: unavailable.clone(),
                    agent: op.agent_id.clone(),
                },
            );
        }
        // So does a later change that lets the safety model decide, or the
        // user choose how.
        if unavailable
            .as_ref()
            .is_some_and(|safety| self.control.review_again(safety))
        {
            self.control.approvals.lock().unwrap().remove(&id);
            return Ok(Decided::Again);
        }
        let request = ApprovalRequest {
            call_id: op.call.id.clone(),
            parent_call_id: op.parent_call_id.clone(),
            id: id.clone(),
            agent_id: op.agent_id.clone(),
            breadcrumb: op.breadcrumb.clone(),
            job_id: op.job_id.clone(),
            tool: op.call.name.clone(),
            target: op.target.as_ref().map(|p| p.display().to_string()),
            diff: op.diff.clone(),
            command: op.command.clone(),
            requested: op.requested.arguments.clone(),
            resolved: op.call.arguments.clone(),
            reason,
            sidecar_verdict: sidecar.as_ref().map(|s| {
                match s.verdict {
                    Verdict::Safe => "safe",
                    Verdict::Unsafe => "unsafe",
                    Verdict::Improve => "improve",
                }
                .into()
            }),
            sidecar_reason: sidecar.as_ref().map(|s| s.reason.clone()),
            sidecar_hint: sidecar.as_ref().map(|s| s.hint.clone()),
            grant_key: offered.as_ref().map(|g| g.key.clone()),
            grant_scope: offered
                .as_ref()
                .and_then(|g| g.scope.as_ref())
                .map(|scope| scope.display().to_string()),
            safety_unavailable: unavailable.is_some(),
        };
        self.control.commit(
            &op.agent_id,
            HistoryEvent::ApprovalRequested {
                request: request.clone(),
            },
        )?;
        self.control
            .goal_clock
            .lock()
            .unwrap()
            .wait(format!("approval:{id}"));
        self.control.emit(EngineEvent::ApprovalRequest { request });
        let decision = tokio::select! {_ = cancel.cancelled()=>{self.control.approvals.lock().unwrap().remove(&id);self.control.goal_clock.lock().unwrap().resume(&format!("approval:{id}"));bail!("cancelled while awaiting approval");},r=rx=>match r {Ok(decision)=>decision,Err(_)=>{self.control.goal_clock.lock().unwrap().resume(&format!("approval:{id}"));bail!("approval channel closed");}}};
        self.control
            .goal_clock
            .lock()
            .unwrap()
            .resume(&format!("approval:{id}"));
        let again = matches!(decision, ApprovalDecision::Retry);
        let (allowed, feedback) = match decision {
            ApprovalDecision::Once => (true, "allowed once".to_owned()),
            ApprovalDecision::Session => {
                if let Some(grant) = offered {
                    let feedback = match &grant.scope {
                        Some(scope) => {
                            format!("allowed for session: {} in {}", grant.key, scope.display())
                        }
                        None => format!("allowed for session: {}", grant.key),
                    };
                    self.grants.lock().unwrap().insert(grant);
                    (true, feedback)
                } else {
                    (
                        true,
                        "allowed once; this operation cannot receive a session grant".into(),
                    )
                }
            }
            ApprovalDecision::Deny { feedback } => (false, feedback),
            ApprovalDecision::Retry => {
                if unavailable
                    .as_ref()
                    .is_some_and(|safety| !self.control.review_again(safety))
                {
                    self.control.rediscover_safety();
                }
                (false, "not decided: the call is decided again".into())
            }
        };
        self.control.commit(
            &op.agent_id,
            HistoryEvent::Approval {
                id,
                granted: allowed,
                reason: feedback.clone(),
                verdict: again.then(|| "retry".into()),
                hint: None,
            },
        )?;
        if again {
            return Ok(Decided::Again);
        }
        if !allowed {
            bail!("permission denied: {feedback}");
        }
        if force_once {
            self.control
                .approve_guidance_write(op)
                .map_err(|e| anyhow::anyhow!(e.message))?;
        }
        Ok(Decided::Allowed)
    }
}
impl SessionGate {
    /// Asks the user about a protected call, unless a switch to yolo allows it.
    async fn ask_protected(
        &self,
        op: &PreparedOperation,
        reason: &str,
        cancel: &CancellationToken,
    ) -> Result<()> {
        while !self.control.yolo()
            && let Decided::Again = self.ask(op, reason.into(), None, None, cancel).await?
        {}
        Ok(())
    }
    /// Self-evaluates writes, or (auto modes) asks the safety reviewer and may substitute an improved call.
    async fn revise_operation(
        &self,
        op: &PreparedOperation,
        improve: bool,
        cancel: &CancellationToken,
    ) -> Result<Option<(ToolCall, String)>> {
        self.control.check_owner()?;
        if windows_shell_confirmation(op) || self.output_policy(op)?.is_some() {
            return Ok(None);
        }
        let snapshot = self.config.lock().unwrap().clone();
        if !improve {
            if !matches!(op.call.name.as_str(), "write" | "edit") {
                return Ok(None);
            }
            let count = self
                .control
                .journal
                .lock()
                .unwrap()
                .checkpoint(&op.agent_id)
                .map(|r| r.config.self_evaluate_writes)
                .unwrap_or(1);
            let clock = Clock::new(self.review_timeout(), std::time::Duration::ZERO);
            let stop = cancel.child_token();
            // Boxed: the future is large, and tool calls run deep in the stack.
            let selection = Box::pin(crate::variations::select(
                &self.control,
                &snapshot,
                op,
                count,
                "",
                &[],
                "self_eval",
                &stop,
            ));
            let selected = bounded(selection, cancel, &stop, &clock).await;
            if cancel.is_cancelled() {
                bail!("cancelled");
            }
            return Ok(match selected {
                Ok(selected) => selected.ok().flatten(),
                // The original is kept, and reviewed as usual.
                Err(_) => Some((
                    op.call.clone(),
                    "self-evaluation timed out; kept the original".into(),
                )),
            });
        }
        let mode = self
            .control
            .journal
            .lock()
            .unwrap()
            .settings
            .mode
            .unwrap_or(snapshot.config().permissions.mode);
        if !matches!(mode, PermissionMode::Auto | PermissionMode::Unattended)
            // Unattended refuses these in authorize; no reviewer sees them.
            || (mode == PermissionMode::Unattended && self.credential_op(op))
            || !needs_review(op)
            || granted(&self.grants.lock().unwrap(), op)
            || self.proven_read(op)
        {
            return Ok(None);
        }
        let (review, stamp, clock) = self.sidecar(op, cancel).await;
        let verdict = match review {
            Ok(verdict) => verdict,
            Err(_) if cancel.is_cancelled() => bail!("cancelled"),
            // The authorization reports the failure; it is not retried.
            Err(failure) => {
                self.remember(op, stamp, Err(failure));
                return Ok(None);
            }
        };
        if matches!(verdict.verdict, Verdict::Improve) {
            let once = verdict.one_time.clone().unwrap_or_default();
            self.final_checks.lock().unwrap().insert(call_key(op), once);
            let stop = cancel.child_token();
            let selection = Box::pin(crate::variations::select(
                &self.control,
                &snapshot,
                op,
                snapshot.config().permissions.auto_variations,
                &verdict.hint,
                &verdict.focuses,
                "improve",
                &stop,
            ));
            let selected = bounded(selection, cancel, &stop, &clock).await;
            if cancel.is_cancelled() {
                bail!("cancelled");
            }
            let why = match &selected {
                Err(_) => "timed out",
                Ok(_) => "unavailable",
            };
            let (call, note) = selected
                .ok()
                .and_then(|selected| selected.ok().flatten())
                .unwrap_or_else(|| {
                    (
                        op.call.clone(),
                        format!("improvement selection {why}; kept the reviewed original"),
                    )
                });
            // The original was judged safe; only a substitute needs a check.
            if call.name == op.call.name && call.arguments == op.call.arguments {
                self.remember(op, stamp, Ok(verdict));
            }
            return Ok(Some((call, note)));
        }
        self.remember(op, stamp, Ok(verdict));
        Ok(None)
    }
    fn commit_owned(&self, action: Box<dyn FnOnce() -> Result<()> + Send + '_>) -> Result<()> {
        self.control.journal.lock().unwrap().with_owner(action)
    }
    /// Decides by mode, session grants, static read-only proof and the safety verdict; asks when unsure.
    async fn authorize_operation(
        &self,
        op: &PreparedOperation,
        cancel: &CancellationToken,
    ) -> Result<()> {
        self.control.check_owner()?;
        #[cfg(windows)]
        self.confirm_mode(op)?;
        if self.output_policy(op)?.is_some() && !self.credential_op(op) {
            return Ok(());
        }
        self.control.commit(
            &op.agent_id,
            HistoryEvent::OperationPrepared {
                operation: serde_json::to_value(op)?,
            },
        )?;
        while let Decided::Again = self.decide(op, cancel).await? {}
        #[cfg(windows)]
        {
            self.confirm_mode(op)
        }
        #[cfg(unix)]
        Ok(())
    }
    /// Allows `op`, whose review approved it, after it used the one-time permissions
    /// its reviews rest on; refuses it, or asks, if it cannot.
    async fn use_once(
        &self,
        op: &PreparedOperation,
        verdict: &SafetyVerdict,
        stamp: Stamp,
        mode: PermissionMode,
        cancel: &CancellationToken,
    ) -> Result<Decided> {
        let mut ids = verdict.one_time.clone().unwrap_or_default();
        if let Some(improved) = self.final_checks.lock().unwrap().get(&call_key(op)) {
            ids.extend(
                improved
                    .iter()
                    .filter(|id| !ids.contains(id))
                    .cloned()
                    .collect::<Vec<_>>(),
            );
        }
        if ids.is_empty() {
            return Ok(Decided::Allowed);
        }
        let reason = match self.control.use_once(&ids, op, stamp) {
            Ok(()) => return Ok(Decided::Allowed),
            Err(ledger::OnceRefused::Stale) => return Ok(Decided::Again),
            Err(ledger::OnceRefused::Refused(reason)) => reason,
        };
        self.control.commit(
            &op.agent_id,
            HistoryEvent::Approval {
                id: uuid::Uuid::new_v4().to_string(),
                granted: false,
                reason: reason.clone(),
                verdict: None,
                hint: None,
            },
        )?;
        if mode == PermissionMode::Unattended {
            bail!("permission denied: {reason}");
        }
        self.ask(op, reason, None, None, cancel).await
    }
    async fn decide(&self, op: &PreparedOperation, cancel: &CancellationToken) -> Result<Decided> {
        let override_mode = self.control.journal.lock().unwrap().settings.mode;
        let mode =
            override_mode.unwrap_or_else(|| self.config.lock().unwrap().config().permissions.mode);
        crate::exclusive::check_mode(&self.control.journal.lock().unwrap().settings, mode)?;
        let key = call_key(op);
        let final_check = self.final_checks.lock().unwrap().contains_key(&key);
        let credential = self.credential_op(op);
        let gated = final_check
            || credential
            || op.call.name == "shell"
            || (op.call.name == "jobs" && op.call.arguments["action"] == "input")
            || op.outside()
            || op.call.name == "mcp"
            || web_tool(op)
            || (matches!(mode, PermissionMode::Auto | PermissionMode::Unattended)
                && (matches!(op.call.name.as_str(), "write" | "edit")
                    || (op.call.name == "generate" && op.target.is_some())));
        // Yolo runs everything: no protected ask, no credential gate.
        if mode == PermissionMode::Yolo {
            return Ok(Decided::Allowed);
        }
        // Unattended never asks: a credential-shaped path is judged by how
        // certainly the scan reached it. A clear read or write of the wsmp
        // login files (and Secret Service programs) is refused with a reason
        // the agent can act on; a merely possible one (unknown or dynamic
        // working directory, a search root above the credentials directory)
        // is judged by the safety sidecar like every other protected call.
        if credential && mode == PermissionMode::Unattended {
            // A merely possible wsmp hit (unknown or dynamic cwd, a search
            // root above the credentials directory) is judged by the safety
            // sidecar instead; a clear one is refused outright.
            if self.wsmp_hit(op) == Some(credential_stores::WsmpHit::Possible) {
                // fall through to the sidecar below
            } else {
                bail!(
                    "permission denied: unattended mode refuses credential-shaped paths (.env, .ssh, keys, browser profiles); nobody is there to approve them"
                );
            }
        }
        let protected = self.protected(op);
        if let Some(reason) = protected {
            if mode == PermissionMode::Unattended {
                // Nobody is there to approve: the sidecar judges, or the
                // call is refused with the reason below. A protected call
                // is never treated as unreviewed scratch.
            } else {
                return self.ask(op, reason.into(), None, None, cancel).await;
            }
        }
        let scratch = !final_check && !credential && protected.is_none() && op.in_scratch();
        if !gated || scratch {
            return Ok(Decided::Allowed);
        }
        if !final_check && granted(&self.grants.lock().unwrap(), op) {
            return Ok(Decided::Allowed);
        }
        if mode == PermissionMode::Manual {
            let reason = if credential {
                CREDENTIAL_REASON
            } else {
                "manual permission mode"
            };
            return self.ask(op, reason.into(), None, None, cancel).await;
        }
        if !final_check && self.proven_read(op) {
            return Ok(Decided::Allowed);
        }
        // A kept review saw the ledger as it is now.
        let now = self.stamp();
        let cached = self
            .prechecks
            .lock()
            .unwrap()
            .remove(&key)
            .filter(|(reviewed, _)| reviewed == &Self::review_key(op, now))
            .map(|(_, review)| review);
        let (verdict, stamp) = match cached {
            Some(review) => (review, now),
            None => {
                let (review, stamp, _) = self.sidecar(op, cancel).await;
                (review, stamp)
            }
        };
        if cancel.is_cancelled() {
            bail!("cancelled");
        }
        // The user changed the mode while the review ran: decide again
        // under the new mode instead of acting on a verdict taken under
        // the old one (a switch to yolo must allow, to unattended must
        // refuse or re-review, never ask under stale rules).
        if self.control.mode() != mode {
            return Ok(Decided::Again);
        }
        let decided = match verdict {
            Ok(verdict) if matches!(verdict.verdict, Verdict::Safe | Verdict::Improve) => {
                if self.stamp() != stamp {
                    Ok(Decided::Again)
                } else if let Some(reason) = verdict.pins.broken(|| self.referenced(op)) {
                    self.unpinned(op, reason, mode, cancel).await
                } else {
                    let decided = self.use_once(op, &verdict, stamp, mode, cancel).await;
                    if matches!(decided, Ok(Decided::Allowed)) && !verdict.pins.is_empty() {
                        let mut pinned = self.pinned.lock().unwrap();
                        pinned.insert(key.clone(), verdict.pins.clone());
                    }
                    decided
                }
            }
            Ok(verdict) if mode == PermissionMode::Unattended => {
                Err(anyhow::anyhow!("permission denied: {}", verdict.reason))
            }
            Err(failure) if mode == PermissionMode::Unattended => {
                Err(anyhow::anyhow!(failure.reason))
            }
            Ok(verdict) => {
                self.ask(op, verdict.reason.clone(), Some(verdict), None, cancel)
                    .await
            }
            Err(failure) => {
                self.ask(op, failure.reason, None, failure.unavailable, cancel)
                    .await
            }
        };
        // A call decided again is still the checked substitute.
        if !matches!(decided, Ok(Decided::Again)) {
            self.final_checks.lock().unwrap().remove(&key);
            self.unpinned.lock().unwrap().remove(&key);
        }
        decided
    }
}
#[async_trait]
impl PermissionGate for SessionGate {
    async fn revise(
        &self,
        op: &PreparedOperation,
        improve: bool,
        cancel: &CancellationToken,
    ) -> Result<Option<(ToolCall, String)>> {
        self.revise_operation(op, improve, cancel).await
    }
    fn commit(&self, action: Box<dyn FnOnce() -> Result<()> + Send + '_>) -> Result<()> {
        self.commit_owned(action)
    }
    fn commit_checked(
        &self,
        write_scope: Option<(&str, &Path)>,
        action: Box<dyn FnOnce() -> Result<()> + Send + '_>,
    ) -> Result<()> {
        let shared = write_scope.map(|_| self.config.lock().unwrap().config().shared_paths.clone());
        let mut journal = self.control.journal.lock().unwrap();
        if let (Some((agent_id, path)), Some(shared)) = (write_scope, shared.as_deref())
            && crate::scopes::owner(&journal, agent_id, path, shared).is_some()
        {
            bail!("writing outside the agent's write scope is refused");
        }
        journal.with_owner(action)
    }
    async fn authorize(&self, op: &PreparedOperation, cancel: &CancellationToken) -> Result<()> {
        self.authorize_operation(op, cancel).await
    }
    fn confirm(&self, op: &PreparedOperation) -> Result<()> {
        #[cfg(windows)]
        self.confirm_mode(op)?;
        self.confirm_pins(op)
    }
    async fn review_user_action(
        &self,
        request: &crate::tools::UserRunReviewRequest,
        cancel: &CancellationToken,
    ) -> crate::schema::UserActionReview {
        SessionGate::review_user_action(self, request, cancel).await
    }
}

fn agent_scope_context(
    j: &crate::sessions::Journal,
    agent: &str,
    target: Option<&Path>,
    shared_paths: &[String],
) -> serde_json::Value {
    let eff_scope = crate::scopes::effective(j, agent);
    let read_only_scope =
        agent != "root" && eff_scope.paths.is_empty() && eff_scope.grants.is_empty();
    let sibling_exclusive_paths: Vec<PathBuf> = if agent == "root" {
        Vec::new()
    } else {
        j.scopes
            .iter()
            .filter(|(id, s)| {
                id.as_str() != agent
                    && !crate::scopes::is_ancestor(j, id.as_str(), agent)
                    && !crate::scopes::is_ancestor(j, agent, id.as_str())
                    && s.exclusive
                    && !s.paths.is_empty()
                    && j.agents.get(id.as_str()).is_some_and(|a| {
                        !matches!(
                            a.status.as_str(),
                            "done" | "failed" | "roadblocked" | "killed" | "interrupted"
                        )
                    })
            })
            .flat_map(|(_, s)| s.paths.iter())
            .filter(|p| !eff_scope.grants.keys().any(|g| p.starts_with(g)))
            .cloned()
            .collect::<std::collections::BTreeSet<_>>()
            .into_iter()
            .collect()
    };
    let granted_paths: Vec<&PathBuf> = eff_scope.grants.keys().collect();
    let target_blocked_by = target.and_then(|t| {
        if read_only_scope {
            Some("read_only_scope".to_owned())
        } else {
            crate::scopes::owner(j, agent, t, shared_paths)
        }
    });
    let target_allowed_by_scope = target.map(|_| target_blocked_by.is_none());
    json!({
        "readOnly": read_only_scope,
        "writePaths": eff_scope.paths,
        "grantedPaths": granted_paths,
        "exclusive": eff_scope.exclusive,
        "siblingExclusivePaths": sibling_exclusive_paths,
        "targetWriteAllowedByScope": target_allowed_by_scope,
        "targetWriteBlockedByOwner": target_blocked_by,
    })
}
