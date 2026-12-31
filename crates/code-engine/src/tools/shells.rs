//! Shells the shell tool can run a command in, resolved once per session.
use super::ToolDefinition;
use crate::process_groups::{ProcessGroup, refuse_prompts};
use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::{
    ffi::OsStr,
    path::{Path, PathBuf},
};
use tokio::process::Command;
use tokio_util::sync::CancellationToken;

/// Shells by name; the first two are the only defaults, and the user's login
/// shell is never one.
fn known(windows: bool) -> &'static [&'static str] {
    if windows {
        &["pwsh", "powershell", "bash"]
    } else {
        &["bash", "sh", "zsh", "fish", "dash", "ksh"]
    }
}
/// Directories whose `bash.exe` starts WSL, which is not a shell of this machine.
fn starts_wsl(dir: &Path) -> bool {
    dir.components().any(|part| {
        let part = part.as_os_str();
        part.eq_ignore_ascii_case("system32") || part.eq_ignore_ascii_case("windowsapps")
    })
}

/// Installed shells and their absolute paths, the default first.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Shells(Vec<(String, PathBuf)>);

/// A file this user may execute.
#[cfg(unix)]
fn executable(path: &Path) -> bool {
    use std::os::unix::ffi::OsStrExt;
    path.is_file()
        && std::ffi::CString::new(path.as_os_str().as_bytes())
            .is_ok_and(|path| unsafe { libc::access(path.as_ptr(), libc::X_OK) } == 0)
}

#[cfg(windows)]
fn executable(path: &Path) -> bool {
    path.extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("exe"))
        && path.is_file()
}

impl Shells {
    pub(crate) fn resolve() -> Self {
        Self::resolve_in(&std::env::var_os("PATH").unwrap_or_default(), cfg!(windows))
    }
    fn resolve_in(path: &OsStr, windows: bool) -> Self {
        let known = known(windows);
        let dirs: Vec<_> = std::env::split_paths(path)
            .filter(|dir| dir.is_absolute())
            .collect();
        let mut found: Vec<_> = known
            .iter()
            .filter_map(|name| {
                let file = if windows {
                    format!("{name}.exe")
                } else {
                    (*name).to_owned()
                };
                let path = dirs
                    .iter()
                    .filter(|dir| !(windows && *name == "bash" && starts_wsl(dir)))
                    .map(|dir| dir.join(&file))
                    .find(|path| executable(path))?;
                Some(((*name).to_owned(), path))
            })
            .collect();
        let has_default = found
            .iter()
            .any(|(name, _)| known[..2].contains(&name.as_str()));
        if !windows && !has_default {
            found.insert(0, ("sh".into(), "/bin/sh".into()));
        }
        Self(found)
    }
    /// The shell a call runs in, installed or not.
    pub(crate) fn name(&self, requested: Option<&str>) -> String {
        requested
            .or(self.0.first().map(|(name, _)| name.as_str()))
            .unwrap_or("sh")
            .to_owned()
    }
    /// The requested or default shell's name and path; an unknown or missing
    /// one is refused with the shells that are available.
    pub(crate) fn select(&self, requested: Option<&str>) -> Result<(&str, &Path)> {
        let name = self.name(requested);
        if let Some((name, path)) = self.0.iter().find(|(n, p)| *n == name && executable(p)) {
            return Ok((name, path));
        }
        let available: Vec<_> = self
            .0
            .iter()
            .filter(|(_, path)| executable(path))
            .map(|(name, _)| name.as_str())
            .collect();
        bail!(
            "shell {name} is not available; available shells: {}",
            available.join(", ")
        )
    }
    /// `command` in the requested or default shell, without its startup files.
    pub(crate) fn command(&self, requested: Option<&str>, command: &str) -> Result<Command> {
        let (name, path) = self.select(requested)?;
        let mut cmd = Command::new(path);
        #[cfg(unix)]
        cmd.arg0(name);
        match name {
            // -p also skips BASH_ENV and functions exported in the environment.
            "bash" => cmd.args(["--noprofile", "--norc", "-p"]),
            "zsh" => cmd.arg("-f"),
            "fish" => cmd.arg("--no-config"),
            "pwsh" | "powershell" => {
                cmd.args(["-NoProfile", "-NonInteractive", "-Command", command]);
                return Ok(cmd);
            }
            // sh, dash and ksh read startup files only as login or interactive shells.
            _ => &mut cmd,
        };
        cmd.arg("-c").arg(command);
        Ok(cmd)
    }
    /// Names this machine's shells in the shell tool the model sees, whatever
    /// name and description the configuration gives it.
    pub(crate) fn describe(
        &self,
        definitions: &mut [ToolDefinition],
        names: &crate::tool_names::Names,
    ) {
        let Some(shell_tool) = definitions
            .iter_mut()
            .find(|d| names.canonical(&d.name) == "shell")
        else {
            return;
        };
        let shells: Vec<_> = self.0.iter().map(|(name, _)| name.as_str()).collect();
        shell_tool.schema["properties"]["shell"]["enum"] = json!(shells);
        let default = self.name(None);
        shell_tool.description.push_str(&format!(
            " Shells on this machine, the default first: {}. Commands run in {default} unless you pass shell.",
            shells.join(", ")
        ));
    }
}

impl crate::Control {
    pub(crate) fn shells(&self) -> Shells {
        let journal = self.journal.lock().unwrap();
        journal.settings.shells.clone().unwrap_or_default()
    }
}

pub(crate) type RedactFn = std::sync::Arc<dyn Fn(&str) -> String + Send + Sync>;
pub(crate) type RedactPrefixFn =
    std::sync::Arc<dyn Fn(&str, usize, usize) -> (String, usize, usize) + Send + Sync>;
pub(crate) type MaxNeedleFn = std::sync::Arc<dyn Fn() -> usize + Send + Sync>;
pub(crate) type SpansFn = std::sync::Arc<dyn Fn(&str) -> Vec<(usize, usize)> + Send + Sync>;

#[derive(Clone)]
pub(crate) struct SecretRedactor {
    redact_fn: RedactFn,
    redact_prefix_fn: RedactPrefixFn,
    max_needle_fn: MaxNeedleFn,
    marker: &'static str,
    spans_fn: SpansFn,
}

impl SecretRedactor {
    pub(crate) fn new(
        redact_fn: RedactFn,
        redact_prefix_fn: RedactPrefixFn,
        max_needle_fn: MaxNeedleFn,
        marker: &'static str,
        spans_fn: SpansFn,
    ) -> Self {
        Self {
            redact_fn,
            redact_prefix_fn,
            max_needle_fn,
            marker,
            spans_fn,
        }
    }

    /// Byte spans for merging secret and credential matches in diagnostic quotes.
    pub(crate) fn spans(&self, text: &str) -> Vec<(usize, usize)> {
        (self.spans_fn)(text)
    }

    pub(crate) fn marker(&self) -> &'static str {
        self.marker
    }

    pub(crate) fn redact(&self, text: &str) -> String {
        (self.redact_fn)(text)
    }

    pub(crate) fn redact_prefix(
        &self,
        text: &str,
        safe_limit: usize,
        pre_covered: usize,
    ) -> (String, usize, usize) {
        (self.redact_prefix_fn)(text, safe_limit, pre_covered)
    }

    pub(crate) fn max_needle_len(&self) -> usize {
        (self.max_needle_fn)()
    }

    pub(crate) fn redact_json(&self, value: &mut serde_json::Value) {
        redact_json_value(value, self.redact_fn.as_ref());
    }
}

pub(crate) fn zeroize_string_bytes(s: &mut String) {
    let mut bytes = std::mem::take(s).into_bytes();
    let cap = bytes.capacity();
    let ptr = bytes.as_mut_ptr();
    // SAFETY: `ptr` points to a valid allocation of `cap` bytes owned by `bytes`.
    unsafe {
        for i in 0..cap {
            std::ptr::write_volatile(ptr.add(i), 0);
        }
    }
    std::sync::atomic::compiler_fence(std::sync::atomic::Ordering::SeqCst);
    bytes.clear();
}

fn redact_json_value(
    value: &mut serde_json::Value,
    redact: &(dyn Fn(&str) -> String + Send + Sync),
) {
    match value {
        serde_json::Value::String(s) => {
            let next = redact(s);
            if next != *s {
                zeroize_string_bytes(s);
                *s = next;
            }
        }
        serde_json::Value::Number(n) => {
            let raw = n.to_string();
            let next = redact(&raw);
            if next != raw {
                *value = serde_json::Value::String(next);
            }
        }
        serde_json::Value::Bool(b) => {
            let raw = if *b { "true" } else { "false" };
            let next = redact(raw);
            if next != raw {
                *value = serde_json::Value::String(next);
            }
        }
        serde_json::Value::Array(items) => {
            for item in items {
                redact_json_value(item, redact);
            }
        }
        serde_json::Value::Object(map) => {
            let old = std::mem::take(map);
            for (mut k, mut v) in old {
                redact_json_value(&mut v, redact);
                let rk = redact(&k);
                if rk != k {
                    zeroize_string_bytes(&mut k);
                }
                map.insert(rk, v);
            }
        }
        _ => {}
    }
}

/// Stream-redact a shell pipe BEFORE head/tail truncation (1 MiB head + 1 MiB tail)
/// using a rolling overlap window >= max_needle_len AND preserving incomplete
/// multi-byte UTF-8 sequences across chunk boundaries so multibyte secrets split
/// across reads are never corrupted into `\u{FFFD}` before matching.
pub(crate) async fn capture_redacted(
    mut pipe: impl tokio::io::AsyncRead + Unpin,
    redactor: SecretRedactor,
) -> std::io::Result<String> {
    use tokio::io::AsyncReadExt;
    const HALF: usize = 1024 * 1024;
    let mut head = Vec::new();
    let mut tail = std::collections::VecDeque::new();
    let mut total = 0usize;
    struct RedactedScratch {
        buf: [u8; 8192],
        raw_tail: Vec<u8>,
        pending: String,
    }
    impl Drop for RedactedScratch {
        fn drop(&mut self) {
            // SAFETY: volatile writes over valid owned slices/allocations wipe raw pipe bytes
            // even on task cancellation or early I/O error.
            unsafe {
                for b in &mut self.buf {
                    std::ptr::write_volatile(b, 0);
                }
                let ptr = self.raw_tail.as_mut_ptr();
                for i in 0..self.raw_tail.capacity() {
                    std::ptr::write_volatile(ptr.add(i), 0);
                }
            }
            std::sync::atomic::compiler_fence(std::sync::atomic::Ordering::SeqCst);
            self.raw_tail.clear();
            zeroize_string_bytes(&mut self.pending);
        }
    }
    let mut scratch = RedactedScratch {
        buf: [0u8; 8192],
        raw_tail: Vec::new(),
        pending: String::new(),
    };
    let mut pre_covered = 0usize;
    let push_bytes = |slice: &[u8],
                      head: &mut Vec<u8>,
                      tail: &mut std::collections::VecDeque<u8>,
                      total: &mut usize| {
        *total += slice.len();
        for b in slice {
            if head.len() < HALF {
                head.push(*b);
            } else {
                if tail.len() == HALF {
                    tail.pop_front();
                }
                tail.push_back(*b);
            }
        }
    };
    let decode_stream = |raw: &mut Vec<u8>, dst: &mut String, eof: bool| {
        while !raw.is_empty() {
            match std::str::from_utf8(raw) {
                Ok(valid) => {
                    dst.push_str(valid);
                    raw.clear();
                    break;
                }
                Err(err) => {
                    let valid_up_to = err.valid_up_to();
                    if valid_up_to > 0 {
                        // SAFETY: `valid_up_to` is guaranteed valid UTF-8 by `from_utf8`.
                        dst.push_str(unsafe { std::str::from_utf8_unchecked(&raw[..valid_up_to]) });
                    }
                    if let Some(bad_len) = err.error_len() {
                        dst.push('\u{FFFD}');
                        raw.drain(..valid_up_to + bad_len);
                    } else if eof {
                        dst.push('\u{FFFD}');
                        raw.clear();
                    } else {
                        raw.drain(..valid_up_to);
                        break;
                    }
                }
            }
        }
    };
    loop {
        let n = pipe.read(&mut scratch.buf).await?;
        if n == 0 {
            break;
        }
        scratch.raw_tail.extend_from_slice(&scratch.buf[..n]);
        decode_stream(&mut scratch.raw_tail, &mut scratch.pending, false);
        let overlap = redactor.max_needle_len().max(1);
        if scratch.pending.len() > overlap * 2 + 8192 {
            // Keep `overlap` trailing bytes so `safe_limit >= overlap + 8192 > overlap`
            // (every single secret up to 64 KiB at byte 0 fits inside `safe_limit`, and
            // `pre_covered` carries any continuing overlapping chain across flushes).
            let target = scratch.pending.len().saturating_sub(overlap);
            let safe_limit = (0..=target)
                .rev()
                .find(|i| scratch.pending.is_char_boundary(*i))
                .unwrap_or(0);
            if safe_limit > 0 {
                let (emitted, consumed, next_covered) =
                    redactor.redact_prefix(&scratch.pending, safe_limit, pre_covered);
                if consumed > 0 {
                    push_bytes(emitted.as_bytes(), &mut head, &mut tail, &mut total);
                    scratch.pending.drain(..consumed);
                    pre_covered = next_covered;
                }
            }
        }
    }
    decode_stream(&mut scratch.raw_tail, &mut scratch.pending, true);
    if !scratch.pending.is_empty() {
        let (emitted, _, _) =
            redactor.redact_prefix(&scratch.pending, scratch.pending.len(), pre_covered);
        push_bytes(emitted.as_bytes(), &mut head, &mut tail, &mut total);
    }
    drop(scratch);
    let mut result = String::from_utf8_lossy(&head).into_owned();
    if total > HALF * 2 {
        result.push_str(&format!(
            "\n… {} captured bytes elided …\n",
            total - HALF * 2
        ));
    }
    result.push_str(&String::from_utf8_lossy(
        &tail.into_iter().collect::<Vec<_>>(),
    ));
    Ok(redactor.redact(&result))
}

pub(crate) async fn capture(
    mut pipe: impl tokio::io::AsyncRead + Unpin,
    job: Option<std::sync::Arc<crate::jobs::JobHandle>>,
    foreground: Option<std::sync::Arc<crate::foreground::Output>>,
    spool: Option<std::sync::Arc<std::sync::Mutex<std::fs::File>>>,
) -> std::io::Result<String> {
    use tokio::io::AsyncReadExt;
    // Bounded memory while continuing to drain a noisy child: 1 MiB head + 1 MiB tail.
    const HALF: usize = 1024 * 1024;
    let mut head = Vec::new();
    let mut tail = std::collections::VecDeque::new();
    let mut total = 0usize;
    let mut buf = [0; 8192];
    loop {
        let n = pipe.read(&mut buf).await?;
        if n == 0 {
            break;
        }
        if let Some(spool) = &spool {
            std::io::Write::write_all(&mut *spool.lock().unwrap(), &buf[..n])?;
        }
        if let Some(job) = &job {
            job.append(&buf[..n])?;
        }
        if let Some(foreground) = &foreground {
            foreground.append(&buf[..n])?;
        }
        total += n;
        for b in &buf[..n] {
            if head.len() < HALF {
                head.push(*b);
            } else {
                if tail.len() == HALF {
                    tail.pop_front();
                }
                tail.push_back(*b);
            }
        }
    }
    let mut result = String::from_utf8_lossy(&head).into_owned();
    if total > HALF * 2 {
        result.push_str(&format!(
            "\n… {} captured bytes elided …\n",
            total - HALF * 2
        ));
    }
    result.push_str(&String::from_utf8_lossy(
        &tail.into_iter().collect::<Vec<_>>(),
    ));
    Ok(result)
}

/// How long a shell call waits for its command and how long that may run.
/// Script calls are not schema-checked, so the ranges are enforced here.
pub(crate) struct ShellLimits {
    yield_ms: Option<u64>,
    timeout: Option<std::time::Duration>,
}

impl ShellLimits {
    pub(crate) fn new(args: &serde_json::Value) -> Result<Self> {
        use anyhow::Context;
        let limit = |key: &str, min: u64, max: u64| match &args[key] {
            serde_json::Value::Null => Ok(None),
            value => value
                .as_u64()
                .filter(|n| (min..=max).contains(n))
                .map(Some)
                .with_context(|| format!("{key} must be an integer from {min} to {max}")),
        };
        Ok(Self {
            yield_ms: limit("yieldMs", 0, 600_000)?,
            timeout: limit("timeout_secs", 1, 86_400)?.map(std::time::Duration::from_secs),
        })
    }

    pub(crate) async fn expired(
        &self,
        waits: bool,
        foreground: Option<&crate::foreground::Output>,
    ) {
        let default = tokio::time::sleep(std::time::Duration::from_secs(120));
        match (self.timeout, foreground) {
            (Some(limit), _) => tokio::time::sleep(limit).await,
            (None, _) if !waits => std::future::pending().await,
            (None, None) => default.await,
            (None, Some(foreground)) => tokio::select! {
                _ = foreground.backgrounded() => std::future::pending().await,
                _ = default => {}
            },
        }
    }

    pub(crate) fn wait_ms(&self, default: u64) -> u64 {
        self.yield_ms.unwrap_or(default)
    }
}

impl super::ToolBox {
    /// Starts a shell command, whose prompts fail at once in a mode that never
    /// waits for a person. Takes `cmd`: it keeps the other end of a PTY open,
    /// whose reader would otherwise never see its end.
    pub(super) fn start_shell(
        &self,
        mut cmd: Command,
        pty: bool,
        cancel: &CancellationToken,
    ) -> Result<(tokio::process::Child, ProcessGroup)> {
        let control = self.control.upgrade();
        let new_group = if control.as_ref().is_none_or(|c| c.may_wait_for_person()) {
            !pty
        } else {
            refuse_prompts(&mut cmd, pty)
        };
        let mut spawn = || {
            if cfg!(windows) && cancel.is_cancelled() {
                bail!("shell launch cancelled");
            }
            ProcessGroup::spawn(&mut cmd, new_group).context("start shell")
        };
        #[cfg(windows)]
        if let Some(control) = control {
            return control.with_attended_shell(spawn);
        }
        spawn()
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::{os::unix::fs::PermissionsExt, sync::Arc, time::Duration};

    fn install(dir: &Path, name: &str) {
        let path = dir.join(name);
        std::fs::write(&path, "#!/bin/sh\n").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    fn names(shells: &Shells) -> Vec<&str> {
        shells.0.iter().map(|(name, _)| name.as_str()).collect()
    }

    #[test]
    fn bash_is_the_default_then_sh_and_never_another_shell() {
        let temp = tempfile::tempdir().unwrap();
        install(temp.path(), "zsh");
        let shells = Shells::resolve_in(temp.path().as_os_str(), false);
        assert_eq!(names(&shells), ["sh", "zsh"]);
        install(temp.path(), "sh");
        install(temp.path(), "tcsh");
        let shells = Shells::resolve_in(temp.path().as_os_str(), false);
        assert_eq!(names(&shells), ["sh", "zsh"]);
        install(temp.path(), "bash");
        let shells = Shells::resolve_in(temp.path().as_os_str(), false);
        assert_eq!(names(&shells), ["bash", "sh", "zsh"]);
        assert_eq!(shells.select(None).unwrap().0, "bash");
        // A file that is not executable and a relative directory do not count.
        std::fs::write(temp.path().join("fish"), "").unwrap();
        assert_eq!(
            names(&Shells::resolve_in(temp.path().as_os_str(), false)).len(),
            3
        );
        assert_eq!(names(&Shells::resolve_in(OsStr::new("."), false)), ["sh"]);
    }

    #[test]
    fn shell_limits_allow_24h_timeout_and_unbounded_background_default() {
        let ok = ShellLimits::new(&serde_json::json!({"timeout_secs": 86_400})).unwrap();
        assert_eq!(ok.timeout, Some(std::time::Duration::from_secs(86_400)));
        assert!(ShellLimits::new(&serde_json::json!({"timeout_secs": 1})).is_ok());
        assert!(ShellLimits::new(&serde_json::json!({"timeout_secs": 0})).is_err());
        assert!(ShellLimits::new(&serde_json::json!({"timeout_secs": 86_401})).is_err());
        let none = ShellLimits::new(&serde_json::json!({})).unwrap();
        assert_eq!(none.timeout, None);
    }

    #[test]
    fn windows_offers_the_installed_powershells_and_git_bash() {
        let temp = tempfile::tempdir().unwrap();
        let (apps, git) = (temp.path().join("WindowsApps"), temp.path().join("git"));
        let system = temp.path().join("System32");
        for dir in [&apps, &git, &system] {
            std::fs::create_dir(dir).unwrap();
        }
        let path = std::env::join_paths([&system, &apps, &git]).unwrap();
        let resolve = || Shells::resolve_in(&path, true);
        assert!(names(&resolve()).is_empty());
        // Not Git Bash, and not a shell without its extension.
        install(&system, "bash.exe");
        install(&git, "bash");
        assert!(names(&resolve()).is_empty());
        install(&system, "powershell.exe");
        assert_eq!(names(&resolve()), ["powershell"]);
        install(&git, "bash.exe");
        install(&git, "sh.exe");
        let shells = resolve();
        assert_eq!(names(&shells), ["powershell", "bash"]);
        assert_eq!(shells.select(Some("bash")).unwrap().1, git.join("bash.exe"));
        install(&apps, "pwsh.exe");
        let shells = resolve();
        assert_eq!(names(&shells), ["pwsh", "powershell", "bash"]);
        assert_eq!(shells.select(None).unwrap().0, "pwsh");
        let command = shells.command(None, "Get-Date; 'x y'").unwrap();
        let args: Vec<_> = command.as_std().get_args().collect();
        assert_eq!(
            args,
            [
                "-NoProfile",
                "-NonInteractive",
                "-Command",
                "Get-Date; 'x y'"
            ]
        );
    }

    #[test]
    fn unknown_and_missing_shells_are_refused_with_the_available_ones() {
        let temp = tempfile::tempdir().unwrap();
        for name in ["bash", "zsh"] {
            install(temp.path(), name);
        }
        let shells = Shells::resolve_in(temp.path().as_os_str(), false);
        for name in ["tcsh", "fish", "/bin/sh", ""] {
            let error = shells.select(Some(name)).unwrap_err().to_string();
            assert!(error.ends_with("available shells: bash, zsh"), "{error}");
        }
        std::fs::remove_file(temp.path().join("bash")).unwrap();
        let error = shells.select(None).unwrap_err().to_string();
        assert!(error.ends_with("available shells: zsh"), "{error}");
    }

    #[test]
    fn the_description_names_the_default_and_the_available_shells() {
        let temp = tempfile::tempdir().unwrap();
        for name in ["bash", "dash"] {
            install(temp.path(), name);
        }
        let shells = Shells::resolve_in(temp.path().as_os_str(), false);
        // A renamed tool with its generated description keeps the shell names.
        let defaults = crate::tool_defaults::defaults();
        let mut renamed = json!({"shell":defaults["shell"]});
        renamed["shell"]["name"] = json!("run");
        for overrides in [json!({}), json!({"shell":{"name":"run"}}), renamed] {
            let overrides = serde_json::from_value(overrides).unwrap();
            let mut tools =
                crate::tool_names::apply(super::super::ToolBox::definitions(), &overrides).unwrap();
            let names = crate::tool_names::names(&overrides);
            shells.describe(&mut tools, &names);
            let shell_tool = tools
                .iter()
                .find(|d| names.canonical(&d.name) == "shell")
                .unwrap();
            assert!(
                shell_tool
                    .description
                    .ends_with("Shells on this machine, the default first: bash, dash. Commands run in bash unless you pass shell.")
            );
            assert!(
                shell_tool
                    .description
                    .contains("Fresh shell per call, no startup files.")
            );
            assert_eq!(
                shell_tool.schema["properties"]["shell"]["enum"],
                json!(["bash", "dash"])
            );
        }
    }

    /// Every installed shell runs a command without reading its startup files,
    /// with the caller's environment otherwise unchanged.
    #[tokio::test]
    async fn no_shell_reads_startup_files() {
        let shells = Shells::resolve();
        let home = tempfile::tempdir().unwrap();
        let rc = home.path().join("rc");
        std::fs::write(&rc, "echo startup-file\n").unwrap();
        std::fs::create_dir_all(home.path().join(".config/fish")).unwrap();
        for name in [
            ".profile",
            ".bashrc",
            ".bash_profile",
            ".zshenv",
            ".zshrc",
            ".zprofile",
            ".kshrc",
            ".config/fish/config.fish",
        ] {
            std::fs::copy(&rc, home.path().join(name)).unwrap();
        }
        for (name, _) in &shells.0 {
            let output = shells
                .command(Some(name), "echo \"$KEPT\"; echo done")
                .unwrap()
                .env("HOME", home.path())
                .env("ZDOTDIR", home.path())
                .env("XDG_CONFIG_HOME", home.path().join(".config"))
                .env("ENV", &rc)
                .env("BASH_ENV", &rc)
                .env("KEPT", "kept")
                .output()
                .await
                .unwrap();
            let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
            assert_eq!(stdout, "kept\ndone\n", "{name}: {output:?}");
        }
    }

    /// Password prompts must fail at once where nobody answers them, in the
    /// foreground, in a background job and in a `tty` job.
    #[cfg(unix)]
    #[tokio::test]
    async fn never_waits_shell_commands_cannot_prompt() {
        use code_config::PermissionMode;
        // The session id is the shell's own pid only if it leads a session. The
        // `ps` of macOS cannot show it.
        const SESSIONS: bool = cfg!(target_os = "linux");
        const PROBE: &str = "echo \"git=$GIT_TERMINAL_PROMPT ssh=$SSH_ASKPASS_REQUIRE:$SSH_ASKPASS sudo=$SUDO_ASKPASS helper=$GIT_ASKPASS\"; \
            if [ \"$(ps -o sid= -p $$ 2>/dev/null | tr -d ' ')\" = $$ ]; then echo own-session; else echo shared-session; fi; \
            if (: </dev/tty) 2>/dev/null; then echo terminal; else echo no-terminal; fi";
        const REFUSED: &str = "git=0 ssh=force:/bin/false sudo=/bin/false helper=/bin/false\n";
        for mode in [
            PermissionMode::Yolo,
            PermissionMode::Unattended,
            PermissionMode::Manual,
            PermissionMode::Auto,
        ] {
            let (temp, store) = crate::test_support::store(json!({"permissions":{"mode":mode}}));
            let session =
                crate::Session::create(store, temp.path().to_owned(), Default::default()).unwrap();
            // Jobs need a saved session, as in a turn.
            let journal = &session.control.journal;
            journal.lock().unwrap().ensure_persisted().unwrap();
            let tools = crate::tools::ToolBox::attached(
                temp.path().to_owned(),
                Arc::new(crate::tools::YoloGate),
                &session.control,
            );
            for (extra, terminal) in [
                (json!({}), "no-terminal"),
                (json!({"yieldMs":15000}), "no-terminal"),
                (json!({"yieldMs":15000,"tty":true}), "terminal"),
            ] {
                let mut arguments = json!({"command":PROBE,"shell":"sh"});
                arguments
                    .as_object_mut()
                    .unwrap()
                    .extend(extra.as_object().unwrap().clone());
                let call = crate::schema::ToolCall {
                    id: "call-1".into(),
                    name: "shell".into(),
                    arguments,
                    complete: true,
                };
                let cancel = Default::default();
                let run = async {
                    if extra["yieldMs"].is_null() {
                        tools
                            .run_shell(&call.id, &call.arguments, &cancel, None)
                            .await
                    } else {
                        tools.interactive_shell(&call, &cancel).await
                    }
                };
                let output = tokio::time::timeout(Duration::from_secs(20), run)
                    .await
                    .expect("the command ends by itself")
                    .unwrap()
                    .replace("\\r", "")
                    .replace("\\n", "\n")
                    .replace('\r', "");
                if session.may_wait_for_person() {
                    assert!(!output.contains("helper=/bin/false"), "{mode:?}: {output}");
                    let own = output.contains("own-session");
                    assert_eq!(
                        own,
                        SESSIONS && extra["tty"] == true,
                        "{mode:?} {extra}: {output}"
                    );
                } else {
                    let session = if SESSIONS { "own" } else { "shared" };
                    let expected = format!("{REFUSED}{session}-session\n{terminal}\n");
                    assert!(output.contains(&expected), "{mode:?} {extra}: {output}");
                }
            }
            let ended = tokio::time::timeout(Duration::from_secs(20), session.shutdown()).await;
            ended.expect("shutdown is not held up").unwrap();
        }
    }

    /// zsh stands in for a shell the classifier does not know: the same command
    /// runs unreviewed in sh and needs a verdict in zsh, the list is frozen for
    /// the session, and shells outside it are refused.
    #[tokio::test]
    async fn a_session_keeps_its_shells_and_reviews_by_shell() {
        let (temp, store) =
            crate::test_support::store(json!({"permissions":{"mode":"unattended"}}));
        let frozen = json!([["sh", "/bin/sh"], ["zsh", "/bin/sh"]]);
        let session =
            crate::Session::create(store.clone(), temp.path().to_owned(), Default::default())
                .unwrap();
        let id = {
            let mut journal = session.control.journal.lock().unwrap();
            // Persisted through change_settings like every real freeze: the
            // background LSP detection appends its own envelope and must not
            // resurrect this test's in-memory pokes from stale settings.json.
            journal
                .change_settings(vec![("shells".into(), frozen.clone())], |_, _| None)
                .unwrap();
            journal.header.id.clone()
        };
        {
            let state = session.state.lock().await;
            let run = async |arguments| {
                let call = crate::schema::ToolCall {
                    id: "call-1".into(),
                    name: "shell".into(),
                    arguments,
                    complete: true,
                };
                let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
                crate::execute(&state, call, Default::default(), Default::default(), &tx).await
            };
            for arguments in [
                json!({"command":"pwd"}),
                json!({"command":"pwd","shell":"sh"}),
            ] {
                let output = run(arguments).await;
                assert!(!output.is_error, "{}", output.output);
            }
            for (shell, error) in [
                (json!("zsh"), "safety model unavailable"),
                (json!("fish"), "available shells: sh, zsh"),
                (json!(7), "shell must be a shell name"),
            ] {
                let output = run(json!({"command":"pwd","shell":shell})).await;
                assert!(
                    output.is_error && output.output.contains(error),
                    "{}",
                    output.output
                );
            }
        }
        {
            // A default PowerShell is reviewed like a named one.
            let powershell = json!([["pwsh", "/bin/sh"]]);
            session
                .control
                .journal
                .lock()
                .unwrap()
                .change_settings(vec![("shells".into(), powershell)], |_, _| None)
                .unwrap();
            let state = session.state.lock().await;
            let call = crate::schema::ToolCall {
                id: "call-2".into(),
                name: "shell".into(),
                arguments: json!({"command":"pwd"}),
                complete: true,
            };
            let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
            let output =
                crate::execute(&state, call, Default::default(), Default::default(), &tx).await;
            assert!(
                output.is_error && output.output.contains("safety model unavailable"),
                "{}",
                output.output
            );
            session
                .control
                .journal
                .lock()
                .unwrap()
                .change_settings(vec![("shells".into(), frozen.clone())], |_, _| None)
                .unwrap();
        }
        session.shutdown().await.unwrap();
        let session = crate::Session::resume(store.clone(), &id, Default::default()).unwrap();
        assert_eq!(
            serde_json::to_value(session.control.shells()).unwrap(),
            frozen
        );
        // The freeze was durable: no later background write resurrected the
        // review-only pwsh interlude into the resumed session's settings.
        let text = std::fs::read_to_string(
            store
                .directories()
                .data
                .join("sessions")
                .join(&id)
                .join("settings.json"),
        )
        .unwrap();
        assert!(!text.contains("pwsh"), "{text}");
        session.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn capture_redacted_handles_multibyte_utf8_secret_split_at_every_byte() {
        use std::pin::Pin;
        use std::task::{Context, Poll};
        use tokio::io::{AsyncRead, ReadBuf};

        struct ChunkReader {
            data: Vec<u8>,
            pos: usize,
            split: usize,
        }
        impl AsyncRead for ChunkReader {
            fn poll_read(
                mut self: Pin<&mut Self>,
                _cx: &mut Context<'_>,
                buf: &mut ReadBuf<'_>,
            ) -> Poll<std::io::Result<()>> {
                if self.pos >= self.data.len() {
                    return Poll::Ready(Ok(()));
                }
                let next_end = if self.pos < self.split {
                    self.split.min(self.data.len())
                } else {
                    self.data.len()
                };
                let take = (next_end - self.pos).min(buf.remaining());
                buf.put_slice(&self.data[self.pos..self.pos + take]);
                self.pos += take;
                Poll::Ready(Ok(()))
            }
        }

        const SECRET: &str = "éTOKEN_🚀_9f7d3a";
        let payload = format!("prefix-{SECRET}-suffix").into_bytes();
        for split in 1..payload.len() {
            let reader = ChunkReader {
                data: payload.clone(),
                pos: 0,
                split,
            };
            let redactor = SecretRedactor::new(
                std::sync::Arc::new(|s: &str| s.replace(SECRET, "[secret]")),
                std::sync::Arc::new(|s: &str, limit: usize, _pre: usize| {
                    (s[..limit].replace(SECRET, "[secret]"), limit, 0)
                }),
                std::sync::Arc::new(|| SECRET.len()),
                "[secret]",
                std::sync::Arc::new(|s| {
                    s.match_indices(SECRET)
                        .map(|(start, secret)| (start, start + secret.len()))
                        .collect()
                }),
            );
            let captured = capture_redacted(reader, redactor).await.unwrap();
            assert_eq!(
                captured, "prefix-[secret]-suffix",
                "failed when split at byte {split}"
            );
        }

        let make_merge_redactor = |needles: Vec<String>| {
            let max_len = needles.iter().map(String::len).max().unwrap_or(0);
            let n1 = needles.clone();
            let n3 = needles.clone();
            let n2 = needles;
            let merge = move |s: &str, pre_cov: usize, ns: &[String]| {
                let mut spans = Vec::new();
                if pre_cov > 0 {
                    spans.push((0, pre_cov.min(s.len())));
                }
                for n in ns {
                    let mut off = 0;
                    while let Some(p) = s[off..].find(n.as_str()) {
                        spans.push((off + p, off + p + n.len()));
                        off = off + p + 1;
                    }
                }
                spans.sort_by_key(|&(a, b)| (a, std::cmp::Reverse(b)));
                let mut merged: Vec<(usize, usize)> = Vec::new();
                for (a, b) in spans {
                    if let Some(last) = merged.last_mut()
                        && a <= last.1
                    {
                        last.1 = last.1.max(b);
                    } else {
                        merged.push((a, b));
                    }
                }
                merged
            };
            SecretRedactor::new(
                std::sync::Arc::new(move |s: &str| {
                    let merged = merge(s, 0, &n1);
                    let mut out = String::new();
                    let mut cur = 0;
                    for (a, b) in merged {
                        out.push_str(&s[cur..a]);
                        out.push_str("[secret]");
                        cur = b;
                    }
                    out.push_str(&s[cur..]);
                    out
                }),
                std::sync::Arc::new(move |s: &str, limit: usize, pre: usize| {
                    let limit = limit.min(s.len());
                    let merged = merge(s, pre, &n2);
                    let mut out = String::new();
                    let mut cur = 0;
                    for (a, b) in merged {
                        if a >= limit {
                            break;
                        }
                        if b > limit {
                            if a > 0 {
                                out.push_str(&s[cur..a]);
                                return (out, a, 0);
                            }
                            if pre == 0 {
                                out.push_str("[secret]");
                            }
                            return (out, limit, b - limit);
                        }
                        out.push_str(&s[cur..a]);
                        if !(a == 0 && pre > 0) {
                            out.push_str("[secret]");
                        }
                        cur = b;
                    }
                    out.push_str(&s[cur..limit]);
                    (out, limit, 0)
                }),
                std::sync::Arc::new(move || max_len),
                "[secret]",
                std::sync::Arc::new(move |s| merge(s, 0, &n3)),
            )
        };

        // Test 1: overlapping secrets across >8192-byte flush boundary (s1="ABCDEF", s2="F12345").
        let mut big = vec![b'x'; 16378];
        big.extend_from_slice(b"ABCDEF");
        let split_at = big.len();
        big.extend_from_slice(b"12345");
        let captured = capture_redacted(
            ChunkReader {
                data: big,
                pos: 0,
                split: split_at,
            },
            make_merge_redactor(vec!["ABCDEF".into(), "F12345".into()]),
        )
        .await
        .unwrap();
        assert!(captured.ends_with("[secret]"));
        assert!(!captured.contains("12345"));

        // Test 2: Repeating overlapping chain starting at byte 0 (`ABCDEF` + `FABCDE` * 2729 + "xxxxxxxxxx")
        let mut chain = "ABCDEF".repeat(2729).into_bytes();
        chain.extend_from_slice(b"xxxxxxxxxx");
        let captured_chain = capture_redacted(
            ChunkReader {
                data: chain,
                pos: 0,
                split: 8192,
            },
            make_merge_redactor(vec!["ABCDEF".into(), "FABCDE".into()]),
        )
        .await
        .unwrap();
        assert_eq!(captured_chain, "[secret]xxxxxxxxxx");

        // Test 3: Single > 8 KiB secret (20 KiB PEM-style secret) followed by 30 KiB plain text
        let big_sec = "S".repeat(20_000);
        let mut pem_payload = big_sec.as_bytes().to_vec();
        pem_payload.extend_from_slice(&vec![b'x'; 30_000]);
        let captured_pem = capture_redacted(
            ChunkReader {
                data: pem_payload,
                pos: 0,
                split: 8192,
            },
            make_merge_redactor(vec![big_sec]),
        )
        .await
        .unwrap();
        assert!(!captured_pem.contains('S'), "20 KiB secret tail leaked!");
        assert!(captured_pem.starts_with("[secret]xxxx"));
    }
}
