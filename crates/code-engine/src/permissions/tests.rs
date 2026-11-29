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
        grants.insert(grant_key(&bash(plain, &cwd, Some(cwd.clone()))).unwrap());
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
            assert!(!static_read_only(&command, &cwd), "{command}");
            let op = bash(&command, &cwd, Some(cwd.clone()));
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
            assert!(!static_read_only(&command, &cwd), "{command}");
        }
    }
    // The same normalization lets a quoted allowed flag stay allowed.
    for command in [
        "ls ''-la",
        "ls '-l'",
        r"wc \-l README.md",
        "git 'status' \"--short\"",
    ] {
        assert!(static_read_only(command, &cwd), "{command}");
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
            assert!(!static_read_only(&command, &cwd), "{command}");
        }
    }
    // Quoting a path inside the project does not change what is read.
    std::fs::write(cwd.join("README.md"), "x").unwrap();
    for command in [
        "cat ''README.md",
        "cat 'READ'ME.md",
        "head -n 1 \"README.md\"",
    ] {
        assert!(static_read_only(command, &cwd), "{command}");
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
        let key = grant_key(&bash(command, &cwd, Some(cwd.clone()))).expect(command);
        grants.insert(key);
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
        "awk '{print}' file",
        "gawk -f prog file",
        "tar -I zstd -xf a.tar",
        "tar -xIzstd -f a.tar",
        "tar --use-compress-program=sh -xf a.tar",
        "tar --use-comp=sh -xf a.tar",
        "tar --to-command=sh -xf a.tar",
        "tar --checkpoint-action=exec=sh -xf a.tar",
        "sort --compress-program=sh file",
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
        let op = bash(command, &cwd, Some(cwd.clone()));
        assert_eq!(grant_key(&op), None, "{command}");
        assert!(!granted(&grants, &op), "{command}");
        assert!(!static_read_only(command, &cwd), "{command}");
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
    // A repository file with the same name must not stand in for a new
    // output file (the tool resolver's suffix salvage).
    std::fs::write(cwd.join("README.md"), "x").unwrap();
    let read = format!("cat {hidden}/artifact.txt");
    assert!(!read.contains(&dir));
    assert!(
        gate.output_policy(&bash(&read, &cwd, None))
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
    ] {
        assert!(!command.contains(&dir), "{command}");
        let op = bash(&command, &cwd, None);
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
        assert!(!static_read_only(command, &cwd), "{command}");
    }
    for command in ["cat -- README.md", "git log -- README.md", "git show HEAD"] {
        assert!(static_read_only(command, &cwd), "{command}");
    }
}

#[test]
fn destructive_flag_abbreviations_and_clusters_raise_the_tier() {
    let temp = tempfile::tempdir().unwrap();
    let cwd = temp.path().canonicalize().unwrap();
    let mut grants = BTreeSet::new();
    for plain in ["git reset", "git clean -n", "git push", "docker rm c"] {
        grants.insert(grant_key(&bash(plain, &cwd, Some(cwd.clone()))).expect(plain));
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
        let op = bash(command, &cwd, Some(cwd.clone()));
        assert_eq!(grant_key(&op), None, "{command}");
        assert!(!granted(&grants, &op), "{command}");
    }
}

#[test]
fn nested_expansions_are_analyzed_in_linear_work() {
    let depth = 30;
    let command = format!("echo {}1{}", "$((".repeat(depth), "))".repeat(depth));
    let started = std::time::Instant::now();
    let classification = classify(&command);
    assert!(
        classification.simple_commands().len() <= 1,
        "{classification:?}"
    );
    let nested = format!("echo {}x{}", "$(echo ".repeat(depth), ")".repeat(depth));
    assert!(classify(&nested).simple_commands().len() <= depth + 1);
    assert!(classify::path_words(&command).len() <= 2 * depth + 2);
    assert!(started.elapsed() < std::time::Duration::from_secs(5));
}
