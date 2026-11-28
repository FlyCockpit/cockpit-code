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

fn bash(command: &str, cwd: &Path, target: Option<PathBuf>) -> PreparedOperation {
    PreparedOperation::metadata(
        ToolCall {
            id: "permission-test".into(),
            name: "bash".into(),
            arguments: json!({"command": command}),
            complete: true,
        },
        cwd.to_owned(),
        target,
    )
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
        assert!(!static_read_only(command, &cwd), "{command}");
        for target in [None, Some(cwd.clone())] {
            let op = bash(command, &cwd, target);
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
        "git show",
        "git rev-parse",
        "git ls-files",
        "'ls' -la",
        "cat 'a && b'",
    ] {
        assert!(static_read_only(command, &cwd), "{command}");
        let op = bash(command, &cwd, Some(cwd.clone()));
        assert!(grant_key(&op).is_some(), "{command}");
        assert!(!crate::goal_controller::mutating_call(&op.call, &cwd));
    }
    for command in ["cat .env", "cat ../secret", "cat /etc/passwd"] {
        assert!(!static_read_only(command, &cwd), "{command}");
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
        let op = bash(command, &cwd, Some(cwd.clone()));
        assert!(!static_read_only(command, &cwd), "{command}");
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
        assert!(!static_read_only(command, cwd), "{command}");
        assert_eq!(grant_key(&bash(command, cwd, None)), None);
    }
    for command in ["", "  ", "# comment"] {
        assert_eq!(classify(command), Classification::Empty);
        assert_eq!(grant_key(&bash(command, cwd, None)), None);
    }
}

#[test]
fn session_grants_do_not_widen_to_effects_or_higher_risk() {
    let temp = tempfile::tempdir().unwrap();
    let cwd = temp.path().canonicalize().unwrap();
    let mut grants = BTreeSet::new();
    for command in ["ls", "cat", "git reset", "dd if=input"] {
        let op = bash(command, &cwd, Some(cwd.clone()));
        let key = grant_key(&op).expect(command);
        grants.insert(key);
        assert!(granted(&grants, &op), "{command}");
    }
    // A bash target is its execution directory. Even an old or synthetic
    // path grant must not substitute for a refused command grant.
    grants.insert(format!("path:bash:{}", cwd.display()));
    for command in EFFECTFUL_COMMANDS.iter().copied().chain([
        "git reset --hard",
        "dd if=input of=out",
        "cp a b",
        "rm a",
        "chown root a",
        "sh -c ls",
    ]) {
        let op = bash(command, &cwd, Some(cwd.clone()));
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
    let ordinary = bash("git reset", &cwd, Some(cwd.clone()));
    let grants = BTreeSet::from([grant_key(&ordinary).unwrap()]);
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
        assert_eq!(grant_key(&bash(command, &cwd, Some(cwd.clone()))), None);
        assert!(!granted(&grants, &bash(command, &cwd, Some(cwd.clone()))));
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
        assert_eq!(grant_key(&bash(command, &cwd, Some(cwd.clone()))), None);
    }
    for command in [
        "git '-c' core.pager=evil status",
        r"git -\c core.pager=evil status",
        "git -''c core.pager=evil status",
        "/usr/bin/git '-c' core.pager=evil status",
    ] {
        assert!(classify(command).simple_commands()[0].execution_bearing_option);
        assert_eq!(grant_key(&bash(command, &cwd, Some(cwd.clone()))), None);
        assert!(!static_read_only(command, &cwd));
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
        gate.output_policy(&bash(&read, &cwd, None))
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
        let op = bash(&command, &cwd, Some(outputs.clone()));
        assert!(gate.output_policy(&op).is_err(), "{command}");
    }
    assert_eq!(std::fs::read_to_string(artifact).unwrap(), "artifact");
    session.shutdown().await.unwrap();
}
