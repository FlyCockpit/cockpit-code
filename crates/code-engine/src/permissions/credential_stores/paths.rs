//! The one credential rule every tool shares: an operation on a
//! credential-shaped path is never allowed silently or for the session.
use super::super::{classify, path_candidates};
use crate::sensitive_paths::{credential_file, credential_path};
use crate::tools::PreparedOperation;
use serde_json::Value;
use std::path::{Path, PathBuf};

/// Whether `op` reads or writes a credential-shaped path: its resolved
/// target (symlinks followed, so every spelling of one file agrees) or a
/// path it names in text another program interprets: the words of a shell
/// command or of input sent to a shell job, and path-looking string
/// arguments of an MCP tool. Text a program builds into a path while it
/// runs stays unseen; those operations are gated anyway.
pub(crate) fn credential_operation(op: &PreparedOperation) -> bool {
    credential_operation_in_job(op, None)
}

/// [`credential_operation`], taking a background job's tracked working
/// directory into account for `jobs` input.
pub(crate) fn credential_operation_in_job(
    op: &PreparedOperation,
    job_context: Option<(PathBuf, bool, bool)>,
) -> bool {
    if op.target.as_deref().is_some_and(credential_path) {
        return true;
    }
    if op.target.is_some() && op.named().is_some_and(|p| credential_file(&p)) {
        return true;
    }
    // The spelling asked for (decoded and with any intermediate symlink hops)
    // counts too: `read .env` where `.env` links to an ordinary file,
    // `task {cwd: ".ssh"}`, or `alias -> .aws -> ordinary`.
    let requested = &op.requested.arguments;
    let op_resolver = crate::paths::Resolver::new(op.cwd.clone());
    let path_keys: &[&str] = if op.call.name == "context_pack" && op.target.is_some() {
        &["path", "file", "outPath", "cwd", "target"]
    } else {
        &["path", "file", "outPath", "cwd"]
    };
    if path_keys.iter().any(|key| {
        requested[*key].as_str().is_some_and(|raw| {
            credential_file(&op.cwd.join(raw))
                || op_resolver
                    .named(raw)
                    .is_ok_and(|named| credential_file(&named))
        })
    }) {
        return true;
    }
    let job_cwd = job_context.map(|(cwd, _, _)| cwd);
    if job_cwd.as_deref().is_some_and(credential_file) {
        return true;
    }
    let base_cwd = job_cwd.unwrap_or_else(|| op.effective_cwd().to_path_buf());
    let resolver = crate::paths::Resolver::new(base_cwd.clone());
    let names = |word: &str| {
        credential_path(Path::new(word))
            || credential_file(&base_cwd.join(word))
            || resolver
                .resolve_literal(word)
                .is_ok_and(|path| credential_path(&path))
    };
    let shell_tokens = |text: &str| {
        let mut words = classify::path_words(text);
        // Also inspect raw tokens split on shell delimiters so nested
        // interpreter strings (`bash -c 'cat .env'`) and bash-only syntax
        // still expose named credential paths.
        words.extend(
            text.split(|c: char| {
                c.is_whitespace()
                    || matches!(
                        c,
                        '\'' | '"' | ';' | '|' | '&' | '(' | ')' | '<' | '>' | '`'
                    )
            })
            .filter(|part| !part.is_empty())
            .map(str::to_owned),
        );
        words
            .iter()
            .flat_map(|word| {
                word.split(|c: char| {
                    c.is_whitespace()
                        || matches!(
                            c,
                            '\'' | '"' | ';' | '|' | '&' | '(' | ')' | '<' | '>' | '`'
                        )
                })
                .filter(|part| !part.is_empty())
            })
            .flat_map(path_candidates)
            .any(&names)
    };
    let args = &op.call.arguments;
    match op.call.name.as_str() {
        "shell" => op.command.as_deref().is_some_and(shell_tokens),
        "jobs" if args["action"] == "input" => args["chars"].as_str().is_some_and(shell_tokens),
        "mcp" => {
            let mut strings = Vec::new();
            collect_strings(None, &args["arguments"], &mut strings);
            // A word that names an existing file counts however it is
            // spelled (a symlink too). Otherwise a credential-shaped word
            // counts unless it is an application name given to a browser
            // selector (`"browser": "chrome"`; not `browserPath`, never an
            // object key). Longer than PATH_MAX names no file.
            strings
                .into_iter()
                .filter(|(_, text)| text.len() <= 4096)
                .any(|(key, text)| {
                    let selector = key.is_some_and(|k| {
                        [
                            "browser",
                            "browsername",
                            "browser_name",
                            "browsertype",
                            "browser_type",
                        ]
                        .contains(&k.to_ascii_lowercase().as_str())
                    }) && ["chrome", "chromium", "firefox"]
                        .contains(&text.to_ascii_lowercase().as_str());
                    (!selector && names(text))
                        || resolver.resolve(text).is_ok_and(|path| {
                            credential_path(&path) && (!selector || path.exists())
                        })
                })
        }
        _ => false,
    }
}

/// Every string in `value` with the object key it sits under; object keys
/// count as strings too (`{"files": {".env": "..."}}`).
fn collect_strings<'a>(
    key: Option<&'a str>,
    value: &'a Value,
    out: &mut Vec<(Option<&'a str>, &'a str)>,
) {
    match value {
        Value::String(text) => out.push((key, text)),
        Value::Array(items) => items
            .iter()
            .for_each(|item| collect_strings(key, item, out)),
        Value::Object(map) => map.iter().for_each(|(name, item)| {
            out.push((None, name));
            collect_strings(Some(name), item, out);
        }),
        _ => {}
    }
}
