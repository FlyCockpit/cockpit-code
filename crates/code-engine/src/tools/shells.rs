//! Shells the shell tool can run a command in, resolved once per session.
use super::ToolDefinition;
use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::{
    ffi::OsStr,
    os::unix::ffi::OsStrExt,
    path::{Path, PathBuf},
};
use tokio::process::Command;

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
fn executable(path: &Path) -> bool {
    path.is_file()
        && std::ffi::CString::new(path.as_os_str().as_bytes())
            .is_ok_and(|path| unsafe { libc::access(path.as_ptr(), libc::X_OK) } == 0)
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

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
            journal.settings.shells = Some(serde_json::from_value(frozen.clone()).unwrap());
            journal.ensure_persisted().unwrap();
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
            session.control.journal.lock().unwrap().settings.shells =
                Some(serde_json::from_value(powershell).unwrap());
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
            session.control.journal.lock().unwrap().settings.shells =
                Some(serde_json::from_value(frozen.clone()).unwrap());
        }
        session.shutdown().await.unwrap();
        let session = crate::Session::resume(store, &id, Default::default()).unwrap();
        assert_eq!(
            serde_json::to_value(session.control.shells()).unwrap(),
            frozen
        );
        session.shutdown().await.unwrap();
    }
}
