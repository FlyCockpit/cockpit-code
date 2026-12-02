//! Writes in directories that count as inside the cwd.
use super::review_tests::{Reviewed, Setup, run};
use super::*;

#[tokio::test]
async fn scratch_writes_need_no_review_and_the_directory_goes_with_the_session() {
    for mode in ["unattended", "auto", "manual"] {
        let s = Reviewed::new(Setup {
            mode,
            ..Setup::default()
        });
        // A subagent in its own directory, which has files of the same names.
        let tools = s.agent("child", "a");
        std::fs::write(s.root.join("a/notes.md"), "project").unwrap();
        let scratch = s.session.control.spaces.scratch().to_owned();
        assert!(!scratch.exists());
        let path = scratch.join("new/notes.md");
        let out = run(&tools, "write", json!({"path":path, "content":"one"})).await;
        assert!(!out.is_error, "{}", out.output);
        let out = run(
            &tools,
            "edit",
            json!({"path":path, "old_string":"one", "new_string":"two"}),
        )
        .await;
        assert!(!out.is_error, "{}", out.output);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "two");
        assert_eq!(
            std::fs::read_to_string(s.root.join("a/notes.md")).unwrap(),
            "project"
        );
        assert_eq!(s.reviews(), 0);
        s.session.shutdown().await.unwrap();
        assert!(!scratch.exists());
    }
}

#[tokio::test]
async fn bash_gets_the_scratch_directory_as_tmpdir() {
    let s = Reviewed::new(Setup::default());
    let tools = s.agent("child", "a");
    for tty in [false, true] {
        let out = run(
            &tools,
            "bash",
            json!({"command":"touch \"$TMPDIR/.made\" && printf '<%s>' \"$TMPDIR\"", "tty":tty}),
        )
        .await;
        let scratch = s.session.control.spaces.scratch();
        assert!(
            out.output.contains(&format!("<{}>", scratch.display())),
            "{}",
            out.output
        );
        assert!(scratch.join(".made").exists());
    }
    s.session.shutdown().await.unwrap();
}

#[tokio::test]
async fn only_plain_files_of_the_own_scratch_directory_skip_review() {
    let s = Reviewed::new(Setup::default());
    // Root asks no owner, so every write reaches the reviewer.
    let tools = s
        .agent("child", "a")
        .fork_for_agent("root".into(), "root".into(), s.root.clone());
    let spaces = &s.session.control.spaces;
    spaces.create_scratch().unwrap();
    let scratch = spaces.scratch().to_owned();
    let outside = s.temp.path().canonicalize().unwrap().join("outside");
    std::fs::create_dir(&outside).unwrap();
    std::fs::write(outside.join("file"), "kept").unwrap();
    // A link out and a read follow the ordinary rules.
    std::os::unix::fs::symlink(&outside, scratch.join("link")).unwrap();
    std::fs::write(scratch.join("unread"), "text").unwrap();
    run(
        &tools,
        "write",
        json!({"path":scratch.join("link/new"), "content":"x"}),
    )
    .await;
    assert_eq!(s.reviews(), 1);
    let before = s.reviews();
    run(&tools, "read", json!({"path":scratch.join("unread")})).await;
    assert_eq!(s.reviews(), before + 1);
    assert_eq!(
        std::fs::read_to_string(outside.join("file")).unwrap(),
        "kept"
    );
    // Content the agent has not read stays unknown to it.
    std::fs::write(scratch.join("secret"), "hidden words").unwrap();
    let out = run(
        &tools,
        "edit",
        json!({"path":scratch.join("secret"), "old_string":"x", "new_string":"y"}),
    )
    .await;
    assert!(
        out.is_error && !out.output.contains("hidden"),
        "{}",
        out.output
    );
    // Another session's scratch directory is refused in every mode.
    let other = scratch.parent().unwrap().join("other");
    std::fs::create_dir(&other).unwrap();
    let before = s.reviews();
    let out = run(
        &tools,
        "write",
        json!({"path":other.join("new"), "content":"x"}),
    )
    .await;
    assert!(out.output.contains("another session"), "{}", out.output);
    assert_eq!(s.reviews(), before);
    assert!(!other.join("new").exists());
    s.session.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_shell_grant_does_not_cover_the_scratch_directory() {
    let s = Reviewed::new(Setup::default());
    let scratch = s.session.control.spaces.scratch();
    let op = |command: String| {
        let call = ToolCall {
            id: "c".into(),
            name: "bash".into(),
            arguments: json!({"command":command}),
            complete: true,
        };
        PreparedOperation::metadata(call, s.root.clone(), None)
    };
    let grants = BTreeSet::from([grant(&op("make all".into())).unwrap()]);
    assert!(granted(&grants, &op("make all".into())));
    assert!(!granted(
        &grants,
        &op(format!("make all -C {}", scratch.display()))
    ));
    s.session.shutdown().await.unwrap();
}
