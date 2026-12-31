use super::*;
use crate::test_support::until;
use code_config::{ConfigStore, PermissionMode};
use serde_json::Value;

fn store() -> (tempfile::TempDir, ConfigStore) {
    let (temp, store) = crate::test_support::store(json!({"defaultModel":"p/m"}));
    let providers = store.directories().config.join("providers");
    std::fs::create_dir_all(&providers).unwrap();
    let script = r#"cat > /dev/null
if grep -q "TRANSCRIPT DATA" "$1"; then
  printf '%s\n' '{"type":"text","delta":"Objective: o\nDecisions and constraints: none\nCompleted work and evidence: none\nFiles and important facts: f\nUnfinished work and next steps: none"}'
else
  printf '%s\n' '{"type":"text","delta":"ok"}'
fi
printf '%s\n' '{"type":"done","stopReason":"end_turn"}'"#;
    std::fs::write(
        providers.join("p.json"),
        json!({"type":"command",
            "command":{"argv":["sh", "-c", script, "p", "{messagesFile}"], "output":"jsonl"},
            "models":{"m":{"contextWindow":1000000, "capabilities":{"output":["text"], "tools":true}}}})
        .to_string(),
    )
    .unwrap();
    let store = ConfigStore::load(store.directories()).unwrap();
    (temp, store)
}
fn session(store: &ConfigStore, temp: &tempfile::TempDir) -> Session {
    let cwd = temp.path().canonicalize().unwrap();
    let session = Session::create(store.clone(), cwd, Default::default()).unwrap();
    session.enable_user_terminals().unwrap();
    session
}
/// Waits, at most 20 s, until `ready` for what an open terminal shows: it is asked
/// again at all output, and when the shell ended.
async fn shows(
    session: &Session,
    terminal: &UserTerminal,
    what: &str,
    ready: impl Fn(&PrivateState) -> bool,
) {
    let mut output = session.subscribe_terminals();
    let wait = async {
        loop {
            let changed = terminal.changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            if ready(&terminal.state.lock().unwrap()) {
                return;
            }
            tokio::select! {
                _ = changed => {}
                // Missed output is as good as any: the state has it all.
                _ = output.recv() => {}
            }
        }
    };
    tokio::time::timeout(Duration::from_secs(20), wait)
        .await
        .unwrap_or_else(|_| panic!("{what}"));
}
/// Whether `text` is on the screen, typed for the user or put out.
fn on_screen(text: &str) -> impl Fn(&PrivateState) -> bool {
    move |state| {
        let bytes: Vec<u8> = state.output.iter().copied().collect();
        plain_output(&bytes).contains(text)
    }
}
/// One turn; its error, if any.
async fn turn(session: &Session) -> Option<String> {
    finish(session.send("hi")).await
}
async fn finish(mut turn: tokio::sync::mpsc::UnboundedReceiver<EngineEvent>) -> Option<String> {
    let mut error = None;
    while let Some(event) = turn.recv().await {
        match event {
            EngineEvent::Error { error: e } => error = Some(e.message),
            EngineEvent::TurnEnd { .. } => break,
            _ => {}
        }
    }
    error
}
/// The terminal notices `agent` has been given.
fn notices(session: &Session, agent: &str) -> Vec<String> {
    session.control.journal.lock().unwrap().histories[agent]
        .iter()
        .filter_map(|event| match event {
            HistoryEvent::SystemReminder { text } => {
                Some(crate::injection::body(text).unwrap_or(text).to_owned())
            }
            _ => None,
        })
        // A retained tail is wrapped once more.
        .filter(|text| text.contains("User terminal") || text.contains("user terminal"))
        .collect()
}
async fn call(state: &State, name: &str, arguments: Value) -> Result<String, String> {
    let call = ToolCall {
        id: uuid::Uuid::new_v4().to_string(),
        name: name.into(),
        arguments,
        complete: true,
    };
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let cancel = CancellationToken::new();
    let result = crate::execute(state, call, cancel, Default::default(), &tx).await;
    if result.is_error {
        Err(result.output)
    } else {
        Ok(result.output)
    }
}

/// Whether `script` discovers the terminal, the same in all three ways.
async fn discovered(state: &State) -> bool {
    let code = "[any(t['name'] == 'terminal' for t in tools.list()), any(t['name'] == 'terminal' for t in tools.search(query='terminal'))]";
    let output = call(state, "script", json!({ "code": code })).await;
    let output: Value = serde_json::from_str(&output.unwrap()).unwrap();
    let described = call(
        state,
        "script",
        json!({"code":"tools.describe(name='terminal')"}),
    );
    let described = json!(described.await.is_ok());
    assert_eq!(output["value"], json!([described, described]));
    described == true
}
/// The frozen native tools, and whether they and the prompt have the terminal.
async fn native(session: &Session) -> (Value, bool) {
    let state = session.state.lock().await;
    let native = state.definitions();
    let has = native.iter().any(ToolDefinition::is_user_terminal);
    assert_eq!(state.prompt(None).contains("- terminal("), has);
    (serde_json::to_value(native).unwrap(), has)
}

#[tokio::test]
async fn a_mid_session_switch_refuses_the_frozen_terminal_until_switched_back() {
    let (temp, store) = store();
    let session = session(&store, &temp);
    assert_eq!(turn(&session).await, None);
    let frozen = serde_json::to_value(session.state.lock().await.definitions()).unwrap();
    // Neither a switch that is undone nor a repeated one says anything more.
    session.set_mode(PermissionMode::Unattended).unwrap();
    session.set_mode(PermissionMode::Manual).unwrap();
    assert_eq!(turn(&session).await, None);
    assert!(notices(&session, "root").is_empty());
    session.set_mode(PermissionMode::Unattended).unwrap();
    for _ in 0..2 {
        assert_eq!(turn(&session).await, None);
        assert_eq!(notices(&session, "root").len(), 1);
    }
    assert!(notices(&session, "root")[0].contains("whenever"));
    {
        let mut state = session.state.lock().await;
        assert_eq!(serde_json::to_value(state.definitions()).unwrap(), frozen);
        session
            .control
            .journal
            .lock()
            .unwrap()
            .register(crate::sessions::AgentRecord {
                agent_id: "child".into(),
                parent_id: Some("root".into()),
                agent: "build".into(),
                model: None,
                status: "running".into(),
                created_at: crate::sessions::now(),
                stable_prompt: String::new(),
            })
            .unwrap();
        for agent in ["root", "child"] {
            state.agent_id = agent.into();
            for (name, arguments) in [
                ("terminal", json!({"prompt":"log in","wait":"blocking"})),
                (
                    "script",
                    json!({"code":"terminal(prompt='log in', wait='blocking')"}),
                ),
            ] {
                // Unattended never waits: a blocking request queues as
                // whenever instead of being refused.
                let queued = call(&state, name, arguments).await.unwrap();
                assert!(queued.contains("queued"), "{agent} {name}: {queued}");
            }
            // Non-blocking wait:whenever succeeds and queues for the user.
            let queued = call(
                &state,
                "terminal",
                json!({"prompt":"log in","wait":"whenever"}),
            )
            .await
            .unwrap();
            assert!(queued.contains("queued"), "{agent}: {queued}");
            state.drain_mailbox().unwrap();
            assert_eq!(notices(&session, agent).len(), 1, "{agent}");
        }
        state.agent_id = "root".into();
    }
    assert!(session.terminals().is_empty());
    session.set_mode(PermissionMode::Manual).unwrap();
    assert_eq!(turn(&session).await, None);
    let root = notices(&session, "root");
    assert!(
        root.len() == 2 && root[1].contains("blocking and non-blocking"),
        "{root:?}"
    );
    {
        let mut state = session.state.lock().await;
        state.agent_id = "child".into();
        state.drain_mailbox().unwrap();
        assert_eq!(notices(&session, "child").len(), 2);
        state.agent_id = "root".into();
    }
    session.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_switch_closes_open_terminals_and_shares_only_the_reason() {
    // Terminals need a bash or zsh login shell.
    if supported_shell().is_err() {
        return;
    }
    let (temp, store) = store();
    let session = session(&store, &temp);
    assert_eq!(turn(&session).await, None);
    let open = |wait: &'static str| {
        let state = session.state.clone();
        tokio::spawn(async move {
            let state = state.lock().await;
            let arguments = json!({"prompt":"log in","command":"echo secret",
                "share":"output","wait":wait});
            call(&state, "terminal", arguments).await
        })
    };
    let running = || {
        session
            .terminals()
            .iter()
            .filter(|t| t.status == "running")
            .count()
    };
    let whenever_out = open("whenever").await.unwrap().unwrap();
    let whenever_id = serde_json::from_str::<Value>(&whenever_out).unwrap()["terminalId"]
        .as_str()
        .unwrap()
        .to_owned();
    session.user_queue_open(&whenever_id).await.unwrap();
    let blocking = open("blocking");
    until(&session, "not both open", || (running() == 2).then_some(())).await;
    // Both have something to share by now.
    let terminals = session.control.terminals.user.lock().unwrap().clone();
    assert_eq!(terminals.len(), 2);
    for terminal in terminals.values() {
        let secret = on_screen("echo secret");
        shows(&session, terminal, "no command was typed", secret).await;
    }
    // The user's own close of one is under way: it must not share either.
    let closing = session.terminals()[0].id.clone();
    let user = session.clone();
    let close = tokio::spawn(async move {
        user.terminal_close(&closing, None, Some(Verdict::Worked))
            .await
    });
    tokio::task::yield_now().await;
    session.set_mode(PermissionMode::Unattended).unwrap();
    let _ = close.await;
    let result = blocking.await.unwrap().unwrap();
    assert!(
        result.contains(FORCED)
            && result.contains(r#""ended":"cancelled""#)
            && !result.contains("userVerdict")
            && !result.contains("commands")
            && !result.contains("secret"),
        "{result}"
    );
    until(&session, "a terminal stays open", || {
        let open = session.control.terminals.user.lock().unwrap();
        open.is_empty().then_some(())
    })
    .await;
    assert_eq!(running(), 0);
    let mail = session.control.journal.lock().unwrap().histories["root"]
        .iter()
        .filter_map(|event| match event {
            HistoryEvent::Message { text, .. } => Some(text.clone()),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert!(
        mail.iter().any(|m| m.contains(FORCED))
            && !mail
                .iter()
                .any(|m| m.contains("secret") || m.contains("userVerdict")),
        "{mail:?}"
    );
    session.shutdown().await.unwrap();
}

#[tokio::test]
async fn an_unattended_default_mode_closes_open_terminals() {
    if supported_shell().is_err() {
        return;
    }
    let (temp, store) = store();
    let file = store.directories().config.join("config.json");
    let session = session(&store, &temp);
    assert_eq!(turn(&session).await, None);
    let mut state = session.state.lock().await;
    for by_child in [true, false] {
        let default = |mode: &str| {
            let config = json!({"defaultModel":"p/m", "permissions":{"mode":mode}});
            std::fs::write(&file, config.to_string()).unwrap();
        };
        default("manual");
        session.reload_configuration().unwrap();
        let arguments = json!({"prompt":"log in","share":"output","wait":"whenever"});
        let queued = call(&state, "terminal", arguments).await.unwrap();
        let queued_id = serde_json::from_str::<Value>(&queued).unwrap()["terminalId"]
            .as_str()
            .unwrap()
            .to_owned();
        drop(state);
        session.user_queue_open(&queued_id).await.unwrap();
        state = session.state.lock().await;
        let open = || session.terminals().iter().any(|t| t.status == "running");
        assert!(open());
        default("unattended");
        if by_child {
            state.agent_id = "child".into();
            state.reload().unwrap();
            state.agent_id = "root".into();
        } else {
            session.reload_configuration().unwrap();
        }
        until(&session, "the terminal stays open", || {
            (!open()).then_some(())
        })
        .await;
        let ok = call(
            &state,
            "terminal",
            json!({"prompt":"log in","wait":"blocking"}),
        )
        .await
        .unwrap();
        // Unattended never waits: the blocking request queues as whenever.
        let queued = serde_json::from_str::<Value>(&ok).unwrap();
        let item = session
            .user_queue()
            .into_iter()
            .find(|i| i.id == queued["id"].as_str().unwrap())
            .unwrap();
        assert_eq!(item.wait, "whenever");
    }
    drop(state);
    session.shutdown().await.unwrap();
}

/// A blocking call, `input` typed after its proposal, and the result once
/// the shell exited or the user closed it.
async fn result_of(session: &Session, mut arguments: Value, input: &str, exits: bool) -> Value {
    let state = session.state.clone();
    arguments["prompt"] = json!("do it");
    let blocking = tokio::spawn(async move {
        call(&*state.lock().await, "terminal", arguments)
            .await
            .unwrap()
    });
    let (id, terminal) = until(session, "no terminal opened", || {
        let open = session.control.terminals.user.lock().unwrap();
        open.iter().next().map(|(id, t)| (id.clone(), t.clone()))
    })
    .await;
    // What was typed for the user is echoed only after this is set.
    shows(session, &terminal, "nothing was typed", |state| {
        state.proposal != Proposal::Pending
    })
    .await;
    session.terminal_input(&id, input).await.unwrap();
    if exits {
        shows(session, &terminal, "the shell goes on", |state| {
            state.exited
        })
        .await;
    }
    session.terminal_close(&id, None, None).await.unwrap();
    serde_json::from_str(&blocking.await.unwrap()).unwrap()
}

#[tokio::test]
async fn the_result_tells_how_the_terminal_ended() {
    let Ok((_, shell)) = supported_shell() else {
        return;
    };
    let (temp, store) = store();
    let session = session(&store, &temp);
    assert_eq!(turn(&session).await, None);
    for (command, input, exits, expected) in [
        (
            Some("exit 3"),
            "\r",
            true,
            json!({"ended":"shell_exited","shellStatus":3,"proposedSubmitted":true}),
        ),
        // Edited first, so not submitted as proposed.
        (
            Some("exit 3"),
            "4\r",
            true,
            json!({"ended":"shell_exited","shellStatus":34,"proposedSubmitted":false}),
        ),
        (
            Some("true"),
            "\r",
            false,
            json!({"ended":"closed_by_user","proposedSubmitted":true}),
        ),
        (
            Some("true"),
            "",
            false,
            json!({"ended":"closed_by_user","proposedSubmitted":false}),
        ),
        (
            None,
            "exit 5\r",
            true,
            json!({"ended":"shell_exited","shellStatus":5}),
        ),
    ] {
        let arguments = command.map_or(json!({}), |command| json!({ "command": command }));
        let mut result = result_of(&session, arguments, input, exits).await;
        let fields = result.as_object_mut().unwrap();
        assert!(fields.remove("terminalId").is_some());
        assert!(fields.remove("commands").unwrap().is_array());
        assert_eq!(fields.remove("shell"), Some(json!(shell)));
        assert_eq!(result, expected);
    }
    session.shutdown().await.unwrap();
}

/// A command that fails with 1, whose output is not what was typed for it, and that
/// output.
const ANSWER: (&str, &str) = ("echo $((40+2)); (exit 1)", "\n42\n");

/// Reads on until the shell waits for more than what was `typed`, if anything; false
/// if it ended instead. It asks with a prompt at the end of a line of its own: its
/// first, or one after the line that was typed, and after the output of [`ANSWER`].
/// Bash may show no prompt after a ^C, which is done once the shell reacts. Zsh answers
/// a refused ^D below its prompt and moves back up to it, without showing it again.
async fn asks(reader: &mut crate::pty::Reader, typed: Option<&str>) -> bool {
    static PROMPT: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        // `bash-5.3$ `, `host% `, root's `# `, or for the rest of a command `> `
        // and zsh's `then> `.
        regex::Regex::new(r"^([^ %#$>]*[$#]|[^ %#$>]+%|[a-z ]*>)$").unwrap()
    });
    let (mut output, mut buf) = (vec![], [0; 4096]);
    let read = async {
        loop {
            match reader.read(&mut buf).await {
                Ok(0) | Err(_) => return false,
                Ok(n) => output.extend_from_slice(&buf[..n]),
            }
            if typed == Some("\x04") {
                // It reads a line again once it turned bracketed paste back on.
                let raw = String::from_utf8_lossy(&output);
                let refused = raw.split_once("zsh: use '");
                if refused.is_some_and(|(_, since)| since.contains("\x1b[?2004h")) {
                    return true;
                }
            }
            // From a new line on.
            let text = plain_output(&output);
            let since = match typed {
                None => Some(&*text),
                Some(typed) if typed.ends_with('\x03') => {
                    if output.contains(&b'\r') {
                        return true;
                    }
                    None
                }
                Some(typed) if typed.contains(ANSWER.0) => {
                    text.rsplit_once(ANSWER.1).map(|(_, since)| since)
                }
                Some(_) => text.split_once('\n').map(|(_, since)| since),
            };
            let line = since.and_then(|since| since.rsplit('\n').next());
            if line.is_some_and(|line| PROMPT.is_match(line)) {
                return true;
            }
        }
    };
    let asked = tokio::time::timeout(Duration::from_secs(20), read).await;
    asked.unwrap_or_else(|_| panic!("no prompt: {:?}", String::from_utf8_lossy(&output)))
}

/// `input` typed into a shell, waiting at each `~` until it asks for more; its exit
/// status, or None if it still ran a moment later, and what it reported. `old`: as a
/// bash without PS0.
async fn run_in(
    shell: &str,
    old: bool,
    once: bool,
    home: &Path,
    proposed: &str,
    input: &str,
) -> (Option<i32>, Value) {
    let path = system_shell(shell).unwrap();
    let mut command = login_shell(path.as_os_str(), shell, proposed, once);
    let status = commands::StatusFile::create(home, &mut command).unwrap();
    command.env("HOME", home).kill_on_drop(true);
    if old {
        let script = include_str!("hook.bash");
        command.env("PROMPT_COMMAND", script.replace(">= 404", ">= 9999"));
    }
    let pty = crate::pty::Pty::open(&mut command).unwrap();
    let mut child = command.spawn().unwrap();
    // It holds the shell's side of the terminal open, which must end with the shell.
    drop(command);
    let mut reader = crate::pty::Reader(pty.clone());
    assert!(asks(&mut reader, None).await, "the shell did not start");
    let mut parts = input.split('~').peekable();
    while let Some(part) = parts.next() {
        // A shell that already exited takes no more input (EIO on macOS); the
        // status says whether it exited when it should have.
        if pty.write(part.as_bytes()).await.is_err() {
            break;
        }
        if parts.peek().is_some() && !asks(&mut reader, Some(part)).await {
            break;
        }
    }
    let drain = tokio::spawn(async move {
        let mut buf = [0; 4096];
        while reader.read(&mut buf).await.is_ok_and(|n| n > 0) {}
    });
    let exit = tokio::time::timeout(Duration::from_secs(3), child.wait()).await;
    drain.abort();
    let exit = exit.ok().and_then(|status| status.unwrap().code());
    (exit, serde_json::to_value(status.read(true)).unwrap())
}

/// The shell of this name in /bin or /usr/bin.
fn system_shell(shell: &str) -> Option<std::path::PathBuf> {
    let path = ["/bin", "/usr/bin"].map(|dir| Path::new(dir).join(shell));
    path.into_iter().find(|path| path.exists())
}

/// Bash before 4.4 (macOS's) has no PS0, so which command ran stays unknown.
fn without_ps0(path: &Path) -> bool {
    if path.file_name() != Some("bash".as_ref()) {
        return false;
    }
    let version = std::process::Command::new(path)
        .args(["-c", "echo $((BASH_VERSINFO[0] * 100 + BASH_VERSINFO[1]))"])
        .env_remove("BASH_ENV")
        .env_remove("ENV")
        .output()
        .unwrap();
    assert!(version.status.success(), "{version:?}");
    let version = String::from_utf8_lossy(&version.stdout);
    version.trim().parse::<u32>().unwrap() < 404
}

#[tokio::test]
async fn a_run_once_shell_exits_with_its_first_commands_status() {
    for (shell, old) in [("bash", false), ("bash", true), ("zsh", false)] {
        if !["/bin", "/usr/bin"]
            .iter()
            .any(|d| Path::new(d).join(shell).exists())
        {
            continue;
        }
        let home = tempfile::tempdir().unwrap();
        for file in [
            ".bashrc",
            ".profile",
            ".bash_logout",
            ".zshrc",
            ".zlogin",
            ".zlogout",
        ] {
            std::fs::write(home.path().join(file), "exit 99\n").unwrap();
        }
        std::fs::write(home.path().join(".inputrc"), "set history-size 0\n").unwrap();
        for (input, status) in [
            ("(exit 7)\r", Some(7)),
            ("true\r", Some(0)),
            ("printf '> '; read x; (exit $x)\r~6\r", Some(6)),
            // Neither an empty line, a lone ^D nor an abandoned line runs anything.
            ("\r~\r~\x04~(exit 8)\r", Some(8)),
            ("(exit 5)\x15(exit 4)\r", Some(4)),
            ("exit 9\r", Some(9)),
            // The command finds nothing of the hook in its environment.
            (
                "env | grep -e COCKPIT_TERMINAL -e ^PROMPT_COMMAND -e ^PS1\r",
                Some(1),
            ),
            ("if true; then\r~false; fi\r", Some(1)),
            ("IFS=24; (exit 124)\r", Some(124)),
            (
                "setopt shwordsplit 2>/dev/null; IFS=24; (exit 124)\r",
                Some(124),
            ),
            ("(exit 5)", None),
            ("  # exit 5\r", (shell == "zsh").then_some(127)),
            (
                "# exit 5\r~(exit 6)\r",
                Some(if shell == "zsh" { 127 } else { 6 }),
            ),
        ] {
            let (got, commands) = run_in(shell, old, true, home.path(), "true", input).await;
            assert_eq!(got, status, "{shell} {old}: {input:?}");
            let ran = status.filter(|status| *status != 9);
            let ran = ran.map(|s| {
                match old || system_shell(shell).is_some_and(|path| without_ps0(&path)) {
                    true => json!({ "status": s }),
                    false => json!({"status":s,"ranProposed":input.starts_with("true")}),
                }
            });
            assert_eq!(commands, json!(ran.as_slice()), "{shell} {old}: {input:?}");
        }
    }
}

#[tokio::test]
async fn an_interactive_shell_reports_each_commands_status() {
    for shell in ["bash", "zsh"] {
        if !["/bin", "/usr/bin"]
            .iter()
            .any(|d| Path::new(d).join(shell).exists())
        {
            continue;
        }
        let home = tempfile::tempdir().unwrap();
        for file in [".bashrc", ".bash_logout", ".zshrc", ".zlogin", ".zlogout"] {
            std::fs::write(home.path().join(file), "exit 99\n").unwrap();
        }
        // Shell syntax in the proposal stays data.
        let proposed = r#"(: '] * $(exit 2)' "q\" " \[ `: x` ; exit 7)"#;
        let hidden = "env | grep -e COCKPIT_TERMINAL -e ^PROMPT_COMMAND -e ^PS1";
        let input = [
            proposed,
            "", // an empty line runs nothing
            "(exit 3)",
            &format!(" abandoned\x03~\r{}", ANSWER.0), // after an empty line
            // Does not parse, which is no command. After a success it would be one in
            // zsh, which then sets $? to 1 itself; an earlier failure's it leaves alone.
            "for )",
            "if true",
            "then false; fi",
            proposed,
            "set -xu",
            "trap 'echo D' DEBUG",
            "false",
            "trap - DEBUG; set +xu",
            "(IFS=12; exit 121)",
            "IFS=12; (exit 121)",
            "setopt shwordsplit 2>/dev/null; (exit 121)",
            hidden,
            "(bash -c 'exit 5'; exit 6)",
            " \x15exec sh",
            "false",
            "exit 4",
        ]
        .join("\r~")
            + "\r";
        let (exit, reported) = run_in(shell, false, false, home.path(), proposed, &input).await;
        assert_eq!(exit, Some(4), "{shell}");
        let expected = [
            (7, 1),
            (3, 0),
            (1, 0),
            (1, 0),
            (7, 1),
            (0, 0),
            (0, 0),
            (1, 0),
            (0, 0),
            (121, 0),
            (121, 0),
            (121, 0),
            (1, 0),
            (6, 0),
        ];
        // Without PS0 only the statuses are known.
        let known = !system_shell(shell).is_some_and(|path| without_ps0(&path));
        let command = |s: i32, p: bool| match known {
            true => json!({"status":s,"ranProposed":p}),
            false => json!({ "status": s }),
        };
        let expected = expected.map(|(s, p)| command(s, p == 1));
        assert_eq!(reported, json!(expected), "{shell}");
        // A line that a command put in the history is not one that ran.
        let input = "history -s true; print -s true; false\r~true\r~exit 4\r";
        let (_, reported) = run_in(shell, false, false, home.path(), "true", input).await;
        let expected = [(1, false), (0, true)].map(|(s, p)| command(s, p));
        assert_eq!(reported, json!(expected), "{shell}");
        if !known {
            continue;
        }
        // Neither another case nor another line break is the same command.
        let input = "shopt -s nocasematch\r~if true; then FALSE; fi\r~if true\r~then false; fi\r~\
            if true; then false; fi\r~exit 4\r";
        let proposed = "if true; then false; fi";
        let (_, reported) = run_in(shell, false, false, home.path(), proposed, input).await;
        let ran: Vec<_> = reported.as_array().unwrap().iter().collect();
        let ran: Vec<_> = ran.iter().map(|c| c["ranProposed"] == true).collect();
        let last = ran.len() - 1;
        assert!(
            ran[last] && !ran[..last].contains(&true),
            "{shell}: {reported}"
        );
    }
}

/// Yolo stops the agent's wait, not the user's work: the terminal stays open and
/// its result arrives as mail.
#[tokio::test]
async fn never_waits_switch_to_yolo_releases_user_actions_and_keeps_terminals_open() {
    // Terminals need a bash or zsh login shell.
    if supported_shell().is_err() {
        return;
    }
    let (temp, store) = store();
    let session = session(&store, &temp);
    assert_eq!(turn(&session).await, None);
    for (name, arguments) in [
        ("terminal", json!({"prompt":"log in","wait":"blocking"})),
        (
            "user_script",
            json!({"prompt":"log in","code":"1","wait":"blocking"}),
        ),
    ] {
        session.set_mode(PermissionMode::Manual).unwrap();
        let state = session.state.clone();
        let waiting = tokio::spawn(async move {
            let state = state.lock().await;
            call(&state, name, arguments).await
        });
        let id = tokio::time::timeout(Duration::from_secs(20), async {
            loop {
                let changed = session.control.changed.notified();
                tokio::pin!(changed);
                changed.as_mut().enable();
                let mut queue = session.user_queue().into_iter();
                let item = queue.find(|item| item.wait == "blocking");
                let waiters = session
                    .control
                    .terminals
                    .queue_waiters
                    .lock()
                    .unwrap()
                    .len();
                if let Some(item) = item.filter(|_| waiters == 1) {
                    break item.id;
                }
                changed.await;
            }
        })
        .await
        .unwrap();
        session.set_mode(PermissionMode::Yolo).unwrap();
        let result = tokio::time::timeout(Duration::from_secs(20), waiting)
            .await
            .expect("the switch releases the agent")
            .unwrap()
            .unwrap();
        assert!(result.contains("switched to yolo"), "{result}");
        let items = session.user_queue();
        let item = items.iter().find(|item| item.id == id).unwrap();
        assert!(item.wait == "whenever" && !item.status.is_final());
        if name == "terminal" {
            assert_eq!(session.terminals()[0].status, "running");
            session.terminal_close(&id, None, None).await.unwrap();
            let journal = session.control.journal.lock().unwrap();
            assert!(journal.histories["root"].iter().any(|event| matches!(
                event,
                HistoryEvent::Message { text, .. } if text.contains(&id)
            )));
        }
    }
    session.shutdown().await.unwrap();
}

#[tokio::test]
async fn results_carry_the_commands_status_and_the_users_verdict() {
    let Ok((shell, _)) = supported_shell() else {
        return;
    };
    let (temp, store) = store();
    let session = session(&store, &temp);
    assert_eq!(turn(&session).await, None);
    {
        let state = session.state.lock().await;
        for (arguments, error) in [
            (json!({"prompt":"x","mode":"command"}), "needs a command"),
            (json!({"prompt":"x","mode":"other"}), "mode must be"),
        ] {
            let got = call(&state, "terminal", arguments).await.unwrap_err();
            assert!(got.contains(error), "{got}");
        }
    }
    for (verdict, expected) in [
        (None, Value::Null),
        (Some(Verdict::Worked), json!("worked")),
        (Some(Verdict::DidNotWork), json!("did_not_work")),
    ] {
        let open = json!({"prompt":"x","wait":"whenever"});
        let open = call(&*session.state.lock().await, "terminal", open).await;
        let open: Value = serde_json::from_str(&open.unwrap()).unwrap();
        let id = open["terminalId"].as_str().unwrap();
        session.user_queue_open(id).await.unwrap();
        session.terminal_close(id, None, verdict).await.unwrap();
        let mail = session.control.journal.lock().unwrap().histories["root"].clone();
        let told = mail.iter().rev().find_map(|event| match event {
            HistoryEvent::Message { text, .. } if text.contains(id) => Some(text.clone()),
            _ => None,
        });
        let told = told.unwrap();
        let result = &told[told.find('{').unwrap()..];
        let result: Value = serde_json::from_str(result).unwrap();
        assert_eq!(result["userVerdict"], expected);
    }
    let arguments = json!({"command":"(exit 3)","mode":"command"});
    let result = result_of(&session, arguments, "\r", true).await;
    assert_eq!(result["ended"], "shell_exited");
    // As the account's shell knows it: a bash before 4.4 (macOS's) cannot tell.
    let command = match without_ps0(Path::new(&shell)) {
        false => json!({"status":3,"ranProposed":true}),
        true => json!({ "status": 3 }),
    };
    assert_eq!(result["commands"], json!([command]));
    assert_eq!(result["shellStatus"], 3);
    assert_eq!(result["proposedSubmitted"], true);
    session.shutdown().await.unwrap();
}

#[tokio::test]
async fn the_frozen_tool_names_the_shell_whatever_its_description() {
    let (temp, store) = store();
    let provider = store.directories().config.join("providers/p.json");
    let mut value: Value = serde_json::from_slice(&std::fs::read(&provider).unwrap()).unwrap();
    value["models"]["m"]["tools"] = json!({"terminal":{"name":"ask_shell","description":"Mine."}});
    std::fs::write(provider, value.to_string()).unwrap();
    let store = ConfigStore::load(store.directories()).unwrap();
    let session = session(&store, &temp);
    assert_eq!(turn(&session).await, None);
    let state = session.state.lock().await;
    for tools in [state.definitions(), state.available_definitions()] {
        let tool = tools.iter().find(|d| d.is_user_terminal()).unwrap();
        assert!(
            tool.description
                .starts_with("Mine. The user's login shell is "),
            "{}",
            tool.description
        );
        if let Ok((_, shell)) = supported_shell() {
            assert!(tool.description.contains(&format!(" is {shell}:")));
        }
    }
    drop(state);
    session.shutdown().await.unwrap();
}

#[tokio::test]
async fn output_shared_with_a_script_is_mailed_past_its_files() {
    if supported_shell().is_err() {
        return;
    }
    let (temp, store) = store();
    let session = session(&store, &temp);
    assert_eq!(turn(&session).await, None);
    let state = session.state.clone();
    let script = tokio::spawn(async move {
        let code =
            "r = terminal(prompt='log in', command='echo sec''ret', share='output')\nprint(r)\nr";
        call(&*state.lock().await, "script", json!({ "code": code })).await
    });
    let (id, terminal) = until(&session, "no terminal opened", || {
        let open = session.control.terminals.user.lock().unwrap();
        open.iter().next().map(|(id, t)| (id.clone(), t.clone()))
    })
    .await;
    let typed = on_screen("echo secret");
    shows(&session, &terminal, "no command was typed", typed).await;
    session.terminal_close(&id, None, None).await.unwrap();
    let result = script.await.unwrap().unwrap();
    assert!(
        result.contains("delivered as a message") && !result.contains("echo"),
        "{result}"
    );
    let history = session.control.journal.lock().unwrap().histories["root"].clone();
    assert!(history.iter().any(|event| matches!(event,
        HistoryEvent::Message { text, .. } if text.contains(&id) && text.contains("echo sec"))));
    session.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_session_started_unattended_offers_nonblocking_terminal_with_frontend() {
    let (temp, store) = store();
    let session = session(&store, &temp);
    session.set_mode(PermissionMode::Unattended).unwrap();
    assert_eq!(turn(&session).await, None);
    let frozen = native(&session).await;
    assert!(frozen.1);
    assert!(discovered(&*session.state.lock().await).await);
    // Explicit blocking wait never waits for a person in unattended mode: it is
    // treated as whenever and queues cleanly; non-blocking queues cleanly.
    let ok = call(
        &*session.state.lock().await,
        "terminal",
        json!({"prompt":"x","wait":"blocking"}),
    )
    .await
    .unwrap();
    assert!(ok.contains("queued"), "{ok}");
    let item = session
        .user_queue()
        .into_iter()
        .find(|i| i.id == serde_json::from_str::<serde_json::Value>(&ok).unwrap()["id"])
        .unwrap();
    assert_eq!(item.wait, "whenever", "blocking is coerced to whenever");
    // Switching between unattended and attended announces wait-mode changes once per transition.
    for (mode, count, text) in [
        (PermissionMode::Manual, 1, "blocking and non-blocking"),
        (PermissionMode::Unattended, 2, "whenever"),
        (PermissionMode::Auto, 3, "blocking and non-blocking"),
    ] {
        session.set_mode(mode).unwrap();
        for _ in 0..2 {
            assert_eq!(turn(&session).await, None);
            let told = notices(&session, "root");
            assert!(
                told.len() == count && told[count - 1].contains(text),
                "{told:?}"
            );
        }
        assert_eq!(native(&session).await, frozen);
    }
    session.shutdown().await.unwrap();
}

#[tokio::test]
async fn script_discovers_the_native_terminal_in_all_modes_with_frontend() {
    let (temp, store) = store();
    let session = session(&store, &temp);
    assert_eq!(turn(&session).await, None);
    let frozen = native(&session).await;
    assert!(frozen.1);
    for mode in [
        PermissionMode::Auto,
        PermissionMode::Unattended,
        PermissionMode::Yolo,
        PermissionMode::Manual,
    ] {
        session.set_mode(mode).unwrap();
        assert_eq!(turn(&session).await, None);
        let state = session.state.lock().await;
        assert!(discovered(&state).await, "mode {mode:?}");
        let error = call(&state, "terminal", json!({"prompt":" "}))
            .await
            .unwrap_err();
        assert!(error.contains("prompt required"), "{mode:?}: {error}");
        drop(state);
        assert_eq!(native(&session).await, frozen);
    }
    session.shutdown().await.unwrap();
}

#[tokio::test]
async fn compaction_keeps_native_terminal_across_modes_with_frontend() {
    let (temp, store) = store();
    let session = session(&store, &temp);
    assert_eq!(turn(&session).await, None);
    let attended = native(&session).await;
    assert!(attended.1);
    let id = session.id();
    session.shutdown().await.unwrap();
    let live = Session::resume(store.clone(), &id, Default::default()).unwrap();
    live.enable_user_terminals().unwrap();
    live.set_mode(PermissionMode::Unattended).unwrap();
    assert_eq!(finish(live.compact(None)).await, None);
    let (tools, has) = native(&live).await;
    assert!(has);
    assert_eq!(tools, attended.0);
    assert_eq!(turn(&live).await, None);
    assert!(discovered(&*live.state.lock().await).await);
    live.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_session_without_a_frontend_never_gets_the_terminal() {
    let (temp, store) = store();
    let cwd = temp.path().canonicalize().unwrap();
    let session = Session::create(store, cwd, Default::default()).unwrap();
    for mode in [
        PermissionMode::Manual,
        PermissionMode::Unattended,
        PermissionMode::Auto,
        PermissionMode::Yolo,
    ] {
        session.set_mode(mode).unwrap();
        assert_eq!(turn(&session).await, None);
        assert_eq!(finish(session.compact(None)).await, None);
        assert!(!native(&session).await.1);
        let state = session.state.lock().await;
        assert!(!state.offers_user_terminal() && !discovered(&state).await);
        assert!(
            call(&state, "terminal", json!({"prompt":"x"}))
                .await
                .is_err()
        );
    }
    assert!(notices(&session, "root").is_empty());
    session.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_terminal_session_refuses_resume_without_a_frontend_in_every_mode() {
    let (temp, store) = store();
    let session = session(&store, &temp);
    let id = session.id();
    assert_eq!(turn(&session).await, None);
    session.shutdown().await.unwrap();
    let session = Session::resume(store, &id, Default::default()).unwrap();
    for mode in [PermissionMode::Manual, PermissionMode::Unattended] {
        session.set_mode(mode).unwrap();
        let error = turn(&session).await.unwrap();
        assert!(
            error.contains("requires an interactive terminal frontend"),
            "{mode:?}: {error}"
        );
    }
    session.shutdown().await.unwrap();
}
