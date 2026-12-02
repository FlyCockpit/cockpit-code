//! Placeholders that stand for long write/edit arguments in the history once the call succeeded.
use crate::schema::ToolCall;
use anyhow::{Result, bail};
use regex::Regex;
use serde_json::json;
use std::{path::Path, sync::OnceLock};

/// Longer arguments are replaced.
const LIMIT: usize = 1024;

fn placeholder(key: &str, path: &Path, text: &str) -> String {
    // One line whatever the path holds, as `pattern` expects.
    let path = path.to_string_lossy().replace(char::is_control, "?");
    let (verb, now) = if key == "old_string" {
        ("replaced in", "its current text")
    } else {
        ("written to", "it")
    };
    format!(
        "[{key} {verb} {path} ({} bytes, sha256 {}); read the file to see {now}]",
        text.len(),
        crate::context::digest(text.as_bytes())
    )
}
/// The placeholders in `text`, exactly as `placeholder` generates them: text about one, with
/// a shortened hash, is none.
fn placeholders(text: &str) -> impl Iterator<Item = &str> {
    static END: OnceLock<Regex> = OnceLock::new();
    let end = END.get_or_init(|| {
        Regex::new(
            r" \([0-9]+ bytes, sha256 [0-9a-f]{64}\); read the file to see (?:it|its current text)\]",
        )
        .unwrap()
    });
    end.find_iter(text).filter_map(|end| {
        let line = &text[..end.start()];
        let line = &line[line.rfind('\n').map_or(0, |n| n + 1)..];
        // The last start: an example may precede the placeholder on its line.
        let start = [
            "[content written to ",
            "[new_string written to ",
            "[old_string replaced in ",
        ]
        .iter()
        .filter_map(|start| line.rfind(start))
        .max()?;
        Some(&text[end.start() - line.len() + start..end.end()])
    })
}
/// Replaces the long arguments of a call that changed `path`; whether there were any.
pub(crate) fn elide(call: &mut ToolCall, path: &Path) -> bool {
    let mut elided = false;
    for key in ["content", "old_string", "new_string"] {
        if let Some(value) = call.arguments.get_mut(key)
            && let Some(text) = value.as_str()
            && text.len() > LIMIT
        {
            *value = json!(placeholder(key, path, text));
            elided = true;
        }
    }
    elided
}
/// Refuses a placeholder in `text`, the argument `key`, unless `current` really holds it.
pub(super) fn refuse(key: &str, text: &str, current: &str) -> Result<()> {
    if let Some(found) = placeholders(text).find(|found| !current.contains(found)) {
        bail!(
            "{key} contains the placeholder {found}, which the history shows instead of text an earlier call already wrote. Read the file and pass its real text. To write about such a placeholder, shorten its hash."
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::{CommitBarrier, PreparedOperation, ToolBox, ToolOutput, YoloGate};
    use std::sync::Arc;

    fn call(name: &str, arguments: serde_json::Value) -> ToolCall {
        ToolCall {
            id: "call".into(),
            name: name.into(),
            arguments,
            complete: true,
        }
    }
    async fn run(tools: &ToolBox, name: &str, arguments: serde_json::Value) -> ToolOutput {
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        tools
            .execute(
                call(name, arguments),
                Default::default(),
                Arc::new(CommitBarrier::default()),
                &tx,
            )
            .await
    }

    #[test]
    fn long_arguments_become_placeholders_the_guard_knows() {
        let text = "é".repeat(600);
        let mut edit = call(
            "edit",
            json!({"path":"f","old_string":text,"new_string":"x".repeat(1024)}),
        );
        assert!(elide(&mut edit, Path::new("/w/odd\nname (1).rs")));
        assert_eq!(edit.arguments["new_string"], "x".repeat(1024));
        let old = edit.arguments["old_string"].as_str().unwrap();
        assert_eq!(
            old,
            format!(
                "[old_string replaced in /w/odd?name (1).rs (1200 bytes, sha256 {}); read the file to see its current text]",
                crate::context::digest(text.as_bytes())
            )
        );
        for key in ["content", "new_string", "old_string"] {
            let held = placeholder(key, Path::new("/w/[id].ts"), &text);
            let example =
                "[content written to <path> (N bytes, sha256 …); read the file to see it]";
            refuse(key, &format!("{example} {held}"), &held).unwrap();
            assert!(refuse(key, &format!("{example} {held}"), example).is_err());
            let error = refuse(key, &format!("a\n{held}\nb"), "").unwrap_err();
            assert!(error.to_string().contains(&held));
            refuse(key, &held, &format!("kept {held}")).unwrap();
        }
        let mut short = call("write", json!({"path":"f","content":"x"}));
        assert!(!elide(&mut short, Path::new("/w/f")));
    }

    #[test]
    fn text_about_placeholders_is_not_one() {
        for text in [
            "[content written to <path> (N bytes, sha256 …); read the file to see it]",
            "[content written to /w/f (12 bytes, sha256 0123abcd); read the file to see it]",
            "[old_string replaced in /w/f (12 bytes, sha256 …); read the file to see its current text]",
        ] {
            refuse("content", text, "").unwrap();
        }
    }

    #[tokio::test]
    async fn writes_and_edits_refuse_placeholders() {
        let dir = tempfile::tempdir().unwrap();
        let tools = ToolBox::new(dir.path().to_owned(), Arc::new(YoloGate));
        let path = dir.path().join("f");
        let held = placeholder("content", &path, "gone");
        let output = run(&tools, "write", json!({"path":"f","content":held})).await;
        assert!(output.is_error && output.output.contains("Read the file"));
        assert!(!path.exists());

        std::fs::write(&path, "a\nb\n").unwrap();
        run(&tools, "read", json!({"path":"f"})).await;
        for (key, old, new) in [
            ("new_string", "a", format!("x {held}")),
            ("old_string", held.as_str(), "x".into()),
        ] {
            let args = json!({"path":"f","old_string":old,"new_string":new});
            let output = run(&tools, "edit", args.clone()).await;
            assert!(output.is_error, "{}", output.output);
            assert!(
                output.output.contains(&format!("{key} contains")),
                "{}",
                output.output
            );
            let mut proposed = call("edit", args);
            let op = PreparedOperation::metadata(
                call(
                    "edit",
                    json!({"path":"f","old_string":"a","new_string":"c"}),
                ),
                dir.path().to_owned(),
                Some(tools.resolve_path("f").unwrap()),
            );
            assert!(ToolBox::validate_combined_edit(&op, &mut proposed, true).is_err());
        }
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "a\nb\n");

        // A file that really holds the text can still be edited and rewritten.
        std::fs::write(&path, format!("a {held}\nb\n")).unwrap();
        run(&tools, "read", json!({"path":"f"})).await;
        let args = json!({"path":"f","content":format!("c {held}\n")});
        assert!(!run(&tools, "write", args).await.is_error);
        let args = json!({"path":"f","old_string":held,"new_string":"d"});
        assert!(!run(&tools, "edit", args).await.is_error);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "c d\n");
    }
}
