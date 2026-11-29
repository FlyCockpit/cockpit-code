//! The one credential rule every tool shares: an operation on a
//! credential-shaped path is never allowed silently or for the session.
use super::{classify, path_candidates};
use crate::paths::credential_path;
use crate::tools::PreparedOperation;
use serde_json::Value;
use std::path::Path;

/// Whether `op` reads or writes a credential-shaped path: its resolved
/// target (symlinks followed, so every spelling of one file agrees) or a
/// path it names in text another program interprets: the words of a shell
/// command or of input sent to a shell job, and path-looking string
/// arguments of an MCP tool. Text a program builds into a path while it
/// runs stays unseen; those operations are gated anyway.
pub(crate) fn credential_operation(op: &PreparedOperation) -> bool {
    if op.target.as_deref().is_some_and(credential_path) {
        return true;
    }
    // The spelling asked for counts too: `read .env` where `.env` links to
    // an ordinary file is the same request as `cat .env`.
    let requested = &op.requested.arguments;
    if ["path", "file"].iter().any(|key| {
        requested[*key]
            .as_str()
            .is_some_and(|raw| credential_path(&op.cwd.join(raw)))
    }) {
        return true;
    }
    let resolver = crate::paths::Resolver::new(op.effective_cwd().to_path_buf());
    let names = |word: &str| {
        credential_path(Path::new(word))
            || resolver
                .resolve_literal(word)
                .is_ok_and(|path| credential_path(&path))
    };
    let shell = |text: &str| {
        classify::path_words(text)
            .iter()
            .flat_map(|word| path_candidates(word))
            .any(&names)
    };
    let args = &op.call.arguments;
    match op.call.name.as_str() {
        "bash" => op.command.as_deref().is_some_and(shell),
        "jobs" if args["action"] == "input" => args["chars"].as_str().is_some_and(shell),
        "mcp" => {
            let mut strings = Vec::new();
            collect_strings(None, &args["arguments"], &mut strings);
            // A word that names an existing file counts however it is
            // spelled (a symlink too). Otherwise a credential-shaped word
            // counts unless it is an application name given to a browser
            // selector (`"browser": "chrome"`; not `browserPath`, never an
            // object key). Longer than PATH_MAX names no
            // file.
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
