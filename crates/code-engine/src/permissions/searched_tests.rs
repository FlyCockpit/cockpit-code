use super::*;
use std::{collections::BTreeMap, process::Command};

/// A directory `b` to search, and a home of its own.
struct Tree {
    _temp: tempfile::TempDir,
    root: PathBuf,
    env: BTreeMap<String, OsString>,
}
impl Tree {
    fn new() -> Self {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let env = BTreeMap::from([
            ("HOME".into(), root.join("home").into()),
            ("GIT_CONFIG_SYSTEM".into(), root.join("home/system").into()),
        ]);
        let tree = Self {
            _temp: temp,
            root,
            env,
        };
        tree.write("b/a.txt", "needle\n");
        std::fs::create_dir_all(tree.root.join("home")).unwrap();
        tree
    }
    fn write(&self, name: &str, text: &str) {
        let path = self.root.join(name);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }
    fn proven(&self) -> bool {
        holds_no_credentials(&self.root.join("b"), &|name| self.env.get(name).cloned())
    }
    /// What the installed rg prints of `b`, if there is one.
    fn rg(&self) -> Option<String> {
        let out = Command::new("rg")
            .args(["needle", "b"])
            .current_dir(&self.root)
            .env_remove("RIPGREP_CONFIG_PATH")
            .env_remove("XDG_CONFIG_HOME")
            .env_remove("GIT_CONFIG_GLOBAL")
            .envs(&self.env)
            .output()
            .ok()?;
        Some(String::from_utf8(out.stdout).unwrap())
    }
}

#[test]
fn a_rule_that_lets_a_hidden_credential_in_is_never_proven() {
    // In a repository; elsewhere rg reads no git rules.
    for (git, rules) in [
        (false, "b/.ignore"),
        (false, "b/.rgignore"),
        (false, ".ignore"),
        (false, ".rgignore"),
        (true, "b/.gitignore"),
        (true, ".gitignore"),
        (true, ".git/info/exclude"),
        (true, "home/.config/git/ignore"),
    ] {
        let tree = Tree::new();
        tree.write("b/.env", "needle\n");
        if git {
            tree.write(".git/HEAD", "ref: refs/heads/main\n");
        }
        tree.write(rules, "# no rule\n*.log\n");
        assert!(tree.proven(), "{rules}");
        if let Some(out) = tree.rg() {
            assert!(out.contains("a.txt"), "{rules}: {out}");
            assert!(!out.contains(".env"), "{rules}: {out}");
        }
        for rule in ["!.env\n", "\u{feff}!.env\n", "*.log\r\n!.e*\r\n", "!*\n"] {
            tree.write(rules, rule);
            assert!(!tree.proven(), "{rules}: {rule:?}");
        }
        tree.write(rules, "!.env\n");
        // The rule is real: rg prints the file the proof refused.
        if let Some(out) = tree.rg() {
            assert!(out.contains(".env:needle"), "{rules}: {out}");
        }
        // Without a credential such a rule is harmless.
        std::fs::remove_file(tree.root.join("b/.env")).unwrap();
        assert!(tree.proven(), "{rules}");
        tree.write("b/.config/gh/hosts.yml", "needle\n");
        assert!(!tree.proven(), "{rules}");
    }
}

#[test]
fn the_files_that_name_other_rule_files_are_followed() {
    let worktree = |common: &str| {
        let tree = Tree::new();
        tree.write("b/.env", "needle\n");
        tree.write("b/.git", &format!("gitdir: {}/gd\n", tree.root.display()));
        tree.write("gd/commondir", common);
        tree
    };
    let tree = worktree("../main\n");
    assert!(tree.proven());
    tree.write("main/info/exclude", "!.env\n");
    assert!(!tree.proven());
    if let Some(out) = tree.rg() {
        assert!(out.contains(".env:needle"), "{out}");
    }
    // Relative to wherever rg runs: any rule could apply.
    let tree = worktree("main\n");
    assert!(!tree.proven());
    tree.write("b/.git", "gitdir: gd\n");
    tree.write("gd/commondir", "..\n");
    assert!(!tree.proven());

    for (variable, config) in [
        (None, "home/.gitconfig"),
        (None, "home/.config/git/config"),
        (Some("GIT_CONFIG_GLOBAL"), "elsewhere"),
        (Some("GIT_CONFIG_SYSTEM"), "elsewhere"),
    ] {
        let mut tree = Tree::new();
        tree.write("b/.env", "needle\n");
        tree.write(".git/HEAD", "ref: refs/heads/main\n");
        tree.write(config, "[core]\n\tExcludesFile = \"~/mine\"\n");
        if let Some(variable) = variable {
            tree.env
                .insert(variable.into(), tree.root.join(config).into());
        }
        assert!(tree.proven(), "{config}");
        tree.write("home/mine", "!.env\n");
        assert!(!tree.proven(), "{config}");
        tree.write("home/mine", "*.log\n");
        // Forms that rg may read differently.
        for value in [
            " = mine",
            "\n = /x",
            " =\n /x",
            " = \"\n/x\"",
            " = \"\"/x\"\"",
            " = /x y",
            " = /\u{e9}",
            " = /x\u{a0}",
        ] {
            tree.write(config, &format!("[core]\nexcludesfile{value}\n"));
            assert!(!tree.proven(), "{config}: {value:?}");
        }
    }
    let mut tree = Tree::new();
    tree.write("b/.env", "needle\n");
    tree.write("xdg/git/ignore", "!.env\n");
    assert!(tree.proven());
    tree.env
        .insert("XDG_CONFIG_HOME".into(), tree.root.join("xdg").into());
    assert!(!tree.proven());
    tree.env
        .insert("XDG_CONFIG_HOME".into(), OsString::from("xdg"));
    assert!(!tree.proven(), "relative");
    tree.env.remove("XDG_CONFIG_HOME");
    assert!(tree.proven());
    tree.env.insert("HOME".into(), OsString::from("home"));
    assert!(!tree.proven(), "a home that is not known");
}

#[test]
fn an_ignore_rule_never_excuses_a_credential() {
    for rules in ["b/.ignore", "b/.rgignore", "b/.gitignore"] {
        let tree = Tree::new();
        tree.write(rules, "/kept/\n*.pem\n");
        assert!(tree.proven());
        tree.write("b/kept/deep/key.pem", "needle\n");
        assert!(!tree.proven(), "{rules}");
    }
    let tree = Tree::new();
    tree.write("b/x.PEM", "needle\n");
    assert!(!tree.proven());
    let root = tree.root.join("b/x.PEM");
    assert!(!holds_no_credentials(&root, &|_| None));
    assert!(!holds_no_credentials(&tree.root.join("none"), &|_| None));
    // A link is not followed, but its name counts.
    let tree = Tree::new();
    tree.write("home/.env", "needle\n");
    let link = |name: &str| {
        std::os::unix::fs::symlink(tree.root.join("home/.env"), tree.root.join(name)).unwrap();
    };
    link("b/plain");
    assert!(tree.proven());
    link("b/id_rsa");
    assert!(!tree.proven());
}

#[test]
fn a_rule_file_that_could_block_is_refused() {
    let tree = Tree::new();
    for name in ["b/.rgignore", "b/deep/.rgignore", ".rgignore"] {
        let path = tree.root.join(name);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let made = Command::new("mkfifo").arg(&path).status();
        assert!(made.unwrap().success());
        assert!(!tree.proven(), "{name}");
        std::fs::remove_file(path).unwrap();
        assert!(tree.proven(), "{name}");
    }
    tree.write("b/.rgignore", &"x".repeat(2 * 1024 * 1024));
    assert!(!tree.proven());
}

#[test]
fn the_environment_can_add_no_options_to_a_search() {
    let only =
        |set: &'static str| move |name: &str| (name == set).then(|| OsString::from("/x/config"));
    for (program, variable) in [("rg", "RIPGREP_CONFIG_PATH"), ("grep", "GREP_OPTIONS")] {
        assert!(!takes_no_options_from(program, &only(variable)));
        assert!(takes_no_options_from(program, &only("OTHER")));
        assert!(takes_no_options_from("cat", &only(variable)));
    }
}
