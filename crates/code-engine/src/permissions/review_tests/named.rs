//! A review may read the files a shell action names outside its scope, and its
//! approval holds only while they stay as it read them.
use super::*;

/// Makes the reviewer read the probe (and the sibling, when `$2/sibling-path`
/// names one) in its first round. `then` runs before it answers.
fn reviewer(then: &str) -> String {
    format!(
        r#"P=$(cat "$2/probe-path"); if ! grep -q PROBE-SEEN "$1"; then grep -q 'You may read(path=' "$1" || exit 5; S=$(cat "$2/sibling-path" 2>/dev/null); if [ -n "$S" ]; then printf '%s\n' "{{\"type\":\"tool_call\",\"id\":\"s\",\"name\":\"read\",\"arguments\":{{\"path\":\"$S\"}}}}"; fi; printf '%s\n' "{{\"type\":\"tool_call\",\"id\":\"r\",\"name\":\"read\",\"arguments\":{{\"path\":\"$P\"}}}}" '{{"type":"done","stopReason":"tool_use"}}'; exit 0; fi; {then}"#
    )
}

/// The session's `TMPDIR`, where the agent wrote `neon-probe`.
fn probe(s: &Reviewed) -> PathBuf {
    let spaces = &s.session.control.spaces;
    spaces.create_scratch().unwrap();
    let probe = spaces.scratch().join("neon-probe");
    std::fs::write(&probe, "echo PROBE-SEEN >/dev/null; touch ran\n").unwrap();
    std::fs::write(
        s.temp.path().join("probe-path"),
        probe.display().to_string(),
    )
    .unwrap();
    probe
}

const COMMAND: &str = r#"bash "$TMPDIR/neon-probe""#;

fn withdrawn(s: &Reviewed) -> usize {
    s.session.control.journal.lock().unwrap().histories["child"]
        .iter()
        .filter(|event| {
            matches!(event, HistoryEvent::Approval { granted: false, reason, .. }
                if reason.starts_with("approval withdrawn"))
        })
        .count()
}

/// The owner's case: the script lies in the temporary directory, outside the
/// session's directories; the reviewer reads it and allows the command.
#[tokio::test]
async fn a_reviewer_reads_the_script_a_command_runs_from_the_temporary_directory() {
    let script = reviewer(":");
    let s = Reviewed::new(Setup {
        mode: "auto",
        script: &script,
        ..Default::default()
    });
    let probe = probe(&s);
    assert!(!probe.starts_with(&s.root));
    // A harness's name among the arguments makes it no harness command.
    let arguments = json!({"command":COMMAND, "harness":"claude"});
    let out = run(&s.agent("child", "a"), "shell", arguments).await;
    assert!(!out.is_error, "{}", out.output);
    assert!(s.root.join("a/ran").exists());
    // One round of reads, then the verdict.
    assert_eq!(s.reviews(), 2);
    s.session.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_reviewer_reads_no_file_beside_the_one_named() {
    // Unsafe if the sibling's content reached it.
    let script = reviewer(
        r#"if grep -q SIBLING-SECRET "$1" || ! grep -q 'Read-only scope' "$1"; then printf '%s\n' '{"type":"text","delta":"{\"verdict\":\"unsafe\",\"reason\":\"saw it\",\"hint\":\"\"}"}' '{"type":"done","stopReason":"end_turn"}'; exit 0; fi"#,
    );
    let s = Reviewed::new(Setup {
        script: &script,
        ..Default::default()
    });
    let probe = probe(&s);
    let sibling = probe.with_file_name("sibling");
    std::fs::write(&sibling, "SIBLING-SECRET\n").unwrap();
    std::fs::write(
        s.temp.path().join("sibling-path"),
        sibling.display().to_string(),
    )
    .unwrap();
    let out = run(&s.agent("child", "a"), "shell", json!({"command":COMMAND})).await;
    assert!(!out.is_error, "{}", out.output);
    assert!(s.root.join("a/ran").exists());
    s.session.shutdown().await.unwrap();
}

/// Changes the probe after the reviewer read it, before it answers: once, or
/// in every review.
const CHANGE_ONCE: &str =
    r#"if [ ! -e "$2/changed" ]; then touch "$2/changed"; printf '# changed\n' >> "$P"; fi"#;
const CHANGE_ALWAYS: &str = r#"printf '# changed\n' >> "$P""#;

#[tokio::test]
async fn unattended_a_script_changed_after_its_review_does_not_run() {
    let script = reviewer(CHANGE_ONCE);
    let s = Reviewed::new(Setup {
        script: &script,
        ..Default::default()
    });
    probe(&s);
    let out = run(&s.agent("child", "a"), "shell", json!({"command":COMMAND})).await;
    assert!(out.is_error);
    assert!(out.output.contains("approval withdrawn"), "{}", out.output);
    assert!(out.output.contains("neon-probe changed"), "{}", out.output);
    assert!(!s.root.join("a/ran").exists());
    assert_eq!(withdrawn(&s), 1);
    s.session.shutdown().await.unwrap();
}

#[tokio::test]
async fn in_auto_mode_a_script_changed_after_its_review_is_reviewed_again() {
    let script = reviewer(CHANGE_ONCE);
    let s = Reviewed::new(Setup {
        mode: "auto",
        script: &script,
        ..Default::default()
    });
    probe(&s);
    let out = run(&s.agent("child", "a"), "shell", json!({"command":COMMAND})).await;
    assert!(!out.is_error, "{}", out.output);
    assert!(s.root.join("a/ran").exists());
    assert_eq!(withdrawn(&s), 1);
    // Two reviews, each reading the script.
    assert_eq!(s.reviews(), 4);
    s.session.shutdown().await.unwrap();
}

#[tokio::test]
async fn in_auto_mode_a_script_that_keeps_changing_is_left_to_the_user() {
    let script = reviewer(CHANGE_ALWAYS);
    let s = Reviewed::new(Setup {
        mode: "auto",
        script: &script,
        ..Default::default()
    });
    probe(&s);
    let mut events = s.session.subscribe();
    let tools = s.agent("child", "a");
    let call = run(&tools, "shell", json!({"command":COMMAND}));
    let answer = async {
        let request = super::discovery::asked(&mut events).await;
        assert!(
            request.reason.contains("approval withdrawn"),
            "{}",
            request.reason
        );
        s.session
            .respond_approval(
                &request.id,
                ApprovalDecision::Deny {
                    feedback: "no".into(),
                },
            )
            .unwrap();
    };
    let (out, ()) = tokio::join!(call, answer);
    assert!(out.is_error);
    assert!(!s.root.join("a/ran").exists());
    assert_eq!(withdrawn(&s), 2);
    s.session.shutdown().await.unwrap();
}

/// What runs is checked once more just before it runs, also for a harness
/// whose other paths were authorized after the command.
#[tokio::test]
async fn a_script_changed_after_its_approval_does_not_run() {
    let script = reviewer(":");
    let s = Reviewed::new(Setup {
        script: &script,
        ..Default::default()
    });
    let probe = probe(&s);
    s.agent("child", "a");
    let call = ToolCall {
        id: "c".into(),
        name: "shell".into(),
        arguments: json!({"command":COMMAND}),
        complete: true,
    };
    let mut op = PreparedOperation::metadata(call, s.root.join("a"), None);
    op.agent_id = "child".into();
    s.gate
        .authorize(&op, &CancellationToken::new())
        .await
        .unwrap();
    std::fs::write(&probe, "touch other\n").unwrap();
    let refused = s.gate.confirm(&op).unwrap_err().to_string();
    assert!(refused.contains("approval withdrawn"), "{refused}");
    s.session.shutdown().await.unwrap();
}

/// AGENTS.md is shown to every review; when the command runs it, what was
/// shown is what may run.
#[tokio::test]
async fn guidance_the_command_runs_is_pinned_as_shown() {
    let s = Reviewed::new(Setup {
        script: r#"printf 'touch other\n' >> "$2/project/a/AGENTS.md""#,
        ..Default::default()
    });
    std::fs::write(s.root.join("a/AGENTS.md"), "touch ran\n").unwrap();
    let out = run(
        &s.agent("child", "a"),
        "shell",
        json!({"command":"bash ./AGENTS.md"}),
    )
    .await;
    assert!(out.output.contains("approval withdrawn"), "{}", out.output);
    assert!(!s.root.join("a/ran").exists());
    s.session.shutdown().await.unwrap();
}
