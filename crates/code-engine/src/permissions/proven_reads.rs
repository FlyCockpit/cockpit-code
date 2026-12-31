//! Reads the gate proves harmless, so they need no model call in auto and
//! unattended modes. Everything not proven here is reviewed.
use super::{SessionGate, classify, credential_path, searched, web_tool};
use crate::{paths::Resolver, tools::PreparedOperation};
use std::path::{Component, Path, PathBuf};

impl SessionGate {
    /// A read the gate can prove needs no review: inside the session root or
    /// the agent's cwd, and not credential-shaped.
    pub(super) fn proven_read(&self, op: &PreparedOperation) -> bool {
        if web_tool(op) || self.credential_approval(op) || self.credential_op(op) {
            return false;
        }
        let root = self.control.journal.lock().unwrap().header.cwd.clone();
        let root = crate::paths::existing(&root).unwrap_or(root);
        file(op, &root)
            || shell(op, &root)
            || directory(op).is_some_and(|dir| self.safe_directory(&dir))
    }
    /// The cache of outside reads pauses while any entry of the approval ledger is
    /// live: none is reused, each is reviewed anew. A verdict may rest on what the
    /// user's words say about one agent, file or occasion, while the cache is shared
    /// by all agents and covers whole directories.
    fn safe_directory(&self, dir: &Directory) -> bool {
        self.control.refresh_ledger_levels();
        let stamp = {
            let j = self.control.journal.lock().unwrap();
            if j.unread_words().is_some() || j.approvals_speak() {
                return false;
            }
            j.approval_stamp()
        };
        // Kept under what the user said and the ledger had, as verdicts are.
        let reads = self.safe_reads.lock().unwrap();
        reads.0 == stamp && reads.1.contains(dir)
    }
}

/// Conservative allowlist. Complex syntax, substitutions, wrappers and unknown flags use the sidecar.
pub fn static_read_only(command: &str, cwd: &Path, shell: &str) -> bool {
    static_read_only_in(command, cwd, shell, None)
}

pub(super) fn static_read_only_in(
    command: &str,
    cwd: &Path,
    shell: &str,
    outputs: Option<&Path>,
) -> bool {
    let classify::Classification::Parsed {
        simple_commands,
        compound: false,
    } = classify::classify_in(shell, command)
    else {
        return false;
    };
    if simple_commands.len() != 1 {
        return false;
    }
    static_simple(&simple_commands[0], cwd, &|p| {
        (p.starts_with(cwd) || outputs.is_some_and(|dir| p.starts_with(dir))) && !credential_path(p)
    })
}

/// A bare program name with static words and no known way to run or write
/// anything: the precondition of every static read-only rule.
fn static_words(c: &classify::SimpleCommandInfo) -> bool {
    !(c.wrapper
        || c.execution_bearing_option
        || c.dynamic_args
        || c.risk.tier != classify::RiskTier::Ordinary
        || c.normalized_program.contains('/'))
}

/// Whether an argv word is the path (or option) it looks like. Quoted shell
/// or path syntax (`'~/x'`, `'$HOME'`, `' /etc/x'`) is literal to the program
/// but could be read differently by it, so it fails closed.
fn plain_word(arg: &str) -> bool {
    !(arg.starts_with('~')
        || arg.trim() != arg
        || arg.contains([
            '$', '`', '*', '?', '[', ']', '{', '}', '\\', '<', '>', '(', ')', '\'', '"',
        ]))
}

/// One simple command of the read-only allowlist whose operands, resolved
/// against `cwd`, are all `readable`.
fn static_simple(
    c: &classify::SimpleCommandInfo,
    cwd: &Path,
    readable: &dyn Fn(&Path) -> bool,
) -> bool {
    if !static_words(c)
        || !searched::takes_no_options_from(&c.normalized_program, &|name| std::env::var_os(name))
    {
        return false;
    }
    let resolver = crate::paths::Resolver::new(cwd.into());
    let (allowed, skip) = match c.normalized_program.as_str() {
        "pwd" => (true, 0),
        "ls" | "cat" | "head" | "tail" | "wc" | "rg" | "grep" => (true, 0),
        "git" => {
            let ok = match c.args.first().map(String::as_str) {
                Some("status" | "log" | "rev-parse" | "ls-files") => true,
                Some(sub @ ("diff" | "show")) => git_metadata_only(sub, &c.args[1..]),
                _ => false,
            };
            (ok, 1)
        }
        _ => (false, 0),
    };
    if !allowed {
        return false;
    }
    // `args` are the words the program receives.
    let mut options = true;
    for arg in c.args.iter().skip(skip) {
        if !plain_word(arg) {
            return false;
        }
        // Git reads `<rev>:<path>` from the object store, not the work tree.
        if c.normalized_program == "git" && arg.contains(':') {
            return false;
        }
        if options && arg == "--" {
            // Every later word is an operand, even one starting with `-`.
            options = false;
        } else if options && arg.starts_with('-') {
            if ![
                "-l",
                "-a",
                "-la",
                "-al",
                "-n",
                "-h",
                "-i",
                "-s",
                "-S",
                "-F",
                "-c",
                "-v",
                "--count",
                "--line-number",
                "--short",
                "--stat",
                "--name-only",
                "--cached",
                "--staged",
                "--oneline",
                "--no-ext-diff",
                "--no-textconv",
            ]
            .contains(&arg.as_str())
                // `-E` is extended-regexp for grep, but `--encoding <ENCODING>`
                // (taking the next word as a value) for rg.
                && !(arg == "-E" && c.normalized_program != "rg")
                && !plain_option(c, arg)
            {
                return false;
            }
        } else if credential_path(&cwd.join(arg))
            || !resolver.resolve_literal(arg).is_ok_and(|p| readable(&p))
        {
            return false;
        }
    }
    c.normalized_program != "rg" || search_is_clean(c, cwd)
}

/// More commands, or possible working directories, than this fails closed.
const MAX_COMMANDS: usize = 32;
const MAX_CWDS: usize = 8;

/// A read, grep or glob inside the session root.
pub(super) fn file(op: &PreparedOperation, root: &Path) -> bool {
    let Some(path) = op.target.as_deref() else {
        return false;
    };
    matches!(op.call.name.as_str(), "read" | "grep" | "glob")
        && path.starts_with(root)
        && !names_credential(op)
        && (op.call.name != "grep" || no_credentials_below(path))
}

/// A tool and a directory it reads in, directly: not what lies below it.
pub(super) type Directory = (String, PathBuf);

/// What one safe read outside the session root allows for the session. None
/// for credential-shaped and hidden names, and for the home directory and `/`,
/// which hold credentials of their own.
pub(super) fn directory(op: &PreparedOperation) -> Option<Directory> {
    let path = op.target.as_deref()?;
    let dir = if crate::paths::metadata(path).is_ok_and(|meta| meta.is_dir()) {
        path
    } else {
        path.parent()?
    };
    let home = code_config::user_home().and_then(|home| crate::paths::existing(&home).ok());
    let is_hidden = |path: &Path| {
        path.file_name()
            .is_some_and(|name| name.to_string_lossy().starts_with('.'))
    };
    let hidden = is_hidden(path) || op.named().is_none_or(|path| is_hidden(&path));
    (matches!(op.call.name.as_str(), "read" | "grep" | "glob")
        && !hidden
        && !names_credential(op)
        && dir.parent().is_some()
        && home.as_deref() != Some(dir)
        && (op.call.name != "grep" || no_credentials_below(path)))
    .then(|| (op.call.name.clone(), dir.to_owned()))
}

/// Whether the path as requested or as resolved looks like a credential: a
/// link of either kind counts.
fn names_credential(op: &PreparedOperation) -> bool {
    op.named().is_none_or(|path| credential_path(&path))
        || op.target.as_deref().is_some_and(credential_path)
}

/// A list of read-only commands (see [`classify::plain_lists_in`]) that all stay
/// inside the agent's cwd and the session root.
pub(super) fn shell(op: &PreparedOperation, root: &Path) -> bool {
    let Some(command) = op.command.as_deref().filter(|_| op.call.name == "shell") else {
        return false;
    };
    // On a terminal git runs its configured pager.
    if op.call.arguments["tty"] == true
        || command.chars().any(|c| {
            (c.is_control() && !matches!(c, '\n' | '\t')) || (c.is_whitespace() && !c.is_ascii())
        })
    {
        return false;
    }
    let readable =
        |p: &Path| (p.starts_with(&op.cwd) || p.starts_with(root)) && !credential_path(p);
    let start = op.effective_cwd().to_path_buf();
    if start != op.cwd && !readable(&start) {
        return false;
    }
    let Some(lists) = classify::plain_lists_in(&op.shell, command) else {
        return false;
    };
    let commands: usize = lists.iter().flat_map(|l| &l.pipelines).map(Vec::len).sum();
    if commands > MAX_COMMANDS {
        return false;
    }
    let allowed = |c: &classify::SimpleCommandInfo, cwds: &[Cwd]| {
        cwds.iter()
            .all(|cwd| reads_only(c, &cwd.path, &op.cwd, root, &readable))
    };
    // Every directory the next list may run in.
    let mut cwds = vec![Cwd {
        exact: started_exactly_in(&start),
        path: start,
    }];
    for list in &lists {
        // In `a && b`, b runs in the directories where a succeeded; where a
        // failed, a `cd` included, the next list runs.
        let mut running = cwds;
        let mut stopped: Vec<Cwd> = vec![];
        for pipeline in &list.pipelines {
            match pipeline.as_slice() {
                [c] if c.normalized_program == "cd" => {
                    if list.has_or || !static_words(c) {
                        return false;
                    }
                    let mut entered = vec![];
                    for cwd in &running {
                        match cwd.enter(&c.args, &readable) {
                            Cd::Entered(cwd) => entered.push(cwd),
                            Cd::Missing => {}
                            Cd::Refused => return false,
                        }
                    }
                    if entered.is_empty() {
                        return false;
                    }
                    stopped.append(&mut running);
                    running = entered;
                }
                commands => {
                    if !commands.iter().all(|c| allowed(c, &running)) {
                        return false;
                    }
                    stopped.extend(running.iter().cloned());
                }
            }
        }
        cwds = running;
        cwds.extend(stopped);
        cwds.sort();
        cwds.dedup();
        if cwds.len() > MAX_CWDS {
            return false;
        }
    }
    true
}

/// A working directory the shell may be in, symlinks resolved.
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord)]
struct Cwd {
    path: PathBuf,
    /// The shell knows it by this very path, so its `..` (which it resolves
    /// by name) is the real parent.
    exact: bool,
}
impl Cwd {
    /// Where `cd <args>` leads. Refused when it is not a literal directory the
    /// shell may be in, when CDPATH may redirect it, or when `..` follows a
    /// symlink.
    fn enter(&self, args: &[String], readable: &dyn Fn(&Path) -> bool) -> Cd {
        let [dir] = args else { return Cd::Refused };
        if dir.is_empty()
            || dir.starts_with(['-', '+'])
            || !plain_word(dir)
            || credential_path(&self.path.join(dir))
            || std::env::var_os("CDPATH").is_some()
        {
            return Cd::Refused;
        }
        let Ok(path) = Resolver::new(self.path.clone()).resolve_literal(dir) else {
            return Cd::Refused;
        };
        let dir = Path::new(dir);
        let mut named = if dir.is_absolute() {
            PathBuf::new()
        } else {
            self.path.clone()
        };
        let mut up = false;
        for part in dir.components() {
            match part {
                Component::ParentDir => {
                    up = true;
                    named.pop();
                }
                Component::CurDir => {}
                part => named.push(part),
            }
        }
        let exact = (self.exact || dir.is_absolute()) && named == path;
        if (up && !exact) || !readable(&path) {
            Cd::Refused
        } else if crate::paths::metadata(&path).is_ok_and(|meta| meta.is_dir()) {
            Cd::Entered(Self { path, exact })
        } else {
            Cd::Missing
        }
    }
}

/// What a `cd` does. It may always fail as well.
enum Cd {
    Entered(Cwd),
    /// No such directory: it fails.
    Missing,
    Refused,
}

/// A shell started in `cwd` keeps an inherited PWD that names the same
/// directory another way.
fn started_exactly_in(cwd: &Path) -> bool {
    std::env::var_os("PWD").is_none_or(|pwd| {
        Path::new(&pwd) == cwd
            || crate::paths::existing(Path::new(&pwd)).is_ok_and(|pwd| pwd != cwd)
    })
}

fn reads_only(
    c: &classify::SimpleCommandInfo,
    cwd: &Path,
    agent_cwd: &Path,
    root: &Path,
    readable: &dyn Fn(&Path) -> bool,
) -> bool {
    if c.normalized_program == "sed" {
        return prints_lines(c, cwd, readable);
    }
    if !static_words(c) {
        return false;
    }
    match c.normalized_program.as_str() {
        "true" | "echo" => true,
        // Filters of standard input: no operand, so no file is opened. uniq's
        // second operand and sort's -o write.
        "sort" => c.args.iter().all(|arg| {
            letters(arg, "nrufbdhV")
                || arg.strip_prefix("-k").is_some_and(|key| {
                    key.starts_with(|c: char| c.is_ascii_digit())
                        && key
                            .chars()
                            .all(|c| c.is_ascii_digit() || ",.nrfb".contains(c))
                })
        }),
        "uniq" => c.args.iter().all(|arg| letters(arg, "cdui")),
        "cut" => c.args.iter().all(|arg| {
            let list = |rest: &str| {
                !rest.is_empty() && rest.chars().all(|c| c.is_ascii_digit() || ",-".contains(c))
            };
            arg.strip_prefix("-f").is_some_and(list)
                || arg.strip_prefix("-c").is_some_and(list)
                || arg
                    .strip_prefix("-d")
                    .is_some_and(|d| d.chars().count() == 1)
        }),
        program => {
            // Another repository's configuration can make git run programs.
            if program == "git"
                && !same_repository(cwd, agent_cwd, root)
                && !plain_repository(c, cwd, agent_cwd, root)
            {
                return false;
            }
            // `git branch` with an operand creates or changes one.
            if program == "git" && c.args.first().is_some_and(|arg| arg == "branch") {
                return c.args[1..]
                    .iter()
                    .all(|arg| BRANCH_LISTING.contains(&arg.as_str()));
            }
            static_simple(c, cwd, readable)
        }
    }
}

/// `sed -n <line>[,<line>]p FILE...`: sed is otherwise an interpreter.
fn prints_lines(
    c: &classify::SimpleCommandInfo,
    cwd: &Path,
    readable: &dyn Fn(&Path) -> bool,
) -> bool {
    let [quiet, script, files @ ..] = c.args.as_slice() else {
        return false;
    };
    let resolver = Resolver::new(cwd.to_owned());
    !c.dynamic_args
        && quiet == "-n"
        && script.strip_suffix('p').is_some_and(|range| {
            range
                .split(',')
                .all(|n| !n.is_empty() && n.chars().all(|c| c.is_ascii_digit()))
                && range.matches(',').count() <= 1
        })
        && files.iter().all(|file| {
            !file.starts_with('-')
                && plain_word(file)
                && !credential_path(&cwd.join(file))
                && resolver
                    .resolve_literal(file)
                    .is_ok_and(|path| readable(&path))
        })
}

/// Options of `git branch` that only list.
const BRANCH_LISTING: &[&str] = &[
    "-a",
    "-r",
    "-v",
    "-vv",
    "-l",
    "--list",
    "--all",
    "--show-current",
];

/// `-` and letters of `allowed` only.
fn letters(arg: &str, allowed: &str) -> bool {
    arg.strip_prefix('-')
        .is_some_and(|rest| !rest.is_empty() && rest.chars().all(|c| allowed.contains(c)))
}

/// The directories from `cwd` up to, not including, the agent's cwd (or the
/// session root) it lies in.
fn below<'a>(cwd: &'a Path, agent_cwd: &'a Path, root: &'a Path) -> impl Iterator<Item = &'a Path> {
    let base = if cwd.starts_with(agent_cwd) {
        agent_cwd
    } else {
        root
    };
    cwd.ancestors().take_while(move |dir| *dir != base)
}

/// None of those directories starts a repository of its own, so git reads the
/// configuration it reads in the agent's cwd or the session root.
fn same_repository(cwd: &Path, agent_cwd: &Path, root: &Path) -> bool {
    below(cwd, agent_cwd, root).all(|dir| {
        // `HEAD`: a bare repository is its own directory.
        [".git", "HEAD"]
            .iter()
            .all(|name| std::fs::symlink_metadata(dir.join(name)).is_err())
    })
}

/// A git command that reads only objects and refs, in a nested repository
/// whose own configuration sets nothing beyond what a plain clone writes.
fn plain_repository(
    c: &classify::SimpleCommandInfo,
    cwd: &Path,
    agent_cwd: &Path,
    root: &Path,
) -> bool {
    /// Keys a plain clone writes, per section; none makes git run anything.
    const KEYS: &[(&str, &[&str])] = &[
        (
            "core",
            &[
                "repositoryformatversion",
                "filemode",
                "bare",
                "logallrefupdates",
                "ignorecase",
                "precomposeunicode",
            ],
        ),
        ("remote", &["url", "fetch", "pushurl"]),
        ("branch", &["remote", "merge", "rebase"]),
        ("user", &["name", "email"]),
    ];
    if !c
        .args
        .first()
        .is_some_and(|sub| ["branch", "log", "show", "rev-parse"].contains(&sub.as_str()))
    {
        return false;
    }
    let marked = |dir: &Path, name: &str| std::fs::symlink_metadata(dir.join(name)).is_ok();
    // Exactly one marker: git passes over an invalid one to the next.
    let mut tops =
        below(cwd, agent_cwd, root).filter(|dir| marked(dir, ".git") || marked(dir, "HEAD"));
    let (Some(top), None) = (tops.next(), tops.next()) else {
        return false;
    };
    let git = top.join(".git");
    if marked(top, "HEAD")
        || !std::fs::symlink_metadata(&git).is_ok_and(|m| m.is_dir())
        || marked(&git, "commondir")
        || marked(&git, "config.worktree")
    {
        return false;
    }
    let path = git.join("config");
    if !std::fs::symlink_metadata(&path).is_ok_and(|m| m.is_file() && m.len() <= 64 * 1024) {
        return false;
    }
    let Some(config) = crate::tools::read_bytes(&path)
        .ok()
        .and_then(|bytes| String::from_utf8(bytes).ok())
    else {
        return false;
    };
    let mut keys: Option<&[&str]> = None;
    config.lines().map(str::trim).all(|line| {
        if line.is_empty() || line.starts_with(['#', ';']) {
            return !line.ends_with('\\');
        }
        if let Some(section) = line.strip_prefix('[') {
            let Some(section) = section.strip_suffix(']') else {
                return false;
            };
            let name = section.split([' ', '\t']).next().unwrap_or("");
            keys = KEYS
                .iter()
                .find(|(known, _)| known.eq_ignore_ascii_case(name))
                .map(|(_, keys)| *keys);
            return keys.is_some() && !section.contains([']', '\\']);
        }
        let Some((key, value)) = line.split_once('=') else {
            return false;
        };
        !value.contains('\\')
            && keys.is_some_and(|keys| keys.iter().any(|k| k.eq_ignore_ascii_case(key.trim())))
    })
}

/// Whether a `git diff` / `git show` invocation requests metadata-only output
/// (`--stat`, `--name-only`, `--name-status`) before `--`, with no value-taking
/// options that could consume that flag as an argument (e.g. `git diff -S --stat`)
/// and, for `git show`, no operand that could name a blob OID (`git show --stat <oid>`).
fn git_metadata_only(sub: &str, args: &[String]) -> bool {
    let mut has_meta = false;
    for arg in args {
        if arg == "--" {
            return sub != "show" && has_meta;
        }
        if matches!(arg.as_str(), "--stat" | "--name-only" | "--name-status") {
            has_meta = true;
        } else if arg.starts_with('-') {
            let attached_n = arg
                .strip_prefix("-n")
                .is_some_and(|rest| !rest.is_empty() && rest.chars().all(|c| c.is_ascii_digit()));
            if !attached_n
                && !matches!(
                    arg.as_str(),
                    "--cached"
                        | "--staged"
                        | "--oneline"
                        | "--no-color"
                        | "--no-ext-diff"
                        | "--no-textconv"
                        | "--graph"
                        | "--decorate"
                )
            {
                return false;
            }
        } else if sub == "show" {
            return false;
        }
    }
    has_meta
}

/// Every directory rg walks holds no credentials.
fn search_is_clean(c: &classify::SimpleCommandInfo, cwd: &Path) -> bool {
    let resolver = Resolver::new(cwd.to_owned());
    std::iter::once(cwd.to_owned())
        .chain(
            c.args
                .iter()
                .filter_map(|arg| resolver.resolve_literal(arg).ok()),
        )
        .filter(|path| crate::paths::metadata(path).is_ok_and(|meta| meta.is_dir()))
        .all(|path| no_credentials_below(&path))
}

fn no_credentials_below(root: &Path) -> bool {
    searched::holds_no_credentials(root, &|name| std::env::var_os(name))
}

/// Options that only select or format output, beyond the shared allowlist.
pub(super) fn plain_option(c: &classify::SimpleCommandInfo, arg: &str) -> bool {
    let digits = |s: &str| !s.is_empty() && s.chars().all(|c| c.is_ascii_digit());
    let count = |letters: &[char]| {
        arg.strip_prefix('-')
            .is_some_and(|rest| digits(rest.strip_prefix(letters).unwrap_or(rest)))
    };
    match c.normalized_program.as_str() {
        "head" | "tail" => count(&['n', 'c']),
        "git" => match c.args.first().map(String::as_str) {
            Some("log" | "show") => {
                count(&['n'])
                    || ["--graph", "--decorate", "--no-color", "--name-status"].contains(&arg)
            }
            Some("diff") => ["--no-color", "--name-status"].contains(&arg),
            Some("status") => ["--porcelain", "-sb", "--branch"].contains(&arg),
            Some("rev-parse") => ["--show-toplevel", "--abbrev-ref"].contains(&arg),
            _ => false,
        },
        "rg" | "grep" => {
            let valued = arg
                .strip_prefix('-')
                .and_then(|rest| rest.strip_prefix(['A', 'B', 'C', 'm']));
            letters(arg, "nivlcwoHx")
                || valued.is_some_and(|value| {
                    if value.is_empty() {
                        // The value is the next word; anything but a number
                        // could shift what later words mean.
                        c.args
                            .iter()
                            .zip(c.args.iter().skip(1))
                            .filter(|(option, _)| *option == arg)
                            .all(|(_, value)| digits(value))
                            && c.args.last().is_some_and(|last| last != arg)
                    } else {
                        digits(value)
                    }
                })
        }
        "ls" => letters(arg, "lahtr1dF"),
        _ => false,
    }
}
