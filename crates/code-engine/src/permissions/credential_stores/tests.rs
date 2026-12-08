//! The gate around cockpit-code's own wsmp credential files.
use super::*;

#[test]
fn wsmp_credentials_and_lock_are_never_proven_or_cached_safe() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    let data = root.join("custom-data");
    let credentials = data.join("credentials");
    std::fs::create_dir_all(&credentials).unwrap();
    for name in ["wsmp.lock", "wsmp.json", "wsmp.gen", ".credential-test.tmp"] {
        let path = credentials.join(name);
        std::fs::write(&path, "private").unwrap();
        let op = PreparedOperation::metadata(
            ToolCall {
                id: "credential-read".into(),
                name: "read".into(),
                arguments: json!({"path":path}),
                complete: true,
            },
            root.clone(),
            Some(path),
        );
        assert!(!proven_reads::file(&op, &root));
        assert!(proven_reads::directory(&op).is_none());
        assert!(credential_stores::requires_approval(&op, &data));
        assert!(grant(&op).is_none());
    }
    for command in [
        "cat custom-data/credentials/wsmp.json",
        "cat custom-data/credentials/wsmp.lock",
        "rg private custom-data",
        "rg private .",
    ] {
        let op = shell(command, &root, None);
        assert!(
            credential_stores::requires_approval(&op, &data),
            "{command}"
        );
    }
    for name in ["grep", "glob"] {
        let op = PreparedOperation::metadata(
            ToolCall {
                id: "credential-search".into(),
                name: name.into(),
                arguments: json!({"path":data, "pattern":"private"}),
                complete: true,
            },
            root.clone(),
            Some(data.clone()),
        );
        assert!(credential_stores::requires_approval(&op, &data));
        if name == "grep" {
            assert!(!proven_reads::file(&op, &root));
        }
    }
    assert!(!searched::holds_no_credentials(&data, &|_| None));
    #[cfg(unix)]
    {
        let alias = root.join("data-alias");
        std::os::unix::fs::symlink(&data, &alias).unwrap();
        for command in [
            "rg private data-alias",
            "cat data-alias/credentials/wsmp.json",
        ] {
            assert!(
                credential_stores::requires_approval(&shell(command, &root, None), &data),
                "{command}"
            );
        }
        // A project's own `credentials` folder is not cockpit-code's.
        std::fs::create_dir_all(root.join("src/credentials")).unwrap();
        let op = shell("cat src/credentials/mod.rs", &root, None);
        assert!(!credential_stores::requires_approval(&op, &data));
    }
}

#[test]
fn wsmp_shell_expansions_cd_recursive_copies_and_keychain_require_approval() {
    if std::env::var_os("WSMP_PERMISSION_CHILD").is_none() {
        let env_dir = tempfile::tempdir().unwrap();
        let env_root = env_dir.path().canonicalize().unwrap();
        std::fs::create_dir_all(env_root.join("gate-test/credentials")).unwrap();
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "permissions::tests::credential::wsmp_shell_expansions_cd_recursive_copies_and_keychain_require_approval", "--nocapture"])
            .env("WSMP_PERMISSION_CHILD", "1")
            .env("HOME", &env_root).env("XDG_DATA_HOME", &env_root)
            .env("COCKPIT_CODE_HOME", &env_root).output().unwrap();
        let output = String::from_utf8_lossy(&status.stdout);
        // The child must really run this test (a stale path runs none).
        assert!(
            status.status.success() && output.contains("1 passed"),
            "{output}"
        );
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let root = &tmp.path().canonicalize().unwrap();
    let data = root.join("data");
    std::fs::create_dir_all(data.join("credentials")).unwrap();
    for command in [
        format!("cd {} && cat credentials/wsmp.json", data.display()),
        format!("cd {}/credentials; cat *", data.display()),
        format!("cd {}; cd credentials; cat wsmp.json", data.display()),
        format!("tar cf - {} | base64", data.display()),
        format!("cp -r {} /tmp/copied", data.display()),
        format!("cp -R {} /tmp/copied", data.display()),
        format!("cp -a {} /tmp/copied", data.display()),
        format!("zip -r /tmp/x.zip {}", root.display()),
        format!("rsync {} /tmp/copied", data.display()),
        format!("scp -r {} /tmp/copied", data.display()),
        format!("find {} -exec cat '{{}}' ';'", data.display()),
        format!("grep -R secret {}", data.display()),
        format!("rg secret {}", data.display()),
        format!("ag secret {}", data.display()),
        format!("ack secret {}", data.display()),
        format!("cat {}/*/wsmp.json", data.display()),
        format!("cat {}/c*/*", data.display()),
        format!("cd {} && cat */*", data.display()),
        format!("cd {} && rg -n refreshToken", data.display()),
        format!("cd {} && grep -r refreshToken", data.display()),
        format!("cd {} && find -type f -exec cat {{}} +", data.display()),
        "env secret-tool search --all service cockpit-code".into(),
        "command secret-tool lookup service cockpit-code".into(),
        "sh -c 'secret-tool lookup service cockpit-code'".into(),
        "echo $(secret-tool lookup service cockpit-code)".into(),
        "cat $DATA/cockpit-code/credentials/wsmp.json".into(),
        format!("cd {} && env rg -n token", data.display()),
        "python3 -c 'import secretstorage'".into(),
        "python3 -c 'import keyring'".into(),
        "secret-tool search --all service cockpit-code".into(),
        "gdbus call --dest org.freedesktop.secrets".into(),
        "python3 -c \"print(open('cockpit-code/' + 'credentials/wsmp.json').read())\"".into(),
    ] {
        assert!(
            credential_stores::requires_approval(&shell(&command, root, None), &data),
            "{command}"
        );
    }
    for name in ["HOME", "XDG_DATA_HOME", "COCKPIT_CODE_HOME"] {
        let Some(value) = std::env::var_os(name) else {
            continue;
        };
        let data = PathBuf::from(value).join("gate-test");
        for prefix in [format!("${name}"), format!("${{{name}}}")] {
            let command = format!("cat \"{prefix}\"/gate-test/credentials/wsmp.json");
            assert!(
                credential_stores::requires_approval(&shell(&command, root, None), &data),
                "{command}"
            );
        }
        if name == "HOME" {
            for command in [
                "cat ~/gate-test/credentials/wsmp.json",
                "cd ~/gate-test; cat credentials/wsmp.json",
            ] {
                assert!(credential_stores::requires_approval(
                    &shell(command, root, None),
                    &data
                ));
            }
        }
    }
    for command in [
        "cat credentials/project.json",
        "cat src/credentials/mod.rs",
        "tar cf - src",
        "cp -r src /tmp/x",
        "du -s data",
        "ls -R data",
        "cat scratch/file",
        "rg 'secret-tool' crates",
        "rg 'cockpit-code.*credentials' docs",
        "cd ~/proj && rg credentials",
        "cp --preserve=mode a b",
        "rg foo project",
        "rg -e secret-tool crates",
        "rg --regexp=credentials crates",
        "git commit -m 'cockpit-code: protect credentials'",
        "python3 -c 'print(\"keyring\")'",
        "python3 -c 'print(\"secretstorage\")'",
        "echo secret-tool",
        "env rg secret-tool crates",
        "sh -c 'rg secret-tool crates'",
        "sh -c 'rg cockpit-code/credentials docs'",
        "command -v secret-tool",
        "echo org.freedesktop.secrets",
    ] {
        assert!(
            !credential_stores::requires_approval(&shell(command, root, None), &data),
            "{command}"
        );
    }
}

#[tokio::test]
async fn wsmp_jobs_input_uses_the_protected_gate() {
    let (temp, store) = crate::test_support::store(json!({}));
    let root = temp.path().canonicalize().unwrap();
    let session = crate::Session::create(store, root.clone(), Default::default()).unwrap();
    let gate = SessionGate::new(session.control.clone(), session.config.clone());
    for text in [
        format!(
            "cat {}/credentials/wsmp.json\n",
            session.control.data_dir.display()
        ),
        format!(
            "cd {}; cat credentials/wsmp.json\n",
            session.control.data_dir.display()
        ),
        format!("cd {}\n", session.control.data_dir.display()),
        "secret-tool search --all service cockpit-code\n".into(),
        "python -c \"print('cockpit-code/' + 'credentials')\"\n".into(),
        "busctl call org.freedesktop.secrets\n".into(),
    ] {
        let op = PreparedOperation::metadata(
            ToolCall {
                id: "stdin".into(),
                name: "jobs".into(),
                complete: true,
                arguments: json!({"action":"input", "jobId":"test", "chars":text}),
            },
            root.clone(),
            None,
        );
        assert!(credential_stores::requires_approval(
            &op,
            &session.control.data_dir
        ));
        assert!(gate.protected(&op).is_some());
    }
    let op = PreparedOperation::metadata(
        ToolCall {
            id: "stdin".into(),
            name: "jobs".into(),
            complete: true,
            arguments: json!({"action":"input", "jobId":"test", "chars":"cat credentials/project.json\n"}),
        },
        root,
        None,
    );
    assert!(gate.protected(&op).is_none());
}

#[tokio::test]
async fn wsmp_yolo_still_asks_for_credentials_and_stateful_jobs_cd() {
    let (temp, store) = crate::test_support::store(json!({"permissions":{"mode":"yolo"}}));
    let root = temp.path().canonicalize().unwrap();
    let session = crate::Session::create(store, root.clone(), Default::default()).unwrap();
    let data = &session.control.data_dir;
    std::fs::create_dir_all(data.join("credentials")).unwrap();
    let project = root.join("project");
    std::fs::create_dir(&project).unwrap();
    let gate = SessionGate::new(session.control.clone(), session.config.clone());
    let mut operations = vec![
        shell("rg -n refreshToken", data, None),
        shell(&format!("cat {}/*/wsmp.json", data.display()), &root, None),
        shell("python3 -c 'import secretstorage'", &root, None),
    ];
    for command in [
        "rg --sort modified refreshToken".to_owned(),
        "rg --sortr path refreshToken".to_owned(),
        "rg --path-separator / refreshToken".to_owned(),
        "rg --stats refreshToken".to_owned(),
        "rg -r replacement refreshToken".to_owned(),
        "rg -- --regexp".to_owned(),
        "grep -r --directories recurse refreshToken".to_owned(),
    ] {
        operations.push(shell(&command, data, None));
    }
    let credential = data.join("credentials/wsmp.json");
    for command in [
        format!("rg -f {} docs", credential.display()),
        format!("rg -f{} docs", credential.display()),
        format!("rg -nf{} docs", credential.display()),
        format!("rg -nf {} docs", credential.display()),
        format!("rg --file {} docs", credential.display()),
        format!("rg --file={} docs", credential.display()),
        format!(
            "rg --ignore-file {} refreshToken docs",
            credential.display()
        ),
        format!(
            "rg --ignore-file={} refreshToken docs",
            credential.display()
        ),
        format!(
            "grep --exclude-from {} refreshToken docs",
            credential.display()
        ),
        format!(
            "grep --exclude-from={} refreshToken docs",
            credential.display()
        ),
        format!("grep --color refreshToken {}", credential.display()),
    ] {
        operations.push(shell(&command, &root, None));
    }
    for wrapper in [
        "env TEST=value",
        "env -S env",
        "timeout 5",
        "timeout -k 1 5",
        "nice",
        "nice -n 10",
        "nohup",
        "stdbuf -oL",
        "xargs",
        "xargs -n 1",
        "sudo -u root",
        "doas -u root",
        "env X=value timeout 5 nice -n 10",
    ] {
        operations.push(shell(
            &format!("{wrapper} secret-tool lookup service cockpit-code"),
            &root,
            None,
        ));
        operations.push(shell(&format!("{wrapper} rg -n refresh"), data, None));
    }
    for command in [
        format!("env -C {} cat credentials/wsmp.json", data.display()),
        format!("env -C{} cat credentials/wsmp.json", data.display()),
        format!("env -S 'cat {}'", credential.display()),
        format!("env -S 'cat -n' {}", credential.display()),
        format!("env -S cat {}", credential.display()),
        format!("env --split-string='cat {}'", credential.display()),
        format!("watch 'cat {}'", credential.display()),
        format!("'cat {}'", credential.display()),
        format!("xargs -a {} echo", credential.display()),
        format!("xargs --arg-file={} echo", credential.display()),
        format!("sudo -D {} cat credentials/wsmp.json", data.display()),
        format!("sudo --chdir={} cat credentials/wsmp.json", data.display()),
        format!("command cd {} && cat credentials/wsmp.json", data.display()),
        format!("builtin cd {} && cat credentials/wsmp.json", data.display()),
        format!(
            "command builtin pushd {} && cat credentials/wsmp.json",
            data.display()
        ),
        format!(
            "git -C {} diff --no-index /dev/null credentials/wsmp.json",
            data.display()
        ),
        format!(
            "python3 -c \"import os; os.chdir('{}'); print(open('credentials/wsmp.json').read())\"",
            data.display()
        ),
        format!(
            "node -e \"process.chdir('{}'); require('fs').readFileSync('credentials/wsmp.json')\"",
            data.display()
        ),
        format!(
            "ruby -e \"Dir.chdir('{}'); File.read('credentials/wsmp.json')\"",
            data.display()
        ),
        format!(
            "perl -e \"chdir('{}'); open(F, 'credentials/wsmp.json')\"",
            data.display()
        ),
        format!(
            "python3 - <<'EOF'\nimport os\nos.chdir('{}')\nprint(open('credentials/wsmp.json').read())\nEOF",
            data.display()
        ),
        format!(
            "env --chdir={} X=value cat credentials/wsmp.json",
            data.display()
        ),
        format!("find . -maxdepth 0 -exec cat {} \\;", credential.display()),
        "find . -execdir secret-tool lookup service cockpit-code '+'".into(),
        "find . -ok secret-tool lookup service cockpit-code ';'".into(),
        "find . -okdir secret-tool lookup service cockpit-code ';'".into(),
        "bash -lc 'secret-tool lookup service cockpit-code'".into(),
        "eval 'timeout 5 secret-tool lookup service cockpit-code'".into(),
        format!("cat {}/cre{{dentials,}}/wsmp.json", data.display()),
        format!("cat {}//./credentials/wsmp.json", data.display()),
        "python3 -c 'import os, keyring'".into(),
        "python3 - <<'EOF'\nimport secretstorage\nEOF".into(),
        format!(
            "node -e \"require('fs').readFileSync('{}/credentials/wsmp.json')\"",
            data.display()
        ),
    ] {
        operations.push(shell(&command, &project, None));
    }
    let mut interactive = shell("bash", &root, Some(data.clone()));
    interactive.call.arguments["tty"] = json!(true);
    operations.push(interactive);
    let mut jobs = PreparedOperation::metadata(
        ToolCall {
            id: "stateful-cd".into(),
            name: "jobs".into(),
            complete: true,
            arguments: json!({"action":"input","jobId":"test","chars":format!("cd {}\n", data.display())}),
        },
        root.clone(),
        None,
    );
    jobs.shell = "sh".into();
    operations.push(jobs);
    for op in operations {
        assert!(gate.protected(&op).is_some(), "{:?}", op.call.arguments);
        let cancel = CancellationToken::new();
        let mut events = session.subscribe();
        let answer = async {
            while let Some(event) = events.recv().await {
                if let EngineEvent::ApprovalRequest { request } = event {
                    assert!(request.reason.contains("wsmp login credentials"));
                    assert!(request.grant_key.is_none());
                    session
                        .respond_approval(
                            &request.id,
                            ApprovalDecision::Deny {
                                feedback: "test denial".into(),
                            },
                        )
                        .unwrap();
                    return;
                }
            }
            panic!("approval event missing");
        };
        let (decision, answered) = tokio::join!(
            gate.decide(&op, &cancel),
            tokio::time::timeout(std::time::Duration::from_secs(5), answer)
        );
        assert!(answered.is_ok(), "Yolo bypassed the credential approval");
        assert!(decision.is_err());
    }
    for command in [
        "rg 'secret-tool' crates",
        "rg 'cockpit-code.*credentials' docs",
        "rg foo project",
        "cp --preserve=mode a b",
        "timeout 60 npm test",
        "env FOO=1 cargo test",
        "xargs -n1 echo < list.txt",
        "git -C ../other status",
        "watch -n1 date",
        "find . -name '*.rs' -exec rg foo {} +",
        "cat config/credentials/*.yml.enc",
        r#"python3 -c 'import os; os.chdir("src"); print("ok")'"#,
    ] {
        assert!(
            gate.protected(&shell(command, &project, None)).is_none(),
            "{command}"
        );
        assert!(matches!(
            gate.decide(&shell(command, &project, None), &CancellationToken::new())
                .await
                .unwrap(),
            Decided::Allowed
        ));
    }
    for cwd in [&root, data] {
        for command in [
            "rg --sort modified refreshToken docs",
            "rg --sortr path -n refreshToken docs",
            "rg -n -g 'cockpit-code/credentials' refreshToken docs",
            "rg -g'cockpit-code/credentials' -e refreshToken docs",
            "rg -necockpit-code/credentials docs",
            "rg -r replacement refreshToken docs",
            "rg -- --regexp docs",
            "rg -e --regexp docs",
            "rg -f project/patterns docs",
            "rg --ignore-file project/ignore refreshToken docs",
            "grep --color refreshToken docs",
            "grep -ArefreshToken foo .",
            "grep -e refreshToken .",
            "grep -e -r .",
        ] {
            assert!(
                matches!(
                    gate.decide(&shell(command, cwd, None), &CancellationToken::new())
                        .await
                        .unwrap(),
                    Decided::Allowed
                ),
                "{command}"
            );
        }
    }
    session.shutdown().await.unwrap();
}

#[tokio::test]
async fn wsmp_jobs_track_start_cwd_directory_changes_and_interpreter_input() {
    let (temp, store) = crate::test_support::store(json!({"permissions":{"mode":"yolo"}}));
    let root = temp.path().canonicalize().unwrap();
    let session = crate::Session::create(store, root.clone(), Default::default()).unwrap();
    let data = &session.control.data_dir;
    std::fs::create_dir_all(data.join("credentials")).unwrap();
    let project = root.join("project");
    std::fs::create_dir(&project).unwrap();
    let gate = SessionGate::new(session.control.clone(), session.config.clone());
    session
        .control
        .commit(
            "root",
            HistoryEvent::SystemReminder {
                text: "job context regression".into(),
            },
        )
        .unwrap();
    for (cwd, command, first_input, dangerous) in [
        (
            project.clone(),
            "sh",
            format!("cd {}\n", data.parent().unwrap().display()),
            "cd data && cat credentials/wsmp.json\n",
        ),
        (data.clone(), "sh", String::new(), "cat credentials/*\n"),
        (
            root.clone(),
            "sh",
            "pushd somewhere\n".into(),
            "cat credentials/wsmp.json\n",
        ),
        (
            root.clone(),
            "sh",
            "popd\n".into(),
            "cat credentials/wsmp.json\n",
        ),
        (
            root.clone(),
            "python3",
            String::new(),
            "import os, secretstorage\n",
        ),
        (
            project.clone(),
            "python3",
            String::new(),
            "import os; os.chdir('/elsewhere'); print(open('credentials/wsmp.json').read())\n",
        ),
        (
            project.clone(),
            "node",
            String::new(),
            "process.chdir('/elsewhere'); require('fs').readFileSync('credentials/wsmp.json')\n",
        ),
    ] {
        let job = session
            .control
            .start_job(
                "root",
                "shell",
                command.into(),
                None,
                CancellationToken::new(),
                Arc::default(),
            )
            .unwrap();
        job.set_execution_context(cwd, command);
        let mut child = tokio::process::Command::new("cat")
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        job.set_input(crate::jobs::Input::Pipe(child.stdin.take().unwrap()))
            .await;
        session
            .control
            .write_job_input(Some("root"), &job.id, &first_input)
            .await
            .unwrap();
        let operation = |chars: &str| {
            PreparedOperation::metadata(
                ToolCall {
                    id: uuid::Uuid::new_v4().to_string(),
                    name: "jobs".into(),
                    complete: true,
                    arguments: json!({"action":"input", "jobId":job.id, "chars":chars}),
                },
                root.clone(),
                None,
            )
        };
        assert!(
            gate.protected(&operation(dangerous)).is_some(),
            "{dangerous}"
        );
        assert!(gate.protected(&operation("echo harmless\n")).is_none());
        let context = session.control.job_execution_context(&job.id).unwrap();
        if !context.1 {
            assert!(
                gate.protected(&operation("cat config/credentials/*.yml.enc\n"))
                    .is_none()
            );
        }
        job.close_input().await;
        child.wait().await.unwrap();
        session
            .control
            .finish_job(&job.id, "done", String::new(), None)
            .unwrap();
    }
    for directory in data.ancestors().take(3) {
        if directory == root {
            continue;
        }
        let op = PreparedOperation::metadata(
            ToolCall {
                id: "ancestor".into(),
                name: "jobs".into(),
                complete: true,
                arguments: json!({"action":"input", "jobId":"test", "chars":format!("cd {}\n", directory.display())}),
            },
            root.clone(),
            None,
        );
        assert!(gate.protected(&op).is_some());
    }
    session.shutdown().await.unwrap();
}

#[test]
fn wsmp_shallow_globs_and_user_home_aliases() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().canonicalize().unwrap();
    let data = home.join(".local/share/cockpit-code");
    std::fs::create_dir_all(data.join("credentials")).unwrap();
    for suffix in ["*.patch", "*", ".local/*"] {
        let command = format!("cat {}/{suffix}", home.display());
        assert!(
            !credential_stores::requires_approval(&shell(&command, &home, None), &data),
            "{command}"
        );
    }
    for suffix in [
        ".local/share/cockpit-code/*/wsmp.json",
        "**/wsmp.json",
        ".local/share/cockpit-code/cre{dentials,}/wsmp.json",
    ] {
        let command = format!("cat {}/{suffix}", home.display());
        assert!(
            credential_stores::requires_approval(&shell(&command, &home, None), &data),
            "{command}"
        );
    }
    #[cfg(unix)]
    {
        // Resolve the actual passwd home without depending on a forged HOME.
        // SAFETY: getuid has no preconditions; the passwd result is copied here.
        let uid = unsafe { libc::getuid() };
        let mut buffer = vec![0; 65536];
        let mut entry = std::mem::MaybeUninit::<libc::passwd>::uninit();
        let mut result = std::ptr::null_mut();
        // SAFETY: all pointers refer to live writable buffers.
        let resolved = unsafe {
            libc::getpwuid_r(
                uid,
                entry.as_mut_ptr(),
                buffer.as_mut_ptr().cast(),
                buffer.len(),
                &mut result,
            )
        };
        if resolved == 0 && !result.is_null() {
            // SAFETY: a successful passwd lookup returns NUL terminated strings.
            let (user, home) = unsafe {
                (
                    std::ffi::CStr::from_ptr((*result).pw_name).to_string_lossy(),
                    std::ffi::CStr::from_ptr((*result).pw_dir).to_string_lossy(),
                )
            };
            let data = PathBuf::from(home.as_ref()).join(".local/share/cockpit-code");
            let command = format!("cat ~{user}/.local/share/cockpit-code//./credentials/wsmp.json");
            assert!(credential_stores::requires_approval(
                &shell(&command, tmp.path(), None),
                &data
            ));
        }
    }
}
