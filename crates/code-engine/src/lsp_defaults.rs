//! Session-start resolution shared by navigation, post-write diagnostics and CLI advice.
use crate::tools::ignore_files;
use code_config::lsp::{LspConfig, LspServer};
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, path::Path};
use tokio_util::sync::CancellationToken;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct DefaultServer {
    #[serde(flatten)]
    server: LspServer,
    #[serde(default)]
    alternatives: Vec<String>,
    install: String,
}
#[derive(Debug, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Detection {
    pub servers: BTreeMap<String, LspServer>,
    pub hints: Vec<String>,
    pub scan_truncated: bool,
}

/// Candidate servers from [`stage_one`], waiting for the tree walk.
#[derive(Clone)]
pub struct Partial {
    candidates: BTreeMap<String, LspServer>,
    hints: Vec<String>,
}
#[cfg(unix)]
fn executable(command: &str) -> bool {
    use std::os::unix::fs::PermissionsExt;
    let check = |p: &Path| {
        p.metadata()
            .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
    };
    if command.contains('/') {
        return check(Path::new(command));
    }
    std::env::var_os("PATH")
        .is_some_and(|paths| std::env::split_paths(&paths).any(|p| check(&p.join(command))))
}
#[cfg(windows)]
fn executable(command: &str) -> bool {
    let path = Path::new(command);
    let exists = |path: &Path| {
        if path
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("exe"))
        {
            path.is_file()
        } else {
            let mut name = path.as_os_str().to_owned();
            name.push(".exe");
            Path::new(&name).is_file()
        }
    };
    if path.components().count() > 1 {
        return exists(path);
    }
    std::env::var_os("PATH")
        .is_some_and(|paths| std::env::split_paths(&paths).any(|dir| exists(&dir.join(path))))
}
fn matches(server: &LspServer, path: &Path) -> bool {
    server.file_globs.iter().any(|pattern| {
        globset::Glob::new(pattern).is_ok_and(|g| {
            let matcher = g.compile_matcher();
            matcher.is_match(path)
                || path
                    .file_name()
                    .is_some_and(|n| matcher.is_match(Path::new(n)))
        })
    })
}
/// Never downloads or starts a server. Only executable binaries and observed project languages qualify.
pub fn resolve(config: &LspConfig, cwd: &Path) -> Detection {
    match stage_one(config) {
        Some(partial) => finish(partial, cwd, &CancellationToken::new()),
        None => Detection::default(),
    }
}

/// Everything except the tree walk: candidate servers patched with `config`.
/// Returns `None` when no configured candidate can ever match a project file
/// (only globs add servers), so the walk is not needed.
pub fn stage_one(config: &LspConfig) -> Option<Partial> {
    let defaults: BTreeMap<String, DefaultServer> =
        serde_json::from_str(include_str!("builtin/lsp-defaults.json"))
            .expect("builtin LSP defaults");
    let mut candidates = BTreeMap::new();
    let hints = Vec::new();
    for (id, default) in &defaults {
        let mut server = default.server.clone();
        if !executable(&server.command)
            && let Some(command) = default.alternatives.iter().find(|c| executable(c))
        {
            server.command.clone_from(command);
        }
        candidates.insert(id.clone(), server);
    }
    for (id, patch) in &config.servers {
        if patch.enabled == Some(false) {
            candidates.remove(id);
            continue;
        }
        let server = candidates
            .entry(id.clone())
            .or_insert_with(LspServer::default);
        if let Some(v) = &patch.command {
            server.command.clone_from(v);
        }
        if let Some(v) = &patch.args {
            server.args.clone_from(v);
        }
        if let Some(v) = &patch.file_globs {
            server.file_globs.clone_from(v);
        }
        if let Some(v) = &patch.root_markers {
            server.root_markers.clone_from(v);
        }
    }
    let empty = candidates
        .values()
        .all(|server| server.file_globs.is_empty());
    if empty {
        // With no globs to match, the walk cannot add a server.
        return None;
    }
    Some(Partial { candidates, hints })
}

fn install_hint(id: &str) -> String {
    let defaults: BTreeMap<String, DefaultServer> =
        serde_json::from_str(include_str!("builtin/lsp-defaults.json"))
            .expect("builtin LSP defaults");
    defaults
        .get(id)
        .map(|d| d.install.as_str())
        .unwrap_or("Install the configured language server and put its command on PATH")
        .to_string()
}
#[cfg(test)]
type TestHook = std::sync::Arc<dyn Fn(&CancellationToken) + Send + Sync>;

#[cfg(test)]
fn test_hooks() -> &'static std::sync::Mutex<std::collections::HashMap<std::path::PathBuf, TestHook>>
{
    static HOOKS: std::sync::OnceLock<
        std::sync::Mutex<std::collections::HashMap<std::path::PathBuf, TestHook>>,
    > = std::sync::OnceLock::new();
    HOOKS.get_or_init(Default::default)
}

#[cfg(test)]
pub(crate) struct TestHookGuard(std::path::PathBuf);

#[cfg(test)]
impl Drop for TestHookGuard {
    fn drop(&mut self) {
        test_hooks().lock().unwrap().remove(&self.0);
    }
}

#[cfg(test)]
pub(crate) fn install_test_hook(
    cwd: &Path,
    hook: impl Fn(&CancellationToken) + Send + Sync + 'static,
) -> TestHookGuard {
    let key = std::fs::canonicalize(cwd).unwrap_or_else(|_| cwd.to_path_buf());
    test_hooks()
        .lock()
        .unwrap()
        .insert(key.clone(), std::sync::Arc::new(hook));
    TestHookGuard(key)
}

#[cfg(test)]
fn run_test_hook(cwd: &Path, cancel: &CancellationToken) {
    let key = std::fs::canonicalize(cwd).unwrap_or_else(|_| cwd.to_path_buf());
    let hook = test_hooks().lock().unwrap().get(&key).cloned();
    if let Some(hook) = hook {
        hook(cancel);
    }
}

/// Walks the working tree once to see which languages are present.
/// Stops promptly and returns an empty [`Detection`] when `cancel` is triggered.
pub fn finish(partial: Partial, cwd: &Path, cancel: &CancellationToken) -> Detection {
    if cancel.is_cancelled() {
        return Detection::default();
    }
    #[cfg(test)]
    {
        run_test_hook(cwd, cancel);
        if cancel.is_cancelled() {
            return Detection::default();
        }
    }
    let Partial {
        candidates,
        mut hints,
        ..
    } = partial;
    let mut observed = std::collections::BTreeSet::new();
    let mut count = 0;
    let mut scan_truncated = false;
    #[cfg(unix)]
    let mut walk = {
        let mut walk = ignore::WalkBuilder::new(cwd);
        walk.hidden(false).follow_links(false);
        ignore_files::walk(walk, cwd, ignore_files::STALL, cancel)
    };
    #[cfg(windows)]
    let mut walk = ignore_files::walk_local(cwd, ignore_files::STALL, cancel, false, None);
    for entry in walk.iter_mut().flatten().flatten() {
        if cancel.is_cancelled() {
            return Detection::default();
        }
        count += 1;
        if count > 100_000 {
            scan_truncated = true;
            break;
        }
        if !entry.file_type().is_some_and(|t| t.is_file()) {
            continue;
        }
        let path = entry.path().strip_prefix(cwd).unwrap_or(entry.path());
        for (id, server) in &candidates {
            if !observed.contains(id) && matches(server, path) {
                observed.insert(id.clone());
            }
        }
    }
    if cancel.is_cancelled() {
        return Detection::default();
    }
    scan_truncated |= walk.map_or(true, |walk| !walk.skipped().is_empty());
    let mut servers = BTreeMap::new();
    for (id, server) in candidates {
        if cancel.is_cancelled() {
            return Detection::default();
        }
        if !observed.contains(&id) {
            continue;
        }
        if executable(&server.command) {
            servers.insert(id, server);
        } else {
            let install = install_hint(&id);
            hints.push(format!("{id}: {} unavailable. {install}", server.command));
        }
    }
    Detection {
        servers,
        hints,
        scan_truncated,
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use ignore_files::tests::{blocking_tree, in_time};

    fn config_with(servers: &str) -> LspConfig {
        serde_json::from_str::<LspConfig>(servers).expect("lsp config")
    }

    fn test_exe() -> String {
        std::env::current_exe()
            .unwrap()
            .to_str()
            .expect("utf-8 test binary path")
            .to_owned()
    }

    #[test]
    fn stage_one_without_globs_needs_no_walk() {
        // Every builtin candidate disabled: no candidate carries file globs,
        // so no tree walk can ever add a server.
        let defaults: BTreeMap<String, serde_json::Value> =
            serde_json::from_str(include_str!("builtin/lsp-defaults.json")).expect("defaults");
        let mut disabled = serde_json::Map::new();
        for id in defaults.keys() {
            disabled.insert(id.clone(), serde_json::json!({"enabled": false}));
        }
        let config: LspConfig =
            serde_json::from_value(serde_json::Value::Object(disabled)).expect("lsp config");
        assert!(stage_one(&config).is_none());
        let detection = resolve(&config, std::path::Path::new("/"));
        assert!(detection.servers.is_empty());
        assert!(detection.hints.is_empty());
        assert!(!detection.scan_truncated);
    }

    #[test]
    fn stage_one_with_globs_defers_only_the_walk() {
        let config: LspConfig = serde_json::from_value(serde_json::json!({
            "demo": {"command": test_exe(), "fileGlobs": ["*.demo"], "rootMarkers": []}
        }))
        .expect("lsp config");
        let partial = stage_one(&config).expect("walk needed");
        // The candidate survives the split and the walk still finds it.
        let temp = tempfile::tempdir().unwrap();
        std::fs::write(temp.path().join("sample.demo"), "x").unwrap();
        let detection = finish(partial, temp.path(), &CancellationToken::new());
        assert_eq!(detection.servers.len(), 1);
        assert!(detection.servers.contains_key("demo"));
        assert!(detection.hints.is_empty());
    }

    #[test]
    fn finish_aborts_immediately_when_cancelled() {
        let config: LspConfig = serde_json::from_value(serde_json::json!({
            "demo": {"command": test_exe(), "fileGlobs": ["*.demo"], "rootMarkers": []}
        }))
        .expect("lsp config");
        let partial = stage_one(&config).expect("walk needed");
        let temp = tempfile::tempdir().unwrap();
        std::fs::write(temp.path().join("sample.demo"), "x").unwrap();
        let cancel = CancellationToken::new();
        cancel.cancel();
        let detection = finish(partial, temp.path(), &cancel);
        assert!(detection.servers.is_empty());
        assert!(detection.hints.is_empty());
    }

    #[test]
    fn a_missing_language_server_becomes_a_hint() {
        let config = config_with(
            r#"{"demo":{"command":"/nonexistent-ls-xyz","fileGlobs":["*.demo"],"rootMarkers":[]}}"#,
        );
        let partial = stage_one(&config).expect("walk needed");
        let temp = tempfile::tempdir().unwrap();
        std::fs::write(temp.path().join("sample.demo"), "x").unwrap();
        let detection = finish(partial, temp.path(), &CancellationToken::new());
        assert!(detection.servers.is_empty());
        assert_eq!(detection.hints.len(), 1);
        assert!(detection.hints[0].starts_with("demo: /nonexistent-ls-xyz unavailable."));
    }

    #[test]
    fn an_ignore_file_that_blocks_cannot_hang_the_detection() {
        let temp = blocking_tree();
        in_time("the detection", move || {
            let found = resolve(&LspConfig::default(), temp.path());
            assert!(found.scan_truncated);
        });
    }

    #[test]
    fn a_user_override_keeps_the_builtin_globs_so_the_walk_is_needed() {
        // Patching a builtin's command does not clear its file globs: the
        // split must still hand the candidates to the tree walk.
        let config: LspConfig = serde_json::from_value(serde_json::json!({
            "demo": {"command": test_exe()}
        }))
        .expect("lsp config");
        let partial = stage_one(&config).expect("walk needed");
        assert!(!partial.candidates.is_empty());
        // An empty tree observes nothing, so nothing qualifies.
        let temp = tempfile::tempdir().unwrap();
        let detection = finish(partial, temp.path(), &CancellationToken::new());
        assert!(detection.servers.is_empty());
        assert!(detection.hints.is_empty());
        assert!(!detection.scan_truncated);
    }
}
