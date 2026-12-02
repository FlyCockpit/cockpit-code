//! Reads the gate proves harmless, so they need no model call in auto and
//! unattended modes. Everything not proven here is reviewed.
use super::{classify, credential_path, plain_word, static_simple, static_words};
use crate::{paths::Resolver, tools::PreparedOperation};
use std::path::{Component, Path, PathBuf};

/// More entries than this below a searched directory fails closed.
const MAX_WALK: usize = 10_000;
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
        && !credential_path(path)
        // grep prints file contents, so nothing it walks may be a credential.
        && (op.call.name != "grep"
            || no_credentials_below(ignore::WalkBuilder::new(path).hidden(true).require_git(false)))
}

/// A list of read-only commands (see [`classify::plain_list`]) that all stay
/// inside the agent's cwd and the session root.
pub(super) fn shell(op: &PreparedOperation, root: &Path) -> bool {
    let Some(command) = op.command.as_deref().filter(|_| op.call.name == "bash") else {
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
    let Some(list) = classify::plain_list(command).filter(|list| list.len() <= MAX_COMMANDS) else {
        return false;
    };
    // Every directory the next command may run in: a `cd` may not have run
    // or may have failed, so it adds one and later commands must be safe in all.
    let mut cwds = vec![start];
    for item in &list {
        if item.info.normalized_program == "cd" {
            if item.piped || item.after_or || !static_words(&item.info) {
                return false;
            }
            let Some(entered) = change_directory(&item.info.args, &cwds) else {
                return false;
            };
            for dir in entered {
                if !readable(&dir) {
                    return false;
                }
                if !cwds.contains(&dir) {
                    cwds.push(dir);
                }
            }
            if cwds.len() > MAX_CWDS {
                return false;
            }
        } else if !cwds
            .iter()
            .all(|cwd| reads_only(&item.info, cwd, &op.cwd, root, &readable))
        {
            return false;
        }
    }
    true
}

/// Where `cd <args>` may lead from each of `cwds`. None when not a literal
/// existing directory. `..` fails closed: the shell resolves it against the
/// path it came by, not the real one. So does CDPATH.
fn change_directory(args: &[String], cwds: &[PathBuf]) -> Option<Vec<PathBuf>> {
    let [dir] = args else { return None };
    if dir.is_empty()
        || dir.starts_with(['-', '+'])
        || !plain_word(dir)
        || Path::new(dir)
            .components()
            .any(|c| matches!(c, Component::ParentDir))
        || std::env::var_os("CDPATH").is_some()
    {
        return None;
    }
    cwds.iter()
        .map(|cwd| {
            Resolver::new(cwd.clone())
                .resolve_literal(dir)
                .ok()
                .filter(|path| path.is_dir())
        })
        .collect()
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
            if program == "git" && !same_repository(cwd, agent_cwd, root) {
                return false;
            }
            // `git branch` with an operand creates or changes one.
            if program == "git" && c.args.first().is_some_and(|arg| arg == "branch") {
                return c.args[1..]
                    .iter()
                    .all(|arg| BRANCH_LISTING.contains(&arg.as_str()));
            }
            static_simple(c, cwd, readable)
                && (program != "rg" || search_is_clean(c, cwd, agent_cwd))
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

/// No directory from `cwd` up to the agent's cwd (or the session root) starts
/// a repository of its own, so git reads the configuration it reads there.
fn same_repository(cwd: &Path, agent_cwd: &Path, root: &Path) -> bool {
    let base = if cwd.starts_with(agent_cwd) {
        agent_cwd
    } else {
        root
    };
    cwd.ancestors().take_while(|dir| *dir != base).all(|dir| {
        // `HEAD`: a bare repository is its own directory.
        [".git", "HEAD"]
            .iter()
            .all(|name| std::fs::symlink_metadata(dir.join(name)).is_err())
    })
}

/// What rg walks outside the agent's own cwd holds no credentials.
fn search_is_clean(c: &classify::SimpleCommandInfo, cwd: &Path, agent_cwd: &Path) -> bool {
    let resolver = Resolver::new(cwd.to_owned());
    std::iter::once(cwd.to_owned())
        .chain(
            c.args
                .iter()
                .filter_map(|arg| resolver.resolve_literal(arg).ok()),
        )
        .filter(|path| !path.starts_with(agent_cwd) && path.is_dir())
        .all(|path| {
            std::env::var_os("RIPGREP_CONFIG_PATH").is_none()
                && no_credentials_below(&mut ignore::WalkBuilder::new(path))
        })
}

fn no_credentials_below(walk: &mut ignore::WalkBuilder) -> bool {
    walk.build()
        .take(MAX_WALK + 1)
        .enumerate()
        .all(|(index, entry)| {
            index < MAX_WALK && entry.is_ok_and(|entry| !credential_path(entry.path()))
        })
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
                    || [
                        "-p",
                        "--patch",
                        "--graph",
                        "--decorate",
                        "--no-color",
                        "--name-status",
                    ]
                    .contains(&arg)
            }
            Some("diff") => ["-p", "--patch", "--no-color", "--name-status"].contains(&arg),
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
