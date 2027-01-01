//! Which agent wrote a file. Files that change while an agent's shell command runs count as
//! that command's changes, unless the engine knows another agent wrote them.
use super::{OpenedFile, ToolBox, hash, path_barrier, read_bytes};
use crate::{jobs::JobHandle, subscriptions::CommandStart};
use anyhow::{Result, anyhow};
use serde_json::Value;
use std::{
    collections::{BTreeSet, HashMap},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};
use tokio_util::sync::CancellationToken;

/// Files a tool box never reads or searches.
#[derive(Default)]
pub(crate) struct Hidden {
    /// (device, inode) of each.
    pub files: BTreeSet<crate::permissions::referenced::FileId>,
    /// Paths whatever file they hold now.
    pub paths: std::collections::BTreeSet<PathBuf>,
    /// Whether credential stores are hidden too, by their names below these
    /// directories (or whole, outside them).
    pub credentials: Option<Vec<PathBuf>>,
}
impl Hidden {
    /// What a search says of the `skipped` hidden files it did not search.
    pub(super) fn note(skipped: usize) -> String {
        if skipped == 0 {
            return String::new();
        }
        format!(
            "\n[{skipped} files were not searched: credential stores, or files the reviewed action names (read those by the paths it names)]"
        )
    }
}
impl ToolBox {
    /// Never reads or searches these files: whoever uses this tool box reads
    /// them some other way.
    pub(crate) fn hiding(mut self, hidden: Hidden) -> Self {
        self.hidden = Some(Arc::new(hidden));
        self
    }
    /// What a search says of the entries it could not read. Where files are
    /// hidden, only how many: an error may quote a file it read on the way
    /// (an ignore file that is a link to a credential store).
    pub(super) fn unreadable_note(&self, errors: &[String]) -> String {
        match errors.first() {
            None => String::new(),
            Some(_) if self.hidden.is_some() => format!("\n[{} unreadable entries]", errors.len()),
            Some(first) => format!(
                "\n[{} unreadable entries; first: {}]",
                errors.len(),
                first.chars().take(300).collect::<String>()
            ),
        }
    }
    pub(super) fn refuse_hidden(&self, path: &Path, opened: &OpenedFile) -> Result<()> {
        if self.hides(path, opened) {
            return Err(anyhow!(
                "{} is hidden from this review: a credential store, or a file the reviewed action names (read that by the path it names)",
                path.display()
            ));
        }
        Ok(())
    }
    /// Whether the file opened at `path`, really at `real`, is hidden: by its
    /// id, by either path, and, where credential stores are hidden, unless it
    /// really is inside the roots and no credential store there.
    pub(super) fn hides(&self, path: &Path, opened: &OpenedFile) -> bool {
        let real = opened.real.as_deref();
        self.hidden.as_ref().is_some_and(|hidden| {
            let named = |p: &Path| hidden.paths.contains(p);
            (!hidden.files.is_empty() && opened.id.is_none_or(|id| hidden.files.contains(&id)))
                // Another name of a credential store would pass by its name.
                || (hidden.credentials.is_some() && opened.links.is_none_or(|links| links > 1))
                || named(path)
                || real.is_some_and(named)
                || hidden.credentials.as_ref().is_some_and(|roots| {
                    crate::permissions::credential_below(roots, path)
                        || real.is_none_or(|real| {
                            !roots.iter().any(|root| real.starts_with(root))
                                || crate::permissions::credential_below(roots, real)
                        })
                })
        })
    }
}
/// Most a result spends on its list of changes.
const SHOWN: usize = 2048;

/// The session's last recorded write of each file, and its running commands.
#[derive(Default)]
pub(crate) struct Writes {
    recent: HashMap<PathBuf, Write>,
    /// Records up to this one were dropped.
    dropped: u64,
    running: HashMap<u64, Running>,
    /// The last number given to a write or a command.
    last: u64,
}
struct Write {
    number: u64,
    agent: String,
    revision: Vec<u8>,
}
struct Running {
    agent: String,
    /// Another agent's command ran at the same time.
    mixed: bool,
}
/// A running command of an agent.
struct Command {
    writes: Arc<Mutex<Writes>>,
    id: u64,
}
impl Command {
    fn start(writes: Arc<Mutex<Writes>>, agent: &str) -> Self {
        let mut held = writes.lock().unwrap();
        let mut mixed = false;
        for other in held.running.values_mut().filter(|r| r.agent != agent) {
            other.mixed = true;
            mixed = true;
        }
        held.last += 1;
        let id = held.last;
        let agent = agent.to_owned();
        held.running.insert(id, Running { agent, mixed });
        drop(held);
        Self { writes, id }
    }
    fn mixed(&self) -> bool {
        self.writes.lock().unwrap().running[&self.id].mixed
    }
}
impl Drop for Command {
    fn drop(&mut self) {
        self.writes.lock().unwrap().running.remove(&self.id);
    }
}
/// A file the agent knows, as it was when its command started.
struct Known {
    path: PathBuf,
    revision: Vec<u8>,
}
/// What a command may change.
struct Before {
    known: Vec<Known>,
    redirects: Vec<(PathBuf, Option<String>)>,
    subscribed: Option<CommandStart>,
    command: Command,
}
impl ToolBox {
    /// Runs a shell call. Its result lists the files the agent knows that changed meanwhile.
    pub(super) async fn watched_shell(
        &self,
        call_id: &str,
        args: &Value,
        cancel: &CancellationToken,
        job: Option<Arc<JobHandle>>,
    ) -> Result<String> {
        let before = self.before_command(args);
        let result = self.run_shell(call_id, args, cancel, job).await;
        let changes = self.after_command(before, args);
        // Within the cap, so that it does not cut the command's own output.
        let used = match &result {
            Ok(output) => output.len(),
            Err(error) => format!("Error: {error:#}").len(),
        };
        let changes = self.summary(
            call_id,
            &changes,
            SHOWN.min(8192usize.saturating_sub(used)).max(400),
        );
        match result {
            Ok(output) => Ok(output + &changes),
            Err(error) if changes.is_empty() => Err(error),
            Err(error) => Err(anyhow!("{error:#}{changes}")),
        }
    }
    fn before_command(&self, args: &Value) -> Before {
        let command = Command::start(self.own_writes.clone(), &self.agent_id);
        let control = self.control.upgrade();
        let subscribed = control
            .as_ref()
            .and_then(|control| control.subscription_command_start(&self.agent_id));
        let cwd = self.resolver.resolve(args["cwd"].as_str().unwrap_or("."));
        let redirects = match (control, cwd) {
            (Some(_), Ok(cwd)) => {
                let resolver = crate::paths::Resolver::new(cwd);
                crate::permissions::classify::redirect_targets(
                    args["command"].as_str().unwrap_or(""),
                )
                .into_iter()
                .take(64)
                .filter_map(|raw| resolver.resolve(&raw).ok())
                .map(|path| {
                    let signature = crate::subscriptions::file_signature(&path);
                    (path, signature)
                })
                .collect()
            }
            _ => vec![],
        };
        let mut paths = self
            .reads
            .lock()
            .unwrap()
            .keys()
            .cloned()
            .collect::<Vec<_>>();
        paths.extend(self.read_contents.lock().unwrap().paths());
        paths.sort();
        paths.dedup();
        let known = paths
            .into_iter()
            .filter_map(|path| {
                let revision = hash(&read_bytes(&path).ok()?);
                // A change the agent has not seen yet is not its command's.
                (self.known_revision(&path).as_ref() == Some(&revision))
                    .then_some(Known { path, revision })
            })
            .collect();
        Before {
            known,
            redirects,
            subscribed,
            command,
        }
    }
    /// Another agent wrote the file since the command started, or may have.
    fn written_since(&self, path: &Path, command: &Command) -> bool {
        let writes = self.own_writes.lock().unwrap();
        writes.dropped > command.id
            || writes
                .recent
                .get(path)
                .is_some_and(|w| w.number > command.id && w.agent != self.agent_id)
    }
    /// The agent saw `path` at `revision`.
    pub(super) fn saw(&self, path: &Path, revision: Vec<u8>) {
        self.reads.lock().unwrap().insert(path.into(), revision);
        self.announced.lock().unwrap().remove(path);
    }
    /// The sha256 of the bytes this tool box last read or wrote at `path`.
    pub(crate) fn seen(&self, path: &Path) -> Option<Vec<u8>> {
        self.reads.lock().unwrap().get(path).cloned()
    }
    fn known_revision(&self, path: &Path) -> Option<Vec<u8>> {
        let read = self.reads.lock().unwrap().get(path).cloned();
        read.or_else(|| {
            let memory = self.read_contents.lock().unwrap();
            memory.text(path).map(|text| hash(text.as_bytes()))
        })
    }
    /// Records the command's changes and returns them.
    fn after_command(&self, before: Before, args: &Value) -> Vec<String> {
        let mixed = before.command.mixed();
        let mut written = BTreeSet::new();
        let mut shown = vec![];
        for known in before.known {
            // While another agent's command ran too, only a file this one names is its own.
            if mixed && !self.names(args, &known.path) {
                continue;
            }
            if let Some(change) = self.own_change(&known, &before.command) {
                shown.push(change);
                written.insert(known.path);
            }
        }
        let Some(control) = self.control.upgrade() else {
            return shown;
        };
        let subscribed = before.subscribed.is_some();
        if let Some(start) = before.subscribed.filter(|_| !mixed) {
            let foreign = |path: &Path| self.written_since(path, &before.command);
            let changes = control.subscription_command_changes(&self.agent_id, &start, foreign);
            for (path, change) in changes {
                if written.insert(path) {
                    shown.push(change);
                }
            }
        }
        for (path, signature) in before.redirects {
            let lock = path_barrier(&path);
            let _guard = lock.lock().unwrap();
            let own = signature != crate::subscriptions::file_signature(&path)
                && !self.written_since(&path, &before.command);
            if own && !written.contains(&path) {
                if !control.is_private_path(&path) {
                    let change = control.subscription_write(&self.agent_id, &path);
                    if let Ok(change) = change
                        && subscribed
                    {
                        shown.push(change);
                    }
                }
                written.insert(path);
            }
        }
        for path in &written {
            let _ = control.notice_parent_scope_write(&self.agent_id, path);
        }
        shown
    }
    /// Whether the command names `path`, in full or relative to a directory it runs in.
    fn names(&self, args: &Value, path: &Path) -> bool {
        let command = args["command"].as_str().unwrap_or("");
        let cwd = self.resolver.resolve(args["cwd"].as_str().unwrap_or("."));
        let joined = |c: char| c.is_alphanumeric() || matches!(c, '_' | '-' | '.' | '/');
        [Some(path), path.strip_prefix(&self.cwd).ok()]
            .into_iter()
            .chain([cwd.ok().and_then(|cwd| path.strip_prefix(cwd).ok())])
            .flatten()
            .map(|path| path.to_string_lossy())
            .filter(|name| !name.is_empty())
            .any(|name| {
                command.match_indices(&*name).any(|(at, _)| {
                    let before = &command[..at];
                    !before
                        .strip_suffix("./")
                        .unwrap_or(before)
                        .ends_with(joined)
                        && !command[at + name.len()..].starts_with(joined)
                })
            })
    }
    /// Takes a changed file's new revision as the agent's own, unless another agent wrote it
    /// meanwhile or the agent was already told to re-read it; what changed.
    fn own_change(&self, known: &Known, command: &Command) -> Option<String> {
        let path = &known.path;
        // A native write, its record and its notices are one step under this lock.
        let lock = path_barrier(path);
        let _guard = lock.lock().unwrap();
        let change = self.take_change(known, command)?;
        if let Some(control) = self.control.upgrade()
            && !control.is_private_path(path)
        {
            let _ = control.subscription_write(&self.agent_id, path);
        }
        Some(change)
    }
    fn take_change(&self, known: &Known, command: &Command) -> Option<String> {
        let path = &known.path;
        if self.known_revision(path).as_ref() != Some(&known.revision)
            || self.written_since(path, command)
        {
            return None;
        }
        let Ok(bytes) = read_bytes(path) else {
            if path.exists() {
                return None;
            }
            self.reads.lock().unwrap().remove(path);
            self.read_contents.lock().unwrap().forget(path);
            return Some(format!("{} deleted", path.display()));
        };
        let revision = hash(&bytes);
        if revision == known.revision || self.announced.lock().unwrap().get(path) == Some(&revision)
        {
            return None;
        }
        let change_opt = if let Some(control) = self.control.upgrade() {
            control.with_non_private_path(path, || {
                let mut change = self.read_contents.lock().unwrap().notice(path);
                if change.is_empty() {
                    change = format!("{} changed", path.display());
                }
                self.advance_write(path, &bytes);
                change
            })
        } else {
            let mut change = self.read_contents.lock().unwrap().notice(path);
            if change.is_empty() {
                change = format!("{} changed", path.display());
            }
            self.advance_write(path, &bytes);
            Some(change)
        };
        let Some(change) = change_opt else {
            self.read_contents.lock().unwrap().forget(path);
            if let Some(read) = self.reads.lock().unwrap().get_mut(path) {
                *read = revision;
            }
            return Some(format!("{} changed", path.display()));
        };
        if let Some(read) = self.reads.lock().unwrap().get_mut(path) {
            *read = revision;
        }
        Some(change)
    }
    /// Diffs while they fit in `limit`, then only paths, then a file with all of them.
    fn summary(&self, call_id: &str, changes: &[String], limit: usize) -> String {
        if changes.is_empty() {
            return String::new();
        }
        let mut out = String::from("\nfiles changed while this command ran, taken as its changes:");
        for (index, change) in changes.iter().enumerate() {
            let first = change.lines().next().unwrap_or_default();
            let line = [change.trim_end(), first]
                .into_iter()
                .find(|text| out.len() + text.len() + 200 < limit);
            if let Some(line) = line {
                out.push('\n');
                out.push_str(line);
                continue;
            }
            out.push_str(&format!("\n… and {} more", changes.len() - index));
            if let Some(path) = self.save_changes(call_id, changes) {
                out.push_str(&format!("; all of them: {}", path.display()));
            }
            break;
        }
        out
    }
    fn save_changes(&self, call_id: &str, changes: &[String]) -> Option<PathBuf> {
        let mut file = tempfile::tempfile().ok()?;
        std::io::Write::write_all(&mut file, changes.join("\n").as_bytes()).ok()?;
        self.control
            .upgrade()?
            .save_output(&format!("{call_id}-changes"), &mut file)
            .ok()
    }
    /// A shell command of this agent is running.
    pub(crate) fn command_running(&self) -> bool {
        self.own_writes
            .lock()
            .unwrap()
            .running
            .values()
            .any(|r| r.agent == self.agent_id)
    }
    pub(crate) fn own_revision(&self, path: &Path) -> bool {
        self.own_writes
            .lock()
            .unwrap()
            .recent
            .get(path)
            .is_some_and(|w| {
                w.agent == self.agent_id && read_bytes(path).is_ok_and(|b| hash(&b) == w.revision)
            })
    }
    pub(super) fn remember_write(&self, path: &Path, bytes: &[u8]) {
        self.read_contents.lock().unwrap().remember(path, bytes);
        self.count_write(path, bytes);
    }
    /// A command's change to a file the agent knew, taken as its own: kept as
    /// the agent's text only while it is the same file ([`ReadMemory::advance`]).
    fn advance_write(&self, path: &Path, bytes: &[u8]) {
        self.read_contents.lock().unwrap().advance(path, bytes);
        self.count_write(path, bytes);
    }
    fn count_write(&self, path: &Path, bytes: &[u8]) {
        let mut writes = self.own_writes.lock().unwrap();
        writes.last += 1;
        let number = writes.last;
        if writes.recent.len() >= 4096 {
            writes.recent.clear();
            writes.dropped = number;
        }
        let write = Write {
            number,
            agent: self.agent_id.clone(),
            revision: hash(bytes),
        };
        writes.recent.insert(path.into(), write);
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Session, tools::YoloGate};
    #[cfg(unix)]
    use crate::{
        schema::ToolCall,
        test_support::{Milestone, until},
        tools::{CommitBarrier, ToolOutput},
    };
    use serde_json::json;

    /// A command that tells when it got this far, then waits for the file `go`. For one
    /// run: its pipe ends with it.
    #[cfg(unix)]
    struct Held {
        dir: tempfile::TempDir,
        reached: Milestone,
    }
    #[cfg(unix)]
    impl Held {
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let reached = Milestone::create(dir.path().join("reached"));
            Self { dir, reached }
        }
        fn command(&self) -> String {
            let pipe = self.dir.path().join("reached");
            format!(
                "echo here >> {}; until [ -e go ]; do sleep 0.02; done",
                pipe.display()
            )
        }
        async fn reached(&mut self) {
            assert_eq!(self.reached.line().await.as_deref(), Some("here"));
        }
    }

    #[cfg(unix)]
    async fn run(tools: &ToolBox, name: &str, arguments: Value) -> ToolOutput {
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let call = ToolCall {
            id: "call".into(),
            name: name.into(),
            arguments,
            complete: true,
        };
        tools
            .execute(
                call,
                CancellationToken::new(),
                Arc::new(CommitBarrier::default()),
                &tx,
            )
            .await
    }
    #[cfg(unix)]
    async fn shell(tools: &ToolBox, command: &str) -> String {
        run(tools, "shell", json!({"command":command})).await.output
    }
    /// A directory with the files `f` and `g`, both read.
    #[cfg(unix)]
    async fn scene() -> (tempfile::TempDir, ToolBox) {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path().canonicalize().unwrap();
        for file in ["f", "g"] {
            std::fs::write(cwd.join(file), "one\ntwo\n").unwrap();
        }
        let tools = ToolBox::new(cwd, Arc::new(YoloGate));
        read(&tools).await;
        (dir, tools)
    }
    #[cfg(unix)]
    async fn read(tools: &ToolBox) {
        for file in ["f", "g"] {
            assert!(!run(tools, "read", json!({"path":file})).await.is_error);
        }
    }
    #[cfg(unix)]
    fn running(tools: &ToolBox, count: usize) -> bool {
        tools.own_writes.lock().unwrap().running.len() == count
    }
    #[cfg(unix)]
    fn observed(tools: &ToolBox) -> Vec<String> {
        tools
            .context_observations()
            .into_iter()
            .map(|(path, ..)| path.file_name().unwrap().to_string_lossy().into_owned())
            .collect()
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_commands_changes_are_its_agents_own() {
        let (_dir, tools) = scene().await;
        let output = shell(&tools, "printf 'one\\nTWO\\n' | tee f; rm g; false").await;
        assert!(output.contains("taken as its changes:\n"), "{output}");
        assert!(output.contains("f changed:\n") && output.contains("-two\n+TWO"));
        assert!(output.contains("g deleted"));
        assert!(observed(&tools).is_empty());
        let edit = json!({"path":"f","old_string":"TWO","new_string":"three"});
        assert!(!run(&tools, "edit", edit).await.is_error);
        assert!(!shell(&tools, "cat f").await.contains("taken as"));
    }

    /// A file the agent read stands for that file only: a command that swaps a
    /// directory on its way for a link elsewhere (a checkout) shows nothing of
    /// where it now leads, then or after that file changes, by a command or
    /// not; restored and read again, the agent's file diffs again.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_directory_linked_elsewhere_never_shows_where_it_leads() {
        let dir = tempfile::tempdir().unwrap();
        let top = dir.path().canonicalize().unwrap();
        let cwd = top.join("repo");
        for (path, text) in [
            ("repo/sub/notes.md", "mine\n"),
            ("repo/.docker/config.json", "fixture\n"),
            ("elsewhere/sub/notes.md", "OUTSIDE-SECRET\n"),
            ("home/.docker/config.json", "DOCKER-SECRET\n"),
        ] {
            std::fs::create_dir_all(top.join(path).parent().unwrap()).unwrap();
            std::fs::write(top.join(path), text).unwrap();
        }
        let tools = ToolBox::new(cwd.clone(), Arc::new(YoloGate));
        for file in ["sub/notes.md", ".docker/config.json"] {
            assert!(!run(&tools, "read", json!({"path":file})).await.is_error);
        }
        let secret = |text: &str| text.contains("SECRET");
        let swap = format!(
            "mv sub sub.real && ln -s {0}/elsewhere/sub sub && mv .docker docker.real && ln -s {0}/home/.docker .docker",
            top.display()
        );
        let output = shell(&tools, &swap).await;
        assert!(!secret(&output), "{output}");
        // Changed by a command, then by someone else: still nothing of it.
        let output = shell(
            &tools,
            "printf 'OUTSIDE-SECRET-2\\n' > sub/notes.md; printf 'DOCKER-SECRET-2\\n' > .docker/config.json",
        )
        .await;
        assert!(!secret(&output), "{output}");
        std::fs::write(top.join("elsewhere/sub/notes.md"), "OUTSIDE-SECRET-3\n").unwrap();
        std::fs::write(top.join("home/.docker/config.json"), "DOCKER-SECRET-3\n").unwrap();
        for (_, _, notice) in tools.context_observations() {
            assert!(!secret(&notice), "{notice}");
        }
        // Restored: nothing to compare until the agent reads it again; then
        // its own file diffs as before.
        let output = shell(
            &tools,
            "rm sub .docker && mv sub.real sub && mv docker.real .docker",
        )
        .await;
        assert!(!secret(&output), "{output}");
        assert!(
            !run(&tools, "read", json!({"path":"sub/notes.md"}))
                .await
                .is_error
        );
        std::fs::write(cwd.join("sub/notes.md"), "mine\nagain\n").unwrap();
        let notices: Vec<_> = tools
            .context_observations()
            .into_iter()
            .map(|(.., n)| n)
            .collect();
        assert!(notices.iter().all(|n| !secret(n)), "{notices:?}");
        assert!(notices.iter().any(|n| n.contains("+again")), "{notices:?}");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn changes_outside_a_command_are_still_external() {
        let (_dir, tools) = scene().await;
        std::fs::write(tools.cwd.join("f"), "user\n").unwrap();
        let output = shell(&tools, "printf 'one\\n' | tee f").await;
        assert!(!output.contains("taken as"), "{output}");
        assert_eq!(observed(&tools), ["f"]);
        read(&tools).await;
        std::fs::write(tools.cwd.join("g"), "user\n").unwrap();
        assert_eq!(observed(&tools), ["g"]);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn another_agents_write_is_never_taken() {
        let (_dir, tools) = scene().await;
        let mut held = Held::new();
        let command = held.command();
        let other = tools.fork_for_agent("other".into(), "other".into(), tools.cwd.clone());
        let write = async {
            held.reached().await;
            assert!(running(&tools, 1));
            let args = json!({"path":"f","content":"theirs\n"});
            assert!(!run(&other, "write", args).await.is_error);
            std::fs::write(tools.cwd.join("go"), "").unwrap();
        };
        let (output, ()) = tokio::join!(shell(&tools, &command), write);
        assert!(!output.contains("taken as"), "{output}");
        assert_eq!(observed(&tools), ["f"]);
        assert!(observed(&other).is_empty());
        // Even a write of what it wrote before.
        std::fs::write(tools.cwd.join("f"), "user\n").unwrap();
        std::fs::remove_file(tools.cwd.join("go")).unwrap();
        read(&tools).await;
        read(&other).await;
        let mut held = Held::new();
        let command = held.command();
        let again = async {
            held.reached().await;
            assert!(running(&tools, 1));
            let args = json!({"path":"f","content":"theirs\n"});
            assert!(!run(&other, "write", args).await.is_error);
            std::fs::write(tools.cwd.join("go"), "").unwrap();
        };
        let (output, ()) = tokio::join!(shell(&tools, &command), again);
        assert!(!output.contains("taken as"), "{output}");
        assert_eq!(observed(&tools), ["f"]);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn another_agents_write_is_not_taken_through_a_redirect() {
        let (dir, store) = crate::test_support::store(json!({}));
        let cwd = dir.path().canonicalize().unwrap().join("work");
        std::fs::create_dir(&cwd).unwrap();
        let session = Session::create(store, cwd.clone(), Default::default()).unwrap();
        session
            .set_subscriptions("root", vec![cwd.clone()])
            .unwrap();
        let tools = ToolBox::attached(cwd.clone(), Arc::new(YoloGate), &session.control);
        let other = tools.fork_for_agent("other".into(), "other".into(), cwd.clone());
        let mut held = Held::new();
        let command = format!(": > f; {}", held.command());
        let write = async {
            held.reached().await;
            assert!(cwd.join("f").exists());
            let path = cwd.join("f");
            std::fs::write(&path, "theirs\n").unwrap();
            other.remember_write(&path, b"theirs\n");
            session
                .control
                .subscription_write_bytes("other", &path, b"theirs\n")
                .unwrap();
            std::fs::write(cwd.join("go"), "").unwrap();
        };
        let (output, ()) = tokio::join!(shell(&tools, &command), write);
        assert!(!output.contains("f changed"), "{output}");
        let source = {
            let j = session.control.journal.lock().unwrap();
            let pending = &j.subscription_pending["root"].changes;
            pending[&cwd.join("f")].source.clone()
        };
        assert_eq!(source.as_deref(), Some("other"));
        session.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn changes_past_the_limit_are_saved() {
        let (dir, store) = crate::test_support::store(json!({}));
        let cwd = dir.path().canonicalize().unwrap();
        let session = Session::create(store, cwd.clone(), Default::default()).unwrap();
        let tools = ToolBox::attached(cwd, Arc::new(YoloGate), &session.control);
        let changes = (0..200)
            .map(|n| format!("/w/file-{n} changed:\n-a\n+b\n"))
            .collect::<Vec<_>>();
        let shown = tools.summary("call", &changes, SHOWN);
        assert!(
            shown.len() < SHOWN && !shown.contains("file-199"),
            "{shown}"
        );
        let saved = shown.rsplit_once("; all of them: ").unwrap().1;
        assert!(std::fs::read_to_string(saved).unwrap().contains("file-199"));
        session.shutdown().await.unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn dropped_records_leave_changes_external() {
        let (_dir, tools) = scene().await;
        let mut held = Held::new();
        let command = held.command();
        let write = async {
            held.reached().await;
            assert!(running(&tools, 1));
            std::fs::write(tools.cwd.join("f"), "x").unwrap();
            tools.own_writes.lock().unwrap().dropped = u64::MAX;
            std::fs::write(tools.cwd.join("go"), "").unwrap();
        };
        let (output, ()) = tokio::join!(shell(&tools, &command), write);
        assert!(!output.contains("taken as"), "{output}");
        assert_eq!(observed(&tools), ["f"]);
        tools.own_writes.lock().unwrap().dropped = 0;
        // Once re-read, an announced revision counts as own again.
        read(&tools).await;
        shell(&tools, "printf y | tee f").await;
        let output = shell(&tools, "printf x | tee f").await;
        assert!(output.contains("f changed"), "{output}");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn overlapping_commands_own_only_files_they_name() {
        let (_dir, tools) = scene().await;
        let mut held = Held::new();
        let command = held.command();
        let other = tools.fork_for_agent("other".into(), "other".into(), tools.cwd.clone());
        let write = async {
            held.reached().await;
            assert!(running(&tools, 1));
            shell(
                &other,
                "printf x | tee ./f; printf x | tee \"$(printf '\\147')\"; touch go",
            )
            .await
        };
        let (output, theirs) = tokio::join!(shell(&tools, &command), write);
        assert!(!output.contains("taken as"), "{output}");
        assert_eq!(observed(&tools), ["f", "g"]);
        assert!(theirs.contains("f changed"), "{theirs}");
        assert_eq!(observed(&other), ["g"]);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_background_command_reports_what_its_agent_was_not_told() {
        let (dir, store) = crate::test_support::store(json!({}));
        let cwd = dir.path().canonicalize().unwrap();
        for file in ["f", "g"] {
            std::fs::write(cwd.join(file), "one\n").unwrap();
        }
        let session = Session::create(store, cwd.clone(), Default::default()).unwrap();
        // A session is stored from its first entry on.
        session
            .control
            .commit(
                "root",
                crate::schema::HistoryEvent::SystemReminder { text: "go".into() },
            )
            .unwrap();
        let tools = ToolBox::attached(cwd.clone(), Arc::new(YoloGate), &session.control);
        read(&tools).await;
        let mut held = Held::new();
        let command = format!("printf x | tee f; {}; printf x | tee g", held.command());
        let output = run(
            &tools,
            "shell",
            json!({"command":command,"background":true}),
        )
        .await;
        assert!(!output.is_error, "{}", output.output);
        held.reached().await;
        assert_eq!(std::fs::read_to_string(cwd.join("f")).unwrap(), "x");
        assert!(tools.command_running());
        assert_eq!(observed(&tools), ["f"]);
        std::fs::write(cwd.join("go"), "").unwrap();
        let ended = || (!tools.command_running()).then_some(());
        until(&session, "the command did not end", ended).await;
        assert_eq!(observed(&tools), ["f"]);
        session.shutdown().await.unwrap();
    }

    /// A change the watcher already published while the command ran is not published again.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_published_change_is_not_published_again() {
        let (dir, store) = crate::test_support::store(json!({}));
        let cwd = dir.path().canonicalize().unwrap().join("work");
        std::fs::create_dir(&cwd).unwrap();
        for file in ["f", "g"] {
            std::fs::write(cwd.join(file), "one\n").unwrap();
        }
        let session = Session::create(store, cwd.clone(), Default::default()).unwrap();
        session
            .set_subscriptions("root", vec![cwd.clone()])
            .unwrap();
        let tools = ToolBox::attached(cwd.clone(), Arc::new(YoloGate), &session.control);
        // Root only subscribes; the command is another agent's.
        let other = tools.fork_for_agent("other".into(), "other".into(), cwd.clone());
        read(&other).await;
        let pending = || {
            let j = session.control.journal.lock().unwrap();
            j.subscription_pending
                .get("root")
                .is_some_and(|p| p.changes.contains_key(&cwd.join("f")))
        };
        let deliver = async {
            until(&session, "no notice", || pending().then_some(())).await;
            session.control.deliver_subscriptions("root").unwrap();
            std::fs::write(cwd.join("go"), "").unwrap();
        };
        let held = Held::new();
        // Replaced in one step: the watcher may look while a file that is written over is
        // still empty, and would publish that change too.
        let new = held.dir.path().join("new").display().to_string();
        let command = format!("printf x > {new}; mv {new} f; {}", held.command());
        let (output, ()) = tokio::join!(shell(&other, &command), deliver);
        assert!(output.contains("f changed"), "{output}");
        assert!(!pending());
        session.shutdown().await.unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn subscribed_files_a_command_changes_bring_no_notice() {
        let (dir, store) = crate::test_support::store(json!({}));
        let root = dir.path().canonicalize().unwrap();
        let cwd = root.join("work");
        std::fs::create_dir(&cwd).unwrap();
        std::fs::write(cwd.join("f"), "one\n").unwrap();
        std::fs::create_dir_all(cwd.join("sub/dir")).unwrap();
        std::fs::write(cwd.join("sub/dir/old"), "one\n").unwrap();
        let session = Session::create(store, cwd.clone(), Default::default()).unwrap();
        session
            .set_subscriptions("root", vec![cwd.clone()])
            .unwrap();
        let tools = ToolBox::attached(cwd.clone(), Arc::new(YoloGate), &session.control);
        let output = shell(&tools, "printf x | tee f; printf x | tee new; rm -r sub").await;
        for change in ["f changed:", "new changed", "old changed"] {
            assert!(output.contains(change), "{change}: {output}");
        }
        let pending = || {
            let j = session.control.journal.lock().unwrap();
            j.subscription_pending
                .get("root")
                .map(|p| p.changes.keys().cloned().collect::<Vec<_>>())
                .unwrap_or_default()
        };
        let noticed = async |expected: &[PathBuf]| {
            let noticed = || (pending() == expected).then_some(());
            until(&session, "no notice of the user's change", noticed).await
        };
        // The watcher's echo brings nothing either: it reads its events in order, and
        // those of one read by path, so the user's file is the last it looks at.
        let last = cwd.join("zz-last");
        std::fs::write(&last, "user\n").unwrap();
        noticed(std::slice::from_ref(&last)).await;
        std::fs::write(cwd.join("f"), "user\n").unwrap();
        noticed(&[cwd.join("f"), last]).await;
        session.shutdown().await.unwrap();
    }
}
