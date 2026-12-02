use super::*;
use serde_json::{Value, json};
use std::os::unix::fs::PermissionsExt;

struct Temp(PathBuf);
impl Temp {
    fn new(name: &str) -> Self {
        let dir = env::temp_dir().join(format!(
            "cockpit-code-discovery-{name}-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("config/providers")).unwrap();
        Self(dir)
    }
    fn dirs(&self) -> Directories {
        Directories {
            config: self.0.join("config"),
            data: self.0.join("data"),
            cache: self.0.join("cache"),
        }
    }
    fn store(&self) -> ConfigStore {
        ConfigStore::load(self.dirs()).unwrap()
    }
    /// The provider file `p`, whose discover command is `script`; every run
    /// of it adds a line to `runs`.
    fn provider(&self, script: &str, extra: Value) {
        let runs = self.0.join("runs");
        let script = format!("echo run >> '{}'; {script}", runs.display());
        let mut file = json!({"type":"command","command":{
            "argv":["false"],"discover":{"argv":["sh","-c",script]}}});
        merge(&mut file, &extra);
        fs::write(source_path(&self.dirs(), "p"), file.to_string()).unwrap();
    }
    fn runs(&self) -> usize {
        fs::read_to_string(self.0.join("runs")).map_or(0, |t| t.lines().count())
    }
    fn refresh(&self, force: bool) -> ConfigStore {
        let mut store = self.store();
        store
            .refresh_discovery_provider("p", force, &|| false)
            .unwrap();
        store
    }
    /// Pretend `path` was written two days ago.
    fn age(&self, path: &Path) {
        fs::File::options()
            .write(true)
            .open(path)
            .unwrap()
            .set_modified(SystemTime::now() - Duration::from_secs(2 * 86400))
            .unwrap();
    }
    /// Let the success cache of `p` expire.
    fn expire(&self) {
        self.age(&source_path(&self.dirs(), "p"));
        self.age(&cache_path(&self.dirs(), "p"));
    }
}
impl Drop for Temp {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}
fn list(model: &str) -> String {
    format!("printf '%s' '{{\"protocol\":\"{PROTOCOL}\",\"models\":{{\"{model}\":{{}}}}}}'")
}
fn models(store: &ConfigStore) -> Vec<String> {
    store.models().map(|(_, _, id, _)| id.clone()).collect()
}

#[test]
fn a_cold_start_runs_once_and_a_fresh_cache_never_runs() {
    let temp = Temp::new("cold");
    temp.provider(&list("one"), json!({}));
    let store = temp.store();
    assert!(models(&store).is_empty());
    assert!(store.discovery_error("p").is_none());
    assert_eq!(store.discovery_due().len(), 1);
    assert_eq!(models(&temp.refresh(false)), ["one"]);
    assert_eq!(models(&temp.refresh(false)), ["one"]);
    assert!(temp.store().discovery_due().is_empty());
    assert_eq!(temp.runs(), 1);
}

#[test]
fn an_expired_list_is_used_until_its_refresh_succeeds() {
    let temp = Temp::new("stale-success");
    let answer = temp.0.join("answer");
    temp.provider(&format!("cat '{}'", answer.display()), json!({}));
    fs::write(
        &answer,
        json!({"protocol":PROTOCOL,"models":{"one":{}}}).to_string(),
    )
    .unwrap();
    temp.refresh(false);
    temp.expire();
    fs::write(
        &answer,
        json!({"protocol":PROTOCOL,"models":{"two":{}}}).to_string(),
    )
    .unwrap();
    let store = temp.store();
    assert_eq!(models(&store), ["one"]);
    assert_eq!(store.discovery_due().len(), 1);
    assert_eq!(models(&temp.refresh(false)), ["two"]);
    assert_eq!(models(&temp.store()), ["two"]);
}

#[test]
fn a_failed_refresh_keeps_the_last_good_list_and_backs_off() {
    let temp = Temp::new("stale-failure");
    let answer = temp.0.join("answer");
    temp.provider(&format!("cat '{}'", answer.display()), json!({}));
    fs::write(
        &answer,
        json!({"protocol":PROTOCOL,"models":{"one":{}}}).to_string(),
    )
    .unwrap();
    temp.refresh(false);
    for (bad, kind) in [
        ("not json", DiscoveryErrorKind::Json),
        (
            r#"{"protocol":"cockpit-code.provider/1","models":{"two":{"contextWindow":"big"}}}"#,
            DiscoveryErrorKind::Schema,
        ),
    ] {
        temp.expire();
        fs::write(&answer, bad).unwrap();
        let _ = fs::remove_file(failure_path(&cache_path(&temp.dirs(), "p")));
        let before = temp.runs();
        let store = temp.refresh(false);
        assert_eq!(models(&store), ["one"]);
        assert_eq!(store.discovery_error("p").unwrap().kind, kind);
        assert!(store.errors()[0].ends_with("using the last known models"));
        // Within the retry delay nothing runs again, and a restart keeps both.
        let store = temp.refresh(false);
        assert_eq!(temp.runs(), before + 1);
        assert_eq!(models(&store), ["one"]);
        let error = store.discovery_error("p").unwrap();
        assert!(error.cached && error.retry_at > now());
        assert!(store.discovery_due().is_empty());
    }
}

#[test]
fn a_failed_forced_refresh_keeps_a_fresh_list() {
    let temp = Temp::new("forced");
    let answer = temp.0.join("answer");
    temp.provider(&format!("cat '{}'", answer.display()), json!({}));
    fs::write(
        &answer,
        json!({"protocol":PROTOCOL,"models":{"one":{}}}).to_string(),
    )
    .unwrap();
    temp.refresh(false);
    fs::remove_file(&answer).unwrap();
    assert_eq!(models(&temp.refresh(true)), ["one"]);
    let mut store = temp.store();
    assert_eq!(models(&store), ["one"]);
    assert!(store.discovery_error("p").is_some());
    assert!(store.take_expired_failures().is_empty());
    Arc::make_mut(&mut store.snapshot)
        .discovery_errors
        .get_mut("p")
        .unwrap()
        .retry_at = 0;
    assert_eq!(store.take_expired_failures().len(), 1);
    assert!(store.discovery_error("p").is_none());
}

#[test]
fn a_changed_command_drops_the_old_list_even_with_an_older_file() {
    let temp = Temp::new("argv");
    temp.provider(&list("one"), json!({}));
    temp.refresh(false);
    // Another label keeps the list; the edit makes it due.
    temp.provider(&list("one"), json!({"label":"Renamed"}));
    assert_eq!(models(&temp.store()), ["one"]);
    for extra in [json!({}), json!({"command":{"env":{"ACCOUNT":"other"}}})] {
        temp.provider(if extra == json!({}) { "exit 1" } else { "true" }, extra);
        temp.age(&source_path(&temp.dirs(), "p"));
        let store = temp.store();
        assert!(models(&store).is_empty());
        assert_eq!(store.discovery_due().len(), 1);
    }
    temp.provider(&list("one"), json!({"command":{"env":{"ACCOUNT":"other"}}}));
    assert!(models(&temp.store()).is_empty());
}

#[test]
fn a_disabled_provider_is_never_due() {
    let temp = Temp::new("disabled");
    temp.provider(&list("one"), json!({"enabled":false}));
    assert!(temp.store().discovery_due().is_empty());
    temp.refresh(true);
    assert_eq!(temp.runs(), 0);
}

#[test]
fn a_failure_explains_itself_without_secrets() {
    let temp = Temp::new("explain");
    temp.provider(
        "printf 'boom %s %s \\033[31m\\nhome %s\\npin %s 12ab34\\n' \"$TOKEN\" hdr-token-99 \"$HOME\" \"$PIN\" >&2; exit 3",
        json!({
            "headers":{"authorization":"Bearer hdr-token-99"},
            "command":{"env":{"TOKEN":"literal-secret-1","HOME":"${HOME}","PIN":"ab"}}
        }),
    );
    let store = temp.refresh(true);
    let error = store.discovery_error("p").unwrap();
    let text = error.explain();
    assert!(
        text.contains("discovery exited unsuccessfully: `sh` was found on PATH at /"),
        "{text}"
    );
    assert!(text.contains("exit status: 3"), "{text}");
    assert!(text.contains("boom [redacted] [redacted]"), "{text}");
    assert!(text.contains("home ${HOME}"), "{text}");
    assert!(text.contains("pin [redacted] 12ab34"), "{text}");
    let shown = serde_json::to_string(error).unwrap() + &text;
    assert!(!shown.contains("literal-secret-1") && !shown.contains("hdr-token-99"));
    assert!(!shown.contains(&env::var("HOME").unwrap()) && !text.contains('\u{1b}'));
    let written = fs::read_to_string(failure_path(&cache_path(&temp.dirs(), "p"))).unwrap();
    assert!(
        !written.contains("boom") && !written.contains("sh"),
        "{written}"
    );
    assert!(
        temp.store()
            .discovery_error("p")
            .unwrap()
            .diagnosis
            .is_none()
    );
}

#[test]
fn inherited_environment_values_are_hidden_by_name() {
    let temp = Temp::new("inherited");
    temp.provider("printf 'p %s\\n' \"$PATH\" >&2; echo nope", json!({}));
    let store = temp.refresh(true);
    let text = store.discovery_error("p").unwrap().explain();
    assert!(text.starts_with("invalid discovery JSON"), "{text}");
    assert!(text.contains("p ${PATH}"), "{text}");
    assert!(!text.contains(&env::var("PATH").unwrap()), "{text}");
}

#[test]
fn a_multi_line_secret_is_hidden_even_in_part() {
    let temp = Temp::new("pem");
    temp.provider(
        "printf '%s\\n' \"$KEY\" | tail -n 1 >&2; printf '%s' \"$KEY\" >&2; exit 1",
        json!({"command":{"env":{"KEY":"-----BEGIN-----\r\nabcdefghij\r\nklmno"}}}),
    );
    let store = temp.refresh(true);
    let text = store.discovery_error("p").unwrap().explain();
    assert!(text.contains("[redacted]"), "{text}");
    for part in ["BEGIN", "abcdefghij", "klmno"] {
        assert!(!text.contains(part), "{text}");
    }
}

#[test]
fn a_model_that_fails_the_schema_is_explained_too() {
    let temp = Temp::new("schema");
    temp.provider(
        "echo hint >&2; printf '%s' '{\"protocol\":\"cockpit-code.provider/1\",\"models\":{\"m\":{\"contextWindow\":\"big\"}}}'",
        json!({}),
    );
    let store = temp.refresh(true);
    let error = store.discovery_error("p").unwrap();
    assert_eq!(error.kind, DiscoveryErrorKind::Schema);
    assert!(error.explain().ends_with("hint"), "{}", error.explain());
}

#[test]
fn an_edit_during_discovery_publishes_nothing() {
    for old in [list("old"), "exit 1".into()] {
        let temp = Temp::new("edit");
        let source = source_path(&temp.dirs(), "p");
        let next = temp.0.join("next.json");
        temp.provider(
            &format!("mv '{}' '{}'; {}", next.display(), source.display(), old),
            json!({}),
        );
        let mut file: Value = parse(&source).unwrap();
        file["command"]["discover"]["argv"] = json!(["sh", "-c", list("new")]);
        fs::write(&next, file.to_string()).unwrap();
        let store = temp.refresh(false);
        assert!(models(&store).is_empty());
        assert_eq!(
            store.discovery_error("p").unwrap().kind,
            DiscoveryErrorKind::Changed
        );
        assert_eq!(models(&temp.refresh(false)), ["new"]);
    }
}

#[test]
fn the_command_key_follows_expanded_values_but_not_credentials() {
    let key = |argv: &str| {
        let provider: Provider = serde_json::from_value(
            json!({"type":"command","command":{"argv":["a"],"discover":{"argv":[argv]}}}),
        )
        .unwrap();
        provider.command_key()
    };
    assert_eq!(key("${PATH}"), key(&env::var("PATH").unwrap()));
    assert_ne!(key("${NO_SUCH_TOKEN}"), key("${NO_SUCH_KEY}"));
    let key = |value: &str| {
        let provider: Provider = serde_json::from_value(json!({"type":"command","command":{
            "argv":["a"],"env":{"API_KEY":value},"discover":{"argv":["a"]}}}))
        .unwrap();
        provider.command_key()
    };
    assert_eq!(key("literal-1"), key("literal-2"));
    assert_ne!(key("${A}"), key("${B}"));
}

#[test]
fn a_failure_the_cache_could_not_keep_is_adopted() {
    let temp = Temp::new("unwritable");
    temp.provider(&list("one"), json!({}));
    fs::write(temp.dirs().cache, "not a directory").unwrap();
    let failed = temp.refresh(false);
    let mut store = temp.store();
    assert!(store.discovery_error("p").is_none());
    store.adopt_failures(&failed);
    assert_eq!(
        store.discovery_error("p").unwrap().kind,
        DiscoveryErrorKind::Cache
    );
    assert!(store.discovery_due().is_empty());
    store.reload_if_changed().unwrap();
    assert!(store.discovery_waiting("p"));
    // The edit of the file ends the wait, and so does another command.
    temp.provider(&list("two"), json!({}));
    let mut edited = temp.store();
    edited.adopt_failures(&failed);
    assert!(edited.discovery_error("p").is_none());
}

#[test]
fn an_unkept_failure_over_a_fresh_list_is_adopted_and_retried_after_a_restart() {
    let temp = Temp::new("fresh-failure");
    let answer = temp.0.join("answer");
    temp.provider(&format!("cat '{}'", answer.display()), json!({}));
    fs::write(
        &answer,
        json!({"protocol":PROTOCOL,"models":{"one":{}}}).to_string(),
    )
    .unwrap();
    temp.refresh(false);
    fs::remove_file(&answer).unwrap();
    let failed = temp.refresh(true);
    let kept = failure_path(&cache_path(&temp.dirs(), "p"));
    let mut failure: Failure = parse(&kept).unwrap();
    fs::remove_file(&kept).unwrap();
    let mut store = temp.store();
    store.adopt_failures(&failed);
    assert!(store.discovery_error("p").is_some());
    // An older kept failure gives way to it.
    failure.failed_at -= 60;
    failure.kind = DiscoveryErrorKind::Timeout;
    fs::write(&kept, serde_json::to_vec(&failure).unwrap()).unwrap();
    let mut store = temp.store();
    store.adopt_failures(&failed);
    let error = store.discovery_error("p").unwrap();
    assert_eq!(error.kind, DiscoveryErrorKind::Exit);
    // Its retry time passed while nothing ran.
    failure.failed_at -= FAILURE_TTL_SECS + 1;
    fs::write(&kept, serde_json::to_vec(&failure).unwrap()).unwrap();
    let store = temp.store();
    assert_eq!(models(&store), ["one"]);
    assert_eq!(store.discovery_due().len(), 1);
}

#[test]
fn a_missing_or_unstartable_program_is_named() {
    let temp = Temp::new("spawn");
    let explain = |argv0: &str, extra: Value| {
        let mut file = json!({"type":"command","command":{
            "argv":["false"],"discover":{"argv":[argv0]}}});
        merge(&mut file, &extra);
        fs::write(source_path(&temp.dirs(), "p"), file.to_string()).unwrap();
        temp.refresh(true).discovery_error("p").unwrap().explain()
    };
    let text = explain("no-such-cli-0", json!({}));
    assert!(
        text.starts_with("discovery spawn failed: `no-such-cli-0` was not found on PATH; "),
        "{text}"
    );
    let plain = temp.0.join("plain");
    fs::write(&plain, "#!/bin/sh\n").unwrap();
    fs::set_permissions(&plain, fs::Permissions::from_mode(0o644)).unwrap();
    let text = explain(plain.to_str().unwrap(), json!({}));
    assert!(
        text.contains("does not exist or is not executable"),
        "{text}"
    );
    let text = explain(
        "alpha\rbravo",
        json!({"command":{"env":{"KEY":"alpha\rbravo"}}}),
    );
    assert!(text.contains("`[redacted]` was not found"), "{text}");
    let text = explain("sh", json!({"command":{"cwd":"/no/such/dir"}}));
    assert!(
        text.ends_with("its working directory does not exist"),
        "{text}"
    );
}

#[test]
fn a_descendant_holding_the_pipes_does_not_block() {
    let temp = Temp::new("pipes");
    // `setsid` is not on macOS; perl is on both.
    temp.provider(
        &format!(
            "perl -e 'use POSIX; if (!fork) {{ setsid(); sleep 20 }}'; {}",
            list("one")
        ),
        json!({}),
    );
    let started = Instant::now();
    assert_eq!(models(&temp.refresh(false)), ["one"]);
    assert!(started.elapsed() < Duration::from_secs(15));
}

#[test]
fn cancelling_stops_the_command_and_caches_no_failure() {
    let temp = Temp::new("cancel");
    temp.provider("sleep 30", json!({}));
    let mut store = temp.store();
    let started = Instant::now();
    store
        .refresh_discovery_provider("p", false, &|| true)
        .unwrap();
    assert!(started.elapsed() < Duration::from_secs(15));
    assert!(!failure_path(&cache_path(&temp.dirs(), "p")).exists());
    assert_eq!(temp.store().discovery_due().len(), 1);
}

#[test]
fn a_cut_stderr_tail_drops_its_partial_first_line() {
    let captured = Captured {
        bytes: b"ret-part\nkept".to_vec(),
        over_limit: true,
    };
    assert_eq!(captured.text(), "kept");
    assert_eq!(tail("aé", 1), "");
}

#[test]
fn only_other_configs_with_provider_files_are_reported_unread() {
    let temp = Temp::new("unread");
    let home = temp.0.join("home");
    let legacy = home.join(".cockpit-code");
    fs::create_dir_all(legacy.join("providers")).unwrap();
    assert!(temp.dirs().unread_under(&home).is_empty());
    fs::write(legacy.join("providers/p.json"), "{}").unwrap();
    assert_eq!(
        temp.dirs().unread_under(&home),
        std::slice::from_ref(&legacy)
    );
    let used = Directories {
        config: legacy,
        ..temp.dirs()
    };
    assert!(used.unread_under(&home).is_empty());
}
