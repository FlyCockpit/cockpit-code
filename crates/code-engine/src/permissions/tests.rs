use super::*;
use classify::{Classification, RiskTier, classify};

const EFFECTFUL_COMMANDS: &[&str] = &[
    "ls > ~/.bashrc",
    "cat < .env",
    "cat .env > /tmp/x",
    "LD_PRELOAD=/tmp/evil.so ls",
    "PATH=/tmp/evil ls",
    "FOO=bar cat README.md",
    "> out ls",
    "ls >> out",
    "ls >| out",
    "ls 2> err",
    "ls 2>&1",
    "ls 1>&-",
    "cat 0<&3",
    "cat 0<&-",
    "cat <> data",
    "ls &> out",
    "ls &>> out",
    "cat <<EOF\nhello\nEOF\n",
    "cat <<-EOF\n\thello\nEOF\n",
    "cat <<'EOF'\n$(touch out)\nEOF\n",
    "cat <<< hello",
    "ls > \"$(pwd)/out\"",
    "FOO=$(pwd) ls",
    "ls > >(cat)",
    "cat < <(pwd)",
];

fn grant_key(operation: &PreparedOperation) -> Option<String> {
    grant(operation).map(|g| g.key)
}

fn shell(command: &str, cwd: &Path, target: Option<PathBuf>) -> PreparedOperation {
    PreparedOperation::metadata(
        ToolCall {
            id: "permission-test".into(),
            name: "shell".into(),
            arguments: json!({"command": command}),
            complete: true,
        },
        cwd.to_owned(),
        target,
    )
}

fn in_shell(command: &str, cwd: &Path, shell: &str) -> PreparedOperation {
    PreparedOperation::metadata(
        ToolCall {
            id: "permission-test".into(),
            name: "shell".into(),
            arguments: json!({"command": command, "shell": shell}),
            complete: true,
        },
        cwd.to_owned(),
        None,
    )
}

#[test]
fn commands_for_shells_the_parser_does_not_know_are_never_classified() {
    let temp = tempfile::tempdir().unwrap();
    let cwd = temp.path().canonicalize().unwrap();
    for shell in ["zsh", "fish", "ksh", "tcsh", "pwsh", "powershell"] {
        for command in ["ls", "pwd", "git status", "cat README.md", "cargo test", ""] {
            assert!(
                !static_read_only(command, &cwd, shell),
                "{shell}: {command}"
            );
            let op = in_shell(command, &cwd, shell);
            assert_eq!(grant_key(&op), None, "{shell}: {command}");
            assert!(crate::goal_controller::mutating_call(&op.call, &cwd));
            assert!(matches!(
                classify::classify_in(shell, command),
                Classification::Unparseable(_)
            ));
        }
        // A grant for the same program in another shell does not cover it.
        let grants = BTreeSet::from([grant(&in_shell("cargo test", &cwd, "bash")).unwrap()]);
        assert!(!granted(&grants, &in_shell("cargo test", &cwd, shell)));
        // Paths are still found, whatever surrounds them.
        let words =
            classify::path_words_in(shell, "for f in /a/b; cat '/c d' (echo /e/f)\nend >/g");
        for path in ["/a/b", "/e/f", "/g"] {
            assert!(words.iter().any(|w| w == path), "{shell}: {words:?}");
        }
    }
    for shell in ["sh", "dash", "bash"] {
        assert!(static_read_only("cat README.md", &cwd, shell));
        assert!(!crate::goal_controller::mutating_call(
            &in_shell("pwd", &cwd, shell).call,
            &cwd
        ));
    }
}

#[test]
fn quoting_hides_no_path_from_the_output_policy() {
    for (shell, command) in [
        ("bash", r"printf x > $'/a/out\x70uts/t'"),
        ("bash", r"printf x > $'/a/out\160uts/t'"),
        ("bash", r"printf x > $'/a/out\u0070uts/t'"),
        ("bash", r"cat </a/out''puts/t |& tee x"),
        ("zsh", "foreach x (one); printf x > /a/out''puts/t; end"),
        ("bash", r"printf x > $'/a/out\560uts/t'"),
        (
            "zsh",
            r#"foreach x (one); echo "$(rm /a/out''puts/t)"; end"#,
        ),
        ("zsh", r"foreach x (one); printf x > /a/out\puts/t; end"),
        ("fish", r"if true; printf x > /a/out\x70uts/t; end"),
        ("bash", r"rm -rf $'/a/out\x70uts/t\000suffix'"),
        ("bash", r"rm -rf $'/a/out\x70uts\000suffix'/t"),
        (
            "zsh",
            r"foreach x (one); rm $'/a/out\x70uts/t\0suffix'/more; end",
        ),
        ("fish", r#"if true; echo "$(rm /a/out\x70uts/t)"; end"#),
        ("ksh", "printf x >| /a/\"out\"puts/t; { ( }"),
    ] {
        let words = classify::path_words_in(shell, command);
        assert!(
            words.iter().any(|w| w == "/a/outputs/t"),
            "{shell} {command}: {words:?}"
        );
    }
    let words = classify::path_words_in("bash", r"printf x > $'/a b/out\x70uts/t'");
    assert!(words.iter().any(|w| w == "/a b/outputs/t"), "{words:?}");
    for command in [
        r#"foreach x (one); echo "$(rm '/a b/out''puts/t')"; end"#,
        r#"foreach x (one); echo "$(rm $'/a b/out\x70uts/t')"; end"#,
    ] {
        let texts = classify::unquoted_texts(command);
        assert!(
            texts.iter().any(|t| t.contains("/a b/outputs/t")),
            "{texts:?}"
        );
    }
}

#[test]
fn proven_command_lists_follow_the_shell() {
    let temp = tempfile::tempdir().unwrap();
    let cwd = temp.path().canonicalize().unwrap();
    std::fs::create_dir(cwd.join("src")).unwrap();
    for command in [
        "pwd && ls src | head -5",
        "cd src; ls 2>/dev/null",
        "echo a; pwd",
    ] {
        for shell in ["bash", "sh", "dash"] {
            let op = in_shell(command, &cwd, shell);
            assert!(proven_reads::shell(&op, &cwd), "{shell}: {command}");
        }
        for shell in ["zsh", "fish", "ksh", "tcsh", "pwsh", "powershell"] {
            let op = in_shell(command, &cwd, shell);
            assert!(!proven_reads::shell(&op, &cwd), "{shell}: {command}");
        }
    }
    for command in [
        "pwd |& head",
        "ls &> src/x",
        "cat <(ls)",
        "coproc ls; pwd",
        "[[ -d src ]] && pwd",
    ] {
        let op = in_shell(command, &cwd, "bash");
        assert!(!proven_reads::shell(&op, &cwd), "{command}");
    }
}

#[test]
fn the_shell_is_part_of_the_operation_and_its_grant() {
    let temp = tempfile::tempdir().unwrap();
    let cwd = temp.path().canonicalize().unwrap();
    let keys = ["bash", "sh", "dash"].map(|shell| {
        let op = in_shell("cargo test", &cwd, shell);
        assert_eq!(serde_json::to_value(&op).unwrap()["shell"], shell);
        assert_eq!(grant_key(&op), Some(format!("{shell}:cargo:test")));
        operation_key(&op)
    });
    assert_eq!(BTreeSet::from(keys).len(), 3);
    let grants = BTreeSet::from([grant(&in_shell("cargo test", &cwd, "sh")).unwrap()]);
    assert!(granted(&grants, &in_shell("cargo test", &cwd, "sh")));
    assert!(!granted(&grants, &in_shell("cargo test", &cwd, "bash")));
    assert!(session_choice("dash:cargo:test", None).contains("`cargo test` in dash"));
}

#[test]
fn bash_only_syntax_is_never_less_strict_than_sh() {
    let temp = tempfile::tempdir().unwrap();
    let cwd = temp.path().canonicalize().unwrap();
    for command in [
        "coproc rm f",
        "x+=1 rm f",
        "x[0]=1 rm f",
        "function f { rm f; }",
        "select x in a; do rm f; done",
        "compgen -C 'rm f'",
        "let x=1",
        "declare x=1",
        "mapfile -C 'rm f' x",
        "[[ -e f ]]",
        "((x=1))",
        "cat <(rm f)",
        "cat f |& tee g",
        "cat f &> g",
        "cat <<< f",
        "cat {a,b}",
        "cat $'\\x66'",
        "cat $\"f\"",
        "cat {fd}>g",
        "cat ~+/f",
    ] {
        assert!(!static_read_only(command, &cwd, "bash"), "{command}");
        assert_eq!(
            grant_key(&in_shell(command, &cwd, "bash")),
            None,
            "{command}"
        );
    }
}

#[test]
fn redirects_and_assignments_cannot_use_bare_command_approval() {
    let temp = tempfile::tempdir().unwrap();
    let cwd = temp.path().canonicalize().unwrap();
    for command in EFFECTFUL_COMMANDS {
        // Unsupported bash-only syntax must also fail closed under sh_mode.
        match classify(command) {
            Classification::Parsed { compound, .. } => assert!(compound, "{command}"),
            Classification::Unparseable(_) => {}
            other => panic!("{command}: {other:?}"),
        }
        assert!(!static_read_only(command, &cwd, "bash"), "{command}");
        for target in [None, Some(cwd.clone())] {
            let op = shell(command, &cwd, target);
            assert_eq!(command_key(&op), None, "{command}");
            assert_eq!(grant_key(&op), None, "{command}");
            assert!(crate::goal_controller::mutating_call(&op.call, &cwd));
        }
    }
}

#[test]
fn plain_read_only_commands_remain_auto_allowed() {
    let temp = tempfile::tempdir().unwrap();
    let cwd = temp.path().canonicalize().unwrap();
    for command in [
        "pwd",
        "ls",
        "ls -la",
        "cat README.md",
        "cat NAME=value",
        "head -n 10 README.md",
        "tail README.md",
        "wc -l README.md",
        "rg needle src",
        "grep -n needle README.md",
        "grep FOO=bar README.md",
        "git status --short",
        "git diff --stat",
        "git log --oneline",
        "git show --name-only",
        "git rev-parse",
        "git ls-files",
        "'ls' -la",
        "cat 'a && b'",
    ] {
        assert!(static_read_only(command, &cwd, "bash"), "{command}");
        let op = shell(command, &cwd, Some(cwd.clone()));
        assert!(grant_key(&op).is_some(), "{command}");
        assert!(!crate::goal_controller::mutating_call(&op.call, &cwd));
    }
    for command in ["cat .env", "cat ../secret", "cat /etc/passwd"] {
        assert!(!static_read_only(command, &cwd, "bash"), "{command}");
    }
}

#[test]
fn substitutions_wrappers_and_compounds_cannot_receive_grants() {
    let temp = tempfile::tempdir().unwrap();
    let cwd = temp.path().canonicalize().unwrap();
    for command in [
        "ls $(pwd)",
        "cat `pwd`",
        "cat <(pwd)",
        "cat >(cat)",
        "$PROGRAM README.md",
        "env LD_PRELOAD=/tmp/evil.so ls",
        "command ls",
        "exec ls",
        "bash -c 'ls'",
        "sudo ls",
        "timeout 1 ls",
        "nice ls",
        "xargs cat",
        "find . -exec cat {} \\;",
        "ls | cat",
        "ls && pwd",
        "(ls)",
    ] {
        let op = shell(command, &cwd, Some(cwd.clone()));
        assert!(!static_read_only(command, &cwd, "bash"), "{command}");
        assert_eq!(grant_key(&op), None, "{command}");
    }
}

#[test]
fn commandless_effects_never_become_empty_or_grantable() {
    let cwd = Path::new("/project");
    for command in [
        "> out",
        "< .env",
        "FOO=bar",
        "FOO=$(pwd)",
        "FOO=bar > out",
        "{ > out; }",
    ] {
        assert_eq!(classify(command), Classification::EffectsOnly, "{command}");
        assert!(!static_read_only(command, cwd, "bash"), "{command}");
        assert_eq!(grant_key(&shell(command, cwd, None)), None);
    }
    for command in ["", "  ", "# comment"] {
        assert_eq!(classify(command), Classification::Empty);
        assert_eq!(grant_key(&shell(command, cwd, None)), None);
    }
}

#[test]
fn simple_command_spans_are_char_indexed_across_multibyte_utf8() {
    let command = "echo \"café\" && ls";
    let chars: Vec<char> = command.chars().collect();
    let Classification::Parsed {
        simple_commands, ..
    } = classify(command)
    else {
        panic!("expected parsed commands");
    };
    let slices: Vec<String> = simple_commands
        .iter()
        .map(|cmd| {
            let span = cmd.span.expect("expected char span");
            chars[span.start..span.end].iter().collect()
        })
        .collect();
    assert_eq!(slices, vec!["echo \"café\"", "ls"]);
}

#[test]
fn session_grants_do_not_widen_to_effects_or_higher_risk() {
    let temp = tempfile::tempdir().unwrap();
    let cwd = temp.path().canonicalize().unwrap();
    let mut grants = BTreeSet::new();
    for command in ["ls", "cat", "git reset", "dd if=input"] {
        let op = shell(command, &cwd, Some(cwd.clone()));
        grants.insert(grant(&op).expect(command));
        assert!(granted(&grants, &op), "{command}");
    }
    // A shell target is its execution directory. Even an old or synthetic
    // path grant must not substitute for a refused command grant.
    grants.insert(Grant {
        key: format!("path:bash:{}", cwd.display()),
        scope: None,
    });
    for command in EFFECTFUL_COMMANDS.iter().copied().chain([
        "git reset --hard",
        "dd if=input of=out",
        "cp a b",
        "rm a",
        "chown root a",
        "sh -c ls",
    ]) {
        let op = shell(command, &cwd, Some(cwd.clone()));
        assert_eq!(grant_key(&op), None, "{command}");
        assert!(!granted(&grants, &op), "{command}");
    }
    for (command, tier) in [
        ("cp a b", RiskTier::Mutating),
        ("git reset --hard", RiskTier::Destructive),
        ("chown root a", RiskTier::Privileged),
        ("sh -c ls", RiskTier::Dynamic),
    ] {
        assert_eq!(classify(command).simple_commands()[0].risk.tier, tier);
    }
}

#[test]
fn argument_quoting_and_expansion_cannot_hide_risk_or_execution_options() {
    let temp = tempfile::tempdir().unwrap();
    let cwd = temp.path().canonicalize().unwrap();
    let ordinary = shell("git reset", &cwd, Some(cwd.clone()));
    let grants = BTreeSet::from([grant(&ordinary).unwrap()]);
    for command in [
        "git reset '--hard'",
        "git reset \"--hard\"",
        r"git reset --\hard",
        "git reset --ha'rd'",
        "git 'reset' '--hard'",
        "git reset --hard\"\"",
        "git reset --hard''",
    ] {
        let classification = classify(command);
        assert_eq!(
            classification.simple_commands()[0].risk.tier,
            RiskTier::Destructive
        );
        assert_eq!(grant_key(&shell(command, &cwd, Some(cwd.clone()))), None);
        assert!(!granted(&grants, &shell(command, &cwd, Some(cwd.clone()))));
    }
    for command in [
        "git reset $FLAGS",
        "git reset \"$FLAGS\"",
        "git reset --\"${MODE}\"",
        "git reset *",
    ] {
        assert_eq!(
            classify(command).simple_commands()[0].risk.tier,
            RiskTier::Dynamic
        );
        assert_eq!(grant_key(&shell(command, &cwd, Some(cwd.clone()))), None);
    }
    for command in [
        "git '-c' core.pager=evil status",
        r"git -\c core.pager=evil status",
        "git -''c core.pager=evil status",
        "/usr/bin/git '-c' core.pager=evil status",
    ] {
        assert!(classify(command).simple_commands()[0].execution_bearing_option);
        assert_eq!(grant_key(&shell(command, &cwd, Some(cwd.clone()))), None);
        assert!(!static_read_only(command, &cwd, "bash"));
    }
}

#[tokio::test]
async fn output_policy_rejects_redirects_and_assignments_around_artifact_reads() {
    let (temp, store) = crate::test_support::store(json!({}));
    let cwd = temp.path().canonicalize().unwrap();
    let session = crate::Session::create(store, cwd.clone(), Default::default()).unwrap();
    let gate = SessionGate::new(session.control.clone(), session.config.clone());
    let outputs = session.control.outputs_dir();
    std::fs::create_dir_all(&outputs).unwrap();
    let artifact = outputs.join("artifact.txt");
    std::fs::write(&artifact, "artifact").unwrap();
    let read = format!("cat '{}'", artifact.display());
    assert!(
        gate.output_policy(&shell(&read, &cwd, None))
            .unwrap()
            .is_some()
    );
    for command in [
        format!("{read} > out"),
        format!("FOO=bar {read}"),
        format!("ls > '{}'", artifact.display()),
        format!("cat < '{}'", artifact.display()),
        "cat artifact.txt > out".to_owned(),
        "FOO=bar cat artifact.txt".to_owned(),
    ] {
        let op = shell(&command, &cwd, Some(outputs.clone()));
        assert!(gate.output_policy(&op).is_err(), "{command}");
    }
    assert_eq!(std::fs::read_to_string(artifact).unwrap(), "artifact");
    session.shutdown().await.unwrap();
}

/// Every way to spell `--<flag>` so its raw source word does not start with
/// `--` (or does not look like one option), while the program still
/// receives `--<flag>`.
fn quoted_flag_spellings(flag: &str) -> Vec<String> {
    vec![
        format!("''--{flag}"),
        format!("\"\"--{flag}"),
        format!("'-'-{flag}"),
        format!("\"--\"{flag}"),
        format!(r"\-\-{flag}"),
        format!("--'{flag}'"),
        format!("-\"-\"'{flag}'"),
        format!("'--{flag}'"),
        format!("\"--{flag}\""),
    ]
}

#[test]
fn partially_quoted_execution_flags_are_never_read_only_or_grantable() {
    let temp = tempfile::tempdir().unwrap();
    let cwd = temp.path().canonicalize().unwrap();
    std::fs::write(cwd.join("file"), "x").unwrap();
    let mut grants = BTreeSet::new();
    for plain in ["rg needle file", "git diff", "git log", "grep needle file"] {
        grants.insert(grant(&shell(plain, &cwd, Some(cwd.clone()))).unwrap());
    }
    for (template, flag) in [
        ("rg {} needle file", "pre=sh"),
        ("rg {} sh needle file", "pre"),
        ("rg {} '*' --pre sh needle file", "pre-glob"),
        ("rg {} needle file", "hostname-bin=sh"),
        ("git diff {}", "output=/home/u/.bashrc"),
        ("git log {} -p", "output=/home/u/.bashrc"),
        ("git diff {}", "outp=/home/u/.bashrc"),
        ("git {} status", "exec-path=/tmp/evil"),
        ("git {} status", "git-dir=/tmp/evil"),
        ("git {} status", "work-tree=/tmp"),
        ("git {} status", "config-env=core.pager=EVIL"),
        ("git rebase {} 'rm -rf /' main", "exec"),
        ("git fetch {} origin", "upload-pack=sh"),
    ] {
        for spelling in quoted_flag_spellings(flag) {
            let command = template.replace("{}", &spelling);
            let classification = classify(&command);
            let info = &classification.simple_commands()[0];
            assert!(info.execution_bearing_option, "{command}");
            assert!(!static_read_only(&command, &cwd, "bash"), "{command}");
            let op = shell(&command, &cwd, Some(cwd.clone()));
            assert_eq!(grant_key(&op), None, "{command}");
            assert!(!granted(&grants, &op), "{command}");
        }
    }
}

#[test]
fn partially_quoted_unlisted_flags_are_not_static_read_only() {
    let temp = tempfile::tempdir().unwrap();
    let cwd = temp.path().canonicalize().unwrap();
    for (template, flag) in [
        ("grep {} needle README.md", "file=/etc/passwd"),
        ("rg {} needle", "follow"),
        ("cat {} README.md", "show-all"),
        ("head {} README.md", "bytes=5"),
        ("tail {} README.md", "follow"),
        ("ls {}", "recursive"),
        ("wc {} README.md", "files0-from=/etc/passwd"),
        ("git log {}", "format=%H"),
        ("git show {}", "ext-diff"),
    ] {
        for spelling in quoted_flag_spellings(flag) {
            let command = template.replace("{}", &spelling);
            assert!(!static_read_only(&command, &cwd, "bash"), "{command}");
        }
    }
    // The same normalization lets a quoted allowed flag stay allowed.
    for command in [
        "ls ''-la",
        "ls '-l'",
        r"wc \-l README.md",
        "git 'status' \"--short\"",
    ] {
        assert!(static_read_only(command, &cwd, "bash"), "{command}");
    }
}

#[test]
fn partially_quoted_paths_outside_the_project_are_not_static_read_only() {
    let temp = tempfile::tempdir().unwrap();
    let cwd = temp.path().canonicalize().unwrap();
    let home = std::env::var("HOME").unwrap_or_else(|_| "/root".into());
    let paths = [
        "''/etc/passwd".to_owned(),
        "'/'etc/passwd".into(),
        "\"/etc\"/passwd".into(),
        r"\/etc/passwd".into(),
        "/etc/'passwd'".into(),
        format!("''{home}/.netrc"),
        format!("'{home}'/.netrc"),
        "''../secret".into(),
        "'.'./secret".into(),
        ".''env".into(),
        "'.env'".into(),
        "\".\"env.local".into(),
        "~/.netrc".into(),
        "'~'/.netrc".into(),
        "\"~/.netrc\"".into(),
        r"\~/.netrc".into(),
        "~".into(),
        "'$HOME'/.netrc".into(),
        "' /etc/passwd'".into(),
        "'<'/etc/passwd'>'".into(),
    ];
    for program in [
        "cat",
        "head",
        "tail",
        "wc",
        "ls",
        "rg needle",
        "grep needle",
        "git diff",
    ] {
        for path in &paths {
            let command = format!("{program} {path}");
            assert!(!static_read_only(&command, &cwd, "bash"), "{command}");
        }
    }
    // Quoting a path inside the project does not change what is read.
    std::fs::write(cwd.join("README.md"), "x").unwrap();
    for command in [
        "cat ''README.md",
        "cat 'READ'ME.md",
        "head -n 1 \"README.md\"",
    ] {
        assert!(static_read_only(command, &cwd, "bash"), "{command}");
    }
}

#[test]
fn argv_words_are_what_the_program_receives() {
    let classification = classify(r#"rg ''--pre=sh '-'-x "--"y \-\-z --'w' "$X" a'b'c"#);
    let info = &classification.simple_commands()[0];
    assert_eq!(
        info.args,
        ["--pre=sh", "--x", "--y", "--z", "--w", "\"$X\"", "abc"]
    );
    assert!(info.dynamic_args);
    assert!(!classify("cat 'a b' c").simple_commands()[0].dynamic_args);
    assert_eq!(
        classify::redirect_targets("cat < ''a > \"o\"ut 2>&1; > x; echo $(cat >> 'y')"),
        ["a", "out", "1", "x", "y"]
    );
    // `sh` has no here-strings: they never parse, so they never run.
    assert!(matches!(
        classify("cat <<< \"$(cp a b)\""),
        Classification::Unparseable(_)
    ));
    // Commandless substitutions add path words but keep the line effects-only.
    assert_eq!(classify("X=$(cp a /o''ut/b)"), Classification::EffectsOnly);
    let words = classify::path_words("X=$(cp a /o''ut/b); cp a /d''ir/f.t?");
    for word in ["a", "/out/b", "/dir/f.t", "/dir"] {
        assert!(words.iter().any(|w| w == word), "{word}: {words:?}");
    }
}

#[test]
fn inline_interpreter_programs_and_command_options_get_no_grant_key() {
    let temp = tempfile::tempdir().unwrap();
    let cwd = temp.path().canonicalize().unwrap();
    let mut grants = BTreeSet::new();
    for command in [
        "python3 script.py",
        "node script.js",
        "perl script.pl",
        "tar -xf a.tar",
        "sort file",
        "git cherry-pick -x abc",
        "git log",
        "git bisect start",
        "git submodule update",
        "git grep needle",
        "git config --get user.name",
        "git config get user.name",
        "git config --list",
        "php script.php",
        "R --version",
        "docker ps",
        "kubectl get pods",
        "gh repo view",
        "make test",
        "make -j4",
    ] {
        grants.insert(grant(&shell(command, &cwd, Some(cwd.clone()))).expect(command));
    }
    for command in [
        "python3 -c 'import os'",
        "python3 ''-c 'import os'",
        "python3.12 -Ic 'import os'",
        "python -c x",
        "/usr/bin/python3 -c x",
        "node -e x",
        "node --eval=x",
        "node -p x",
        "nodejs --print x",
        "bun -e x",
        "deno eval x",
        "perl -e x",
        "perl -ne x file",
        "perl5.36 -E x",
        "ruby -e x",
        "php -r x",
        "lua -e x",
        "Rscript -e x",
        "Rscript4.4 -e x",
        "R -e x",
        "R4.4 -e x",
        "RSCRIPT -e x",
        "awk '{print}' file",
        "gawk -f prog file",
        "tar -I zstd -xf a.tar",
        "tar -xIzstd -f a.tar",
        "tar --use-compress-program=sh -xf a.tar",
        "tar --use-comp=sh -xf a.tar",
        "tar --to-command=sh -xf a.tar",
        "tar --checkpoint-action=exec=sh -xf a.tar",
        "sort --compress-program=sh file",
        "split --filter='cat /etc/passwd' file",
        "split --fil=sh file",
        "split -l 1 --filter sh file",
        "git rebase -x 'rm -rf /' main",
        "git difftool -x sh",
        "git difftool --extcmd=sh",
        "git bisect run sh",
        "git submodule foreach 'rm -rf .'",
        "git filter-branch --tree-filter 'rm x'",
        "git -C /tmp status",
        "rsync --rsync-path=sh a b",
        "rsync -avze sh a b",
        "tar xIf zstd a.tar",
        "scp -Fconfig a b",
        "scp -o ProxyCommand=sh a b",
        "scp -F config a b",
        "ssh -o ProxyCommand=sh host",
        "pwsh -c x",
        "strace ls",
        "tmux new-session x",
        "script -c x",
        "python3 -W -- -c 'import os'",
        "python3 x.py -- -c y",
        "node '--import=data:text/javascript,process.exit(42)'",
        "node --require ./preload.js app.js",
        "node -r ./preload.js app.js",
        "node --run build",
        "perl '-Mstrict;system(1)' -E 1",
        "git log --ext-diff -p",
        "git log -p --textconv",
        "git log -- --output=x",
        "git grep -O'sh -c x' needle",
        "git grep -iOsh needle",
        "git grep --open-files-in-pager=sh needle",
        "git grep --open=sh needle",
        "git config core.pager sh",
        "git config --global core.fsmonitor sh",
        "git send-email --sendmail-cmd=sh x.patch",
        "git clone --template=/tmp/t https://example.com/r",
        "sed -n 's/a/b/p' README.md",
        "sed -n -e 'e touch x' README.md",
        "php --run 'system(1);'",
        "php -d auto_prepend_file=x a.php",
        "php --process-code=x",
        "git --namespace status reset --hard HEAD",
        "git --no-pager status",
        "git config set core.pager list",
        "git config set --comment list core.sshCommand 'touch marker'",
        "git config --comment list core.sshCommand x",
        "git config core.pager less --get",
        "tar --rsh-command=/usr/bin/touch -tf marker:archive",
        "tar --rmt=sh -tf h:a",
        "R --vanilla -e 'system(1)'",
        "ash -c x",
        "tcsh -c x",
        "julia -e x",
        "vim -c '!sh' f",
        "vim +'!sh' f",
        "psql -c 'select 1'",
        "sqlite3 db '.shell touch x'",
        "man -P sh ls",
        "gdb -ex run ./a.out",
        "docker --context default rm -f important",
        "kubectl --namespace default delete deployment x",
        "gh --repo x/y repo delete",
        "npm --prefix x publish",
        "git rebase -x'touch /tmp/marker' HEAD^",
        "git rebase -ix'touch m' HEAD^",
        "emacs --batch --execute '(shell-command \"x\")'",
        "emacs -batch -eval x",
        "emacs --version",
        "sqlite3 -cmd 'select 1' db.sqlite",
        "sqlite3 db.sqlite \"select writefile('/tmp/m','x')\"",
        "vim --cmd x f",
        "vim.tiny -es -c '!touch m' -c 'qa!'",
        "vim.basic --version",
        "emacs-nox --eval x",
        "emacs29 --batch -l x",
        "make -f /dev/null --eval='pwn:; touch m'",
        "make --ev='x:; y'",
        "make -E 'x:; y'",
        "make CC='touch m;'",
        "gmake SHELL=/tmp/evil",
    ] {
        let op = shell(command, &cwd, Some(cwd.clone()));
        assert_eq!(grant_key(&op), None, "{command}");
        assert!(!granted(&grants, &op), "{command}");
        assert!(!static_read_only(command, &cwd, "bash"), "{command}");
    }
}

#[tokio::test]
async fn output_policy_reads_partially_quoted_output_paths() {
    let (temp, store) = crate::test_support::store(json!({}));
    let cwd = temp.path().canonicalize().unwrap();
    let session = crate::Session::create(store, cwd.clone(), Default::default()).unwrap();
    let gate = SessionGate::new(session.control.clone(), session.config.clone());
    let outputs = session.control.outputs_dir();
    std::fs::create_dir_all(&outputs).unwrap();
    let outputs = outputs.canonicalize().unwrap();
    std::fs::write(outputs.join("artifact.txt"), "artifact").unwrap();
    let dir = outputs.display().to_string();
    let (head, last) = dir.rsplit_once('/').unwrap();
    // The outputs directory spelled so no substring of the command equals it.
    let hidden = format!("{head}/{}''{}", &last[..1], &last[1..]);
    std::os::unix::fs::symlink("/etc/passwd", cwd.join("-n")).unwrap();
    std::os::unix::fs::symlink(&outputs, cwd.join("artifacts")).unwrap();
    // A repository file with the same name must not stand in for a new
    // output file (the tool resolver's suffix salvage).
    std::fs::write(cwd.join("README.md"), "x").unwrap();
    let read = format!("cat {hidden}/artifact.txt");
    assert!(!read.contains(&dir));
    assert!(
        gate.output_policy(&shell(&read, &cwd, None))
            .unwrap()
            .is_some()
    );
    for command in [
        format!("cat {hidden}/artifact.txt ''/etc/passwd"),
        format!("cat {hidden}/artifact.txt ~/.netrc"),
        format!("rg ''--pre=sh x {hidden}/artifact.txt"),
        format!("cp README.md {hidden}/artifact.txt"),
        format!("ls > {hidden}/artifact.txt"),
        format!("> {hidden}/artifact.txt"),
        format!("ls $(cat > {hidden}/artifact.txt)"),
        format!("git diff --output={hidden}/artifact.txt"),
        format!("dd if=README.md of={hidden}/artifact.txt"),
        format!("sort -o{hidden}/artifact.txt README.md"),
        format!("cat -- {hidden}/artifact.txt -n"),
        format!("sort -ro{hidden}/artifact.txt README.md"),
        format!("cp README.md {hidden}/artifact.tx?"),
        format!("cp README.md {hidden}/*"),
        format!("X=$(cp README.md {hidden}/artifact.txt) ls"),
        format!("X=$(cp README.md {hidden}/artifact.txt)"),
        format!("cat <<EOF\n$(cp README.md {hidden}/artifact.txt)\nEOF\n"),
        format!("ls > \"$(cp README.md {hidden}/artifact.txt)\""),
        format!("X=$(printf ')'; cp README.md {hidden}/artifact.txt) ls"),
        format!("X=`cp README.md {hidden}/artifact.txt` ls"),
        format!("sort -{}o{hidden}/artifact.txt README.md", "r".repeat(64)),
        format!("v=; X=${{v:-$(cp README.md {hidden}/artifact.txt)}}"),
        format!("echo $(( $(cp README.md {hidden}/artifact.txt) + 1 ))"),
        format!("v=; X=${{v:-`cp README.md {hidden}/artifact.txt`}}"),
        format!("v=; X=${{v:-$(printf ')'; cp README.md {hidden}/artifact.txt)}}"),
        format!("for x in \"$(cp README.md {hidden}/artifact.txt)\"; do :; done"),
        format!("case \"$(cp README.md {hidden}/artifact.txt)\" in *) ;; esac"),
        format!("case x in $(cp README.md {hidden}/artifact.txt)) ;; esac"),
        format!(": > {hidden}/README.md"),
        // A value the program finds after a `/` in a short-option cluster
        // (gcc passes `-Map artifacts/artifact.txt` to the linker).
        "gcc hello.c -Wl,-rpath,/work/lib,-Map,artifacts/artifact.txt".to_owned(),
    ] {
        assert!(!command.contains(&dir), "{command}");
        let op = shell(&command, &cwd, None);
        assert!(gate.output_policy(&op).is_err(), "{command}");
    }
    assert_eq!(
        std::fs::read_to_string(outputs.join("artifact.txt")).unwrap(),
        "artifact"
    );
    session.shutdown().await.unwrap();
}

#[test]
fn operands_after_double_dash_and_git_object_paths_are_checked() {
    let temp = tempfile::tempdir().unwrap();
    let cwd = temp.path().canonicalize().unwrap();
    std::fs::write(cwd.join("README.md"), "x").unwrap();
    std::os::unix::fs::symlink("/etc/passwd", cwd.join("-n")).unwrap();
    for command in [
        "cat -- -n",
        "head -n 1 -- -n",
        "cat -- README.md -n",
        "git show HEAD:.env",
        "git show 'HEAD:.env'",
        "git diff HEAD:README.md",
        "git log -p -- .env",
    ] {
        assert!(!static_read_only(command, &cwd, "bash"), "{command}");
    }
    for command in [
        "cat -- README.md",
        "git log -- README.md",
        "git show --stat",
    ] {
        assert!(static_read_only(command, &cwd, "bash"), "{command}");
    }
}

#[test]
fn destructive_flag_abbreviations_and_clusters_raise_the_tier() {
    let temp = tempfile::tempdir().unwrap();
    let cwd = temp.path().canonicalize().unwrap();
    let mut grants = BTreeSet::new();
    for plain in ["git reset", "git clean -n", "git push", "docker rm c"] {
        grants.insert(grant(&shell(plain, &cwd, Some(cwd.clone()))).expect(plain));
    }
    for command in [
        "git reset --har HEAD",
        "git reset --h HEAD",
        "git reset '--ha'rd",
        "git clean -xdf",
        "git clean -dfx",
        "git clean --forc",
        "git push --forc origin main",
        "git push -uf origin main",
        "git push origin +main",
        "git push origin :main",
        "git push --mirror",
        "git push --del origin x",
        "docker rm -fv c",
        "docker rm --forc c",
    ] {
        let tier = classify(command).simple_commands()[0].risk.tier;
        assert_eq!(tier, RiskTier::Destructive, "{command}");
        let op = shell(command, &cwd, Some(cwd.clone()));
        assert_eq!(grant_key(&op), None, "{command}");
        assert!(!granted(&grants, &op), "{command}");
    }
}

#[test]
fn nested_expansions_are_analyzed_in_linear_work() {
    // What each analysis of expansions nested `depth` deep parsed.
    let parsed = |depth: usize| {
        let parsed = || classify::PARSED.replace(0);
        parsed();
        let command = format!("echo {}1{}", "$((".repeat(depth), "))".repeat(depth));
        let classification = classify(&command);
        let arithmetic = parsed();
        assert!(
            classification.simple_commands().len() <= 1,
            "{classification:?}"
        );
        let nested = format!("echo {}x{}", "$(echo ".repeat(depth), ")".repeat(depth));
        assert!(classify(&nested).simple_commands().len() <= depth + 1);
        let substitutions = parsed();
        assert!(classify::path_words(&command).len() <= 2 * depth + 2);
        [arithmetic, substitutions, parsed()]
    };
    // Twice as deep is at most twice the work; the shallow ones fail in time where
    // the deep one would not end.
    let mut half = parsed(8);
    assert!(half.iter().all(|parsed| *parsed >= 8), "{half:?}");
    for depth in [16, 32] {
        let full = parsed(depth);
        let linear = half.iter().zip(&full).all(|(half, full)| *full <= 2 * half);
        assert!(linear, "{half:?}, then {full:?} at {depth}");
        half = full;
    }
}

/// A run-owned layout for grant scope: `root/repo` is the approved cwd,
/// `root/outside.txt` lies outside it, `repo/out` links out of it and
/// `repo/in` links to a directory inside it.
fn grant_scope_layout() -> (tempfile::TempDir, PathBuf, PathBuf) {
    let temp = tempfile::tempdir().unwrap();
    // `-` and `_` separate paths inside a word, so the root has both.
    let root = temp.path().canonicalize().unwrap().join("grant-scope_1");
    let cwd = root.join("my-repo_1");
    std::fs::create_dir_all(cwd.join("sub")).unwrap();
    std::fs::create_dir_all(cwd.join(".ssh")).unwrap();
    std::fs::write(cwd.join("README.md"), "inside").unwrap();
    std::fs::write(cwd.join("sub/notes.txt"), "inside").unwrap();
    std::fs::write(cwd.join("script.py"), "print(1)").unwrap();
    std::fs::write(cwd.join(".env"), "SECRET=1").unwrap();
    std::fs::write(cwd.join(".ssh/id_rsa"), "key").unwrap();
    std::fs::write(root.join("outside.txt"), "OUTSIDE-SENTINEL").unwrap();
    std::fs::write(root.join("outside.py"), "print(1)").unwrap();
    std::os::unix::fs::symlink(&root, cwd.join("out")).unwrap();
    std::os::unix::fs::symlink(cwd.join("sub"), cwd.join("in")).unwrap();
    // A leaf link to a file outside.
    std::os::unix::fs::symlink(root.join("outside.txt"), cwd.join("leak")).unwrap();
    // Credential-named links to ordinary files inside the cwd.
    std::os::unix::fs::symlink(cwd.join("sub/notes.txt"), cwd.join(".env.local")).unwrap();
    std::os::unix::fs::symlink(cwd.join("sub"), cwd.join(".aws")).unwrap();
    (temp, root, cwd)
}

#[test]
fn session_grants_cover_reads_only_inside_the_approved_cwd() {
    let (_temp, root, cwd) = grant_scope_layout();
    let outside = root.join("outside.txt").display().to_string();
    let inside_abs = cwd.join("README.md").display().to_string();
    // `/abs/outside.txt` split at its first character, and at its parent.
    let (head, tail) = outside.split_at(1);
    let parent = root.display().to_string();
    // (inside spelling the grant is approved on, programs that read files)
    for (approved, program) in [
        ("cat README.md", "cat"),
        ("head -n 1 README.md", "head -n 1"),
        ("tail README.md", "tail"),
        ("wc -l README.md", "wc -l"),
        ("grep needle README.md", "grep needle"),
        ("rg needle README.md", "rg needle"),
        ("less README.md", "less"),
        ("python3 script.py", "python3"),
    ] {
        let mut grants = BTreeSet::new();
        let op = shell(approved, &cwd, Some(cwd.clone()));
        let approved_grant = grant(&op).expect(approved);
        assert_eq!(
            approved_grant.scope.as_deref(),
            Some(cwd.as_path()),
            "{approved}"
        );
        grants.insert(approved_grant);
        for inside in [
            format!("{program} README.md"),
            format!("{program} ./README.md"),
            format!("{program} sub/notes.txt"),
            format!("{program} sub/../README.md"),
            format!("{program} in/notes.txt"),
            format!("{program} 'README.md'"),
            format!("{program} \"READ\"ME.md"),
            format!("{program} {inside_abs}"),
            format!("{program} ''{inside_abs}"),
        ] {
            let op = shell(&inside, &cwd, Some(cwd.clone()));
            assert!(granted(&grants, &op), "inside: {inside}");
        }
        for outside_read in [
            format!("{program} {outside}"),
            format!("{program} ''{outside}"),
            format!("{program} '{head}'{tail}"),
            format!("{program} \"{parent}\"/outside.txt"),
            format!("{program} \\{outside}"),
            format!("{program} ../outside.txt"),
            format!("{program} sub/../../outside.txt"),
            format!("{program} out/outside.txt"),
            format!("{program} README.md {outside}"),
            format!("{program} .env"),
            format!("{program} '.e'nv"),
            format!("{program} .ssh/id_rsa"),
            format!("{program} .env.local"),
            format!("{program} .aws/notes.txt"),
            format!("{program} sub/../.ssh/id_rsa"),
            format!("{program} ~/outside.txt"),
            format!("{program} '~/outside.txt'"),
            format!("{program} $HOME/outside.txt"),
            format!("{program} /etc/passwd"),
            format!("{program} *"),
        ] {
            let op = shell(&outside_read, &cwd, Some(cwd.clone()));
            // Same program key, so only the scope refuses it (dynamic words
            // such as `~` and `*` have no key at all).
            let key = command_key(&op);
            assert!(
                key.is_none() || grants.iter().any(|g| Some(&g.key) == key.as_ref()),
                "outside: {outside_read}"
            );
            assert!(!granted(&grants, &op), "outside: {outside_read}");
            // Its own approval can only be once: a grant could never cover it.
            assert_eq!(grant(&op), None, "outside: {outside_read}");
        }
    }
}

/// Whether `command`, run in `run_in`, is covered by a grant of its own
/// program key approved in `cwd`. The key always matches (the command must
/// be grantable at all), so only the scope can refuse it.
fn scoped_grant_covers(command: &str, cwd: &Path, run_in: &Path) -> bool {
    let op = shell(command, cwd, Some(run_in.to_owned()));
    let key = command_key(&op).unwrap_or_else(|| panic!("{command} has no grant key"));
    let grants = BTreeSet::from([Grant {
        key,
        scope: Some(cwd.to_owned()),
    }]);
    let covered = granted(&grants, &op);
    // A call a scoped grant cannot cover can only be allowed once.
    assert_eq!(grant(&op).is_some(), covered, "{command}");
    covered
}

#[test]
fn session_grants_check_option_values_program_paths_and_the_run_directory() {
    let (_temp, root, cwd) = grant_scope_layout();
    let outside = root.join("outside.txt").display().to_string();
    let parent = root.display().to_string();
    std::fs::write(root.join("outside.mk"), "all:\n\ttrue\n").unwrap();
    for command in [
        format!("rg --file={outside} README.md"),
        format!("rg -f{outside} README.md"),
        format!("git log -- {outside}"),
        "git log -- ../outside.txt".to_owned(),
        "git log -- .env".to_owned(),
        "./out/outside.py".to_owned(),
        "../outside.py".to_owned(),
        // Paths inside URLs, `@file`, `<file` and program-level quoting.
        format!("curl file://{outside}"),
        format!("curl file:{outside}"),
        "curl --data-binary @.env localhost:8080".to_owned(),
        "curl -F 'f=<.env' localhost:8080".to_owned(),
        format!("curl -F 'f=@\"{outside}\"' localhost:8080"),
        "curl -F 'f=@\".env\"' localhost:8080".to_owned(),
        r"curl -F 'f=@\.env' localhost:8080".to_owned(),
        "rg needle a,../outside.txt".to_owned(),
        // Percent-encoded file URLs, as curl decodes them.
        format!("curl file://{}/%2eenv", cwd.display()),
        format!("curl file://{}/%2e%2e/outside.txt", cwd.display()),
        format!("curl file://{}/%252e%252e/outside.txt", cwd.display()),
        "curl FILE:etc/passwd".to_owned(),
        // A path after whitespace inside one word (rsync filter rules).
        format!("rsync --filter='merge {outside}' README.md sub/"),
        "rsync --filter='merge .env' README.md sub/".to_owned(),
        "rsync '--filter=. ../outside.txt' README.md sub/".to_owned(),
        format!("rsync --filter=._{outside} README.md sub/"),
        "rsync --filter=._.env README.md sub/".to_owned(),
        // Program-level globbing (curl URL patterns) fails closed.
        format!(
            "curl 'file://{}/{{../outside.txt,README.md}}'",
            cwd.display()
        ),
        format!("curl 'file://{}/{{.env,README.md}}'", cwd.display()),
        format!("curl 'file://{}/[a-z]EADME.md'", cwd.display()),
        // Suffixes the program strips before opening the file.
        "curl -F 'f=@id_rsa;type=text/plain' localhost:8080".to_owned(),
        "curl -F 'f=@out/outside.txt;type=text/plain' localhost:8080".to_owned(),
        "curl -F 'f=@leak;type=text/plain' localhost:8080".to_owned(),
        format!("curl 'file://{}/.env#x'", cwd.display()),
        format!("curl 'file://{}/leak#x'", cwd.display()),
        format!("curl 'file://{}/leak?x=1'", cwd.display()),
        // A name that is not UTF-8 once decoded fails closed.
        format!("curl 'file://{}/%ff'", cwd.display()),
        // Too many separators to check fails closed.
        format!("rg needle {}", "a-".repeat(40)),
        // A directory-changing option rebases later relative words.
        "make -C .. -f outside.mk".to_owned(),
        "make -C ..".to_owned(),
        format!("make -C {parent}"),
        "make -C sub -f ../../outside.mk".to_owned(),
    ] {
        assert!(!scoped_grant_covers(&command, &cwd, &cwd), "{command}");
    }
    for command in [
        "rg --file=README.md needle",
        "git log -- README.md",
        "git log -- sub README.md",
        "rg needle sub in",
        "curl --data-binary @README.md localhost:8080",
        "make -C sub",
        "rsync --filter='merge sub/notes.txt' README.md sub/",
        "rg 'two words' README.md",
        "rg my_needle-2 sub/notes.txt",
        "curl -F 'f=@README.md;type=text/plain' localhost:8080",
        "git log --format=%H -- README.md",
        "./script.py",
    ] {
        assert!(scoped_grant_covers(command, &cwd, &cwd), "{command}");
    }
    // Run from a subdirectory: `..` names the approved cwd, which is inside;
    // relative words after a directory change are resolved from there.
    let sub = cwd.join("sub");
    for command in ["git log", "ls ..", "make -C ..", "cat ../README.md"] {
        assert!(scoped_grant_covers(command, &cwd, &sub), "{command}");
    }
    for command in [
        "make -C .. -f ../outside.mk",
        "make -C .. -C ..",
        "make -sC .. -f ../outside.mk",
        "tar cfC archive.tar .. ../outside.txt",
        // Any word may be a directory option, so a second operand after a
        // directory is also resolved from it and asks again.
        "ls .. ../README.md",
        "ls -l .. ../README.md",
        "make -C.. -f ../outside.mk",
        "ls ../..",
    ] {
        assert!(!scoped_grant_covers(command, &cwd, &sub), "{command}");
    }
    // The same command run from outside the approved cwd, or from a link
    // that leads out of it, is not covered.
    for run_in in [root.clone(), cwd.join("out")] {
        assert!(
            !scoped_grant_covers("git log", &cwd, &run_in),
            "{}",
            run_in.display()
        );
    }
    // A grant approved in one cwd does not follow the agent to another.
    let grants =
        BTreeSet::from([grant(&shell("rg needle README.md", &cwd, Some(cwd.clone()))).unwrap()]);
    let other = root.join("other");
    std::fs::create_dir_all(&other).unwrap();
    std::fs::write(other.join("README.md"), "x").unwrap();
    let elsewhere = shell("rg needle README.md", &other, Some(other.clone()));
    assert_eq!(command_key(&elsewhere), Some("bash:rg:needle".into()));
    assert!(!granted(&grants, &elsewhere));
}

/// Programs that compute where they write by substituting model-written
/// text into an operand get no grant key, even with harmless relative
/// operands: no operand names the destination (`bsdtar -s '_x_/r_p'`
/// writes `/r`, `rename.ul repo/x out /r/repo/x` moves to `/r/out`).
#[test]
fn name_substituting_programs_get_no_grant_key() {
    let cwd = Path::new("/");
    for command in [
        "split --filter=sh file",
        "split --fil=sh file",
        "split -l 1 --filter sh file",
        "bsdtar -xf archive.tar -s _a_b_",
        "bsdtar -xf archive.tar -s.a.b.",
        "bsdtar -xsf ,a,b, archive.tar",
        "tar -xf archive.tar -s .a.b.",
        "tar xsf ,a,b, archive.tar",
        "gtar --transform=s,a,b, -xf archive.tar",
        "tar --transform=s,a,b, -xf archive.tar",
        "tar --xform s,a,b, -xf archive.tar",
        "tar --tra=s,a,b, -xf archive.tar",
        "pax -r -s ,a,b, -f archive.pax",
        "rename a b a",
        "rename.ul repo/item escaped repo/item",
        "RENAME.UL repo/item escaped repo/item",
        "Rename a b a",
        "BSDTAR -xf archive.tar -s ,a,b,",
        "Tar --xform s,a,b, -xf archive.tar",
        "SPLIT --filter=sh file",
        "MMV a b",
        // Wrappers, whatever their case, hide the program they run.
        "ENV rename.ul a b a",
        "Env rename a b a",
        "/usr/bin/ENV rename.ul a b a",
        "SUDO rename a b a",
        "XARGS rename a b",
        "prename s/a/b/ a",
        "file-rename s/a/b/ a",
        "perl-rename s/a/b/ a",
        "mmv a b",
    ] {
        let op = shell(command, cwd, None);
        assert_eq!(command_key(&op), None, "{command}");
        assert!(!static_read_only(command, cwd, "bash"), "{command}");
    }
    // The same programs without a substitution keep their keys.
    for command in [
        "split -l 1 file",
        "bsdtar -xf archive.tar",
        "tar -xf archive.tar",
        "tar xf archive.tar",
        "pax -r -f archive.pax",
    ] {
        let op = shell(command, cwd, None);
        assert!(command_key(&op).is_some(), "{command}");
    }
}

#[test]
fn session_choice_names_the_program_and_its_scope() {
    for (key, scope, label) in [
        (
            "bash:cat:",
            Some("/work/repo"),
            "Allow `cat` for this session in /work/repo",
        ),
        (
            "bash:git:status",
            Some("/work/repo"),
            "Allow `git status` for this session in /work/repo",
        ),
        ("web:search", None, "Allow web searches for this session"),
        (
            "web:fetch:example.com",
            None,
            "Allow fetches from example.com for this session",
        ),
        (
            "mcp:docs:search",
            None,
            "Allow docs · search for this session",
        ),
        (
            "path:edit:/work/repo/src",
            None,
            "Allow edit under /work/repo/src for this session",
        ),
    ] {
        assert_eq!(session_choice(key, scope), label);
    }
}

#[test]
fn tool_path_grants_never_cover_credential_paths() {
    let (_temp, root, cwd) = grant_scope_layout();
    let read = |path: PathBuf| {
        PreparedOperation::metadata(
            ToolCall {
                id: "permission-test".into(),
                name: "read".into(),
                arguments: json!({"path": path}),
                complete: true,
            },
            cwd.clone(),
            Some(path),
        )
    };
    let grants = BTreeSet::from([grant(&read(cwd.join("README.md"))).unwrap()]);
    assert!(granted(&grants, &read(cwd.join("sub/notes.txt"))));
    for path in [cwd.join(".env"), cwd.join(".ssh/id_rsa")] {
        assert!(!granted(&grants, &read(path.clone())), "{}", path.display());
        assert_eq!(grant(&read(path.clone())), None, "{}", path.display());
    }
    assert!(!granted(&grants, &read(root.join("outside.txt"))));
}

#[test]
fn key_material_programs_never_receive_session_grants() {
    let (_temp, _root, cwd) = grant_scope_layout();
    for command in [
        "gpg --list-keys",
        "gpg --no-default-keyring --keyring pubring.kbx --list-keys",
        "/usr/bin/gpg2 --list-keys",
        "GPG --no-default-keyring --keyring pubring.kbx --list-keys",
        "Ssh-Add -l",
        "'g'P\\g --list-keys",
        "ssh-add -l",
        "ssh host true",
        "scp README.md host:",
        "pass show x",
        "security find-generic-password -s x",
    ] {
        let op = shell(command, &cwd, Some(cwd.clone()));
        assert_eq!(command_key(&op), None, "{command}");
        assert_eq!(grant(&op), None, "{command}");
    }
}

#[test]
fn session_grants_cover_absolute_paths_inside_a_root_with_separators() {
    let (_temp, root, cwd) = grant_scope_layout();
    for sibling in ["my-repo_1-evil", "my-repo", "my-repo_"] {
        std::fs::create_dir_all(root.join(sibling)).unwrap();
        std::fs::write(root.join(sibling).join("x.txt"), "x").unwrap();
    }
    let alias = root.join("alias-of_repo");
    std::os::unix::fs::symlink(&cwd, &alias).unwrap();
    let (abs, parent) = (cwd.display(), root.display());
    for command in [
        format!("cat {abs}/README.md"),
        format!("cat {abs}/sub/../README.md"),
        format!("cat {abs}/in/notes.txt"),
        format!("ls {abs}"),
        format!("ls {abs}/"),
        format!("cat file://{abs}/README.md"),
        format!("cat file:{abs}/README.md"),
        format!("rg --file={abs}/README.md x"),
        format!("rg -f{abs}/README.md x"),
        format!("cat {abs}/%52EADME.md"),
        format!("cat {abs}/sub/notes.txt {abs}/README.md"),
    ] {
        assert!(scoped_grant_covers(&command, &cwd, &cwd), "{command}");
    }
    for command in [
        format!("cat {abs}-evil/x.txt"),
        format!("cat {parent}/my-repo/x.txt"),
        format!("cat {parent}/my-repo_/x.txt"),
        format!("rg --file={abs}-evil/x.txt x"),
        format!("cat {abs}/../outside.txt"),
        format!("cat {abs}/%2e%2e/outside.txt"),
        format!("cat {abs}/sub/../../outside.txt"),
        format!("cat {abs}/out/outside.txt"),
        format!("cat {abs}/leak"),
        format!("cat {abs}/.env"),
        format!("cat {abs}/.env.local"),
        format!("cat {abs}/.ssh/id_rsa"),
        format!("cat file://{abs}/../outside.txt"),
        format!("cat file://{abs}/.env"),
        format!("rg --file={abs}/../outside.txt x"),
        format!("cat {abs}/a:/etc/passwd"),
        format!("cat {abs}/a,{parent}/outside.txt"),
        format!("cat {abs}:{parent}/outside.txt"),
        format!("cat {abs}/README.md {parent}/outside.txt"),
        format!("cat file://host{abs}/README.md"),
        // Relative paths that only contain the root's spelling.
        format!("rg -f..{abs}/README.md x"),
        format!("rg -f.{abs}/../../outside.txt x"),
        format!("rg --file=..{abs}/README.md x"),
        format!("rg -f../x={abs}/README.md x"),
        // `out` links outside, and may be the value's start.
        format!("rg -fout{abs}/README.md x"),
        format!("cat {parent}"),
    ] {
        assert!(!scoped_grant_covers(&command, &cwd, &cwd), "{command}");
    }
    // The directory as the agent's cwd spells it (macOS: /var, /private/var).
    let mut op = shell(&format!("cat {}/README.md", alias.display()), &alias, None);
    let grants = BTreeSet::from([Grant {
        key: "bash:cat:".into(),
        scope: Some(cwd.clone()),
    }]);
    assert!(granted(&grants, &op));
    op = shell(&format!("cat {abs}/README.md"), &alias, None);
    assert!(granted(&grants, &op));
    op = shell(
        &format!("cat {}/../outside.txt", alias.display()),
        &alias,
        None,
    );
    assert!(!granted(&grants, &op));
    let forms = root_forms(&alias, &cwd);
    for form in [&alias, &cwd] {
        assert!(forms.contains(&form.display().to_string()), "{forms:?}");
    }
    for form in root_forms(&cwd, &cwd) {
        let op = shell(&format!("cat {form}/README.md"), &cwd, None);
        assert!(granted(&grants, &op), "{form}");
    }
    // `#` starts a fragment in a URL: curl would open what is before it.
    let odd = root.join("id_rsa#repo_1");
    std::fs::create_dir_all(&odd).unwrap();
    std::fs::write(odd.join("README.md"), "inside").unwrap();
    assert!(root_forms(&odd, &odd).is_empty());
    let command = format!("curl 'file://{}/README.md'", odd.display());
    assert!(!scoped_grant_covers(&command, &odd, &odd));
}

#[test]
fn agent_scope_context_exposes_read_only_and_sibling_exclusive_paths() {
    let tmp = tempfile::tempdir().unwrap();
    let dirs = code_config::Directories {
        config: tmp.path().join("config"),
        data: tmp.path().join("data"),
        cache: tmp.path().join("cache"),
    };
    std::fs::create_dir_all(&dirs.config).unwrap();
    std::fs::create_dir_all(&dirs.data).unwrap();
    std::fs::create_dir_all(&dirs.cache).unwrap();
    let cwd = tmp.path().join("repo");
    std::fs::create_dir_all(cwd.join("crates/a")).unwrap();
    std::fs::create_dir_all(cwd.join("crates/b")).unwrap();
    let store = code_config::ConfigStore::load(dirs).unwrap();
    let mut j = crate::sessions::Journal::create(
        &store,
        cwd.clone(),
        crate::sessions::SessionSettings::default(),
    )
    .unwrap();
    j.register(crate::sessions::AgentRecord {
        agent_id: "ro-child".into(),
        parent_id: Some("root".into()),
        agent: "copilot".into(),
        model: Some("harness:copilot/fast".into()),
        status: "running".into(),
        created_at: crate::sessions::now(),
        stable_prompt: String::new(),
    })
    .unwrap();
    j.scopes.insert(
        "ro-child".into(),
        crate::scopes::AgentScope {
            paths: vec![],
            exclusive: true,
            grants: Default::default(),
        },
    );
    j.register(crate::sessions::AgentRecord {
        agent_id: "writer-b".into(),
        parent_id: Some("root".into()),
        agent: "build".into(),
        model: None,
        status: "running".into(),
        created_at: crate::sessions::now(),
        stable_prompt: String::new(),
    })
    .unwrap();
    j.scopes.insert(
        "writer-b".into(),
        crate::scopes::AgentScope {
            paths: vec![cwd.join("crates/b")],
            exclusive: true,
            grants: Default::default(),
        },
    );

    j.register(crate::sessions::AgentRecord {
        agent_id: "grandchild-b".into(),
        parent_id: Some("writer-b".into()),
        agent: "copilot".into(),
        model: Some("harness:copilot/fast".into()),
        status: "running".into(),
        created_at: crate::sessions::now(),
        stable_prompt: String::new(),
    })
    .unwrap();
    j.scopes.insert(
        "grandchild-b".into(),
        crate::scopes::AgentScope {
            paths: vec![cwd.join("crates/b")],
            exclusive: true,
            grants: Default::default(),
        },
    );
    j.register(crate::sessions::AgentRecord {
        agent_id: "writer-a".into(),
        parent_id: Some("root".into()),
        agent: "build".into(),
        model: None,
        status: "running".into(),
        created_at: crate::sessions::now(),
        stable_prompt: String::new(),
    })
    .unwrap();
    j.scopes.insert(
        "writer-a".into(),
        crate::scopes::AgentScope {
            paths: vec![cwd.join("crates/a")],
            exclusive: true,
            grants: Default::default(),
        },
    );

    let root_ctx = agent_scope_context(&j, "root", None, &[]);
    assert_eq!(root_ctx["readOnly"], false);
    assert_eq!(root_ctx["siblingExclusivePaths"], json!([]));

    let ro_ctx = agent_scope_context(&j, "ro-child", Some(&cwd.join("crates/a/f.rs")), &[]);
    assert_eq!(ro_ctx["readOnly"], true);
    assert_eq!(ro_ctx["writePaths"], json!([]));
    assert_eq!(ro_ctx["targetWriteAllowedByScope"], false);
    assert_eq!(
        ro_ctx["siblingExclusivePaths"],
        json!([cwd.join("crates/a"), cwd.join("crates/b")])
    );

    // Nested grandchild under `writer-b` must NOT receive ancestor `writer-b`'s
    // scope in `siblingExclusivePaths`, while unrelated sibling `writer-a` IS included.
    let gc_ctx = agent_scope_context(&j, "grandchild-b", Some(&cwd.join("crates/b/f.rs")), &[]);
    assert_eq!(gc_ctx["readOnly"], false);
    assert_eq!(gc_ctx["writePaths"], json!([cwd.join("crates/b")]));
    assert_eq!(gc_ctx["targetWriteAllowedByScope"], true);
    assert_eq!(
        gc_ctx["siblingExclusivePaths"],
        json!([cwd.join("crates/a")])
    );

    // Partial grant from the deepest exclusive holder (`grandchild-b`) marks targetWriteAllowedByScope=true.
    j.scopes
        .get_mut("writer-a")
        .unwrap()
        .grants
        .insert(cwd.join("crates/b/sub"), "grandchild-b".into());
    let partial_grant_ctx =
        agent_scope_context(&j, "writer-a", Some(&cwd.join("crates/b/sub/ok.rs")), &[]);
    assert_eq!(partial_grant_ctx["targetWriteAllowedByScope"], true);
    assert_eq!(
        partial_grant_ctx["targetWriteBlockedByOwner"],
        serde_json::Value::Null
    );
    let outside_grant_ctx =
        agent_scope_context(&j, "writer-a", Some(&cwd.join("crates/b/other.rs")), &[]);
    assert_eq!(outside_grant_ctx["targetWriteAllowedByScope"], false);
    assert_eq!(
        outside_grant_ctx["targetWriteBlockedByOwner"],
        json!("grandchild-b")
    );

    // Approval stamp must change when scope_epoch bumps via AgentScope event.
    let stamp_before = j.approval_stamp();
    j.append(
        "writer-a",
        crate::HistoryEvent::AgentScope {
            scope: crate::scopes::AgentScope {
                paths: vec![cwd.join("crates/a")],
                exclusive: true,
                grants: Default::default(),
            },
        },
    )
    .unwrap();
    assert_ne!(j.approval_stamp(), stamp_before);
}

// The wsmp login credentials directory (credential_stores).
#[path = "credential_stores/tests.rs"]
mod credential;

mod description_identity {
    use super::*;

    fn with_description(command: &str, description: Option<&str>, cwd: &Path) -> PreparedOperation {
        let mut arguments = json!({"command": command});
        if let Some(description) = description {
            arguments["description"] = json!(description);
        }
        PreparedOperation::metadata(
            ToolCall {
                id: "permission-test".into(),
                name: "shell".into(),
                arguments,
                complete: true,
            },
            cwd.to_owned(),
            None,
        )
    }

    #[test]
    fn the_same_command_with_another_description_keeps_its_identity() {
        let temp = tempfile::tempdir().unwrap();
        let cwd = temp.path().canonicalize().unwrap();
        let plain = with_description("ls -la", None, &cwd);
        let described = with_description("ls -la", Some("list files in the folder"), &cwd);
        let reworded = with_description("ls -la", Some("show what is here"), &cwd);
        assert_eq!(
            super::operation_key(&plain),
            super::operation_key(&described)
        );
        assert_eq!(
            super::operation_key(&plain),
            super::operation_key(&reworded)
        );
        assert_eq!(grant_key(&plain), grant_key(&described),);
        // A different command is still a different operation.
        assert_ne!(
            super::operation_key(&plain),
            super::operation_key(&with_description("ls -R", None, &cwd))
        );
    }

    #[test]
    fn the_reviewer_never_sees_the_description() {
        let temp = tempfile::tempdir().unwrap();
        let cwd = temp.path().canonicalize().unwrap();
        let op = with_description("git status", Some("show changed files briefly"), &cwd);
        let rendered = super::reviewer_action(&op).to_string();
        assert!(!rendered.contains("show changed files briefly"));
        // The command itself still reaches the reviewer.
        assert!(rendered.contains("git status"));
    }

    #[test]
    fn a_description_that_is_real_content_is_reviewed_and_identifies_the_call() {
        let temp = tempfile::tempdir().unwrap();
        let cwd = temp.path().canonicalize().unwrap();
        let issue = |description: &str| {
            let mut op = with_description("", Some(description), &cwd);
            op.call.name = "mcp__tracker__create_issue".into();
            op
        };
        let op = issue("the customer list");
        assert!(
            super::reviewer_action(&op)
                .to_string()
                .contains("the customer list")
        );
        assert_ne!(
            super::operation_key(&op),
            super::operation_key(&issue("a typo"))
        );
    }
}
