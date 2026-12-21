//! Writes in directories that count as inside the cwd.
use super::review_tests::{Reviewed, Setup, run};
use super::*;
use std::os::unix::fs::{DirBuilderExt, MetadataExt};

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
async fn shell_gets_the_scratch_directory_as_tmpdir() {
    let s = Reviewed::new(Setup::default());
    let tools = s.agent("child", "a");
    for tty in [false, true] {
        let out = run(
            &tools,
            "shell",
            json!({"command":"touch \"$TMPDIR/.made\" && printf '<%s>' \"$TMPDIR\"", "tty":tty}),
        )
        .await;
        let scratch = s.session.control.spaces.scratch();
        assert!(
            scratch.to_string_lossy().len() < 48,
            "scratch path should stay short for Unix IPC sockets: {}",
            scratch.display()
        );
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
    let other_session = format!("other-{}", uuid::Uuid::new_v4());
    let other_spaces =
        crate::spaces::Spaces::new(&s.session.control.directories, &other_session, &s.root);
    other_spaces.create_scratch().unwrap();
    let other = other_spaces.scratch().to_owned();
    // Not even when the project has a file of that name.
    std::fs::write(s.root.join("new"), "project").unwrap();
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
    other_spaces.close();
    s.session.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_shell_grant_covers_neither_scratch_nor_temporary_directories() {
    let s = Reviewed::new(Setup::default());
    let spaces = &s.session.control.spaces;
    spaces.create_scratch().unwrap();
    let scratch = spaces.scratch();
    let op = |command: String, cwd: &Path| {
        let call = ToolCall {
            id: "c".into(),
            name: "shell".into(),
            arguments: json!({"command":command}),
            complete: true,
        };
        let mut op = PreparedOperation::metadata(call, cwd.to_owned(), None);
        op.locate(spaces).unwrap();
        op
    };
    let grants = BTreeSet::from([grant(&op("make all".into(), &s.root)).unwrap()]);
    assert!(granted(&grants, &op("make all".into(), &s.root)));
    for dir in [scratch, Path::new("/tmp"), &std::env::temp_dir()] {
        let command = format!("make all -C {}", dir.display());
        assert!(!granted(&grants, &op(command, &s.root)));
    }
    // An agent that works in or around it gets no grant to run its files.
    for cwd in [scratch, scratch.parent().unwrap()] {
        assert_eq!(grant(&op("make all".into(), cwd)), None);
    }
    s.session.shutdown().await.unwrap();
}

#[tokio::test]
async fn temporary_directories_follow_the_rules_inside_the_cwd_for_writes_only() {
    // Reviews of: a write, an edit of it, a read of something else there.
    for (mode, reviews) in [
        ("unattended", [1, 2, 3]),
        ("auto", [1, 2, 3]),
        ("manual", [0; 3]),
    ] {
        let s = Reviewed::new(Setup {
            mode,
            ..Setup::default()
        });
        let base = s.temp.path().canonicalize().unwrap();
        let tmp = base.join("tmp-dir_1");
        std::fs::DirBuilder::new().mode(0o700).create(&tmp).unwrap();
        std::fs::write(tmp.join("theirs"), "kept").unwrap();
        std::os::unix::fs::symlink(&base, tmp.join("out")).unwrap();
        std::os::unix::fs::symlink(s.root.join("a"), tmp.join("in")).unwrap();
        std::os::unix::fs::symlink(tmp.join("theirs"), tmp.join(".env")).unwrap();
        let spaces = crate::spaces::Spaces::with_temp(
            &s.session.control.directories,
            &s.session.id(),
            &s.root,
            vec![tmp.clone()],
        );
        let inside = |name: &str| {
            let path = tmp.join(name);
            let call = ToolCall {
                id: "c".into(),
                name: "write".into(),
                arguments: json!({"path":path}),
                complete: true,
            };
            let target = path.canonicalize().unwrap();
            let mut op = PreparedOperation::metadata(call, s.root.clone(), Some(target));
            op.locate(&spaces).unwrap();
            op.in_space()
        };
        // A link with a credential-shaped name counts as one.
        assert!(inside("theirs") && !inside(".env"));
        let tools = s.agent("child", "a").with_spaces(spaces);
        let path = tmp.join("new/notes.md");
        let out = run(&tools, "write", json!({"path":path, "content":"one"})).await;
        assert!(!out.is_error, "{}", out.output);
        assert_eq!(s.reviews(), reviews[0]);
        let out = run(
            &tools,
            "edit",
            json!({"path":path, "old_string":"one", "new_string":"two"}),
        )
        .await;
        assert!(!out.is_error, "{}", out.output);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "two");
        assert_eq!(s.reviews(), reviews[1]);
        // Credential-shaped names stay outside: the owner is asked.
        let out = run(
            &tools,
            "write",
            json!({"path":tmp.join(".ssh/config"), "content":"x"}),
        )
        .await;
        assert!(out.output.contains("pending"), "{}", out.output);
        assert!(!tmp.join(".ssh").exists());
        // Unread content is neither replaced nor shown.
        let out = run(
            &tools,
            "edit",
            json!({"path":tmp.join("theirs"), "old_string":"x", "new_string":"y"}),
        )
        .await;
        assert!(
            out.is_error && !out.output.contains("kept"),
            "{}",
            out.output
        );
        let out = run(
            &tools,
            "write",
            json!({"path":tmp.join("out/new"), "content":"x"}),
        )
        .await;
        assert!(out.output.contains("through a symlink"), "{}", out.output);
        assert!(!base.join("new").exists());
        // Into the agent's own cwd as well: anyone may have planted the link.
        let out = run(
            &tools,
            "write",
            json!({"path":tmp.join("in/new"), "content":"x"}),
        )
        .await;
        assert!(out.output.contains("through a symlink"), "{}", out.output);
        assert!(!s.root.join("a/new").exists());
        assert_eq!(s.reviews(), reviews[1]);
        if mode != "manual" {
            run(&tools, "read", json!({"path":tmp.join("theirs")})).await;
            assert_eq!(s.reviews(), reviews[2]);
        }
        s.session.shutdown().await.unwrap();
    }
}

#[tokio::test]
async fn scratch_inside_the_project_is_private_deleted_and_reviewed() {
    let s = Reviewed::new(Setup::default());
    let directories = code_config::Directories {
        cache: s.root.join("cache"),
        ..s.session.control.directories.clone()
    };
    let spaces = || crate::spaces::Spaces::with_cache_scratch(&directories, "session", &s.root);
    let held = spaces();
    let tools = s.agent("child", "a").with_spaces(spaces());
    let path = held.scratch().join("sub/file");
    let out = run(&tools, "write", json!({"path":path, "content":"x"})).await;
    assert!(!out.is_error, "{}", out.output);
    // A session grant for a program here could run the file.
    assert_eq!(s.reviews(), 1);
    for dir in [held.scratch(), held.scratch().parent().unwrap()] {
        assert_eq!(std::fs::metadata(dir).unwrap().mode() & 0o777, 0o700);
    }
    drop(tools);
    held.create_scratch().unwrap();
    held.close();
    assert!(!held.scratch().exists());
    s.session.shutdown().await.unwrap();
}

/// A revision is judged by the name first requested and by its own.
#[tokio::test]
async fn a_revision_through_a_temporary_link_out_is_refused() {
    let s = Reviewed::new(Setup::default());
    let base = s.temp.path().canonicalize().unwrap();
    let tmp = base.join("tmp-dir");
    std::fs::DirBuilder::new().mode(0o700).create(&tmp).unwrap();
    std::fs::write(s.root.join("a/data.txt"), "one").unwrap();
    std::os::unix::fs::symlink(s.root.join("a/data.txt"), s.root.join("a/.env")).unwrap();
    std::os::unix::fs::symlink(s.root.join("a"), tmp.join("escape")).unwrap();
    let spaces = crate::spaces::Spaces::with_temp(
        &s.session.control.directories,
        &s.session.id(),
        &s.root,
        vec![tmp.clone()],
    );
    let tools = s.agent("child", "a").with_spaces(spaces);
    let prepare = |path: PathBuf, before: Option<&PreparedOperation>| {
        let call = ToolCall {
            id: "c".into(),
            name: "write".into(),
            arguments: json!({"path":path, "content":"two"}),
            complete: true,
        };
        tools.prepare(call, before, &tools.shells())
    };
    let before = prepare(s.root.join("a/.env"), None).unwrap();
    let same = prepare(s.root.join("a/data.txt"), Some(&before)).unwrap();
    assert_eq!(same.named(), Some(s.root.join("a/.env")));
    let error = prepare(tmp.join("escape/data.txt"), Some(&before)).unwrap_err();
    assert!(error.to_string().contains("through a symlink"), "{error}");
    s.session.shutdown().await.unwrap();
}
