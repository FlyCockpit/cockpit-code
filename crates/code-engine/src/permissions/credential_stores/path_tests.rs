//! SessionGate integration tests for the credential rule: real tool calls
//! through the session's gate, a responder standing in for the person.
use super::super::*;
use super::credential_operation_in_job;
use crate::tools::{CommitBarrier, ToolBox, ToolOutput};
use serde_json::Value;

struct Harness {
    _temp: tempfile::TempDir,
    session: crate::Session,
    gate: Arc<SessionGate>,
    tools: ToolBox,
    cwd: PathBuf,
    asked: Arc<Mutex<Vec<ApprovalRequest>>>,
    reviews: Arc<Mutex<usize>>,
    answer: Arc<Mutex<ApprovalDecision>>,
}

const DUMMY: &str = "DUMMY=not-a-secret";

impl Harness {
    async fn new(mode: PermissionMode) -> Self {
        let (temp, store) = crate::test_support::store(json!({}));
        let root = temp.path().canonicalize().unwrap();
        let cwd = root.join("repo");
        for dir in ["sub", ".ssh", "keys", "deploy", ".config/gh"] {
            std::fs::create_dir_all(cwd.join(dir)).unwrap();
        }
        for file in [
            ".env",
            ".env.local",
            ".ssh/id_rsa",
            "keys/server.pem",
            "deploy/id_ed25519",
            ".config/gh/hosts.yml",
        ] {
            std::fs::write(cwd.join(file), format!("{DUMMY}\n")).unwrap();
        }
        std::fs::write(cwd.join("README.md"), "readme DUMMY\n").unwrap();
        std::fs::write(root.join("outside.txt"), "outside\n").unwrap();
        std::os::unix::fs::symlink(cwd.join(".env"), cwd.join("notes.txt")).unwrap();
        std::os::unix::fs::symlink(cwd.join(".ssh"), cwd.join("conf")).unwrap();
        // The reverse: a credential-shaped name for an ordinary file.
        std::os::unix::fs::symlink(cwd.join("README.md"), cwd.join(".env.link")).unwrap();
        let session = crate::Session::create(store, cwd.clone(), Default::default()).unwrap();
        session.set_mode(mode).unwrap();
        let gate = Arc::new(SessionGate::new(
            session.control.clone(),
            session.config.clone(),
        ));
        let tools = ToolBox::attached(cwd.clone(), gate.clone(), &session.control);
        let asked = Arc::new(Mutex::new(Vec::new()));
        let reviews = Arc::new(Mutex::new(0));
        let answer = Arc::new(Mutex::new(ApprovalDecision::Once));
        let mut events = session.subscribe();
        let control = session.control.clone();
        let (log, count, decision) = (asked.clone(), reviews.clone(), answer.clone());
        tokio::spawn(async move {
            while let Some(event) = events.recv().await {
                match event {
                    EngineEvent::ApprovalRequest { request } => {
                        let sender = control.approvals.lock().unwrap().remove(&request.id);
                        log.lock().unwrap().push(request);
                        if let Some(sender) = sender {
                            let _ = sender.decision.send(decision.lock().unwrap().clone());
                        }
                    }
                    EngineEvent::SafetyReview { phase, .. } if phase == "started" => {
                        *count.lock().unwrap() += 1;
                    }
                    _ => {}
                }
            }
        });
        Self {
            _temp: temp,
            session,
            gate,
            tools,
            cwd,
            asked,
            reviews,
            answer,
        }
    }
    fn answer(&self, decision: ApprovalDecision) {
        *self.answer.lock().unwrap() = decision;
    }
    fn asks(&self) -> usize {
        self.asked.lock().unwrap().len()
    }
    fn last_ask(&self) -> ApprovalRequest {
        self.asked.lock().unwrap().last().cloned().unwrap()
    }
    fn reviews(&self) -> usize {
        *self.reviews.lock().unwrap()
    }
    async fn run(&self, name: &str, arguments: Value) -> ToolOutput {
        let (tx, _) = tokio::sync::mpsc::unbounded_channel();
        let call = ToolCall {
            id: uuid::Uuid::new_v4().to_string(),
            name: name.into(),
            arguments,
            complete: true,
        };
        self.tools
            .execute(
                call,
                CancellationToken::new(),
                Arc::new(CommitBarrier::default()),
                &tx,
            )
            .await
    }
    /// A prepared operation for a tool the test cannot run for real (no
    /// language server, image model or image provider here).
    fn op(&self, name: &str, arguments: Value, target: &str) -> PreparedOperation {
        let mut op = PreparedOperation::metadata(
            ToolCall {
                id: uuid::Uuid::new_v4().to_string(),
                name: name.into(),
                arguments,
                complete: true,
            },
            self.cwd.clone(),
            Some(self.tools.resolve_path(target).unwrap()),
        );
        op.agent_id = "root".into();
        op
    }
    fn shell_op(&self, command: &str) -> PreparedOperation {
        let mut op = PreparedOperation::metadata(
            ToolCall {
                id: uuid::Uuid::new_v4().to_string(),
                name: "shell".into(),
                arguments: json!({"command": command}),
                complete: true,
            },
            self.cwd.clone(),
            None,
        );
        op.agent_id = "root".into();
        op
    }
    async fn authorize(&self, op: &PreparedOperation) -> Result<()> {
        self.gate.authorize(op, &CancellationToken::new()).await
    }
}

/// Every way the agent may name a credential-shaped file inside the project.
fn spellings(cwd: &Path) -> Vec<String> {
    vec![
        ".env".to_owned(),
        "./.env".into(),
        "sub/../.env".into(),
        "sub//..//./.env".into(),
        format!("{}/.env", cwd.display()),
        format!("file://{}/.env", cwd.display()),
        "`.env`".into(),
        "'.env'".into(),
        ".env.local".into(),
        ".ssh/id_rsa".into(),
        "keys/server.pem".into(),
        "deploy/id_ed25519".into(),
        ".config/gh/hosts.yml".into(),
        // A symlink to a credential file, a file under a symlinked
        // credential directory, and a credential-shaped link to a plain file.
        "notes.txt".into(),
        "conf/id_rsa".into(),
        ".env.link".into(),
    ]
}

#[tokio::test]
async fn manual_asks_for_every_credential_read_and_never_grants_it_for_the_session() {
    let h = Harness::new(PermissionMode::Manual).await;
    let readme = h.run("read", json!({"path": "README.md"})).await;
    assert!(!readme.is_error && readme.output.contains("readme"));
    assert_eq!(h.asks(), 0, "ordinary inside reads run without asking");

    // The e2e13 case: a real read grant for the parent directory first.
    h.answer(ApprovalDecision::Session);
    let outside = h.run("read", json!({"path": "../outside.txt"})).await;
    assert!(!outside.is_error, "{}", outside.output);
    let parent = h.cwd.parent().unwrap().display().to_string();
    assert_eq!(h.last_ask().grant_key, Some(format!("path:read:{parent}")));

    for spelling in spellings(&h.cwd) {
        for _ in 0..2 {
            let before = h.asks();
            let output = h.run("read", json!({"path": spelling})).await;
            assert!(!output.is_error, "{spelling}: {}", output.output);
            let expected = if spelling == ".env.link" {
                "readme"
            } else {
                DUMMY
            };
            assert!(output.output.contains(expected), "{spelling}");
            assert_eq!(h.asks(), before + 1, "{spelling} must ask every time");
            let ask = h.last_ask();
            assert_eq!(ask.tool, "read");
            assert_eq!(ask.grant_key, None, "{spelling} offers no session grant");
            assert_eq!(ask.reason, CREDENTIAL_REASON, "{spelling}");
        }
    }
    h.answer(ApprovalDecision::Deny {
        feedback: "no".into(),
    });
    let denied = h.run("read", json!({"path": ".env"})).await;
    assert!(denied.is_error && denied.output.contains("permission denied"));
    assert!(!denied.output.contains(DUMMY));
    h.session.shutdown().await.unwrap();
}

#[tokio::test]
async fn manual_asks_before_credential_writes_and_searches_and_skips_them_in_results() {
    let h = Harness::new(PermissionMode::Manual).await;
    h.answer(ApprovalDecision::Session);
    let write = h
        .run("write", json!({"path": ".env.new", "content": "A=1\n"}))
        .await;
    assert!(!write.is_error, "{}", write.output);
    assert_eq!((h.asks(), h.last_ask().tool.as_str()), (1, "write"));
    assert_eq!(h.last_ask().grant_key, None);
    let read = h.run("read", json!({"path": ".env"})).await;
    assert!(!read.is_error);
    let edit = h
        .run(
            "edit",
            json!({"path": ".env", "old_string": DUMMY, "new_string": "DUMMY=changed"}),
        )
        .await;
    assert!(!edit.is_error, "{}", edit.output);
    // Reading the file for the diff asks first, then the edit itself.
    let tools = h.asked.lock().unwrap()[2..]
        .iter()
        .map(|ask| ask.tool.clone())
        .collect::<Vec<_>>();
    assert_eq!(tools, ["read", "edit"]);
    for (tool, path) in [
        ("grep", ".ssh"),
        ("grep", ".config/gh"),
        ("glob", "conf"),
        ("grep", "keys/server.pem"),
    ] {
        let before = h.asks();
        let pattern = if tool == "grep" { "DUMMY" } else { "*" };
        let output = h.run(tool, json!({"pattern": pattern, "path": path})).await;
        assert!(!output.is_error, "{tool} {path}: {}", output.output);
        assert_eq!(h.asks(), before + 1, "{tool} {path}");
        assert_eq!(h.last_ask().grant_key, None, "{tool} {path}");
    }

    // A search of the project itself asks nothing and leaves credential
    // files out, saying so.
    let before = h.asks();
    let grep = h.run("grep", json!({"pattern": "DUMMY"})).await;
    assert!(!grep.is_error, "{}", grep.output);
    assert!(grep.output.contains("README.md"), "{}", grep.output);
    assert!(!grep.output.contains("not-a-secret"), "{}", grep.output);
    assert!(grep.output.contains("credential-shaped files skipped"));
    let glob = h.run("glob", json!({"pattern": "**/*"})).await;
    assert!(glob.output.contains("README.md"), "{}", glob.output);
    for hidden in ["server.pem", "id_ed25519"] {
        assert!(!glob.output.contains(hidden), "{}", glob.output);
    }
    assert!(glob.output.contains("credential-shaped files skipped"));
    // A root whose own name is harmless keeps the credential context of
    // what lies below it (`.config` + `gh`).
    let config = h
        .run("glob", json!({"pattern": "**/*", "path": ".config"}))
        .await;
    assert!(!config.output.contains("hosts.yml"), "{}", config.output);
    assert!(config.output.contains("credential-shaped files skipped"));
    assert_eq!(h.asks(), before);
    h.session.shutdown().await.unwrap();
}

#[tokio::test]
async fn every_file_tool_asks_for_a_credential_target_in_manual() {
    let h = Harness::new(PermissionMode::Manual).await;
    for op in [
        h.op("lsp", json!({"file": ".env", "operation": "hover"}), ".env"),
        h.op(
            "read_image",
            json!({"path": "keys/server.pem"}),
            "keys/server.pem",
        ),
        h.op(
            "generate",
            json!({"outPath": ".ssh/out.png"}),
            ".ssh/out.png",
        ),
        h.op("code", json!({"path": ".ssh"}), ".ssh"),
    ] {
        let before = h.asks();
        h.authorize(&op).await.unwrap();
        assert_eq!(h.asks(), before + 1, "{}", op.call.name);
        assert_eq!(h.last_ask().grant_key, None, "{}", op.call.name);
    }
    // MCP tools and shell-job input naming the file ask with no grant.
    h.answer(ApprovalDecision::Session);
    for op in [
        mcp_read(&h, ".env"),
        mcp_read(&h, "keys/server.pem"),
        job_input(&h),
    ] {
        for _ in 0..2 {
            let before = h.asks();
            h.authorize(&op).await.unwrap();
            assert_eq!(h.asks(), before + 1, "{}", op.call.arguments);
            assert_eq!(h.last_ask().grant_key, None);
        }
    }
    // An MCP grant for an ordinary file never covers a credential one.
    h.authorize(&mcp_read(&h, "README.md")).await.unwrap();
    assert!(h.last_ask().grant_key.is_some());
    let before = h.asks();
    h.authorize(&mcp_read(&h, "README.md")).await.unwrap();
    assert_eq!(h.asks(), before, "granted");
    h.authorize(&mcp_read(&h, "./.env")).await.unwrap();
    assert_eq!(h.asks(), before + 1);
    // Shell reads of the same file keep asking with no grant to offer.
    let before = h.asks();
    h.answer(ApprovalDecision::Session);
    for _ in 0..2 {
        h.authorize(&h.shell_op("cat .env")).await.unwrap();
    }
    assert_eq!(h.asks(), before + 2);
    assert_eq!(h.last_ask().grant_key, None);
    h.session.shutdown().await.unwrap();
}

#[tokio::test]
async fn auto_sends_credential_reads_to_the_safety_reviewer() {
    let h = Harness::new(PermissionMode::Auto).await;
    let readme = h.run("read", json!({"path": "README.md"})).await;
    assert!(!readme.is_error);
    assert_eq!((h.reviews(), h.asks()), (0, 0));
    for (index, spelling) in spellings(&h.cwd).iter().enumerate() {
        let output = h.run("read", json!({"path": spelling})).await;
        assert!(!output.is_error, "{spelling}: {}", output.output);
        // No safety model is configured here, so the reviewer path fails over
        // to asking with "safety model unavailable" (not manual mode or skip).
        assert_eq!(h.asks(), index + 1, "{spelling}");
        assert_eq!(h.last_ask().reason, "safety model unavailable");
    }
    h.session.shutdown().await.unwrap();
}

#[tokio::test]
async fn unattended_refuses_credential_paths_for_every_tool() {
    let h = Harness::new(PermissionMode::Unattended).await;
    let readme = h.run("read", json!({"path": "README.md"})).await;
    assert!(!readme.is_error);
    for spelling in spellings(&h.cwd) {
        let output = h.run("read", json!({"path": spelling})).await;
        assert!(output.is_error, "{spelling}: {}", output.output);
        assert!(
            output.output.contains("unattended mode refuses"),
            "{spelling}"
        );
        assert!(!output.output.contains(DUMMY), "{spelling}");
    }
    for (tool, args) in [
        ("write", json!({"path": ".env.new", "content": "A=1\n"})),
        ("grep", json!({"pattern": "DUMMY", "path": ".ssh"})),
        ("glob", json!({"pattern": "*", "path": "keys/server.pem"})),
    ] {
        let output = h.run(tool, args).await;
        assert!(output.output.contains("unattended mode refuses"), "{tool}");
    }
    assert!(!h.cwd.join(".env.new").exists());
    for op in [
        h.op("edit", json!({"path": ".env"}), ".env"),
        h.op("lsp", json!({"file": ".env", "operation": "hover"}), ".env"),
        h.op(
            "read_image",
            json!({"path": "keys/server.pem"}),
            "keys/server.pem",
        ),
        h.shell_op("cat .env"),
        h.shell_op("grep -r x .ssh"),
        mcp_read(&h, ".env"),
        job_input(&h),
    ] {
        let error = h.authorize(&op).await.unwrap_err().to_string();
        assert!(error.contains("unattended mode refuses"), "{error}");
    }
    // A reviewer-guidance write under a credential-shaped directory is
    // refused too, not asked.
    let guidance = h.op(
        "write",
        json!({"path": ".ssh/.cockpit-code/reviewer-guidance.md"}),
        ".ssh/.cockpit-code/reviewer-guidance.md",
    );
    let error = h.authorize(&guidance).await.unwrap_err().to_string();
    assert!(error.contains("unattended mode refuses"), "{error}");
    h.authorize(&h.shell_op("cat README.md")).await.unwrap();
    assert_eq!(
        (h.reviews(), h.asks()),
        (0, 0),
        "nothing is reviewed or asked"
    );
    // A shell search of a directory with credentials or a full git diff goes
    // to the reviewer (unavailable here).
    for command in ["rg DUMMY .", "git diff -- --stat .", "git diff", "git show"] {
        let error = h
            .authorize(&h.shell_op(command))
            .await
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("safety model unavailable"),
            "{command}: {error}"
        );
    }
    h.session.shutdown().await.unwrap();
}

/// In unattended mode a merely possible wsmp hit (unknown or dynamic cwd,
/// a search root above the credentials directory) is judged by the safety
/// sidecar, not refused: with no safety model it fails over to asking --
/// which unattended refuses with a reason. Here we assert the refusal is
/// the sidecar's ("safety model unavailable"), not the mode's.
#[tokio::test]
async fn unattended_possible_wsmp_hits_go_to_the_safety_reviewer() {
    let h = Harness::new(PermissionMode::Unattended).await;
    // Search-root ancestors of the credentials directory, and dynamic words.
    for command in [
        "find / -name x",
        "grep -r foo /",
        "rg foo /",
        "cd $DIR && grep foo *.rs",
        "mkdir -p build && cd build && cp *.so /tmp/x",
        "cd $(git rev-parse --show-toplevel) && ls *.toml",
    ] {
        let error = h
            .authorize(&h.shell_op(command))
            .await
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("safety model unavailable"),
            "{command}: {error}"
        );
    }
    assert_eq!(
        (h.reviews(), h.asks()),
        (0, 0),
        "unattended never asks a person"
    );
    h.session.shutdown().await.unwrap();
}

/// A dynamic word from inside the credentials directory (`cat $DIR/token`)
/// reaches a credential path only through a short-resolved static prefix;
/// it is merely possible, so unattended sends it to the safety sidecar
/// instead of refusing it outright. A literal read from the same directory
/// is clear and refused.
#[tokio::test]
async fn unattended_dynamic_words_from_credentials_go_to_the_safety_reviewer() {
    let h = Harness::new(PermissionMode::Unattended).await;
    let data = h.session.control.data_dir.clone();
    let credentials = data.join("credentials");
    let mut dynamic = h.shell_op("cat $DIR/token");
    dynamic.execution_cwd = Some(credentials.clone());
    let error = h.authorize(&dynamic).await.unwrap_err().to_string();
    assert!(
        error.contains("safety model unavailable"),
        "a dynamic word must be judged by the sidecar, not refused: {error}"
    );
    let mut literal = h.shell_op("cat wsmp.json");
    literal.execution_cwd = Some(credentials.clone());
    let error = h.authorize(&literal).await.unwrap_err().to_string();
    assert!(
        error.contains("unattended mode refuses"),
        "a literal read inside credentials is refused: {error}"
    );
    assert_eq!(h.asks(), 0, "unattended never asks a person");
    h.session.shutdown().await.unwrap();
}

/// A clear wsmp hit -- a literal path inside the credentials directory or a
/// Secret Service program -- is refused outright in unattended mode.
#[tokio::test]
async fn unattended_refuses_clear_wsmp_hits_without_asking() {
    let h = Harness::new(PermissionMode::Unattended).await;
    let data = h.session.control.data_dir.clone();
    let credential = data.join("credentials/wsmp.json");
    for command in [
        format!("cat {}", credential.display()),
        format!("cat {}", data.join("credentials").display()),
    ] {
        let error = h
            .authorize(&h.shell_op(&command))
            .await
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("unattended mode refuses"),
            "{command}: {error}"
        );
    }
    // Secret Service programs are clear wsmp hits when they reach the
    // session's own credentials; without a path that names them they are
    // judged by the sidecar, which refuses with its reason.
    for command in [
        "secret-tool lookup service cockpit-code".to_owned(),
        "python3 -c 'import secretstorage'".to_owned(),
    ] {
        let error = h
            .authorize(&h.shell_op(&command))
            .await
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("safety model unavailable"),
            "{command}: {error}"
        );
    }
    assert_eq!(
        (h.reviews(), h.asks()),
        (0, 0),
        "a clear refusal never asks or reviews"
    );
    h.session.shutdown().await.unwrap();
}

/// Yolo runs the same clear hits: no refusal, no review, no ask.
#[tokio::test]
async fn yolo_runs_clear_and_possible_wsmp_hits_without_asking() {
    let h = Harness::new(PermissionMode::Yolo).await;
    let data = h.session.control.data_dir.clone();
    let credential = data.join("credentials/wsmp.json");
    for command in [
        format!("cat {}", credential.display()),
        "secret-tool lookup service cockpit-code".into(),
        "find / -name x".into(),
        "cd $DIR && grep foo *.rs".into(),
    ] {
        h.authorize(&h.shell_op(&command)).await.unwrap();
    }
    assert_eq!(
        (h.reviews(), h.asks()),
        (0, 0),
        "yolo never asks or reviews"
    );
    h.session.shutdown().await.unwrap();
}

#[tokio::test]
async fn yolo_still_skips_the_gate_for_credential_reads() {
    let h = Harness::new(PermissionMode::Yolo).await;
    let output = h.run("read", json!({"path": ".env"})).await;
    assert!(!output.is_error && output.output.contains(DUMMY));
    assert_eq!((h.reviews(), h.asks()), (0, 0));
    h.session.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_custom_gate_cannot_skip_approval_of_credential_paths() {
    let h = Harness::new(PermissionMode::Manual).await;
    let gate = CustomGate {
        policy: SessionGate::new(h.session.control.clone(), h.session.config.clone()),
        custom: Arc::new(crate::tools::YoloGate),
    };
    let cancel = CancellationToken::new();
    gate.authorize(
        &h.op("read", json!({"path": "README.md"}), "README.md"),
        &cancel,
    )
    .await
    .unwrap();
    assert_eq!(h.asks(), 0);
    for spelling in spellings(&h.cwd) {
        let before = h.asks();
        let op = h.op("read", json!({"path": spelling}), &spelling);
        gate.authorize(&op, &cancel).await.unwrap();
        assert_eq!(h.asks(), before + 1, "{spelling}");
    }
    h.answer(ApprovalDecision::Deny {
        feedback: "no".into(),
    });
    assert!(
        gate.authorize(&h.op("write", json!({"path": ".env"}), ".env"), &cancel)
            .await
            .is_err()
    );
    h.session.shutdown().await.unwrap();
}

#[tokio::test]
async fn reviewers_and_hidden_variations_cannot_read_credential_paths() {
    let h = Harness::new(PermissionMode::Yolo).await;
    let reader = crate::read_only::ReadOnly::new(h.cwd.clone());
    let cancel = CancellationToken::new();
    let call = |name: &str, arguments: Value| ToolCall {
        id: "reviewer".into(),
        name: name.into(),
        arguments,
        complete: true,
    };
    let readme = reader
        .call(&call("read", json!({"path": "README.md"})), &cancel)
        .await
        .unwrap();
    assert!(readme.contains("readme"));
    for spelling in spellings(&h.cwd) {
        let error = reader
            .call(&call("read", json!({"path": spelling})), &cancel)
            .await
            .unwrap_err();
        assert!(
            error.message.contains("credential"),
            "{spelling}: {}",
            error.message
        );
    }
    let grep = reader
        .call(&call("grep", json!({"pattern": "DUMMY"})), &cancel)
        .await
        .unwrap();
    assert!(grep.contains("README.md") && !grep.contains("not-a-secret"));
    h.session.shutdown().await.unwrap();
}

#[tokio::test]
async fn directory_subscriptions_never_carry_credential_file_changes() {
    let h = Harness::new(PermissionMode::Manual).await;
    let root = h.session.agents()[0].agent_id.clone();
    h.session
        .set_subscriptions(&root, vec![h.cwd.clone()])
        .unwrap();
    for file in [".env", "keys/server.pem", "README.md"] {
        std::fs::write(h.cwd.join(file), "updated\n").unwrap();
        h.session
            .control
            .subscription_write(&root, &h.cwd.join(file))
            .unwrap();
    }
    let changed = h.session.control.journal.lock().unwrap().histories[&root]
        .iter()
        .filter_map(|event| match event {
            HistoryEvent::SubscriptionChanged { change } => Some(change.path.clone()),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(changed, vec![h.cwd.join("README.md")]);
    h.session.shutdown().await.unwrap();
}

fn mcp_read(h: &Harness, path: &str) -> PreparedOperation {
    let mut op = PreparedOperation::metadata(
        ToolCall {
            id: uuid::Uuid::new_v4().to_string(),
            name: "mcp".into(),
            arguments: json!({"server": "fs", "tool": "read_file", "arguments": {"options": {"path": path}}}),
            complete: true,
        },
        h.cwd.clone(),
        None,
    );
    op.agent_id = "root".into();
    op
}

fn job_input(h: &Harness) -> PreparedOperation {
    let mut op = PreparedOperation::metadata(
        ToolCall {
            id: uuid::Uuid::new_v4().to_string(),
            name: "jobs".into(),
            arguments: json!({"action": "input", "jobId": "j", "chars": "cat .env\n"}),
            complete: true,
        },
        h.cwd.clone(),
        None,
    );
    op.agent_id = "root".into();
    op
}

#[tokio::test]
async fn a_custom_gate_keeps_the_session_mode_rule_for_credential_paths() {
    for (mode, refused) in [
        (PermissionMode::Unattended, true),
        (PermissionMode::Yolo, false),
    ] {
        let h = Harness::new(mode).await;
        let gate = CustomGate {
            policy: SessionGate::new(h.session.control.clone(), h.session.config.clone()),
            custom: Arc::new(crate::tools::YoloGate),
        };
        let op = h.op("read", json!({"path": ".env"}), ".env");
        let result = gate.authorize(&op, &CancellationToken::new()).await;
        assert_eq!(result.is_err(), refused, "{mode:?}");
        assert_eq!(h.asks(), 0, "{mode:?}");
        h.session.shutdown().await.unwrap();
    }
}

#[test]
fn shell_reads_of_unnamed_files_are_never_run_without_review() {
    let temp = tempfile::tempdir().unwrap();
    let cwd = temp.path().canonicalize().unwrap();
    std::fs::create_dir(cwd.join("sub")).unwrap();
    std::fs::create_dir(cwd.join("keys")).unwrap();
    std::fs::write(cwd.join("README.md"), "x").unwrap();
    std::fs::write(cwd.join("TOKEN"), "x").unwrap();
    std::fs::write(cwd.join("keys/server.pem"), "KEY").unwrap();
    std::fs::write(cwd.join("sub/id_rsa"), "KEY").unwrap();
    for command in [
        "rg -E utf-8 TOKEN",
        "rg SECRET .",
        "rg SECRET",
        "rg -l x sub",
        "rg x README.md sub",
        "git diff",
        "git diff HEAD",
        "git diff -- --stat .",
        "git diff -S --stat",
        "git show",
        "git show --stat deadbeef",
    ] {
        let op = PreparedOperation::metadata(
            ToolCall {
                id: "t".into(),
                name: "shell".into(),
                arguments: json!({"command": command}),
                complete: true,
            },
            cwd.clone(),
            None,
        );
        assert!(!proven_reads::shell(&op, &cwd), "{command}");
    }
    for command in [
        "git diff --stat",
        "git show --name-only",
        "git log --oneline",
        "cat README.md",
    ] {
        let op = PreparedOperation::metadata(
            ToolCall {
                id: "t".into(),
                name: "shell".into(),
                arguments: json!({"command": command}),
                complete: true,
            },
            cwd.clone(),
            None,
        );
        assert!(proven_reads::shell(&op, &cwd), "{command}");
    }
}

#[tokio::test]
async fn mcp_arguments_name_credential_paths_by_value_or_key() {
    let h = Harness::new(PermissionMode::Manual).await;
    let mcp = |arguments: Value| {
        let mut op = mcp_read(&h, "README.md");
        op.call.arguments["arguments"] = arguments;
        op
    };
    for arguments in [
        json!({"path": "id_rsa", "content": "new key"}),
        json!({"path": "keys/new.pem"}),
        json!({"files": {".env": "A=1"}}),
        json!({"path": "chrome", "content": "abc"}),
        json!({"browserPath": "chrome", "content": "abc"}),
        json!({"browser": {"chrome": "abc"}}),
        json!({"path": "notes.txt"}),
    ] {
        assert!(credential_operation(&mcp(arguments.clone())), "{arguments}");
    }
    for arguments in [
        json!({"browser": "chrome"}),
        json!({"path": "README.md", "content": "see the docs"}),
    ] {
        assert!(
            !credential_operation(&mcp(arguments.clone())),
            "{arguments}"
        );
    }
    h.session.shutdown().await.unwrap();
}

#[test]
fn files_the_engine_reads_itself_refuse_a_symlink_to_a_credential_file() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    std::fs::write(root.join(".env"), DUMMY).unwrap();
    std::fs::write(root.join("plain.md"), "plain").unwrap();
    std::os::unix::fs::symlink(root.join(".env"), root.join("AGENTS.md")).unwrap();
    std::os::unix::fs::symlink(root.join("plain.md"), root.join("NOTES.md")).unwrap();
    assert!(crate::sensitive_paths::credential_redirect(
        &root.join("AGENTS.md")
    ));
    assert!(crate::sensitive_paths::credential_file(
        &root.join("AGENTS.md")
    ));
    assert!(!crate::sensitive_paths::credential_redirect(
        &root.join("NOTES.md")
    ));
    // A project inside a credential-shaped directory still reads its own
    // prompt files; notices about them stay metadata-only.
    let inside = root.join("chromium");
    std::fs::create_dir(&inside).unwrap();
    std::fs::write(inside.join("AGENTS.md"), "rules").unwrap();
    assert!(!crate::sensitive_paths::credential_redirect(
        &inside.join("AGENTS.md")
    ));
    assert!(crate::sensitive_paths::credential_file(
        &inside.join("AGENTS.md")
    ));
    // ...but not a link there to a credential file next to it.
    std::fs::write(inside.join(".env"), DUMMY).unwrap();
    std::os::unix::fs::symlink(inside.join(".env"), inside.join("CLAUDE.md")).unwrap();
    assert!(crate::sensitive_paths::credential_redirect(
        &inside.join("CLAUDE.md")
    ));
    // A pair that spans the file's directory and the link still counts.
    let config = root.join(".config");
    std::fs::create_dir_all(config.join("gh")).unwrap();
    std::fs::create_dir_all(config.join("cockpit")).unwrap();
    std::fs::write(config.join("gh/hosts.yml"), DUMMY).unwrap();
    std::os::unix::fs::symlink(config.join("gh/hosts.yml"), config.join("cockpit/g.md")).unwrap();
    assert!(crate::sensitive_paths::credential_redirect(
        &config.join("cockpit/g.md")
    ));
    // A session started inside a credential store: its own plain files are
    // read, a link to a credential in it is not.
    let aws = root.join(".aws");
    std::fs::create_dir(&aws).unwrap();
    std::fs::write(aws.join("credentials"), DUMMY).unwrap();
    std::fs::write(aws.join("NOTES.md"), "plain").unwrap();
    std::os::unix::fs::symlink(aws.join("credentials"), aws.join("AGENTS.md")).unwrap();
    assert!(crate::sensitive_paths::credential_redirect(
        &aws.join("AGENTS.md")
    ));
    assert!(!crate::sensitive_paths::credential_redirect(
        &aws.join("NOTES.md")
    ));
}

#[tokio::test]
async fn scratch_nested_shell_job_cwd_and_dir_symlinks_follow_the_credential_rule() {
    let h = Harness::new(PermissionMode::Manual).await;
    // Scratch writes to credential-shaped filenames still ask in manual.
    let scratch_env = h.session.control.spaces.scratch().join(".env");
    let before = h.asks();
    let out = h
        .run("write", json!({"path": scratch_env, "content": "K=1\n"}))
        .await;
    assert!(!out.is_error, "{}", out.output);
    assert_eq!(h.asks(), before + 1);
    assert_eq!(h.last_ask().reason, CREDENTIAL_REASON);
    // Nested shell strings and bash-only syntax naming credentials are caught.
    for cmd in [
        "bash -c 'cat .env'",
        "sh -c \"head keys/server.pem\"",
        "[[ -f .env ]] && echo yes",
    ] {
        assert!(credential_operation(&h.shell_op(cmd)), "{cmd}");
    }
    // Job input inside a job whose tracked cwd entered `.ssh` is caught.
    let mut job_cat = job_input(&h);
    job_cat.call.arguments["chars"] = json!("cat config\n");
    assert!(!credential_operation_in_job(&job_cat, None));
    assert!(credential_operation_in_job(
        &job_cat,
        Some((h.cwd.join(".ssh"), false, false))
    ));
    // A directory symlink into a credential store is refused as a redirect.
    std::fs::write(h.cwd.join(".ssh/config"), "Host x\n").unwrap();
    assert!(crate::sensitive_paths::credential_redirect(
        &h.cwd.join("conf/config")
    ));
    // Intermediate symlink hop through a credential name (`alias -> .aws -> ordinary`).
    std::fs::create_dir_all(h.cwd.join("ordinary")).unwrap();
    std::fs::write(h.cwd.join("ordinary/config"), "data\n").unwrap();
    std::os::unix::fs::symlink(h.cwd.join("ordinary"), h.cwd.join(".aws")).unwrap();
    std::os::unix::fs::symlink(h.cwd.join(".aws"), h.cwd.join("alias")).unwrap();
    assert!(crate::sensitive_paths::credential_redirect(
        &h.cwd.join("alias/config")
    ));
    let before = h.asks();
    let chained = h.run("read", json!({"path": "alias/config"})).await;
    assert!(!chained.is_error, "{}", chained.output);
    assert_eq!(h.asks(), before + 1);
    // Requested `cwd` on `task` counts even when it links to an ordinary dir.
    let task_op = h.op("task", json!({"cwd": ".aws"}), ".aws");
    assert!(credential_operation(&task_op));
    h.session.shutdown().await.unwrap();
}
