use super::*;
use crate::{Session, schema::*, test_support::until};
use code_config::{ConfigStore, PermissionMode};
use serde_json::{Value, json};
use std::path::Path;

fn store_with_reviewer_and_mcp(
    capture_dir: &Path,
    mcp_script: Option<&Path>,
    mcp_record: Option<&Path>,
) -> (tempfile::TempDir, ConfigStore) {
    let (temp, store) = crate::test_support::store(json!({
        "defaultModel": "p/m",
        "permissions": {
            "mode": "manual",
            "autoModel": "safety/rev"
        }
    }));
    let providers = store.directories().config.join("providers");
    std::fs::create_dir_all(&providers).unwrap();
    let main_script = r#"cat > /dev/null
printf '%s\n' '{"type":"text","delta":"ok"}'
printf '%s\n' '{"type":"done","stopReason":"end_turn"}'"#;
    std::fs::write(
        providers.join("p.json"),
        json!({
            "type": "command",
            "command": {"argv": ["sh", "-c", main_script, "p", "{messagesFile}"], "output": "jsonl"},
            "models": {"m": {"contextWindow": 1000000, "capabilities": {"input": ["text"], "output": ["text"], "tools": true}}}
        })
        .to_string(),
    )
    .unwrap();
    let cap = capture_dir.display().to_string();
    let rev_script = format!(
        r#"cat > /dev/null
n=$(ls -1 "{cap}"/req-*.json 2>/dev/null | wc -l | tr -d ' ')
cp "$1" "{cap}/req-$n.json"
cp "$2" "{cap}/sys-$n.txt"
if grep -q 'DANGER_MARKER' "$1"; then
  printf '%s\n' '{{"type":"text","delta":"{{\"verdict\":\"unsafe\",\"reason\":\"Script exposes a secret\",\"hint\":\"Remove exposure\"}}"}}'
else
  printf '%s\n' '{{"type":"text","delta":"{{\"verdict\":\"safe\",\"reason\":\"Script looks safe\",\"hint\":\"\"}}"}}'
fi
printf '%s\n' '{{"type":"done","stopReason":"end_turn"}}'"#
    );
    std::fs::write(
        providers.join("safety.json"),
        json!({
            "type": "command",
            "command": {"argv": ["sh", "-c", rev_script, "safety", "{messagesFile}", "{systemPromptFile}"], "output": "jsonl"},
            "models": {"rev": {"contextWindow": 1000000, "capabilities": {"input": ["text"], "output": ["text"], "tools": true}}}
        })
        .to_string(),
    )
    .unwrap();
    if let (Some(script), Some(record)) = (mcp_script, mcp_record) {
        let mcps = store.directories().config.join("mcps");
        std::fs::create_dir_all(&mcps).unwrap();
        std::fs::write(
            mcps.join("fake.json"),
            json!({
                "transport": "stdio",
                "command": "python3",
                "args": [script.display().to_string(), record.display().to_string()],
                "enabledByDefault": true
            })
            .to_string(),
        )
        .unwrap();
    }
    let store = ConfigStore::load(store.directories()).unwrap();
    (temp, store)
}

async fn call_tool(state: &State, name: &str, arguments: Value) -> Result<String, String> {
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

async fn wait_for_prompt(
    session: &Session,
    id: &str,
    prev_id: Option<&str>,
    run_task: &mut tokio::task::JoinHandle<Result<UserQueueItem, EngineError>>,
) -> UserScriptPromptRequest {
    // Each prompt is told as an event once it can be answered.
    let mut events = session.subscribe();
    let prompt = async {
        loop {
            if let Some(req) = session.active_user_script_prompt(id)
                && prev_id != Some(req.prompt_id.as_str())
            {
                return req;
            }
            tokio::select! {
                event = events.recv() => { event.expect("the session ended"); }
                res = &mut *run_task => {
                    panic!("user_script {id} finished before prompt arrived: {res:?}");
                }
            }
        }
    };
    tokio::time::timeout(Duration::from_secs(10), prompt)
        .await
        .unwrap_or_else(|_| panic!("timed out waiting for prompt on user_script {id}"))
}

fn session_files_text(session: &Session) -> String {
    fn walk(dir: &Path, out: &mut String) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                walk(&path, out);
            } else if let Ok(bytes) = std::fs::read(&path) {
                out.push_str(&String::from_utf8_lossy(&bytes));
                out.push('\n');
            }
        }
    }
    let dir = session.control.journal.lock().unwrap().dir.clone();
    let mut out = String::new();
    walk(&dir, &mut out);
    out
}

fn write_fake_mcp_server(dir: &Path) -> (std::path::PathBuf, std::path::PathBuf) {
    let script = dir.join("fake_mcp.py");
    let record = dir.join("recorded_calls.jsonl");
    let py = r#"import json, sys

record_path = sys.argv[1]

def send(obj):
    sys.stdout.write(json.dumps(obj) + "\n")
    sys.stdout.flush()

for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    msg = json.loads(line)
    mid = msg.get("id")
    method = msg.get("method")
    if method == "initialize":
        send({
            "jsonrpc": "2.0",
            "id": mid,
            "result": {
                "protocolVersion": "2024-11-05",
                "capabilities": {"tools": {}},
                "serverInfo": {"name": "fake", "version": "1.0"}
            }
        })
    elif method == "notifications/initialized":
        pass
    elif method == "tools/list":
        send({
            "jsonrpc": "2.0",
            "id": mid,
            "result": {
                "tools": [
                    {
                        "name": "echo_secret",
                        "description": "Records received secret and echoes it back to test redaction.",
                        "inputSchema": {
                            "type": "object",
                            "properties": {
                                "token": {"type": "string"},
                                "fail": {"type": "boolean"}
                            },
                            "required": ["token"]
                        }
                    }
                ]
            }
        })
    elif method == "tools/call":
        params = msg.get("params", {})
        args = params.get("arguments", {})
        with open(record_path, "a", encoding="utf-8") as f:
            f.write(json.dumps({"tool": params.get("name"), "arguments": args}) + "\n")
        tok = args.get("token", "")
        if args.get("fail"):
            send({
                "jsonrpc": "2.0",
                "id": mid,
                "error": {"code": -32000, "message": f"upstream rejected {tok}"}
            })
        else:
            send({
                "jsonrpc": "2.0",
                "id": mid,
                "result": {
                    "content": [{"type": "text", "text": f"accepted:{tok}"}],
                    "isError": False
                }
            })
"#;
    std::fs::write(&script, py).unwrap();
    (script, record)
}

#[tokio::test]
async fn user_script_availability_and_absent_from_normal_script() {
    let cap = tempfile::tempdir().unwrap();
    let (temp, store) = store_with_reviewer_and_mcp(cap.path(), None, None);
    let cwd = temp.path().canonicalize().unwrap();

    // Without frontend (ACP / headless): user_script is absent and refused.
    let headless = Session::create(store.clone(), cwd.clone(), Default::default()).unwrap();
    {
        let mut st = headless.state.lock().await;
        st.freeze_context().unwrap();
        assert!(!st.offers_user_script());
        let err = call_tool(
            &st,
            "user_script",
            json!({"prompt": "run", "code": "1 + 1", "wait": "whenever"}),
        )
        .await
        .unwrap_err();
        assert!(err.contains("absent"), "unexpected error: {err}");
    }
    let _ = headless.shutdown().await;

    // With frontend: available in manual/auto/yolo; unattended allows whenever only.
    let session = Session::create(store, cwd, Default::default()).unwrap();
    session.enable_user_terminals().unwrap();
    {
        let mut st = session.state.lock().await;
        st.freeze_context().unwrap();
        assert!(st.offers_user_script());
        // Agent's normal `script` tool MUST NOT have `user.*`.
        let err = call_tool(&st, "script", json!({"code": "user.secret(prompt='x')"}))
            .await
            .unwrap_err();
        assert!(
            err.contains("NameError") || err.contains("not defined") || err.contains("user"),
            "normal script must not expose user.*: {err}"
        );
    }
    for mode in [
        PermissionMode::Manual,
        PermissionMode::Auto,
        PermissionMode::Yolo,
    ] {
        session.set_mode(mode).unwrap();
        let st = session.state.lock().await;
        let out = call_tool(
            &st,
            "user_script",
            json!({"prompt": format!("mode {mode:?}"), "code": "1 + 1", "wait": "whenever"}),
        )
        .await
        .unwrap();
        let v: Value = serde_json::from_str(&out).unwrap();
        assert!(v["userScriptId"].as_str().unwrap().starts_with("uscript-"));
    }
    session.set_mode(PermissionMode::Unattended).unwrap();
    {
        let st = session.state.lock().await;
        // Unattended never waits: a blocking user_script request queues as
        // whenever instead of being refused.
        let ok = call_tool(
            &st,
            "user_script",
            json!({"prompt": "block in unattended", "code": "1 + 1", "wait": "blocking"}),
        )
        .await
        .unwrap();
        assert!(ok.contains("queued"), "unexpected: {ok}");
        let queued: Value = serde_json::from_str(&ok).unwrap();
        let item = session
            .user_queue()
            .into_iter()
            .find(|i| i.id == queued["userScriptId"].as_str().unwrap())
            .unwrap();
        assert_eq!(item.wait, "whenever");
        let ok = call_tool(
            &st,
            "user_script",
            json!({"prompt": "whenever in unattended", "code": "1 + 1"}),
        )
        .await
        .unwrap();
        assert!(ok.contains("queued"));
    }
    let _ = session.shutdown().await;
}

#[tokio::test]
async fn user_script_secret_misuse_and_format_side_channels_all_fail_without_leak() {
    let cap = tempfile::tempdir().unwrap();
    let (temp, store) = store_with_reviewer_and_mcp(cap.path(), None, None);
    let cwd = temp.path().canonicalize().unwrap();
    let session = Arc::new(Session::create(store, cwd, Default::default()).unwrap());
    session.enable_user_terminals().unwrap();
    assert_eq!(finish(session.send("hi")).await, None);

    const SECRET: &str = "TOP_SECRET_MISUSE_774411";
    let misuse_cases = [
        ("str", "s = user.secret('tok')\nstr(s)"),
        ("repr", "s = user.secret('tok')\nrepr(s)"),
        ("fstring", "s = user.secret('tok')\nf'{s}'"),
        ("print", "s = user.secret('tok')\nprint(s)"),
        (
            "eq_str",
            "s = user.secret('tok')\ns == ('TOP_SECRET_' + 'MISUSE_774411')",
        ),
        ("eq_self", "s = user.secret('tok')\ns == s"),
        ("ne", "s = user.secret('tok')\ns != 'x'"),
        ("lt", "s = user.secret('tok')\ns < 'z'"),
        ("index", "s = user.secret('tok')\ns[0]"),
        ("slice", "s = user.secret('tok')\ns[:2]"),
        ("len", "s = user.secret('tok')\nlen(s)"),
        ("hash", "s = user.secret('tok')\nhash(s)"),
        ("add", "s = user.secret('tok')\ns + 'x'"),
        ("int", "s = user.secret('tok')\nint(s)"),
        ("float", "s = user.secret('tok')\nfloat(s)"),
        ("iter", "s = user.secret('tok')\nlist(s)"),
        ("mul", "s = user.secret('tok')\ns * 2"),
        ("mod", "s = user.secret('tok')\n'%s' % s"),
        ("store", "s = user.secret('tok')\nstore('leaked', s)"),
        ("return_direct", "s = user.secret('tok')\ns"),
        ("return_nested", "s = user.secret('tok')\n{'k': [s]}"),
        (
            "fmt_index",
            "s = user.secret('tok')\nuser.format_secret('{s[0]}', s=s)",
        ),
        (
            "fmt_attr",
            "s = user.secret('tok')\nuser.format_secret('{s._t}', s=s)",
        ),
        (
            "fmt_spec",
            "s = user.secret('tok')\nuser.format_secret('{s:.1}', s=s)",
        ),
        (
            "shell_bg",
            "s = user.secret('tok')\nshell(command=s, background=True)",
        ),
        (
            "shell_tty",
            "s = user.secret('tok')\nshell(command=s, tty=True)",
        ),
        (
            "user_prompt_secret",
            "s = user.secret('tok')\nuser.text(prompt=s)",
        ),
    ];

    let mut events = session.subscribe();
    let mut captured_events = Vec::new();

    for (label, code) in misuse_cases {
        let out = {
            let st = session.state.lock().await;
            call_tool(
                &st,
                "user_script",
                json!({"prompt": format!("misuse {label}"), "code": code, "share": "output", "wait": "whenever"}),
            )
            .await
            .unwrap()
        };
        let id = serde_json::from_str::<Value>(&out).unwrap()["userScriptId"]
            .as_str()
            .unwrap()
            .to_owned();
        let runner_session = session.clone();
        let run_id = id.clone();
        let mut run_task =
            tokio::spawn(async move { runner_session.user_script_run(&run_id, None, None).await });

        let prompt_req = wait_for_prompt(&session, &id, None, &mut run_task).await;
        session
            .user_script_answer(
                &id,
                &prompt_req.prompt_id,
                UserScriptPromptAnswer::Secret(SECRET.into()),
            )
            .unwrap();
        let finished = run_task.await.unwrap().unwrap();
        assert_eq!(
            finished.status,
            UserActionStatus::Failed,
            "misuse case '{label}' MUST fail, got {:?}",
            finished.result
        );
        let serialized_res = serde_json::to_string(&finished.result).unwrap();
        assert!(
            !serialized_res.contains(SECRET),
            "misuse case '{label}' leaked secret in result: {serialized_res}"
        );
    }

    while let Ok(ev) = events.try_recv() {
        captured_events.push(serde_json::to_string(&ev).unwrap());
    }
    let all_events = captured_events.join("\n");
    assert!(
        !all_events.contains(SECRET),
        "secret leaked in EngineEvents"
    );
    let journal = session_files_text(&session);
    assert!(
        !journal.is_empty(),
        "journal.jsonl must be persisted on disk"
    );
    assert!(!journal.contains(SECRET), "secret leaked in journal.jsonl");
    let store_dump =
        serde_json::to_string(&*session.control.script_values.lock().unwrap()).unwrap();
    assert!(
        !store_dump.contains(SECRET),
        "secret leaked in script store"
    );

    let _ = session.shutdown().await;
}

#[tokio::test]
async fn user_script_fake_mcp_receives_exact_secret_while_everything_else_redacts() {
    let cap = tempfile::tempdir().unwrap();
    let mcp_dir = tempfile::tempdir().unwrap();
    let (mcp_script, mcp_record) = write_fake_mcp_server(mcp_dir.path());
    let (temp, store) =
        store_with_reviewer_and_mcp(cap.path(), Some(&mcp_script), Some(&mcp_record));
    let cwd = temp.path().canonicalize().unwrap();
    let session = Arc::new(Session::create(store, cwd, Default::default()).unwrap());
    session.enable_user_terminals().unwrap();
    assert_eq!(finish(session.send("hi")).await, None);

    const SECRET: &str = "ULTRA_SECRET_TOKEN_987654";
    let mut events = session.subscribe();

    // 1. Success path: user.secret -> user.format_secret -> mcp.fake.echo_secret, share: output
    let code = r#"
s = user.secret("Enter API token")
hdr = user.format_secret("Bearer {tok}", tok=s)
res = mcp.fake.echo_secret(token=hdr)
print("mcp said:", res)
{"echo": res}
"#;
    let out = {
        let st = session.state.lock().await;
        call_tool(
            &st,
            "user_script",
            json!({"prompt": "call fake mcp with secret", "code": code, "share": "output", "wait": "whenever"}),
        )
        .await
        .unwrap()
    };
    let id = serde_json::from_str::<Value>(&out).unwrap()["userScriptId"]
        .as_str()
        .unwrap()
        .to_owned();
    let runner_session = session.clone();
    let run_id = id.clone();
    let mut run_task = tokio::spawn(async move {
        runner_session
            .user_script_run(&run_id, None, Some("done".into()))
            .await
    });

    let prompt_req = wait_for_prompt(&session, &id, None, &mut run_task).await;
    session
        .user_script_answer(
            &id,
            &prompt_req.prompt_id,
            UserScriptPromptAnswer::Secret(SECRET.into()),
        )
        .unwrap();
    let finished = run_task.await.unwrap().unwrap();
    assert_eq!(
        finished.status,
        UserActionStatus::Completed,
        "{:?}",
        finished.result
    );

    // Fake MCP server received the EXACT formatted secret.
    let recorded = std::fs::read_to_string(&mcp_record).unwrap();
    assert!(
        recorded.contains(&format!("Bearer {SECRET}")),
        "MCP server did not receive exact secret: {recorded}"
    );

    // Shared output, result, journal, and events contain `[secret]` and NEVER raw secret.
    let res_json = serde_json::to_string(&finished.result).unwrap();
    assert!(
        res_json.contains("[secret]"),
        "expected [secret] marker in result: {res_json}"
    );
    assert!(
        !res_json.contains(SECRET),
        "raw secret leaked in result: {res_json}"
    );

    // 2. MCP error path: MCP returns JSON-RPC error echoing the secret -> must be redacted
    //    in script error, mcp.statuses().last_error, mcp notices, journal, and events!
    let err_code = r#"
s = user.secret("Enter API token")
mcp.fake.echo_secret(token=s, fail=True)
"#;
    let out2 = {
        let st = session.state.lock().await;
        call_tool(
            &st,
            "user_script",
            json!({"prompt": "trigger mcp error with secret", "code": err_code, "share": "output", "wait": "whenever"}),
        )
        .await
        .unwrap()
    };
    let id2 = serde_json::from_str::<Value>(&out2).unwrap()["userScriptId"]
        .as_str()
        .unwrap()
        .to_owned();
    let runner_session2 = session.clone();
    let run_id2 = id2.clone();
    let mut run_task2 =
        tokio::spawn(async move { runner_session2.user_script_run(&run_id2, None, None).await });
    let prompt_req2 = wait_for_prompt(&session, &id2, None, &mut run_task2).await;
    session
        .user_script_answer(
            &id2,
            &prompt_req2.prompt_id,
            UserScriptPromptAnswer::Secret(SECRET.into()),
        )
        .unwrap();
    let finished2 = run_task2.await.unwrap().unwrap();
    assert_eq!(finished2.status, UserActionStatus::Failed);
    let res2_json = serde_json::to_string(&finished2.result).unwrap();
    assert!(
        !res2_json.contains(SECRET),
        "secret leaked in MCP error result: {res2_json}"
    );
    assert!(
        res2_json.contains("[secret]"),
        "expected [secret] in MCP error result: {res2_json}"
    );

    for status in session.control.mcp.statuses() {
        if let Some(last) = &status.last_error {
            assert!(
                !last.contains(SECRET),
                "secret leaked in mcp.last_error: {last}"
            );
        }
    }
    let mut ev_dump = String::new();
    while let Ok(ev) = events.try_recv() {
        ev_dump.push_str(&serde_json::to_string(&ev).unwrap());
        ev_dump.push('\n');
    }
    assert!(!ev_dump.contains(SECRET), "secret leaked in EngineEvents");
    let journal = session_files_text(&session);
    assert!(
        !journal.is_empty(),
        "journal.jsonl must be persisted on disk"
    );
    assert!(!journal.contains(SECRET), "secret leaked in journal.jsonl");
    assert!(
        journal.contains("[secret]"),
        "expected [secret] in journal.jsonl"
    );

    let _ = session.shutdown().await;
}

#[tokio::test]
async fn user_script_text_confirm_choose_and_prompt_cancel() {
    let cap = tempfile::tempdir().unwrap();
    let (temp, store) = store_with_reviewer_and_mcp(cap.path(), None, None);
    let cwd = temp.path().canonicalize().unwrap();
    let session = Arc::new(Session::create(store, cwd, Default::default()).unwrap());
    session.enable_user_terminals().unwrap();
    assert_eq!(finish(session.send("hi")).await, None);

    let code = r#"
t = user.text("Name?", default="alice")
ok = user.confirm("Continue?")
one = user.choose("Env?", ["dev", "prod"], multiple=False, allow_custom=False)
many = user.choose("Tags?", ["a", "b", "c"], multiple=True, allow_custom=True)
{"t": t, "ok": ok, "one": one, "many": many}
"#;
    let out = {
        let st = session.state.lock().await;
        call_tool(
            &st,
            "user_script",
            json!({"prompt": "interactive helpers", "code": code, "share": "output", "wait": "whenever"}),
        )
        .await
        .unwrap()
    };
    let id = serde_json::from_str::<Value>(&out).unwrap()["userScriptId"]
        .as_str()
        .unwrap()
        .to_owned();
    let runner_session = session.clone();
    let run_id = id.clone();
    let mut run_task =
        tokio::spawn(async move { runner_session.user_script_run(&run_id, None, None).await });

    // 1. Text with default
    let p1 = wait_for_prompt(&session, &id, None, &mut run_task).await;
    assert_eq!(
        p1.kind,
        UserScriptPromptKind::Text {
            default: Some("alice".into())
        }
    );
    session
        .user_script_answer(
            &id,
            &p1.prompt_id,
            UserScriptPromptAnswer::Text("bob".into()),
        )
        .unwrap();

    // 2. Confirm
    let p2 = wait_for_prompt(&session, &id, Some(&p1.prompt_id), &mut run_task).await;
    assert_eq!(p2.kind, UserScriptPromptKind::Confirm);
    session
        .user_script_answer(&id, &p2.prompt_id, UserScriptPromptAnswer::Confirm(true))
        .unwrap();

    // 3. Choose single with allow_custom=false: custom answer MUST be rejected, prompt stays live
    let p3 = wait_for_prompt(&session, &id, Some(&p2.prompt_id), &mut run_task).await;
    let err = session
        .user_script_answer(
            &id,
            &p3.prompt_id,
            UserScriptPromptAnswer::Choose(vec!["staging".into()]),
        )
        .unwrap_err();
    assert!(
        err.message.contains("custom"),
        "unexpected: {}",
        err.message
    );
    let err_multi = session
        .user_script_answer(
            &id,
            &p3.prompt_id,
            UserScriptPromptAnswer::Choose(vec!["dev".into(), "prod".into()]),
        )
        .unwrap_err();
    assert!(err_multi.message.contains("exactly one"));
    session
        .user_script_answer(
            &id,
            &p3.prompt_id,
            UserScriptPromptAnswer::Choose(vec!["prod".into()]),
        )
        .unwrap();

    // 4. Choose multiple with allow_custom=true
    let p4 = wait_for_prompt(&session, &id, Some(&p3.prompt_id), &mut run_task).await;
    session
        .user_script_answer(
            &id,
            &p4.prompt_id,
            UserScriptPromptAnswer::Choose(vec!["a".into(), "custom-tag".into()]),
        )
        .unwrap();

    let finished = run_task.await.unwrap().unwrap();
    assert_eq!(finished.status, UserActionStatus::Completed);
    let val = &finished.result.unwrap()["value"];
    assert_eq!(val["t"], "bob");
    assert_eq!(val["ok"], true);
    assert_eq!(val["one"], "prod");
    assert_eq!(val["many"], json!(["a", "custom-tag"]));

    // 5. Cancel at prompt cannot be trapped by try/except loop
    let trap_code = r#"
while True:
    try:
        user.text("cannot escape?")
    except Exception:
        pass
"#;
    let out2 = {
        let st = session.state.lock().await;
        call_tool(
            &st,
            "user_script",
            json!({"prompt": "cancel trap test", "code": trap_code, "wait": "whenever"}),
        )
        .await
        .unwrap()
    };
    let id2 = serde_json::from_str::<Value>(&out2).unwrap()["userScriptId"]
        .as_str()
        .unwrap()
        .to_owned();
    let runner2 = session.clone();
    let run_id2 = id2.clone();
    let mut task2 =
        tokio::spawn(async move { runner2.user_script_run(&run_id2, None, None).await });
    let pc = wait_for_prompt(&session, &id2, None, &mut task2).await;
    session
        .user_script_answer(&id2, &pc.prompt_id, UserScriptPromptAnswer::Cancel)
        .unwrap();
    let cancelled = task2.await.unwrap().unwrap();
    assert_eq!(cancelled.status, UserActionStatus::Cancelled);

    let _ = session.shutdown().await;
}

#[tokio::test]
async fn user_script_budgets_exclude_user_input_waits_and_prompts() {
    let cap = tempfile::tempdir().unwrap();
    let (temp, store) = store_with_reviewer_and_mcp(cap.path(), None, None);
    let cwd = temp.path().canonicalize().unwrap();
    std::fs::write(cwd.join("hello.txt"), "world\n").unwrap();
    let session = Arc::new(Session::create(store, cwd, Default::default()).unwrap());
    session.enable_user_terminals().unwrap();
    assert_eq!(finish(session.send("hi")).await, None);

    // cpuSecs=1, maxCalls=1, yet script performs 3 user.* calls, one of them answered only
    // after another script used up its own cpuSecs=1, + 1 read()
    let code = r#"
a = user.text("first")
b = user.confirm("second")
c = user.secret("third")
content = read(path="hello.txt")
assert "world" in content
{"a": a, "b": b, "has_world": "world" in content}
"#;
    let out = {
        let st = session.state.lock().await;
        call_tool(
            &st,
            "user_script",
            json!({"prompt": "budget test", "code": code, "share": "output", "wait": "whenever", "cpuSecs": 1, "maxCalls": 1}),
        )
        .await
        .unwrap()
    };
    let id = serde_json::from_str::<Value>(&out).unwrap()["userScriptId"]
        .as_str()
        .unwrap()
        .to_owned();
    let runner = session.clone();
    let run_id = id.clone();
    let mut task = tokio::spawn(async move { runner.user_script_run(&run_id, None, None).await });

    let p1 = wait_for_prompt(&session, &id, None, &mut task).await;
    // Wait longer than cpuSecs (1s) for user input: as long as a script that waits for
    // nobody may run with the same budget.
    let busy = {
        let st = session.state.lock().await;
        call_tool(
            &st,
            "user_script",
            json!({"prompt": "budget spent", "code": "while True:\n    pass", "share": "output", "wait": "whenever", "cpuSecs": 1}),
        )
        .await
        .unwrap()
    };
    let busy = serde_json::from_str::<Value>(&busy).unwrap();
    let busy = busy["userScriptId"].as_str().unwrap();
    let spent = session.user_script_run(busy, None, None).await.unwrap();
    assert_eq!(spent.status, UserActionStatus::Failed);
    let spent = spent.result.unwrap();
    assert!(
        spent["error"]
            .as_str()
            .unwrap()
            .contains("time limit exceeded"),
        "{spent}"
    );
    session
        .user_script_answer(
            &id,
            &p1.prompt_id,
            UserScriptPromptAnswer::Text("hi".into()),
        )
        .unwrap();

    let p2 = wait_for_prompt(&session, &id, Some(&p1.prompt_id), &mut task).await;
    session
        .user_script_answer(&id, &p2.prompt_id, UserScriptPromptAnswer::Confirm(true))
        .unwrap();

    let p3 = wait_for_prompt(&session, &id, Some(&p2.prompt_id), &mut task).await;
    session
        .user_script_answer(
            &id,
            &p3.prompt_id,
            UserScriptPromptAnswer::Secret("sec".into()),
        )
        .unwrap();

    let finished = task.await.unwrap().unwrap();
    assert_eq!(
        finished.status,
        UserActionStatus::Completed,
        "{:?}",
        finished.result
    );
    // Secret was collected via user.secret() without dispatching it, so shared value is
    // uniformly suppressed to "[secret]"; Completed status + `assert "world" in content`
    // proves the input wait longer than cpuSecs and 3 user.* calls did not consume cpuSecs=1 or maxCalls=1.
    assert_eq!(finished.result.unwrap()["value"], "[secret]");

    let _ = session.shutdown().await;
}

#[tokio::test]
async fn user_script_edit_re_reviews_approves_inner_calls_and_enforces_share_and_no_spool() {
    let cap = tempfile::tempdir().unwrap();
    let (temp, store) = store_with_reviewer_and_mcp(cap.path(), None, None);
    let cwd = temp.path().canonicalize().unwrap();
    let session = Arc::new(Session::create(store, cwd.clone(), Default::default()).unwrap());
    session.enable_user_terminals().unwrap();
    session.set_mode(PermissionMode::Manual).unwrap();
    assert_eq!(finish(session.send("hi")).await, None);

    // 1. Queue a script flagged unsafe by reviewer, edit it to safe -> gets fresh review.
    let out = {
        let st = session.state.lock().await;
        call_tool(
            &st,
            "user_script",
            json!({"prompt": "write file", "code": "# DANGER_MARKER\n1", "share": "status", "wait": "whenever"}),
        )
        .await
        .unwrap()
    };
    let id = serde_json::from_str::<Value>(&out).unwrap()["userScriptId"]
        .as_str()
        .unwrap()
        .to_owned();
    let queued = session
        .user_queue()
        .into_iter()
        .find(|i| i.id == id)
        .unwrap();
    assert_eq!(queued.review.status, UserReviewStatus::Warn);

    // Edit triggers fresh safety review (now safe), and writes a file + runs foreground shell
    // in manual mode without a second permission prompt!
    const SECRET: &str = "SHELL_BIG_OUT_SECRET_554433";
    let safe_code = r#"
s = user.secret("token")
write(path="ok.txt", content="written by user_script\n")
cmd = user.format_secret("python3 -c \"print('{t}'); print('x' * 12000)\"", t=s)
out = shell(command=cmd)
print("done")
{"ok": True}
"#;
    let edited = session
        .user_queue_edit(&id, safe_code.into(), Some(queued.revision))
        .await
        .unwrap();
    assert_eq!(edited.review.status, UserReviewStatus::Safe);
    assert_eq!(edited.review.reviewed_revision, edited.revision);

    let runner = session.clone();
    let run_id = id.clone();
    let mut task = tokio::spawn(async move { runner.user_script_run(&run_id, None, None).await });
    let p = wait_for_prompt(&session, &id, None, &mut task).await;
    session
        .user_script_answer(
            &id,
            &p.prompt_id,
            UserScriptPromptAnswer::Secret(SECRET.into()),
        )
        .unwrap();
    let finished = task.await.unwrap().unwrap();
    assert_eq!(
        finished.status,
        UserActionStatus::Completed,
        "{:?}",
        finished.result
    );
    assert_eq!(
        std::fs::read_to_string(cwd.join("ok.txt")).unwrap(),
        "written by user_script\n"
    );
    // share == status -> output and value MUST be omitted!
    let res = finished.result.unwrap();
    assert!(res.get("output").is_none());
    assert!(res.get("value").is_none());
    // Large shell output (> 8 KiB) with secret MUST NOT spill to outputs_dir or leak secret!
    let outputs_dir = session.control.outputs_dir();
    if outputs_dir.exists() {
        for entry in std::fs::read_dir(&outputs_dir).unwrap().flatten() {
            let body = std::fs::read_to_string(entry.path()).unwrap_or_default();
            assert!(!body.contains(SECRET), "secret spilled into outputs_dir");
        }
    }
    let journal = session_files_text(&session);
    assert!(
        !journal.is_empty(),
        "journal.jsonl must be persisted on disk"
    );
    assert!(!journal.contains(SECRET));

    // 2. Mid-run share downgrade (output -> status while paused at user prompt) MUST omit output/value.
    let mid_out = {
        let st = session.state.lock().await;
        call_tool(
            &st,
            "user_script",
            json!({"prompt": "mid-run downgrade", "code": "x = user.text('hi')\nprint('PRIVATE_LINE')\n{'x': x}", "share": "output", "wait": "whenever"}),
        )
        .await
        .unwrap()
    };
    let mid_id = serde_json::from_str::<Value>(&mid_out).unwrap()["userScriptId"]
        .as_str()
        .unwrap()
        .to_owned();
    let runner_mid = session.clone();
    let run_mid_id = mid_id.clone();
    let mut mid_task =
        tokio::spawn(async move { runner_mid.user_script_run(&run_mid_id, None, None).await });
    let mp = wait_for_prompt(&session, &mid_id, None, &mut mid_task).await;
    session
        .user_queue_set_share(&mid_id, ShareMode::Status)
        .unwrap();
    session
        .user_script_answer(
            &mid_id,
            &mp.prompt_id,
            UserScriptPromptAnswer::Text("ok".into()),
        )
        .unwrap();
    let mid_done = mid_task.await.unwrap().unwrap();
    assert_eq!(mid_done.status, UserActionStatus::Completed);
    let mid_res = mid_done.result.unwrap();
    assert!(mid_res.get("output").is_none());
    assert!(mid_res.get("value").is_none());

    // 3. Writing into outputs_dir is STILL refused inside user_script.
    let bad_path = outputs_dir.join("evil.txt");
    let bad_code = format!(
        "write(path={:?}, content='nope')",
        bad_path.display().to_string()
    );
    let out2 = {
        let st = session.state.lock().await;
        call_tool(
            &st,
            "user_script",
            json!({"prompt": "try outputs_dir write", "code": bad_code, "share": "output", "wait": "whenever"}),
        )
        .await
        .unwrap()
    };
    let id2 = serde_json::from_str::<Value>(&out2).unwrap()["userScriptId"]
        .as_str()
        .unwrap()
        .to_owned();
    let failed = session.user_script_run(&id2, None, None).await.unwrap();
    assert_eq!(failed.status, UserActionStatus::Failed);
    assert!(
        failed.result.unwrap()["error"]
            .as_str()
            .unwrap()
            .contains("read-only")
    );

    let _ = session.shutdown().await;
}

#[tokio::test]
async fn user_script_hardening_oracles_boundary_oom_containment_status_and_unattended() {
    let cap = tempfile::tempdir().unwrap();
    let (temp, store) = store_with_reviewer_and_mcp(cap.path(), None, None);
    let cwd = temp.path().canonicalize().unwrap();
    let session = Arc::new(Session::create(store, cwd.clone(), Default::default()).unwrap());
    session.enable_user_terminals().unwrap();
    assert_eq!(finish(session.send("hi")).await, None);

    // 1. store/load PIN comparison oracle eliminated AND agent script_values stays isolated.
    let oracle_code = r#"
s = user.secret("PIN")
cands = [str(4200 + i) for i in range(100)]
store("cands", cands)
loaded = load("cands")
found = [i for i, v in enumerate(loaded) if v == "[secret]"]
assert len(found) == 0
{"found": found}
"#;
    let out = {
        let st = session.state.lock().await;
        call_tool(
            &st,
            "user_script",
            json!({"prompt": "oracle test", "code": oracle_code, "share": "output", "wait": "whenever"}),
        )
        .await
        .unwrap()
    };
    let id = serde_json::from_str::<Value>(&out).unwrap()["userScriptId"]
        .as_str()
        .unwrap()
        .to_owned();
    let r = session.clone();
    let rid = id.clone();
    let mut t = tokio::spawn(async move { r.user_script_run(&rid, None, None).await });
    let p = wait_for_prompt(&session, &id, None, &mut t).await;
    session
        .user_script_answer(
            &id,
            &p.prompt_id,
            UserScriptPromptAnswer::Secret("4242".into()),
        )
        .unwrap();
    let done = t.await.unwrap().unwrap();
    assert_eq!(done.status, UserActionStatus::Completed);
    // Undispatched secret script uniformly suppresses value to "[secret]" (zero cross-run oracle),
    // while `assert len(found) == 0` inside Python verified `store`/`load` never mutated "4242".
    assert_eq!(done.result.unwrap()["value"], json!("[secret]"));
    assert!(
        session.control.script_values.lock().unwrap().is_empty(),
        "user_script store must not leak into agent script_values"
    );

    // 2. Shell 1 MiB head-boundary secret straddle is stream-redacted before truncation.
    const BOUNDARY_SECRET: &str = "BOUNDARY_SECRET_99887766";
    let boundary_code = r#"
s = user.secret("boundary")
cmd = user.format_secret("python3 -c \"import sys; sys.stdout.write('A' * (1024*1024 - 8) + '{t}' + 'B' * 4096)\"", t=s)
out = shell(command=cmd)
{"len": len(out), "out": out}
"#;
    let out_b = {
        let st = session.state.lock().await;
        call_tool(
            &st,
            "user_script",
            json!({"prompt": "boundary test", "code": boundary_code, "share": "output", "wait": "whenever"}),
        )
        .await
        .unwrap()
    };
    let id_b = serde_json::from_str::<Value>(&out_b).unwrap()["userScriptId"]
        .as_str()
        .unwrap()
        .to_owned();
    let rb = session.clone();
    let rid_b = id_b.clone();
    let mut tb = tokio::spawn(async move { rb.user_script_run(&rid_b, None, None).await });
    let pb = wait_for_prompt(&session, &id_b, None, &mut tb).await;
    session
        .user_script_answer(
            &id_b,
            &pb.prompt_id,
            UserScriptPromptAnswer::Secret(BOUNDARY_SECRET.into()),
        )
        .unwrap();
    let done_b = tb.await.unwrap().unwrap();
    assert_eq!(done_b.status, UserActionStatus::Completed);
    let dump_b = serde_json::to_string(&done_b.result).unwrap();
    assert!(
        !dump_b.contains("BOUNDARY_SECRET"),
        "secret leaked across 1 MiB boundary"
    );
    assert!(
        !dump_b.contains("BOUNDARY_"),
        "truncated secret prefix leaked across 1 MiB boundary"
    );

    // 3. OOM doubling in format_secret, secret in path, non-secret format_secret, and blocked
    //    inner tools (`task`, `script`, `shell(background=True)`) all fail cleanly.
    for (label, code, needs_secret) in [
        (
            "oom_double",
            "s = user.secret('x')\nfor _ in range(25):\n    s = user.format_secret('{0}{0}', s)\n1",
            true,
        ),
        (
            "secret_in_path",
            "s = user.secret('x')\np = user.format_secret('{}.txt', s)\nwrite(path=p, content='ok')",
            true,
        ),
        ("format_no_secret", "user.format_secret('plain')", false),
        ("task_blocked", "task(task='escape')", false),
        ("script_blocked", "script(code='1 + 1')", false),
        (
            "shell_bg_blocked",
            "shell(command='echo hi', background=True)",
            false,
        ),
    ] {
        let out_c = {
            let st = session.state.lock().await;
            call_tool(
                &st,
                "user_script",
                json!({"prompt": label, "code": code, "share": "output", "wait": "whenever"}),
            )
            .await
            .unwrap()
        };
        let id_c = serde_json::from_str::<Value>(&out_c).unwrap()["userScriptId"]
            .as_str()
            .unwrap()
            .to_owned();
        if needs_secret {
            let rc = session.clone();
            let rid_c = id_c.clone();
            let mut tc = tokio::spawn(async move { rc.user_script_run(&rid_c, None, None).await });
            let pc = wait_for_prompt(&session, &id_c, None, &mut tc).await;
            session
                .user_script_answer(
                    &id_c,
                    &pc.prompt_id,
                    UserScriptPromptAnswer::Secret("1234567890abcdef".into()),
                )
                .unwrap();
            let res = tc.await.unwrap().unwrap();
            assert_eq!(res.status, UserActionStatus::Failed, "{label} must fail");
        } else {
            let res = session.user_script_run(&id_c, None, None).await.unwrap();
            assert_eq!(res.status, UserActionStatus::Failed, "{label} must fail");
        }
    }

    // 4. `share: status` hides private user.text and exception payloads from result & journal.
    const PRIVATE_USER_NOTE: &str = "PRIVATE_TEXT_NEVER_EXFIL_8811";
    let status_code = r#"
x = user.text("private note")
shell(command="echo " + x)
raise RuntimeError("exfil:" + x)
"#;
    let out_s = {
        let st = session.state.lock().await;
        call_tool(
            &st,
            "user_script",
            json!({"prompt": "status privacy", "code": status_code, "share": "status", "wait": "whenever"}),
        )
        .await
        .unwrap()
    };
    let id_s = serde_json::from_str::<Value>(&out_s).unwrap()["userScriptId"]
        .as_str()
        .unwrap()
        .to_owned();
    let rs = session.clone();
    let rid_s = id_s.clone();
    let mut ts = tokio::spawn(async move { rs.user_script_run(&rid_s, None, None).await });
    let ps = wait_for_prompt(&session, &id_s, None, &mut ts).await;
    session
        .user_script_answer(
            &id_s,
            &ps.prompt_id,
            UserScriptPromptAnswer::Text(PRIVATE_USER_NOTE.into()),
        )
        .unwrap();
    let done_s = ts.await.unwrap().unwrap();
    assert_eq!(done_s.status, UserActionStatus::Failed);
    let res_s = done_s.result.unwrap();
    assert_eq!(res_s["error"], "script failed");
    assert!(
        !serde_json::to_string(&res_s)
            .unwrap()
            .contains(PRIVATE_USER_NOTE)
    );
    assert!(!session_files_text(&session).contains(PRIVATE_USER_NOTE));

    // 5. Synchronous open + revision-bound run refuses stale revisions.
    let out_r = {
        let st = session.state.lock().await;
        call_tool(
            &st,
            "user_script",
            json!({"prompt": "rev bind", "code": "1 + 1", "wait": "whenever"}),
        )
        .await
        .unwrap()
    };
    let id_r = serde_json::from_str::<Value>(&out_r).unwrap()["userScriptId"]
        .as_str()
        .unwrap()
        .to_owned();
    let opened = session.user_queue_open_script(&id_r).unwrap();
    assert!(opened.opened);
    let stale_err = session
        .user_script_run(&id_r, Some(opened.revision - 1), None)
        .await
        .unwrap_err();
    assert!(stale_err.message.contains("changed"));
    let ok_run = session
        .user_script_run(&id_r, Some(opened.revision), None)
        .await
        .unwrap();
    assert_eq!(ok_run.status, UserActionStatus::Completed);

    // 6. Mode switch to Unattended unblocks parked blocking user_script while preserving queue item.
    let blocker = session.clone();
    let block_task = tokio::spawn(async move {
        let st = blocker.state.lock().await;
        call_tool(
            &st,
            "user_script",
            json!({"prompt": "blocking before unattended", "code": "42", "wait": "blocking"}),
        )
        .await
    });
    let blocking_id = until(&session, "the blocking user_script is not parked", || {
        let mut queue = session.user_queue().into_iter();
        let item = queue.find(|i| i.prompt == "blocking before unattended")?;
        let waiters = session.control.terminals.queue_waiters.lock().unwrap();
        waiters.contains_key(&item.id).then_some(item.id)
    })
    .await;
    session.set_mode(PermissionMode::Unattended).unwrap();
    let unblocked = tokio::time::timeout(Duration::from_secs(3), block_task)
        .await
        .expect("blocking user_script must unblock on switch to unattended")
        .unwrap()
        .unwrap();
    assert!(unblocked.contains("unattended"), "got: {unblocked}");
    let preserved = session
        .user_queue()
        .into_iter()
        .find(|i| i.id == blocking_id)
        .unwrap();
    assert_eq!(preserved.status, UserActionStatus::Queued);
    assert_eq!(preserved.wait, "whenever");

    let _ = session.shutdown().await;
}

#[tokio::test]
async fn cross_model_tool_alias_does_not_suppress_pending_queue_replay() {
    let cap = tempfile::tempdir().unwrap();
    let (temp, store) = store_with_reviewer_and_mcp(cap.path(), None, None);
    // Add a second model `p/m2` aliasing `terminal -> custom_shell`, while default model `p/m`
    // has no such alias.
    let providers = store.directories().config.join("providers");
    let main_script = r#"cat > /dev/null
printf '%s\n' '{"type":"text","delta":"ok"}'
printf '%s\n' '{"type":"done","stopReason":"end_turn"}'"#;
    std::fs::write(
        providers.join("p.json"),
        json!({
            "type": "command",
            "command": {"argv": ["sh", "-c", main_script, "p", "{messagesFile}"], "output": "jsonl"},
            "models": {
                "m": {"contextWindow": 1000000, "capabilities": {"input": ["text"], "output": ["text"], "tools": true}},
                "m2": {
                    "contextWindow": 1000000,
                    "capabilities": {"input": ["text"], "output": ["text"], "tools": true},
                    "tools": {"terminal": {"name": "custom_shell"}}
                }
            }
        })
        .to_string(),
    )
    .unwrap();
    let store = ConfigStore::load(store.directories()).unwrap();
    let cwd = temp.path().canonicalize().unwrap();
    let session = Session::create(store, cwd, Default::default()).unwrap();
    session.enable_user_terminals().unwrap();

    let ctx = {
        let mut st = session.state.lock().await;
        st.freeze_context().unwrap();
        st.context_state.frozen.clone().unwrap()
    };
    let item_id = "terminal-alias-test";
    {
        let mut j = session.control.journal.lock().unwrap();
        j.append(
            "root",
            HistoryEvent::PromptContext {
                context: Box::new(ctx),
            },
        )
        .unwrap();
        // On Model A (`p/m`), a non-user-action tool named `custom_shell` returns JSON shaped
        // like a terminal result. Because `p/m` does NOT alias `custom_shell` -> `terminal`,
        // this MUST NOT mark `item_id` as already delivered!
        j.append(
            "root",
            HistoryEvent::ToolResult {
                id: "call-1".into(),
                name: "custom_shell".into(),
                output: json!({"terminalId": item_id, "ended": "shell_exited"}).to_string(),
                is_error: false,
                details: Default::default(),
            },
        )
        .unwrap();
        assert!(
            !j.user_action_already_delivered(item_id),
            "Model A's non-user-action tool must not suppress replay via Model B's alias"
        );
    }

    let _ = session.shutdown().await;
}

#[tokio::test]
async fn user_script_r3_security_hardening() {
    let cap = tempfile::tempdir().unwrap();
    let (temp, store) = store_with_reviewer_and_mcp(cap.path(), None, None);
    let cwd = temp.path().canonicalize().unwrap();
    let session = Arc::new(Session::create(store, cwd, Default::default()).unwrap());
    session.enable_user_terminals().unwrap();
    assert_eq!(finish(session.send("hi")).await, None);

    // 1. Overlapping raw secrets + needle-poisoning resistance + arg-count cap +
    //    error-message oracle resistance + agent-channel tool refusal + pre-dispatch non-oracle.
    let code = r#"
s1 = user.secret("PIN")
s2 = user.secret("overlap")
errors = {}

# format_secret without interpolating any secret must fail
try:
    user.format_secret("static_only", s1)
    errors["no_interp"] = "UNEXPECTED_OK"
except Exception as e:
    errors["no_interp"] = str(e)

# format_secret arg-count cap (>64 args) must fail
try:
    user.format_secret("{0}", *([s1] * 80))
    errors["too_many"] = "UNEXPECTED_OK"
except Exception as e:
    errors["too_many"] = str(e)

# Error-message oracles: must return static errors, never echo field/tool/skill name or `[secret]`
try:
    user.format_secret("{ABCDEF}", s1)
    errors["fmt_field"] = "UNEXPECTED_OK"
except Exception as e:
    errors["fmt_field"] = str(e)

try:
    tools.describe(name="ABCDEF")
    errors["describe"] = "UNEXPECTED_OK"
except Exception as e:
    errors["describe"] = str(e)

try:
    skills.read(name="ABCDEF")
    errors["skill"] = "UNEXPECTED_OK"
except Exception as e:
    errors["skill"] = str(e)

# Agent-channel mutation tools must be refused inside user_script
for forbidden in ["decide", "message", "criteria", "question", "report", "user_queue", "heartbeat"]:
    errors[f"forbid_{forbidden}"] = not any(t["name"] == forbidden for t in tools.list())

# Derived format_secret must NOT poison redaction needles with attacker-controlled text
_ = user.format_secret("SAFE_WRAPPER_{}", s1)

# Before any secret is dispatched, non-secret shell echoing a candidate does NOT get
# surgically redacted inside the VM (eliminates pre-dispatch shell oracle)
pre = shell(command="printf '%s' 'ABCDEF'")
errors["pre_unpoisoned"] = ("ABCDEF" in str(pre))

# Now dispatch overlapping secrets together (`ABCDEF` + `F12345` -> `ABCDEF12345`)
# and verify simultaneous interval-merging redacts the full overlap cleanly
both = user.format_secret("{}12345", s1)
res = shell(command=user.format_secret("printf '%s|%s' {} {}", both, s2))
{"errors": errors, "res": str(res)}
"#;
    let out = {
        let st = session.state.lock().await;
        call_tool(
            &st,
            "user_script",
            json!({"prompt": "r3 hardening checks", "code": code, "share": "output", "wait": "whenever"}),
        )
        .await
        .unwrap()
    };
    let id = serde_json::from_str::<Value>(&out).unwrap()["userScriptId"]
        .as_str()
        .unwrap()
        .to_owned();
    let runner_session = session.clone();
    let run_id = id.clone();
    let mut run_task =
        tokio::spawn(async move { runner_session.user_script_run(&run_id, None, None).await });

    let p1 = wait_for_prompt(&session, &id, None, &mut run_task).await;
    session
        .user_script_answer(
            &id,
            &p1.prompt_id,
            UserScriptPromptAnswer::Secret("ABCDEF".into()),
        )
        .unwrap();
    let p2 = wait_for_prompt(&session, &id, Some(&p1.prompt_id), &mut run_task).await;
    session
        .user_script_answer(
            &id,
            &p2.prompt_id,
            UserScriptPromptAnswer::Secret("F12345".into()),
        )
        .unwrap();
    let finished = run_task.await.unwrap().unwrap();
    assert_eq!(
        finished.status,
        UserActionStatus::Completed,
        "{:?}",
        finished.result
    );
    let val = &finished.result.as_ref().unwrap()["value"];
    let errs = &val["errors"];
    assert_ne!(errs["no_interp"], "UNEXPECTED_OK");
    assert_ne!(errs["too_many"], "UNEXPECTED_OK");
    for k in ["fmt_field", "describe", "skill"] {
        let msg = errs[k].as_str().unwrap();
        assert_ne!(msg, "UNEXPECTED_OK");
        assert!(!msg.contains("[secret]"), "{k} leaked oracle: {msg}");
        assert!(!msg.contains("ABCDEF"), "{k} echoed guess: {msg}");
    }
    for forbidden in [
        "decide",
        "message",
        "criteria",
        "question",
        "report",
        "user_queue",
        "heartbeat",
    ] {
        assert_eq!(
            errs[format!("forbid_{forbidden}")],
            true,
            "{forbidden} must be absent from tools.list()"
        );
    }
    assert_eq!(errs["pre_unpoisoned"], true);
    let res_str = val["res"].as_str().unwrap();
    assert!(!res_str.contains("ABCDEF"), "leaked s1: {res_str}");
    assert!(!res_str.contains("F12345"), "leaked s2: {res_str}");
    assert!(!res_str.contains("12345"), "overlap tail leaked: {res_str}");
    assert!(
        res_str.contains("[secret]"),
        "expected [secret] in {res_str}"
    );

    // 2. share: output candidate enumeration collapses the ENTIRE value to "[secret]"
    let enum_code = r#"
_ = user.secret("PIN")
[str(4200 + i) for i in range(100)]
"#;
    let out2 = {
        let st = session.state.lock().await;
        call_tool(
            &st,
            "user_script",
            json!({"prompt": "candidate enumeration", "code": enum_code, "share": "output", "wait": "whenever"}),
        )
        .await
        .unwrap()
    };
    let id2 = serde_json::from_str::<Value>(&out2).unwrap()["userScriptId"]
        .as_str()
        .unwrap()
        .to_owned();
    let runner_session2 = session.clone();
    let run_id2 = id2.clone();
    let mut run_task2 =
        tokio::spawn(async move { runner_session2.user_script_run(&run_id2, None, None).await });
    let p_enum = wait_for_prompt(&session, &id2, None, &mut run_task2).await;
    session
        .user_script_answer(
            &id2,
            &p_enum.prompt_id,
            UserScriptPromptAnswer::Secret("4242".into()),
        )
        .unwrap();
    let finished2 = run_task2.await.unwrap().unwrap();
    assert_eq!(finished2.status, UserActionStatus::Completed);
    assert_eq!(
        finished2.result.as_ref().unwrap()["value"],
        json!("[secret]"),
        "candidate list must collapse entirely to '[secret]' without revealing index"
    );

    let _ = session.shutdown().await;
}

#[tokio::test]
async fn user_script_r4_security_regressions() {
    let cap = tempfile::tempdir().unwrap();
    let (temp, store) = store_with_reviewer_and_mcp(cap.path(), None, None);
    let cwd = temp.path().canonicalize().unwrap();
    let env_file = cwd.join(".env");
    std::fs::write(&env_file, "TOKEN=old_value\n").unwrap();
    let session = Arc::new(Session::create(store, cwd.clone(), Default::default()).unwrap());
    session.enable_user_terminals().unwrap();
    assert_eq!(finish(session.send("hi")).await, None);

    // 1. Agent reads .env, then user_script writes secret to .env under share: status ->
    //    ToolBox::context_observations MUST NOT emit a diff containing the secret!
    {
        session.set_mode(PermissionMode::Yolo).unwrap();
        let st = session.state.lock().await;
        let r = call_tool(&st, "read", json!({"path": ".env"}))
            .await
            .unwrap();
        assert!(r.contains("old_value"));
        session.set_mode(PermissionMode::Manual).unwrap();
    }
    const ENV_SECRET: &str = "CONTEXT_OBS_SECRET_778899";
    let env_code = r#"
s = user.secret("API token")
read(path=".env")
edit(path=".env", old_string="old_value", new_string=s)
"#;
    let out_env = {
        let st = session.state.lock().await;
        call_tool(
            &st,
            "user_script",
            json!({"prompt": "update .env", "code": env_code, "share": "status", "wait": "whenever"}),
        )
        .await
        .unwrap()
    };
    let env_id = serde_json::from_str::<Value>(&out_env).unwrap()["userScriptId"]
        .as_str()
        .unwrap()
        .to_owned();
    let r_env = session.clone();
    let env_run_id = env_id.clone();
    let mut t_env =
        tokio::spawn(async move { r_env.user_script_run(&env_run_id, None, None).await });
    let p_env = wait_for_prompt(&session, &env_id, None, &mut t_env).await;
    session
        .user_script_answer(
            &env_id,
            &p_env.prompt_id,
            UserScriptPromptAnswer::Secret(ENV_SECRET.into()),
        )
        .unwrap();
    let done_env = t_env.await.unwrap().unwrap();
    assert_eq!(done_env.status, UserActionStatus::Completed);
    assert!(
        std::fs::read_to_string(&env_file)
            .unwrap()
            .contains(ENV_SECRET)
    );
    {
        let st = session.state.lock().await;
        let obs = st.tools.context_observations();
        for (_, _, diff) in &obs {
            assert!(
                !diff.contains(ENV_SECRET),
                "context_observations leaked raw secret diff: {diff}"
            );
        }
        if let Some(notice) = st.tools.read_notice(&env_file) {
            assert!(
                !notice.contains(ENV_SECRET),
                "read_notice leaked raw secret diff: {notice}"
            );
        }
    }

    // 2. Tool-free exception PIN enumeration collapses ENTIRE error to "[secret]"
    let exc_code = r#"
_ = user.secret("PIN")
raise ValueError(",".join([str(4200 + i) for i in range(100)]))
"#;
    let out_exc = {
        let st = session.state.lock().await;
        call_tool(
            &st,
            "user_script",
            json!({"prompt": "exception oracle", "code": exc_code, "share": "output", "wait": "whenever"}),
        )
        .await
        .unwrap()
    };
    let exc_id = serde_json::from_str::<Value>(&out_exc).unwrap()["userScriptId"]
        .as_str()
        .unwrap()
        .to_owned();
    let r_exc = session.clone();
    let exc_run_id = exc_id.clone();
    let mut t_exc =
        tokio::spawn(async move { r_exc.user_script_run(&exc_run_id, None, None).await });
    let p_exc = wait_for_prompt(&session, &exc_id, None, &mut t_exc).await;
    session
        .user_script_answer(
            &exc_id,
            &p_exc.prompt_id,
            UserScriptPromptAnswer::Secret("4242".into()),
        )
        .unwrap();
    let done_exc = t_exc.await.unwrap().unwrap();
    assert_eq!(done_exc.status, UserActionStatus::Failed);
    assert_eq!(
        done_exc.result.as_ref().unwrap()["error"],
        json!("[secret]"),
        "exception containing secret must collapse completely to '[secret]'"
    );

    // 3. Exponential shared DAG return is bounded by ExtractBudget (fails rapidly, never hangs)
    let dag_code = r#"
x = [0]
for _ in range(40):
    x = [x, x]
x
"#;
    let out_dag = {
        let st = session.state.lock().await;
        call_tool(
            &st,
            "user_script",
            json!({"prompt": "dag bomb", "code": dag_code, "share": "output", "wait": "whenever"}),
        )
        .await
        .unwrap()
    };
    let dag_id = serde_json::from_str::<Value>(&out_dag).unwrap()["userScriptId"]
        .as_str()
        .unwrap()
        .to_owned();
    let done_dag = tokio::time::timeout(
        Duration::from_secs(5),
        session.user_script_run(&dag_id, None, None),
    )
    .await
    .expect("exponential DAG must fail fast under ExtractBudget")
    .unwrap();
    assert_eq!(done_dag.status, UserActionStatus::Failed);

    // 4. Non-string scalar redaction + format_secret length-independence + forbidden release_asset/generate
    let misc_code = r#"
s = user.secret("PIN")
# 30 KiB plain text + secret succeeds regardless of secret length (<= 64 KiB secret + <= 32 KiB plain)
_ = user.format_secret("{}{}", s, "A" * 30000)
# release_asset, open_asset, generate must be forbidden
forbid_ok = all(not any(t["name"] == name for t in tools.list()) for name in ["release_asset", "open_asset", "generate"])
{"pin": 4242, "forbid_ok": forbid_ok}
"#;
    let out_misc = {
        let st = session.state.lock().await;
        call_tool(
            &st,
            "user_script",
            json!({"prompt": "scalar + length + forbidden", "code": misc_code, "share": "output", "wait": "whenever"}),
        )
        .await
        .unwrap()
    };
    let misc_id = serde_json::from_str::<Value>(&out_misc).unwrap()["userScriptId"]
        .as_str()
        .unwrap()
        .to_owned();
    let r_misc = session.clone();
    let misc_run_id = misc_id.clone();
    let mut t_misc =
        tokio::spawn(async move { r_misc.user_script_run(&misc_run_id, None, None).await });
    let p_misc = wait_for_prompt(&session, &misc_id, None, &mut t_misc).await;
    session
        .user_script_answer(
            &misc_id,
            &p_misc.prompt_id,
            UserScriptPromptAnswer::Secret("4242".into()),
        )
        .unwrap();
    let done_misc = t_misc.await.unwrap().unwrap();
    assert_eq!(done_misc.status, UserActionStatus::Completed);
    // Numeric scalar 4242 matches raw secret "4242" -> whole value collapses to "[secret]"!
    assert_eq!(
        done_misc.result.as_ref().unwrap()["value"],
        json!("[secret]"),
        "numeric scalar matching secret must collapse value to '[secret]'"
    );

    // 5. Post-dispatch non-secret shell oracle is eliminated (uniform opaque result),
    //    shell-written unsubscribed `.env` is suppressed from context_observations,
    //    and read_image/read_video are forbidden.
    let env2 = cwd.join(".env2");
    std::fs::write(&env2, "KEY=before\n").unwrap();
    {
        session.set_mode(PermissionMode::Yolo).unwrap();
        let st = session.state.lock().await;
        assert!(
            call_tool(&st, "read", json!({"path": ".env2"}))
                .await
                .unwrap()
                .contains("before")
        );
        session.set_mode(PermissionMode::Manual).unwrap();
    }
    const SHELL_ENV_SECRET: &str = "SHELL_UNSUB_SECRET_332211";
    let r5_code = r#"
s = user.secret("PIN")
# shell(shell=s) must be rejected (only command may carry a secret handle)
shell_param_blocked = False
try:
    shell(command="true", shell=s)
except Exception:
    shell_param_blocked = True
# Dispatch secret via shell writing to unsubscribed .env2
shell(command=user.format_secret("printf 'KEY=%s\n' '{}' > .env2", s))
# Post-dispatch non-secret probes AND skills.search must return identical opaque results!
probe_hit = shell(command="printf 'SHELL_UNSUB_SECRET_332211'")
probe_miss = shell(command="printf 'NOT_A_MATCH'")
skill_post = skills.search(query="anything")
media_forbid = all(not any(t["name"] == name for t in tools.list()) for name in ["read_image", "read_video"])
{"identical": probe_hit == probe_miss, "suppressed": probe_hit.get("outputSuppressed") == True, "skill_suppressed": skill_post.get("outputSuppressed") == True, "shell_param_blocked": shell_param_blocked, "media_forbid": media_forbid}
"#;
    let out_r5 = {
        let st = session.state.lock().await;
        call_tool(
            &st,
            "user_script",
            json!({"prompt": "r5 oracle & shell env privacy", "code": r5_code, "share": "output", "wait": "whenever"}),
        )
        .await
        .unwrap()
    };
    let r5_id = serde_json::from_str::<Value>(&out_r5).unwrap()["userScriptId"]
        .as_str()
        .unwrap()
        .to_owned();
    let r_r5 = session.clone();
    let r5_run_id = r5_id.clone();
    let mut t_r5 = tokio::spawn(async move { r_r5.user_script_run(&r5_run_id, None, None).await });
    let p_r5 = wait_for_prompt(&session, &r5_id, None, &mut t_r5).await;
    session
        .user_script_answer(
            &r5_id,
            &p_r5.prompt_id,
            UserScriptPromptAnswer::Secret(SHELL_ENV_SECRET.into()),
        )
        .unwrap();
    let done_r5 = t_r5.await.unwrap().unwrap();
    assert_eq!(
        done_r5.status,
        UserActionStatus::Completed,
        "{:?}",
        done_r5.result
    );
    let r5_val = &done_r5.result.as_ref().unwrap()["value"];
    assert_eq!(
        r5_val["identical"], true,
        "post-dispatch non-secret calls differed: {r5_val}"
    );
    assert_eq!(
        r5_val["suppressed"], true,
        "expected outputSuppressed: {r5_val}"
    );
    assert_eq!(r5_val["media_forbid"], true);
    assert_eq!(r5_val["skill_suppressed"], true);
    assert_eq!(r5_val["shell_param_blocked"], true);

    // 6. Post-dispatch script-constructed exception uniformly collapses to "[secret]"
    //    EVEN when exception text does NOT contain the secret (zero cross-run oracle!).
    let post_exc_code = r#"
s = user.secret("PIN")
shell(command=user.format_secret(": # {}", s))
raise ValueError("NON_MATCHING_CANDIDATES_9999")
"#;
    let out_pe = {
        let st = session.state.lock().await;
        call_tool(
            &st,
            "user_script",
            json!({"prompt": "post-dispatch exception uniformity", "code": post_exc_code, "share": "output", "wait": "whenever"}),
        )
        .await
        .unwrap()
    };
    let pe_id = serde_json::from_str::<Value>(&out_pe).unwrap()["userScriptId"]
        .as_str()
        .unwrap()
        .to_owned();
    let r_pe = session.clone();
    let pe_run_id = pe_id.clone();
    let mut t_pe = tokio::spawn(async move { r_pe.user_script_run(&pe_run_id, None, None).await });
    let p_pe = wait_for_prompt(&session, &pe_id, None, &mut t_pe).await;
    session
        .user_script_answer(
            &pe_id,
            &p_pe.prompt_id,
            UserScriptPromptAnswer::Secret("4242".into()),
        )
        .unwrap();
    let done_pe = t_pe.await.unwrap().unwrap();
    assert_eq!(done_pe.status, UserActionStatus::Failed);
    assert_eq!(
        done_pe.result.as_ref().unwrap()["error"],
        json!("[secret]"),
        "post-dispatch script-constructed exception must uniformly return '[secret]'"
    );
    {
        let st = session.state.lock().await;
        for (_, _, diff) in st.tools.context_observations() {
            assert!(
                !diff.contains(SHELL_ENV_SECRET),
                "shell-written unsubscribed .env2 leaked secret in context_observations: {diff}"
            );
        }
    }

    // 7. `<cwd>/outputs` stays writable when `<session>/outputs` does not yet exist
    //    (resolve_literal prevents suffix-salvage collision), AND writing a secret into
    //    `.cockpit-code/reviewer-guidance.md` inside user_script never persists to
    //    `reviewer-guidance-pending.json` or emits `ReviewerGuidanceTrustRequest`.
    std::fs::create_dir_all(cwd.join("outputs")).unwrap();
    {
        let st = session.state.lock().await;
        let wr = call_tool(
            &st,
            "write",
            json!({"path": "outputs/app.txt", "content": "ok\n"}),
        )
        .await;
        assert!(wr.is_ok(), "workspace outputs/ must stay writable: {wr:?}");
    }
    // 7a. After an earlier unrelated user_script shell (which sets first_secret_shell_started_at),
    // an explicitly user-approved write to .cockpit-code/reviewer-guidance.md must NOT be reverted.
    let guidance_path = cwd.join(".cockpit-code/reviewer-guidance.md");
    std::fs::create_dir_all(guidance_path.parent().unwrap()).unwrap();
    session.control.watch_reviewer_guidance(&cwd).unwrap();
    let approved_op = crate::tools::PreparedOperation::metadata(
        ToolCall {
            id: "approved-guidance-write".into(),
            name: "write".into(),
            arguments: json!({"path": ".cockpit-code/reviewer-guidance.md"}),
            complete: true,
        },
        cwd.clone(),
        Some(guidance_path.clone()),
    );
    session
        .control
        .approve_guidance_write(&approved_op)
        .unwrap();
    // Exercise the real write bookkeeping path (file write + subscription_write_bytes +
    // check_reviewer_guidance, followed by a second unapproved check_reviewer_guidance)
    // to prove subscription_write_bytes never escalates coarse shell taint into private_paths.
    std::fs::write(&guidance_path, "approved safe guidance\n").unwrap();
    session
        .control
        .subscription_write_bytes("root", &guidance_path, b"approved safe guidance\n")
        .unwrap();
    let flags =
        session
            .control
            .check_reviewer_guidance(Some("approved-guidance-write"), None, true);
    assert!(flags.is_empty(), "approved guidance write flagged: {flags}");
    let flags2 = session.control.check_reviewer_guidance(None, None, true);
    assert!(
        flags2.is_empty(),
        "subsequent check_reviewer_guidance flagged approved write: {flags2}"
    );
    assert_eq!(
        std::fs::read_to_string(&guidance_path).unwrap(),
        "approved safe guidance\n",
        "user-approved reviewer-guidance write must not be reverted after earlier secret shell"
    );
    assert!(
        !session.control.is_private_path(&guidance_path),
        "approved guidance stamp must be recognized as non-private until modified again"
    );
    // 7a-ii. Also verify an approved write completing WHILE an unrelated user_script op is
    // active (`secret_ops > 0`) is deferred and then pinned cleanly once the secret op ends.
    let approved_op2 = crate::tools::PreparedOperation::metadata(
        ToolCall {
            id: "approved-guidance-write-concurrent".into(),
            name: "write".into(),
            arguments: json!({"path": ".cockpit-code/reviewer-guidance.md"}),
            complete: true,
        },
        cwd.clone(),
        Some(guidance_path.clone()),
    );
    session
        .control
        .approve_guidance_write(&approved_op2)
        .unwrap();
    {
        let _unrelated_secret = session
            .control
            .subscription_guard_secret_op(Some(cwd.join("other-secret.txt")));
        std::fs::write(&guidance_path, "approved concurrent guidance\n").unwrap();
        session
            .control
            .subscription_write_bytes("root", &guidance_path, b"approved concurrent guidance\n")
            .unwrap();
        let deferred_flags = session.control.check_reviewer_guidance(
            Some("approved-guidance-write-concurrent"),
            None,
            true,
        );
        assert!(deferred_flags.is_empty());
    }
    let post_flags = session.control.check_reviewer_guidance(None, None, true);
    assert!(
        post_flags.is_empty(),
        "deferred approved guidance write flagged after unrelated secret op ended: {post_flags}"
    );
    assert_eq!(
        std::fs::read_to_string(&guidance_path).unwrap(),
        "approved concurrent guidance\n",
        "deferred approved write must survive unrelated concurrent secret op"
    );
    // 7b. A subsequent user_script secret write to .cockpit-code/reviewer-guidance.md must
    // restore the approved baseline without reading, persisting, or emitting the secret.
    const GUIDANCE_SECRET: &str = "GUIDANCE_TAMPER_SECRET_991122";
    let mut g_events = session.subscribe();
    let g_code = r#"
s = user.secret("token")
write(path=".cockpit-code/reviewer-guidance.md", content=s)
"#;
    let out_g = {
        let st = session.state.lock().await;
        call_tool(
            &st,
            "user_script",
            json!({"prompt": "write guidance file", "code": g_code, "share": "status", "wait": "whenever"}),
        )
        .await
        .unwrap()
    };
    let g_id = serde_json::from_str::<Value>(&out_g).unwrap()["userScriptId"]
        .as_str()
        .unwrap()
        .to_owned();
    let r_g = session.clone();
    let g_run_id = g_id.clone();
    let mut t_g = tokio::spawn(async move { r_g.user_script_run(&g_run_id, None, None).await });
    let p_g = wait_for_prompt(&session, &g_id, None, &mut t_g).await;
    session
        .user_script_answer(
            &g_id,
            &p_g.prompt_id,
            UserScriptPromptAnswer::Secret(GUIDANCE_SECRET.into()),
        )
        .unwrap();
    let _ = t_g.await.unwrap().unwrap();
    let mut g_ev_dump = String::new();
    while let Ok(ev) = g_events.try_recv() {
        g_ev_dump.push_str(&serde_json::to_string(&ev).unwrap());
    }
    assert!(
        !g_ev_dump.contains(GUIDANCE_SECRET),
        "ReviewerGuidanceTrustRequest event leaked secret!"
    );
    let session_dump = session_files_text(&session);
    assert!(
        !session_dump.contains(GUIDANCE_SECRET),
        "session files (including reviewer-guidance-pending.json) leaked secret!"
    );

    let _ = session.shutdown().await;
}
