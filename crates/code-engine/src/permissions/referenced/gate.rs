//! How the session gate uses the files an action names: in the environment
//! the action runs with, and checked again just before it runs.
use crate::permissions::{Decided, SessionGate, call_key, referenced};
use crate::{schema::HistoryEvent, tools::PreparedOperation};
use anyhow::{Result, bail};
use code_config::PermissionMode;
#[cfg(unix)]
use std::path::{Path, PathBuf};
use tokio_util::sync::CancellationToken;

impl SessionGate {
    /// The files a shell action names to run or feed in, resolved with the
    /// environment it runs in: a session shell's `TMPDIR` is its scratch
    /// directory, as `run_shell` sets it; a harness's shell gets `HOME` and
    /// `TMPDIR` from this process, and other variables are unknown.
    #[cfg(unix)]
    pub(in crate::permissions) fn referenced(
        &self,
        op: &PreparedOperation,
    ) -> referenced::Referenced {
        let Some(command) = op.command.as_deref().filter(|_| op.call.name == "shell") else {
            return Default::default();
        };
        let shell = if op.shell.is_empty() {
            crate::tools::Shells::resolve().name(None)
        } else {
            op.shell.clone()
        };
        // A harness runs commands in a shell of its own (zsh, maybe), whose
        // startup files may set other variables: only a plain command, with
        // `HOME` and `TMPDIR` as the harness was started with them.
        let harness = op.harness.as_deref();
        if harness.is_some() && !referenced::plain_for_any_shell(command) {
            return Default::default();
        }
        let configured = harness
            .and_then(|name| {
                let config = self.config.lock().unwrap();
                config.config().resolve_harness_by_name(name)
            })
            .map(|harness| harness.env().clone())
            .unwrap_or_default();
        let spaces = &self.control.spaces;
        let scratch = (harness.is_none() && spaces.create_scratch().is_ok())
            .then(|| spaces.scratch().to_string_lossy().into_owned());
        let env = |name: &str| match (name, &scratch) {
            ("TMPDIR", Some(scratch)) => Some(scratch.clone()),
            _ if harness.is_some()
                && (!matches!(name, "HOME" | "TMPDIR" | "PATH")
                    || configured.contains_key(name)) =>
            {
                None
            }
            _ => std::env::var(name).ok(),
        };
        // Where the agent may write, a shell could be its own.
        let cwd = op.effective_cwd();
        let root = |dir: &Path| {
            dir.ancestors()
                .find(|p| crate::paths::metadata(&p.join(".git")).is_ok())
                .map(Path::to_owned)
        };
        // The agent's own directory and its repository count too when the
        // command runs elsewhere.
        let untrusted: Vec<PathBuf> = [cwd.to_owned(), op.cwd.clone()]
            .into_iter()
            .chain(root(cwd))
            .chain(root(&op.cwd))
            .chain([spaces.scratch_base().to_owned()])
            .chain(crate::paths::temp_dirs())
            .chain(std::env::var_os("TMPDIR").map(PathBuf::from))
            .flat_map(|dir| [crate::paths::existing(&dir).ok(), Some(dir)])
            .flatten()
            .collect();
        let found = referenced::files(&shell, command, cwd, &env, &untrusted);
        // Nor what it reads into that shell (`source`), which may be zsh.
        if harness.is_some() && found.sourced {
            return Default::default();
        }
        found
    }
    #[cfg(windows)]
    pub(in crate::permissions) fn referenced(
        &self,
        _: &PreparedOperation,
    ) -> referenced::Referenced {
        // Windows and MSYS command expansion and path lookup have not been
        // verified. No extra reviewer access may be derived from shell text.
        referenced::Referenced::default()
    }
    /// A reviewed approval whose named files changed before the action ran:
    /// reviewed again once in auto mode, refused when unattended, else asked.
    pub(in crate::permissions) async fn unpinned(
        &self,
        op: &PreparedOperation,
        reason: String,
        mode: PermissionMode,
        cancel: &CancellationToken,
    ) -> Result<Decided> {
        let reason = format!("approval withdrawn: {reason}");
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
        if mode == PermissionMode::Auto && self.unpinned.lock().unwrap().insert(call_key(op)) {
            return Ok(Decided::Again);
        }
        self.ask(op, reason, None, None, cancel).await
    }
    /// Refuses an allowed call whose approval rests on files that changed.
    pub(in crate::permissions) fn confirm_pins(&self, op: &PreparedOperation) -> Result<()> {
        let pins = self.pinned.lock().unwrap().remove(&call_key(op));
        if let Some(reason) = pins.and_then(|pins| pins.broken(|| self.referenced(op))) {
            bail!("permission denied: approval withdrawn: {reason}; run the command again");
        }
        Ok(())
    }
}
