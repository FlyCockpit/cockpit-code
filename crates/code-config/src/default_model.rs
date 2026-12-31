//! Writes the default models into config.json, leaving every other byte as it is.
use super::*;
#[cfg(unix)]
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, fchown};
#[cfg(unix)]
use std::sync::atomic::{AtomicU64, Ordering};
use std::{
    io::{Read, Write},
    ops::Range,
};

#[cfg(unix)]
type Original = fs::Metadata;
#[cfg(windows)]
use crate::windows_acl::Destination;

impl Directories {
    /// Set `defaultModel` in the config.json this configuration is read from,
    /// creating it if there is none. Atomic; an unreadable, invalid or
    /// read-only file is an error and stays untouched.
    pub fn set_default_model(&self, id: &str) -> Result<()> {
        self.rewrite(|text| Some(with_member(text, "defaultModel", &id.into())))
    }
    /// Set `permissions.autoModel`, the same way.
    pub fn set_default_safety_model(&self, id: &str) -> Result<()> {
        self.rewrite(|text| with_auto_model(text, id))
    }
    /// Set `harnesses.enabled` atomically, preserving the file's access
    /// policy and validating the candidate config before writing.
    /// Set `toolView` atomically, validating the candidate config.
    pub fn set_tool_view(&self, view: &ToolView) -> Result<()> {
        let value = view.as_str().to_string();
        self.rewrite_json(|obj| {
            obj.insert("toolView".into(), value.clone().into());
            Ok(())
        })
    }
    pub fn set_harnesses_enabled(&self, enabled: bool) -> Result<()> {
        self.rewrite_json(|obj| {
            let harnesses = obj
                .entry("harnesses")
                .or_insert_with(|| serde_json::json!({}));
            let h_obj = harnesses
                .as_object_mut()
                .ok_or_else(|| "harnesses is not an object".to_owned())?;
            h_obj.insert("enabled".into(), serde_json::json!(enabled));
            Ok(())
        })
    }
    /// Set `harnesses.<name>.enabled` atomically, preserving the file's access
    /// policy and validating the candidate config before writing.
    pub fn set_harness_enabled(&self, name: &str, enabled: bool) -> Result<()> {
        let key = name.trim().to_ascii_lowercase();
        self.rewrite_json(|obj| {
            let harnesses = obj
                .entry("harnesses")
                .or_insert_with(|| serde_json::json!({}));
            let h_obj = harnesses
                .as_object_mut()
                .ok_or_else(|| "harnesses is not an object".to_owned())?;
            let entry = h_obj.entry(key).or_insert_with(|| serde_json::json!({}));
            let e_obj = entry
                .as_object_mut()
                .ok_or_else(|| "harness entry is not an object".to_owned())?;
            e_obj.insert("enabled".into(), serde_json::json!(enabled));
            Ok(())
        })
    }
    /// Set or replace `harnesses.<name>` atomically, preserving the file's access
    /// policy and validating the complete candidate config before writing.
    pub fn set_harness_override(&self, name: &str, override_cfg: &HarnessOverride) -> Result<()> {
        let key = name.trim().to_ascii_lowercase();
        let serialized = serde_json::to_value(override_cfg)
            .map_err(|e| ConfigError::Invalid(format!("serialize harness entry: {e}")))?;
        self.rewrite_json(|obj| {
            let harnesses = obj
                .entry("harnesses")
                .or_insert_with(|| serde_json::json!({}));
            let h_obj = harnesses
                .as_object_mut()
                .ok_or_else(|| "harnesses is not an object".to_owned())?;
            h_obj.insert(key, serialized);
            Ok(())
        })
    }
    fn rewrite_json(
        &self,
        mutate: impl FnOnce(
            &mut serde_json::Map<String, serde_json::Value>,
        ) -> std::result::Result<(), String>,
    ) -> Result<()> {
        self.rewrite_checked(|text| {
            let mut val: serde_json::Value = serde_json::from_str(text)
                .map_err(|e| format!("invalid JSON/schema ({:?})", e.classify()))?;
            let obj = val
                .as_object_mut()
                .ok_or_else(|| "config.json root must be a JSON object".to_owned())?;
            mutate(obj)?;
            let mut out = serde_json::to_string_pretty(&val)
                .map_err(|e| format!("serialize config.json: {e}"))?;
            out.push('\n');
            Ok(out)
        })
    }
    fn rewrite(&self, change: impl FnOnce(&str) -> Option<String>) -> Result<()> {
        self.rewrite_checked(|text| {
            change(text).ok_or_else(|| "permissions is not an object".to_owned())
        })
    }
    fn rewrite_checked(
        &self,
        change: impl FnOnce(&str) -> std::result::Result<String, String>,
    ) -> Result<()> {
        let path = self.config.join("config.json");
        let failed = |e: std::io::Error| file_error(&path, e);
        #[cfg(unix)]
        {
            // The whole configuration has to load, with its prompt files.
            load(&self.config)?;
            // Write through a symlink instead of replacing it.
            let target = fs::canonicalize(&path).unwrap_or_else(|_| path.clone());
            let old = match fs::OpenOptions::new().read(true).write(true).open(&target) {
                Ok(mut file) => {
                    let meta = file.metadata().map_err(failed)?;
                    if meta.permissions().readonly() {
                        return Err(file_error(&path, "the file is read-only"));
                    }
                    let mut text = String::new();
                    file.read_to_string(&mut text).map_err(failed)?;
                    Some((text, meta))
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound && !path.is_symlink() => None,
                Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => {
                    return Err(file_error(&path, "the file is read-only"));
                }
                Err(e) => return Err(failed(e)),
            };
            let text = checked_change(&path, old.as_ref().map(|(text, _)| text.as_str()), change)?;
            replace(&target, &text, old.map(|(_, meta)| meta)).map_err(failed)
        }
        #[cfg(windows)]
        {
            let destination = Destination::new(&path, true).map_err(failed)?;
            let original = destination.capture(true).map_err(|e| {
                if e.kind() == std::io::ErrorKind::PermissionDenied {
                    file_error(&path, "the file is read-only")
                } else {
                    failed(e)
                }
            })?;
            load(&self.config)?;
            let mut old = String::new();
            if let Some(original) = &original {
                original.file().read_to_string(&mut old).map_err(failed)?;
            }
            let text = checked_change(&path, original.as_ref().map(|_| old.as_str()), change)?;
            let staged = destination.stage(original, None).map_err(failed)?;
            staged
                .as_file()
                .write_all(text.as_bytes())
                .map_err(failed)?;
            staged.publish().map_err(failed)
        }
    }
}

fn checked_change(
    path: &Path,
    old: Option<&str>,
    change: impl FnOnce(&str) -> std::result::Result<String, String>,
) -> Result<String> {
    if let Some(text) = old {
        let invalid = |e: serde_json::Error| {
            file_error(path, format!("invalid JSON/schema ({:?})", e.classify()))
        };
        // A derived struct also accepts an array.
        serde_json::from_str::<serde_json::Map<_, _>>(text).map_err(invalid)?;
        let config: Config = serde_json::from_str(text).map_err(invalid)?;
        config.validate().map_err(|e| file_error(path, e))?;
    }
    let text = change(old.unwrap_or("{}\n")).map_err(|msg| file_error(path, msg))?;
    let candidate: Config = serde_json::from_str(&text)
        .map_err(|e| file_error(path, format!("invalid candidate config: {e}")))?;
    candidate.validate().map_err(|e| file_error(path, e))?;
    Ok(text)
}

/// Replace `target` atomically, keeping the owner, group and mode of `old`.
#[cfg(unix)]
fn replace(target: &Path, text: &str, old: Option<Original>) -> std::io::Result<()> {
    if let Some(dir) = target.parent() {
        fs::create_dir_all(dir)?;
    }
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let tmp = target.with_extension(format!(
        "{}-{}.tmp",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    if old.is_some() {
        options.mode(0o600);
    }
    let mut file = options.open(&tmp)?;
    let written = (|| {
        if let Some(old) = old {
            let new = file.metadata()?;
            if (new.uid(), new.gid()) != (old.uid(), old.gid()) {
                fchown(&file, Some(old.uid()), Some(old.gid()))?;
            }
            file.set_permissions(old.permissions())?;
        }
        file.write_all(text.as_bytes())?;
        file.sync_all()?;
        fs::rename(&tmp, target)
    })();
    if written.is_err() {
        let _ = fs::remove_file(tmp);
    }
    written
}

/// `text`, a valid configuration, with its `permissions.autoModel` set to
/// `id`; None if `permissions` is not an object (the schema accepts an array).
fn with_auto_model(text: &str, id: &str) -> Option<String> {
    Some(match top_level_value(text, "permissions") {
        Some(at) if !text[at.clone()].starts_with('{') => return None,
        Some(at) => {
            let permissions = with_member(&text[at.clone()], "autoModel", &id.into());
            format!("{}{permissions}{}", &text[..at.start], &text[at.end..])
        }
        None => with_member(text, "permissions", &serde_json::json!({"autoModel": id})),
    })
}

/// `text`, a valid JSON object, with its member `key` set to `new`.
fn with_member(text: &str, key: &str, new: &serde_json::Value) -> String {
    if let Some(value) = top_level_value(text, key) {
        return format!("{}{new}{}", &text[..value.start], &text[value.end..]);
    }
    let open = text.find('{').map_or(0, |at| at + 1);
    let (head, rest) = text.split_at(open);
    let members = rest.trim_start();
    if members.starts_with('}') {
        return format!("{head}\n  \"{key}\": {new}\n{members}");
    }
    // A new first member, spaced like the old one.
    let space = &rest[..rest.len() - members.len()];
    let after = if space.is_empty() { " " } else { "" };
    format!("{head}{space}\"{key}\": {new},{after}{rest}")
}

/// Where the value of `key` is in `text`, a valid JSON object.
fn top_level_value(text: &str, key: &str) -> Option<Range<usize>> {
    let bytes = text.as_bytes();
    let (mut at, mut depth) = (0, 0);
    // The member being read: where its key starts, and its value if it is `key`'s.
    let (mut name, mut value) = (None, None);
    while at < bytes.len() {
        match bytes[at] {
            b'"' => {
                let start = at;
                at += 1;
                while bytes[at] != b'"' {
                    at += if bytes[at] == b'\\' { 2 } else { 1 };
                }
                if depth == 1 && name.is_none() {
                    name = Some(&text[start..=at]);
                }
            }
            b':' if depth == 1 && value.is_none() => {
                let wanted = name
                    .and_then(|name| serde_json::from_str::<String>(name).ok())
                    .is_some_and(|name| name == key);
                value = wanted.then_some(at + 1);
            }
            b',' | b'}' if depth == 1 => {
                if let Some(start) = value {
                    let raw = &text[start..at];
                    let from = start + (raw.len() - raw.trim_start().len());
                    return Some(from..start + raw.trim_end().len());
                }
                name = None;
                depth -= usize::from(bytes[at] == b'}');
            }
            b'{' | b'[' => depth += 1,
            b'}' | b']' => depth -= 1,
            _ => {}
        }
        at += 1;
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;

    struct Temp(Directories);
    impl Temp {
        fn new(name: &str) -> Self {
            let dir = env::temp_dir().join(format!("cockpit-code-{name}-{}", std::process::id()));
            let _ = fs::remove_dir_all(&dir);
            Self(Directories {
                config: dir.clone(),
                data: dir.clone(),
                cache: dir,
            })
        }
        fn file(&self) -> PathBuf {
            self.0.config.join("config.json")
        }
        fn with(self, text: &str) -> Self {
            fs::create_dir_all(&self.0.config).unwrap();
            fs::write(self.file(), text).unwrap();
            self
        }
        fn read(&self) -> String {
            fs::read_to_string(self.file()).unwrap()
        }
    }
    impl Drop for Temp {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0.config);
        }
    }

    #[test]
    fn only_the_default_model_changes() {
        for (before, after) in [
            (" {\t}\r\n", " {\n  \"defaultModel\": \"p/m\"\n}\r\n"),
            (
                "{\n    \"vim\": true,\n    \"x\": 1.50\n}\n",
                "{\n    \"defaultModel\": \"p/m\",\n    \"vim\": true,\n    \"x\": 1.50\n}\n",
            ),
            (r#"{"vim":true}"#, r#"{"defaultModel": "p/m", "vim":true}"#),
            (
                "{ \"a\": {\"defaultModel\": \"q\"}, \"b\": \"\\\"defaultModel\\\": 1,\", \"defaultModel\" : null , \"z\": [1, {\"k\": 2}] }",
                "{ \"a\": {\"defaultModel\": \"q\"}, \"b\": \"\\\"defaultModel\\\": 1,\", \"defaultModel\" : \"p/m\" , \"z\": [1, {\"k\": 2}] }",
            ),
            (
                "{\"a\":\"defaultModel\",\"default\\u004dodel\":\"old/{é}\"}",
                "{\"a\":\"defaultModel\",\"default\\u004dodel\":\"p/m\"}",
            ),
        ] {
            assert_eq!(with_member(before, "defaultModel", &"p/m".into()), after);
        }
    }

    #[test]
    fn only_the_default_safety_model_changes() {
        for (before, after) in [
            ("{}", "{\n  \"permissions\": {\"autoModel\":\"p/m\"}\n}"),
            (
                r#"{"permissions":{"mode":"auto"}, "vim":true}"#,
                r#"{"permissions":{"autoModel": "p/m", "mode":"auto"}, "vim":true}"#,
            ),
            (
                r#"{"autoModel":1, "permissions": {"autoModel" : "q/n", "mode":"auto"}}"#,
                r#"{"autoModel":1, "permissions": {"autoModel" : "p/m", "mode":"auto"}}"#,
            ),
        ] {
            assert_eq!(with_auto_model(before, "p/m").unwrap(), after);
        }
        let array = Temp::new("default-array").with(r#"{"permissions":[]}"#);
        array.0.set_default_safety_model("p/m").unwrap_err();
        assert_eq!(array.read(), r#"{"permissions":[]}"#);
        let temp = Temp::new("default-safety").with(r#"{"permissions":{"mode":"auto"}}"#);
        temp.0.set_default_safety_model("p/m").unwrap();
        let store = ConfigStore::load(temp.0.clone()).unwrap();
        let permissions = &store.config().permissions;
        assert_eq!(permissions.auto_model.as_deref(), Some("p/m"));
        assert_eq!(permissions.mode, PermissionMode::Auto);
    }

    #[test]
    fn the_file_is_created_replaced_and_read_back() {
        let temp = Temp::new("default-create");
        temp.0.set_default_model("p/m").unwrap();
        #[cfg(unix)]
        fs::set_permissions(temp.file(), fs::Permissions::from_mode(0o600)).unwrap();
        temp.0.set_default_model("p/\"n").unwrap();
        assert_eq!(temp.read(), "{\n  \"defaultModel\": \"p/\\\"n\"\n}\n");
        #[cfg(unix)]
        {
            let mode = fs::metadata(temp.file()).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        assert_eq!(fs::read_dir(&temp.0.config).unwrap().count(), 1);
        let store = ConfigStore::load(temp.0.clone()).unwrap();
        assert_eq!(store.config().default_model.as_deref(), Some("p/\"n"));
    }

    #[cfg(unix)]
    #[test]
    fn a_symlinked_file_stays_a_symlink() {
        let temp = Temp::new("default-link").with("{}");
        let real = temp.0.config.join("real.json");
        fs::rename(temp.file(), &real).unwrap();
        std::os::unix::fs::symlink(&real, temp.file()).unwrap();
        temp.0.set_default_model("p/m").unwrap();
        assert!(temp.file().is_symlink());
        assert!(fs::read_to_string(real).unwrap().contains("p/m"));
    }

    #[test]
    fn an_invalid_or_read_only_file_is_left_alone() {
        for text in [
            "{ nope",
            "[]",
            r#"{"lsp":{"afterWriteMs":0}}"#,
            r#"{"systemPrompt":"missing.md"}"#,
        ] {
            let temp = Temp::new("default-invalid").with(text);
            temp.0.set_default_model("p/m").unwrap_err();
            assert_eq!(temp.read(), text);
        }
        let temp = Temp::new("default-readonly").with("{}");
        #[cfg(unix)]
        fs::set_permissions(temp.file(), fs::Permissions::from_mode(0o444)).unwrap();
        #[cfg(windows)]
        let mut permissions = fs::metadata(temp.file()).unwrap().permissions();
        #[cfg(windows)]
        {
            permissions.set_readonly(true);
            fs::set_permissions(temp.file(), permissions.clone()).unwrap();
        }
        let error = temp.0.set_default_model("p/m").unwrap_err().to_string();
        assert!(
            error.ends_with("config.json: the file is read-only"),
            "{error}"
        );
        assert_eq!(temp.read(), "{}");
        #[cfg(windows)]
        {
            permissions.set_readonly(false);
            fs::set_permissions(temp.file(), permissions).unwrap();
        }
    }

    #[test]
    fn tool_view_is_written_validated_and_kept() {
        let temp = Temp::new("tool-view-create");
        temp.0.set_tool_view(&ToolView::Verbose).unwrap();
        assert_eq!(temp.read(), "{\n  \"toolView\": \"verbose\"\n}\n");
        let store = ConfigStore::load(temp.0.clone()).unwrap();
        assert_eq!(store.config().tool_view, ToolView::Verbose);
        // Switching back leaves every other member alone.
        temp.0.set_tool_view(&ToolView::Condensed).unwrap();
        let store = ConfigStore::load(temp.0.clone()).unwrap();
        assert_eq!(store.config().tool_view, ToolView::Condensed);
        assert!(temp.read().contains("\"toolView\""));
        // An invalid file is not touched.
        let bad = Temp::new("tool-view-invalid").with("{ nope");
        bad.0.set_tool_view(&ToolView::Verbose).unwrap_err();
        assert_eq!(bad.read(), "{ nope");
    }
}
