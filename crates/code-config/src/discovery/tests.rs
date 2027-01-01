use super::*;
use crate::merge_provider_models as merge;
use serde_json::{Value, json};
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::{
    io::{BufRead, BufReader, Read, Write},
    net::TcpListener,
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
};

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
        let mut file = json!({"type":"command","command":{
            "argv":["false"],"discover":{"argv":self.argv(script)}}});
        merge(&mut file, &extra);
        fs::write(source_path(&self.dirs(), "p"), file.to_string()).unwrap();
    }
    #[cfg(unix)]
    fn argv(&self, script: &str) -> Vec<String> {
        let runs = self.0.join("runs");
        vec![
            "sh".into(),
            "-c".into(),
            format!("echo run >> '{}'; {script}", runs.display()),
        ]
    }
    #[cfg(windows)]
    fn argv(&self, script: &str) -> Vec<String> {
        use std::hash::{DefaultHasher, Hash, Hasher};
        let mut hash = DefaultHasher::new();
        script.hash(&mut hash);
        let path = self.0.join(format!("fixture-{}.ps1", hash.finish()));
        let runs = ps_path(&self.0.join("runs"));
        let script = format!(
            "\u{feff}$ErrorActionPreference = 'Stop'\n[Console]::OutputEncoding = [Text.UTF8Encoding]::new($false)\n[IO.File]::AppendAllText({runs}, \"run`n\")\n{script}"
        );
        fs::write(&path, script).unwrap();
        let powershell = PathBuf::from(env::var_os("SystemRoot").unwrap())
            .join(r"System32\WindowsPowerShell\v1.0\powershell.exe");
        vec![
            powershell.to_str().unwrap().into(),
            "-NoProfile".into(),
            "-NonInteractive".into(),
            "-ExecutionPolicy".into(),
            "Bypass".into(),
            "-File".into(),
            path.to_str().unwrap().into(),
        ]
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
    /// Pretend `path` was written two days earlier than it was.
    fn age(&self, path: &Path) {
        fs::File::options()
            .write(true)
            .open(path)
            .unwrap()
            .set_modified(modified(path).unwrap() - Duration::from_secs(2 * 86400))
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
    let json = format!("{{\"protocol\":\"{PROTOCOL}\",\"models\":{{\"{model}\":{{}}}}}}");
    if cfg!(windows) {
        format!("[Console]::Write('{json}')")
    } else {
        format!("printf '%s' '{json}'")
    }
}
fn answer_file(path: &Path) -> String {
    if cfg!(windows) {
        let path = ps_path(path);
        format!(
            "if (-not [IO.File]::Exists({path})) {{ exit 1 }}; [Console]::Write([IO.File]::ReadAllText({path}))"
        )
    } else {
        format!("cat '{}'", path.display())
    }
}
fn ps_path(path: &Path) -> String {
    format!("'{}'", path.display().to_string().replace('\'', "''"))
}
/// What `work` returns. Taking 30 s only ever fails a stuck test.
fn unstuck<T: Send + 'static>(work: impl FnOnce() -> T + Send + 'static) -> T {
    let (done, result) = mpsc::channel();
    std::thread::spawn(move || done.send(work()));
    result
        .recv_timeout(Duration::from_secs(30))
        .expect("stuck, or failed above")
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
    temp.provider(&answer_file(&answer), json!({}));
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
    temp.provider(&answer_file(&answer), json!({}));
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
    temp.provider(&answer_file(&answer), json!({}));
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
        let script = if extra == json!({}) {
            "exit 1"
        } else if cfg!(windows) {
            "exit 0"
        } else {
            "true"
        };
        temp.provider(script, extra);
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
    let (script, home) = if cfg!(windows) {
        (
            r#"[Console]::Error.WriteLine("boom $env:TOKEN hdr-token-99 $([char]27)[31m`nhome $env:HOME`npin $env:PIN 12ab34"); exit 3"#,
            "USERPROFILE",
        )
    } else {
        (
            "printf 'boom %s %s \\033[31m\\nhome %s\\npin %s 12ab34\\n' \"$TOKEN\" hdr-token-99 \"$HOME\" \"$PIN\" >&2; exit 3",
            "HOME",
        )
    };
    temp.provider(
        script,
        json!({
            "headers":{"authorization":"Bearer hdr-token-99"},
            "command":{"env":{"TOKEN":"literal-secret-1","HOME":format!("${{{home}}}"),"PIN":"ab"}}
        }),
    );
    let store = temp.refresh(true);
    let error = store.discovery_error("p").unwrap();
    let text = error.explain();
    assert!(
        text.starts_with("discovery exited unsuccessfully: "),
        "{text}"
    );
    #[cfg(unix)]
    assert!(text.contains("`sh` was found on PATH at /"), "{text}");
    #[cfg(windows)]
    assert!(
        text.to_ascii_lowercase().contains("powershell.exe"),
        "{text}"
    );
    assert!(
        text.contains("exit status: 3") || text.contains("exit code: 3"),
        "{text}"
    );
    assert!(text.contains("boom [redacted] [redacted]"), "{text}");
    assert!(text.contains(&format!("home ${{{home}}}")), "{text}");
    assert!(text.contains("pin [redacted] 12ab34"), "{text}");
    let shown = serde_json::to_string(error).unwrap() + &text;
    assert!(!shown.contains("literal-secret-1") && !shown.contains("hdr-token-99"));
    assert!(!shown.contains(&env::var(home).unwrap()) && !text.contains('\u{1b}'));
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
    let script = if cfg!(windows) {
        r#"[Console]::Error.WriteLine("p $env:PATH"); [Console]::Write('nope')"#
    } else {
        "printf 'p %s\\n' \"$PATH\" >&2; echo nope"
    };
    temp.provider(script, json!({}));
    let store = temp.refresh(true);
    let text = store.discovery_error("p").unwrap().explain();
    assert!(text.starts_with("invalid discovery JSON"), "{text}");
    assert!(text.contains("p ${PATH}"), "{text}");
    assert!(!text.contains(&env::var("PATH").unwrap()), "{text}");
}

#[test]
fn a_multi_line_secret_is_hidden_even_in_part() {
    let temp = Temp::new("pem");
    let script = if cfg!(windows) {
        "[Console]::Error.WriteLine($env:KEY.Split([char]10)[-1]); [Console]::Error.Write($env:KEY); exit 1"
    } else {
        "printf '%s\\n' \"$KEY\" | tail -n 1 >&2; printf '%s' \"$KEY\" >&2; exit 1"
    };
    temp.provider(
        script,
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
    let invalid =
        r#"{"protocol":"cockpit-code.provider/1","models":{"m":{"contextWindow":"big"}}}"#;
    let script = if cfg!(windows) {
        format!("[Console]::Error.WriteLine('hint'); [Console]::Write('{invalid}')")
    } else {
        format!("echo hint >&2; printf '%s' '{invalid}'")
    };
    temp.provider(&script, json!({}));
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
        let script = if cfg!(windows) {
            format!(
                "[IO.File]::Delete({source}); [IO.File]::Move({next}, {source}); {old}",
                source = ps_path(&source),
                next = ps_path(&next)
            )
        } else {
            format!("mv '{}' '{}'; {old}", next.display(), source.display())
        };
        temp.provider(&script, json!({}));
        let mut file: Value = parse(&source).unwrap();
        #[cfg(unix)]
        let next_argv = vec!["sh".into(), "-c".into(), list("new")];
        #[cfg(windows)]
        let next_argv = temp.argv(&list("new"));
        file["command"]["discover"]["argv"] = json!(next_argv);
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
    temp.provider(&answer_file(&answer), json!({}));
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
    #[cfg(unix)]
    {
        let plain = temp.0.join("plain");
        fs::write(&plain, "#!/bin/sh\n").unwrap();
        fs::set_permissions(&plain, fs::Permissions::from_mode(0o644)).unwrap();
        let text = explain(plain.to_str().unwrap(), json!({}));
        assert!(
            text.contains("does not exist or is not executable"),
            "{text}"
        );
    }
    #[cfg(windows)]
    {
        let batch = temp.0.join("plain.cmd");
        fs::write(&batch, "@exit /b 0\r\n").unwrap();
        let text = explain(batch.to_str().unwrap(), json!({}));
        assert!(
            text.contains("does not exist or is not executable"),
            "{text}"
        );
    }
    let text = explain(
        "alpha\rbravo",
        json!({"command":{"env":{"KEY":"alpha\rbravo"}}}),
    );
    assert!(text.contains("`[redacted]` was not found"), "{text}");
    let text = explain(
        "no-such-cli-0",
        json!({"command":{"cwd":temp.0.join("missing")}}),
    );
    assert!(
        text.ends_with("its working directory does not exist"),
        "{text}"
    );
}

/// The list and the failure of a provider are kept for exactly their times.
#[test]
fn a_list_and_a_failure_expire_exactly_at_their_limits() {
    let temp = Temp::new("limits");
    let (cache, source) = (
        cache_path(&temp.dirs(), "p"),
        source_path(&temp.dirs(), "p"),
    );
    let nanosecond = Duration::from_nanos(1);
    let read = |at| {
        let store = temp.store();
        Cached::read(store.provider("p").unwrap(), &cache, &source, at)
    };
    for (discover, ttl) in [(json!({"ttlSecs":60}), 60), (json!({}), 86400)] {
        temp.provider(&list("one"), json!({"command":{"discover":discover}}));
        temp.refresh(true);
        let written = modified(&cache).unwrap();
        let limit = written + Duration::from_secs(ttl);
        assert!(!read(written).due());
        assert!(!read(limit - nanosecond).due());
        let expired = read(limit);
        assert!(expired.due());
        // Still used until another replaces it.
        assert!(expired.provider.unwrap().models.contains_key("one"));
    }
    temp.provider("exit 1", json!({}));
    temp.refresh(true);
    let failure: Failure = parse(&failure_path(&cache)).unwrap();
    let limit = UNIX_EPOCH + Duration::from_secs(failure.failed_at + FAILURE_TTL_SECS);
    let kept = read(limit - nanosecond);
    assert!(!kept.due());
    assert_eq!(kept.failure.unwrap().kind, DiscoveryErrorKind::Exit);
    let expired = read(limit);
    assert!(expired.due() && expired.failure.is_none());
}

#[cfg(unix)]
#[test]
fn a_descendant_holding_the_pipes_does_not_block() {
    let temp = Temp::new("pipes");
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    // The command answers only once its descendant left the group and says so;
    // that one then holds the pipes until it is told to go. `setsid` is not on
    // macOS; perl is on both. The alarm ends it after a failed test.
    temp.provider(
        &format!(
            r#"perl -MPOSIX -MIO::Socket::INET -e '
                pipe(my $ready, my $tell) or die;
                if (!fork) {{
                    alarm 60; setsid();
                    my $test = IO::Socket::INET->new("127.0.0.1:{}") or die;
                    syswrite($test, "holding\n"); syswrite($tell, "\n");
                    <$test>; syswrite($test, "released\n"); exit;
                }}
                close $tell; <$ready>;'; {}"#,
            listener.local_addr().unwrap().port(),
            list("one")
        ),
        json!({}),
    );
    unstuck(move || {
        assert_eq!(models(&temp.refresh(false)), ["one"]);
        let (mut descendant, _) = listener.accept().unwrap();
        descendant.write_all(b"\n").unwrap();
        let mut said = String::new();
        descendant.read_to_string(&mut said).unwrap();
        assert_eq!(said, "holding\nreleased\n");
    });
}

#[test]
fn cancelling_stops_the_command_and_caches_no_failure() {
    let temp = Temp::new("cancel");
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    // A child of the command holds the connection too where there is a fork.
    let script = if cfg!(windows) {
        format!(
            "$test = [Net.Sockets.TcpClient]::new('127.0.0.1', {port}).GetStream(); $test.WriteByte(10); Start-Sleep -Seconds 300"
        )
    } else {
        format!(
            r#"perl -MIO::Socket::INET -e '
                my $test = IO::Socket::INET->new("127.0.0.1:{port}") or die;
                defined(my $child = fork) or die;
                syswrite($test, "\n") if $child;
                sleep 300;'"#
        )
    };
    temp.provider(&script, json!({}));
    let started = Arc::new(AtomicBool::new(false));
    let running = started.clone();
    let (gone, stopped) = mpsc::channel();
    std::thread::spawn(move || {
        let mut command = BufReader::new(listener.accept().unwrap().0);
        command.read_line(&mut String::new()).unwrap();
        running.store(true, Ordering::SeqCst);
        // Ends, or is reset, once no process has the connection.
        let _ = command.read_to_end(&mut vec![]);
        gone.send(()).unwrap();
    });
    let temp = unstuck(move || {
        let mut store = temp.store();
        store
            .refresh_discovery_provider("p", false, &|| started.load(Ordering::SeqCst))
            .unwrap();
        assert_eq!(
            store.discovery_error("p").unwrap().kind,
            DiscoveryErrorKind::Cancelled
        );
        temp
    });
    stopped
        .recv_timeout(Duration::from_secs(30))
        .expect("the command still runs");
    assert_eq!(temp.runs(), 1);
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

/// A helper names its protocol features in its discovery document; the
/// provider file can override them, and a feature whose value no template
/// passes never counts, since the helper would miss it.
#[test]
fn compaction_forks_need_declared_and_passed_features() {
    let temp = Temp::new("features");
    let document = temp.0.join("document.json");
    fs::write(
        &document,
        json!({"protocol":PROTOCOL,"models":{"one":{}},"features":["toolChoice","ephemeral"]})
            .to_string(),
    )
    .unwrap();
    let both = json!([
        "helper",
        "--tool-choice",
        "{toolChoice}",
        "{ephemeral?--ephemeral}"
    ]);
    let takes = |store: &ConfigStore| {
        let command = store.provider("p").unwrap().connection_command().unwrap();
        command.takes_ephemeral_forks()
    };
    let warned = |store: &ConfigStore| {
        (store.errors().iter()).any(|e| e.contains("declares compaction forks"))
    };
    for (extra, forks, warning) in [
        // Declared by discovery, passed by the templates, read back from the cache.
        (json!({"command":{"argv":both}}), true, false),
        (
            json!({"command":{"argv":["helper"],"env":{"CHOICE":"{toolChoice}","FORK":"{ephemeral}"}}}),
            true,
            false,
        ),
        // The provider file overrides the document.
        (json!({"command":{"argv":both,"features":[]}}), false, false),
        (
            json!({"command":{"argv":both,"features":["toolChoice"]}}),
            false,
            false,
        ),
        // Declared, but the helper would never be told it runs a fork: only
        // a provider file's declaration warns, so a helper that starts
        // declaring features never warns about configs that predate them.
        (
            json!({"command":{"argv":["helper", "{toolChoice}"]}}),
            false,
            false,
        ),
        (
            json!({"command":{"argv":["helper", "{toolChoice}"],"features":["toolChoice","ephemeral"]}}),
            false,
            true,
        ),
        // Declaring one feature declares no forks, so it never warns.
        (
            json!({"command":{"argv":["helper", "{toolChoice}"],"features":["toolChoice"]}}),
            false,
            false,
        ),
        (
            json!({"command":{"argv":["helper"],"features":["ephemeral"]}}),
            false,
            false,
        ),
        // A conditional passes a value in argv only.
        (
            json!({"command":{"argv":both,"stdin":"{ephemeral?--ephemeral}","env":{"FORK":"{ephemeral?1}"}}}),
            true,
            false,
        ),
        (
            json!({"command":{"argv":["helper", "{toolChoice}"],"env":{"FORK":"{ephemeral?1}"}}}),
            false,
            false,
        ),
    ] {
        temp.provider(&answer_file(&document), extra.clone());
        assert_eq!(takes(&temp.refresh(true)), forks, "{extra}");
        let store = temp.store();
        assert_eq!(takes(&store), forks, "{extra}");
        assert_eq!(warned(&store), warning, "{extra}: {:?}", store.errors());
    }
    // Unknown names are ignored; a malformed list declares nothing and
    // costs no models.
    for (features, forks) in [
        (json!(["toolChoice", "ephemeral", "future"]), true),
        (json!(123), false),
        (json!(["toolChoice", 1]), false),
    ] {
        let doc = json!({"protocol":PROTOCOL,"models":{"one":{}},"features":features});
        fs::write(&document, doc.to_string()).unwrap();
        temp.provider(&answer_file(&document), json!({"command":{"argv":both}}));
        let store = temp.refresh(true);
        assert_eq!(takes(&store), forks, "{features}");
        assert_eq!(models(&store), ["one"], "{features}");
        assert!(store.discovery_error("p").is_none(), "{features}");
    }
}
