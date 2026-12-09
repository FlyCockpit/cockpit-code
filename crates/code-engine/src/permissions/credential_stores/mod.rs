//! Credential stores: the one denylist of them, and the gate around Cockpit
//! Code's own wsmp credential files.
use super::classify;
use crate::{paths::Resolver, tools::PreparedOperation};
use std::path::{Path, PathBuf};

/// Token files must never be exposed by a cached verdict or session grant.
pub(super) fn requires_approval(op: &PreparedOperation, data: &Path) -> bool {
    let resolver = Resolver::new(op.effective_cwd().to_owned());
    let configured = data.join("credentials");
    // Resolve existing ancestors too (notably /var -> /private/var on macOS).
    let resolved = resolver
        .resolve_literal(&configured.to_string_lossy())
        .unwrap_or_else(|_| configured.clone());
    let credentials = [configured, resolved];
    let search = matches!(op.call.name.as_str(), "grep" | "glob");
    if matches!(op.call.name.as_str(), "read" | "grep" | "glob") {
        return op
            .target
            .as_deref()
            .is_some_and(|p| touches(p, &credentials, search))
            || op
                .named()
                .is_some_and(|p| touches(&p, &credentials, search));
    }
    let command = match op.call.name.as_str() {
        "shell" => op.command.as_deref(),
        "jobs" if op.call.arguments["action"] == "input" => op.call.arguments["chars"].as_str(),
        _ => None,
    };
    let Some(command) = command else {
        return false;
    };
    let default_shell;
    let shell = if op.shell.is_empty() {
        default_shell = crate::tools::Shells::resolve().name(None);
        &default_shell
    } else {
        &op.shell
    };
    let scan = Scan {
        data,
        credentials: &credentials,
        jobs: op.call.name == "jobs",
        unknown: false,
        interactive: op.call.arguments["tty"] == true,
    };
    if op.call.name == "shell"
        && op.call.arguments["tty"] == true
        && touches(op.effective_cwd(), &credentials, true)
    {
        return true;
    }
    scan.command(command, shell, op.effective_cwd().to_owned(), 0)
}

pub(super) fn requires_approval_in_job(
    op: &PreparedOperation,
    data: &Path,
    context: Option<(PathBuf, bool, bool)>,
) -> bool {
    let Some((cwd, unknown, interpreter)) = context else {
        return requires_approval(op, data);
    };
    let mut op = op.clone();
    op.execution_cwd = Some(cwd.clone());
    if requires_approval(&op, data) {
        return true;
    }
    let configured = data.join("credentials");
    let resolved = Resolver::new(cwd.clone())
        .resolve_literal(&configured.to_string_lossy())
        .unwrap_or_else(|_| configured.clone());
    let credentials = [configured, resolved];
    let scan = Scan {
        data,
        credentials: &credentials,
        jobs: true,
        unknown,
        interactive: false,
    };
    let text = op.call.arguments["chars"].as_str().unwrap_or("");
    (interpreter && scan.script(text, &cwd)) || scan.command(text, "bash", cwd, 0)
}

#[derive(Clone, Copy)]
struct Scan<'a> {
    data: &'a Path,
    credentials: &'a [PathBuf],
    jobs: bool,
    unknown: bool,
    interactive: bool,
}
impl Scan<'_> {
    fn command(&self, text: &str, shell: &str, mut cwd: PathBuf, depth: usize) -> bool {
        if depth >= 12 {
            return true;
        }
        if self.unknown
            && classify::path_words_in(shell, text)
                .iter()
                .any(|word| self.word(word, &cwd, false))
        {
            return true;
        }
        let parsed = classify::classify(text);
        let mut unknown = self.unknown;
        if let classify::Classification::Parsed {
            simple_commands, ..
        } = &parsed
        {
            for command in simple_commands {
                let scan = Self { unknown, ..*self };
                let Some((program, args, directory)) = execution(
                    &command.normalized_program,
                    &command.args,
                    cwd.clone(),
                    |word, directory| scan.word(word, directory, false),
                ) else {
                    return true;
                };
                let mut local = directory;
                if scan.argv(program, args, text, &mut local, depth) {
                    return true;
                }
                // Only builtins alter the parent shell's directory.
                let (program, args) = parent_program(&command.normalized_program, &command.args);
                advance_directory(
                    &mut cwd,
                    &mut unknown,
                    program,
                    args,
                    text.contains(['(', ')']),
                    self.jobs,
                );
            }
        }
        let words = if matches!(parsed, classify::Classification::Parsed { .. }) {
            classify::redirect_targets(text)
        } else {
            classify::path_words_in(shell, text)
        };
        words
            .iter()
            .any(|word| Self { unknown, ..*self }.word(word, &cwd, false))
    }
    fn argv(
        &self,
        program: &str,
        args: &[String],
        raw: &str,
        cwd: &mut PathBuf,
        depth: usize,
    ) -> bool {
        if self.interactive && touches(cwd, self.credentials, true) {
            return true;
        }
        if program.chars().any(char::is_whitespace) {
            let nested = std::iter::once(program.to_owned())
                .chain(
                    args.iter()
                        .map(|arg| format!("'{}'", arg.replace('\'', "'\\''"))),
                )
                .collect::<Vec<_>>()
                .join(" ");
            return self.command(&nested, "sh", cwd.clone(), depth + 1);
        }
        if program == "git" {
            let mut at = 0;
            while at < args.len() && args[at].starts_with('-') {
                let target = if args[at] == "-C" {
                    at += 1;
                    args.get(at).map(String::as_str)
                } else {
                    args[at].strip_prefix("-C").filter(|s| !s.is_empty())
                };
                if let Some((dir, _)) =
                    target.and_then(|target| resolve_word(&Resolver::new(cwd.clone()), target))
                {
                    *cwd = dir;
                }
                if args.get(at).is_some_and(|arg| {
                    matches!(
                        arg.as_str(),
                        "-c" | "--git-dir" | "--work-tree" | "--namespace"
                    )
                }) {
                    at += 1;
                }
                at += 1;
            }
        }
        if program == "eval" {
            return self.command(&args.join(" "), "sh", cwd.clone(), depth + 1);
        }
        if matches!(program, "bash" | "sh" | "zsh" | "dash")
            && let Some(pair) = args.windows(2).find(|pair| {
                pair[0].starts_with('-') && !pair[0].starts_with("--") && pair[0].contains('c')
            })
        {
            return self.command(&pair[1], program, cwd.clone(), depth + 1);
        }
        if program == "secret-tool"
            || (matches!(program, "dbus-send" | "gdbus" | "busctl" | "qdbus")
                && args
                    .iter()
                    .any(|arg| arg.contains("org.freedesktop.secrets")))
        {
            return true;
        }
        if matches!(program, "python" | "python3" | "node" | "perl" | "ruby")
            && (args
                .windows(2)
                .any(|pair| matches!(pair[0].as_str(), "-c" | "-e") && self.script(&pair[1], cwd))
                || (raw.contains("<<") && self.script(raw, cwd)))
        {
            return true;
        }
        if program == "find" {
            // Predicates may name files too, and each -exec argv is a program.
            if args.iter().any(|word| self.word(word, cwd, false)) {
                return true;
            }
            let mut at = 0;
            while at < args.len() {
                if matches!(args[at].as_str(), "-exec" | "-execdir" | "-ok" | "-okdir") {
                    let start = at + 1;
                    at = start;
                    while at < args.len() && !matches!(args[at].as_str(), ";" | "+") {
                        at += 1;
                    }
                    let nested = args[start..at]
                        .iter()
                        .map(|word| format!("'{}'", word.replace('\'', "'\\''")))
                        .collect::<Vec<_>>()
                        .join(" ");
                    if self.command(&nested, "sh", cwd.clone(), depth + 1) {
                        return true;
                    }
                }
                at += 1;
            }
        }
        let roots = search_roots(program, args);
        let recursive = recursive_program(program, args)
            || roots
                .as_ref()
                .is_some_and(|roots| roots.uncertain || roots.recursive);
        if roots.as_ref().is_some_and(|roots| roots.implicit)
            && recursive
            && touches(cwd, self.credentials, true)
        {
            return true;
        }
        let words = roots.map_or_else(
            || args.iter().map(String::as_str).collect(),
            |roots| roots.paths,
        );
        if words.iter().any(|word| self.word(word, cwd, recursive)) {
            return true;
        }
        if matches!(program, "cd" | "pushd") {
            let target = args
                .iter()
                .find(|arg| !arg.starts_with('-'))
                .map(String::as_str)
                .unwrap_or("~");
            if let Some((dir, dynamic)) = resolve_word(&Resolver::new(cwd.clone()), target) {
                if (self.jobs && self.sensitive_directory(&dir))
                    || touches(&dir, self.credentials, dynamic)
                {
                    return true;
                }
                *cwd = dir;
            }
        }
        false
    }
    fn sensitive_directory(&self, path: &Path) -> bool {
        let home = code_config::user_home();
        self.credentials.iter().any(|dir| {
            path.starts_with(dir)
                || dir.parent().is_some_and(|data| {
                    data.starts_with(path)
                        && data.ancestors().take(3).any(|ancestor| ancestor == path)
                        && path != Path::new("/")
                        && home.as_deref() != Some(path)
                })
        })
    }
    fn word(&self, word: &str, cwd: &Path, recursive: bool) -> bool {
        if path_shape(word, self.data) {
            return true;
        }
        let expanded = expand_word(word);
        if self.unknown
            && !Path::new(&expanded).is_absolute()
            && (recursive
                || expanded.contains(['*', '?', '['])
                || Path::new(&expanded)
                    .components()
                    .any(|part| part.as_os_str() == "credentials")
                || self.credentials.iter().any(|dir| dir.ends_with(&expanded)))
        {
            return true;
        }
        resolve_word(&Resolver::new(cwd.to_owned()), word).is_some_and(|(path, dynamic)| {
            let full = if Path::new(&expanded).is_absolute() {
                PathBuf::from(&expanded)
            } else {
                cwd.join(&expanded)
            };
            let deep = expanded.contains("**")
                || expanded.starts_with('~')
                || self
                    .credentials
                    .iter()
                    .any(|dir| full.components().count() > dir.components().count());
            touches(&path, self.credentials, recursive || (dynamic && deep))
                || (self.unknown
                    && Path::new(&expanded).is_absolute()
                    && self
                        .credentials
                        .iter()
                        .any(|dir| dir.parent().is_some_and(|data| path.starts_with(data))))
        })
    }
    fn script(&self, text: &str, cwd: &Path) -> bool {
        let words = || {
            text.split(|c: char| {
                c.is_whitespace() || matches!(c, '\'' | '"' | '(' | ')' | ';' | ',' | '=')
            })
        };
        let changes_cwd = ["os.chdir", "process.chdir", "Dir.chdir", "chdir"]
            .iter()
            .any(|call| text.contains(call));
        sensitive_identifier(text)
            || (changes_cwd
                && words().any(|word| {
                    Path::new(word)
                        .components()
                        .any(|part| part.as_os_str() == "credentials")
                        || Path::new(word)
                            .file_name()
                            .is_some_and(|name| name == "wsmp.json")
                }))
            || path_shape(text, self.data)
            || text
                .split(|c: char| {
                    c.is_whitespace() || matches!(c, '\'' | '"' | '(' | ')' | ';' | ',' | '=')
                })
                .filter(|word| word.contains('/'))
                .any(|word| self.word(word, cwd, false))
    }
}
fn sensitive_identifier(text: &str) -> bool {
    let mut quote = None;
    let mut escaped = false;
    let mut word = String::new();
    for ch in text.chars().chain(std::iter::once(' ')) {
        if escaped {
            escaped = false;
            continue;
        }
        if ch == '\\' {
            escaped = true;
            continue;
        }
        if let Some(end) = quote {
            if ch == end {
                quote = None;
            }
            continue;
        }
        if ch.is_alphanumeric() || ch == '_' {
            word.push(ch);
            continue;
        }
        if matches!(word.as_str(), "secretstorage" | "keyring") {
            return true;
        }
        word.clear();
        if matches!(ch, '\'' | '"') {
            quote = Some(ch);
        }
    }
    false
}
fn basename(program: &str) -> &str {
    Path::new(program)
        .file_name()
        .and_then(|p| p.to_str())
        .unwrap_or(program)
}
/// Apply wrapper options before interpreting the wrapped command's operands.
fn execution<'a>(
    mut program: &'a str,
    mut args: &'a [String],
    mut cwd: PathBuf,
    mut inspect: impl FnMut(&str, &Path) -> bool,
) -> Option<(&'a str, &'a [String], PathBuf)> {
    'wrappers: loop {
        if program.chars().any(char::is_whitespace) {
            break;
        }
        program = basename(program);
        if !matches!(
            program,
            "env"
                | "command"
                | "exec"
                | "timeout"
                | "nice"
                | "nohup"
                | "stdbuf"
                | "xargs"
                | "sudo"
                | "doas"
                | "setsid"
                | "time"
                | "watch"
                | "flock"
                | "builtin"
        ) {
            break;
        }
        if program == "command" && args.iter().any(|arg| matches!(arg.as_str(), "-v" | "-V")) {
            break;
        }
        let original_cwd = cwd.clone();
        let mut at = 0;
        while let Some(arg) = args.get(at) {
            if arg == "--" {
                at += 1;
                break;
            }
            if (program == "env" && matches!(arg.as_str(), "-S" | "--split-string"))
                || (program == "env" && arg.starts_with("--split-string="))
            {
                if args[..at].iter().any(|arg| {
                    inspect(
                        arg.split_once('=').map_or(arg.as_str(), |(_, value)| value),
                        &original_cwd,
                    )
                }) {
                    return None;
                }
                if arg.contains('=') {
                    program = arg.split_once('=').unwrap().1;
                    args = &args[at + 1..];
                } else {
                    program = args.get(at + 1)?;
                    args = &args[at + 2..];
                }
                continue 'wrappers;
            }
            if ((program == "env" && arg == "-C") || (program == "sudo" && arg == "-D"))
                || (matches!(program, "env" | "sudo") && arg == "--chdir")
            {
                if let Some(dir) = args
                    .get(at + 1)
                    .and_then(|dir| resolve_word(&Resolver::new(cwd.clone()), dir))
                {
                    cwd = dir.0;
                }
                at += 2;
            } else if let Some(target) = arg
                .strip_prefix("--chdir=")
                .filter(|_| matches!(program, "env" | "sudo"))
                .or_else(|| {
                    arg.strip_prefix("-C")
                        .filter(|s| program == "env" && !s.is_empty())
                })
                .or_else(|| {
                    arg.strip_prefix("-D")
                        .filter(|s| program == "sudo" && !s.is_empty())
                })
            {
                if let Some(dir) = resolve_word(&Resolver::new(cwd.clone()), target) {
                    cwd = dir.0;
                }
                at += 1;
            } else if wrapper_value(program, arg) {
                at += 2;
            } else if arg.starts_with('-') || (program == "env" && arg.contains('=')) {
                at += 1;
            } else {
                break;
            }
        }
        if matches!(program, "timeout" | "flock") {
            at += 1;
        }
        if args[..at.min(args.len())].iter().any(|arg| {
            inspect(
                arg.split_once('=').map_or(arg.as_str(), |(_, value)| value),
                &original_cwd,
            )
        }) {
            return None;
        }
        let Some(next) = args.get(at) else {
            break;
        };
        if inspect(next, &cwd) {
            return None;
        }
        program = next;
        args = &args[at + 1..];
    }
    Some((program, args, cwd))
}

fn parent_program<'a>(mut program: &'a str, mut args: &'a [String]) -> (&'a str, &'a [String]) {
    while matches!(basename(program), "command" | "builtin") {
        let Some(next) = args.first() else {
            break;
        };
        if program == "command" && matches!(next.as_str(), "-v" | "-V") {
            break;
        }
        if next.starts_with('-') {
            args = &args[1..];
            continue;
        }
        program = next;
        args = &args[1..];
    }
    (basename(program), args)
}

/// Persist only shell builtins' directory changes between job inputs.
pub(crate) fn advance_job_cwd(cwd: &mut PathBuf, unknown: &mut bool, text: &str) {
    if text.contains(['(', ')'])
        && text
            .split(|c: char| c.is_whitespace() || matches!(c, '(' | ')' | '{' | '}' | ';'))
            .any(|word| matches!(word, "cd" | "pushd" | "popd"))
    {
        *unknown = true;
        return;
    }
    let classify::Classification::Parsed {
        simple_commands, ..
    } = classify::classify(text)
    else {
        if text
            .split_whitespace()
            .any(|word| matches!(word, "cd" | "pushd" | "popd"))
        {
            *unknown = true;
        }
        return;
    };
    for command in simple_commands {
        let (program, args) = parent_program(&command.normalized_program, &command.args);
        advance_directory(cwd, unknown, program, args, false, true);
    }
}
fn advance_directory(
    cwd: &mut PathBuf,
    unknown: &mut bool,
    program: &str,
    args: &[String],
    scoped: bool,
    require_existing: bool,
) {
    if !matches!(program, "cd" | "pushd" | "popd") {
        return;
    }
    let target = args
        .iter()
        .find(|arg| !arg.starts_with('-'))
        .map_or("~", String::as_str);
    let resolved = resolve_word(&Resolver::new(cwd.clone()), target);
    if program == "popd" || args.iter().any(|arg| arg == "-") || scoped {
        *unknown = true;
    } else if let Some((dir, false)) = resolved.filter(|(dir, _)| !require_existing || dir.is_dir())
    {
        let absolute = Path::new(&expand_word(target)).is_absolute();
        if !*unknown || absolute {
            *cwd = dir;
            *unknown = false;
        }
    } else {
        *unknown = true;
    }
}

fn wrapper_value(program: &str, option: &str) -> bool {
    match program {
        "env" => matches!(option, "-u" | "--unset"),
        "exec" => option == "-a",
        "timeout" => matches!(option, "-k" | "--kill-after" | "-s" | "--signal"),
        "nice" => matches!(option, "-n" | "--adjustment"),
        "stdbuf" => matches!(
            option,
            "-i" | "-o" | "-e" | "--input" | "--output" | "--error"
        ),
        "xargs" => matches!(
            option,
            "-a" | "--arg-file"
                | "-E"
                | "-I"
                | "-L"
                | "-n"
                | "--max-args"
                | "--max-lines"
                | "--max-chars"
                | "--process-slot-var"
                | "-P"
                | "--max-procs"
                | "-s"
                | "-d"
                | "--delimiter"
                | "-J"
                | "-R"
                | "-S"
        ),
        "sudo" => matches!(
            option,
            "-u" | "-g" | "-h" | "-p" | "-C" | "-D" | "--user" | "--group" | "--chdir"
        ),
        "doas" => matches!(option, "-u" | "-C"),
        "watch" => matches!(option, "-n" | "--interval"),
        "flock" => matches!(option, "-w" | "--wait" | "-E"),
        _ => false,
    }
}
fn path_shape(word: &str, data: &Path) -> bool {
    let text = word.replace(['\'', '"', ' ', '+'], "");
    let text = text
        .split('/')
        .filter(|part| !part.is_empty() && *part != ".")
        .collect::<Vec<_>>()
        .join("/");
    [
        Some("cockpit-code"),
        data.file_name().and_then(|p| p.to_str()),
    ]
    .into_iter()
    .flatten()
    .any(|name| {
        text.match_indices(&format!("{name}/credentials"))
            .any(|(at, _)| {
                (at == 0
                    || !text[..at]
                        .ends_with(|c: char| c.is_alphanumeric() || matches!(c, '_' | '-')))
                    && text[at + name.len() + "/credentials".len()..]
                        .chars()
                        .next()
                        .is_none_or(|c| !c.is_alphanumeric() && !matches!(c, '_' | '-'))
            })
    })
}
fn recursive_program(program: &str, args: &[String]) -> bool {
    match program {
        "cp" => args.iter().any(|arg| {
            matches!(arg.as_str(), "--recursive" | "--archive")
                || (arg.starts_with('-')
                    && !arg.starts_with("--")
                    && arg[1..].chars().all(|c| c.is_ascii_alphabetic())
                    && arg[1..].contains(['r', 'R', 'a']))
        }),
        "tar" | "zip" | "rsync" | "scp" | "find" | "rg" | "ag" | "ack" => true,
        _ => false,
    }
}
struct SearchRoots<'a> {
    paths: Vec<&'a str>,
    implicit: bool,
    uncertain: bool,
    recursive: bool,
}
#[derive(Clone, Copy, PartialEq)]
enum SearchOption {
    Flag,
    Value,
    Pattern,
    File,
    PatternFile,
    Unknown,
}
fn short_option(program: &str, flag: char) -> SearchOption {
    use SearchOption::*;
    if !matches!(program, "rg" | "grep") {
        return Unknown;
    }
    match flag {
        'e' => Pattern,
        'f' => PatternFile,
        'A' | 'B' | 'C' | 'm' => Value,
        'i' | 'n' | 'v' | 'w' | 'l' | 'c' | 'h' | 'H' | 'o' | 'q' | 's' => Flag,
        'g' | 't' | 'T' | 'r' | 'M' | 'j' | 'E' if program == "rg" => Value,
        'a' | 'b' | 'F' | 'P' | 'U' | 'z' if matches!(program, "rg" | "grep") => Flag,
        'N' | 'I' | 'S' | 'u' | 'L' if program == "rg" => Flag,
        'r' | 'R' | 'E' | 'G' | 'x' | 'L' | 'T' if program == "grep" => Flag,
        _ => Unknown,
    }
}
fn long_option(program: &str, name: &str) -> SearchOption {
    use SearchOption::*;
    if !matches!(program, "rg" | "grep") {
        return Unknown;
    }
    // grep's color argument is optional and accepted only after '='.
    if program == "grep" && matches!(name, "color" | "colour") {
        return Flag;
    }
    match name {
        "regexp" => Pattern,
        "file" => PatternFile,
        "ignore-file" | "exclude-from" => File,
        "glob" | "iglob" | "type" | "type-not" | "max-count" | "after-context"
        | "before-context" | "context" | "include" | "exclude" | "exclude-dir" | "encoding"
        | "max-depth" | "maxdepth" | "type-add" | "type-del" | "sort" | "sortr" | "color"
        | "colors" | "replace" | "threads" | "max-columns" => Value,
        "line-number"
        | "no-line-number"
        | "ignore-case"
        | "case-sensitive"
        | "smart-case"
        | "fixed-strings"
        | "word-regexp"
        | "line-regexp"
        | "invert-match"
        | "count"
        | "files-with-matches"
        | "files-without-match"
        | "hidden"
        | "no-ignore"
        | "multiline"
        | "recursive"
        | "dereference-recursive"
        | "text"
        | "quiet"
        | "no-messages"
        | "with-filename"
        | "no-filename"
        | "only-matching" => Flag,
        _ => Unknown,
    }
}
/// Parse a bounded known option vocabulary. Unknown arity keeps every operand
/// and the cwd in scope, so a newly supported utility option cannot hide a read.
fn search_roots<'a>(program: &str, args: &'a [String]) -> Option<SearchRoots<'a>> {
    if program == "find" {
        let paths: Vec<_> = args
            .iter()
            .skip_while(|arg| matches!(arg.as_str(), "-H" | "-L" | "-P"))
            .take_while(|arg| !arg.starts_with('-') && !matches!(arg.as_str(), "!" | "("))
            .map(String::as_str)
            .collect();
        return Some(SearchRoots {
            implicit: paths.is_empty(),
            paths,
            uncertain: false,
            recursive: true,
        });
    }
    if !matches!(program, "rg" | "grep" | "ag" | "ack") {
        return None;
    }
    let mut paths = Vec::new();
    let mut operands = Vec::new();
    let mut explicit_pattern = false;
    let mut recursive = false;
    let mut options = true;
    let mut args_iter = args.iter();
    while let Some(arg) = args_iter.next() {
        if options && arg == "--" {
            options = false;
            continue;
        }
        if !options || !arg.starts_with('-') || arg == "-" {
            operands.push(arg.as_str());
            continue;
        }
        // rg --files reads paths without a positional search pattern.
        if program == "rg" && arg == "--files" {
            explicit_pattern = true;
            continue;
        }
        let (kind, attached) = if let Some(long) = arg.strip_prefix("--") {
            let (name, value) = long
                .split_once('=')
                .map_or((long, None), |(n, v)| (n, Some(v)));
            recursive |= matches!(name, "recursive" | "dereference-recursive");
            (long_option(program, name), value)
        } else {
            let mut parsed = (SearchOption::Flag, None);
            for (at, flag) in arg[1..].char_indices() {
                let kind = short_option(program, flag);
                recursive |= program == "grep" && matches!(flag, 'r' | 'R');
                if kind != SearchOption::Flag {
                    let tail = &arg[1 + at + flag.len_utf8()..];
                    parsed = (kind, (!tail.is_empty()).then_some(tail));
                    break;
                }
            }
            parsed
        };
        if kind == SearchOption::Unknown {
            return Some(SearchRoots {
                paths: args
                    .iter()
                    .flat_map(|arg| {
                        std::iter::once(arg.as_str())
                            .chain(arg.split_once('=').map(|(_, value)| value))
                    })
                    .chain(attached)
                    .collect(),
                implicit: true,
                uncertain: true,
                recursive: true,
            });
        }
        if kind == SearchOption::Flag {
            continue;
        }
        explicit_pattern |= matches!(kind, SearchOption::Pattern | SearchOption::PatternFile);
        let value = attached.or_else(|| args_iter.next().map(String::as_str));
        if matches!(kind, SearchOption::File | SearchOption::PatternFile)
            && let Some(value) = value
        {
            paths.push(value);
        }
    }
    if !explicit_pattern && !operands.is_empty() {
        operands.remove(0);
    }
    let implicit = operands.is_empty();
    paths.extend(operands);
    Some(SearchRoots {
        paths,
        implicit,
        uncertain: false,
        recursive,
    })
}
fn expand_word(word: &str) -> String {
    let mut word = word.replace(['\'', '"'], "");
    if word.starts_with('~') {
        let (user, suffix) = word[1..]
            .split_once('/')
            .map_or((&word[1..], ""), |(user, rest)| (user, rest));
        let home = if user.is_empty() {
            code_config::user_home().and_then(|home| home.into_os_string().into_string().ok())
        } else {
            user_home(user)
        };
        if let Some(home) = home {
            word = format!("{home}/{suffix}");
        }
    }
    for name in ["COCKPIT_CODE_HOME", "XDG_DATA_HOME", "HOME"] {
        for form in [format!("${{{name}}}"), format!("${name}")] {
            if let Some(suffix) = word.strip_prefix(&form)
                && (suffix.is_empty() || suffix.starts_with('/'))
                && let Ok(value) = std::env::var(name)
            {
                word = format!("{value}{suffix}");
            }
        }
    }
    word
}
fn user_home(user: &str) -> Option<String> {
    #[cfg(unix)]
    {
        let user = std::ffi::CString::new(user).ok()?;
        let mut buffer = vec![0u8; 65536];
        let mut entry = std::mem::MaybeUninit::<libc::passwd>::uninit();
        let mut result = std::ptr::null_mut();
        // SAFETY: all pointers refer to writable live storage, and pw_dir is
        // copied before the backing buffer or passwd entry can be dropped.
        unsafe {
            if libc::getpwnam_r(
                user.as_ptr(),
                entry.as_mut_ptr(),
                buffer.as_mut_ptr().cast(),
                buffer.len(),
                &mut result,
            ) != 0
                || result.is_null()
            {
                return None;
            }
            let directory = (*result).pw_dir;
            if directory.is_null() {
                return None;
            }
            Some(
                std::ffi::CStr::from_ptr(directory)
                    .to_string_lossy()
                    .into_owned(),
            )
        }
    }
    #[cfg(not(unix))]
    {
        let _ = user;
        None
    }
}
fn resolve_word(resolver: &Resolver, word: &str) -> Option<(PathBuf, bool)> {
    let word = expand_word(word);
    let dynamic = word.contains(['*', '?', '[', '$', '`', '{', '}', '~']);
    let prefix = word
        .split(['*', '?', '[', '$', '`', '{', '}', '~'])
        .next()?;
    let prefix = if dynamic {
        prefix.rsplit_once('/').map_or(
            if word.starts_with('~') { "/" } else { "." },
            |(parent, _)| if parent.is_empty() { "/" } else { parent },
        )
    } else {
        prefix
    };
    if prefix.is_empty() {
        return None;
    }
    resolver
        .resolve_literal(prefix)
        .ok()
        .map(|path| (path, dynamic))
}
/// Inside the credentials directory, or (for a search) above it.
/// Symlinks are followed, so an alias of the data directory counts too.
fn touches(path: &Path, credentials: &[PathBuf], search: bool) -> bool {
    let resolved = crate::paths::existing(path).ok();
    std::iter::once(path)
        .chain(resolved.as_deref())
        .any(|path| {
            credentials
                .iter()
                .any(|dir| path.starts_with(dir) || (search && dir.starts_with(path)))
        })
}

/// [`credential_path`] for a path below one of `roots` by its names below
/// it, so a directory the roots lie in never makes all of them look like a
/// credential store; any other path whole.
pub(crate) fn credential_below(roots: &[PathBuf], path: &Path) -> bool {
    // Below the outermost root: a root may itself lie in a credential store.
    let below = roots
        .iter()
        .filter_map(|root| path.strip_prefix(root).ok())
        .max_by_key(|below| below.components().count());
    // A root inside a secret store (`~/.aws`) keeps it one; only the
    // profile-directory names are left to the project. A root that holds the
    // home directory holds the profiles themselves: no exception there.
    let home = code_config::user_home();
    let homes = home
        .iter()
        .flat_map(|home| [Some(home.clone()), crate::paths::existing(home).ok()]);
    let homes: Vec<PathBuf> = homes.flatten().collect();
    let holds_home = homes.iter().any(|home| {
        roots.iter().any(|root| {
            home.starts_with(root)
                || crate::paths::existing(root).is_ok_and(|root| home.starts_with(root))
        })
    });
    match below {
        Some(below) if !holds_home => {
            credential_names(below, false) || credential_names(path, false)
        }
        _ => credential_path(path),
    }
}
/// The one credential denylist: key stores, cloud and tool logins, keychains
/// and browser profiles. Paths in it are never static reads, and the safety
/// reviewer never reads them as files an action names.
pub(crate) fn credential_path(path: &Path) -> bool {
    credential_names(path, true)
}
/// [`credential_path`], with browser profile directory names counted only if
/// `profiles`: in a project those names are its own source directories.
fn credential_names(path: &Path, profiles: bool) -> bool {
    let parts = path
        .components()
        .map(|c| c.as_os_str().to_string_lossy().to_ascii_lowercase())
        .collect::<Vec<_>>();
    parts.iter().any(|p| {
        // Browser profile directories; in a project these names are its own
        // source directories. `credentials` (Cockpit Code's own tokens among
        // them), keychains and keyrings count wherever they are.
        let browser = [
            "firefox",
            "chromium",
            "chrome",
            "google-chrome",
            "bravesoftware",
            "microsoft edge",
            "microsoft-edge",
        ];
        (profiles && browser.contains(&p.as_str()))
            || [
                "keychains",
                "keyrings",
                "credentials",
                ".mozilla",
                ".ssh",
                ".aws",
                ".gnupg",
                ".kube",
                ".azure",
                ".password-store",
                ".netrc",
                "_netrc",
                ".git-credentials",
                ".pgpass",
                ".npmrc",
                ".pypirc",
                ".vault-token",
                ".credentials.json",
                "credentials.toml",
                "credentials.tfrc.json",
            ]
            .contains(&p.as_str())
            || p.starts_with(".credential-")
            || p.starts_with(".env")
            || [
                "id_rsa",
                "id_dsa",
                "id_ecdsa",
                "id_ed25519",
                "id_ecdsa_sk",
                "id_ed25519_sk",
            ]
            .contains(&p.as_str())
            || p.ends_with(".pem")
            || p.ends_with(".key")
            || p.ends_with(".p12")
            || p.ends_with(".pfx")
            || p.ends_with(".keychain")
            || p.ends_with(".keychain-db")
    }) || parts.windows(2).any(|p| {
        matches!(
            (p[0].as_str(), p[1].as_str()),
            (
                ".config",
                "gh" | "gcloud" | "hub" | "op" | "doctl" | "github-copilot"
            ) | (".codex" | "opencode", "auth.json")
                | (".gemini", "oauth_creds.json")
                | (".grok", "user-settings.json")
                | (".docker", "config.json")
                | (
                    "application support",
                    "google" | "firefox" | "bravesoftware"
                )
                | ("library", "cookies")
        )
    })
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::schema::ToolCall;
    use serde_json::json;

    #[test]
    fn wsmp_job_cwd_resolves_each_input_and_ignores_command_local_directories() {
        if std::env::var_os("WSMP_JOB_CWD_CHILD").is_none() {
            let home = tempfile::tempdir().unwrap();
            // macOS temp dirs live under /var, a symlink to /private/var.
            let home = home.path().canonicalize().unwrap();
            let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "permissions::credential_stores::tests::wsmp_job_cwd_resolves_each_input_and_ignores_command_local_directories", "--nocapture"])
            .env("WSMP_JOB_CWD_CHILD", "1").env("HOME", &home)
            .output().unwrap();
            let output = String::from_utf8_lossy(&status.stdout);
            // The child must really run this test (a stale path runs none).
            assert!(
                status.status.success() && output.contains("1 passed"),
                "{output}"
            );
            return;
        }
        let root = PathBuf::from(std::env::var_os("HOME").unwrap())
            .canonicalize()
            .unwrap();
        let data = root.join(".local/share/cockpit-code");
        std::fs::create_dir_all(data.join("credentials")).unwrap();
        let mut cwd = root.join("project");
        std::fs::create_dir(&cwd).unwrap();
        let mut unknown = false;
        advance_job_cwd(&mut cwd, &mut unknown, "cd ~");
        assert_eq!(cwd, PathBuf::from(std::env::var_os("HOME").unwrap()));
        assert!(!unknown);
        assert_eq!(cwd, root);
        let operation = |text: &str| {
            PreparedOperation::metadata(
                ToolCall {
                    id: "cwd".into(),
                    name: "jobs".into(),
                    complete: true,
                    arguments: json!({"action":"input", "chars":text}),
                },
                root.clone(),
                None,
            )
        };
        for text in [
            "cd .local/share/cockpit-code && grep -r refresh .",
            "cd .local/share/cockpit-code && cat */wsmp.json",
        ] {
            assert!(requires_approval_in_job(
                &operation(text),
                &data,
                Some((cwd.clone(), unknown, false))
            ));
        }
        advance_job_cwd(
            &mut cwd,
            &mut unknown,
            "builtin cd .local/share/cockpit-code",
        );
        assert_eq!(cwd, data);
        assert!(!unknown);
        assert!(requires_approval_in_job(
            &operation("cat */wsmp.json"),
            &data,
            Some((cwd.clone(), unknown, false))
        ));
        advance_job_cwd(&mut cwd, &mut unknown, &format!("cd {}", root.display()));
        for text in [
            "grep -C 3 pattern file",
            "command cd ${HOME}",
            "builtin cd $HOME",
            "git -C /tmp status",
            "env -C /tmp pwd",
            "sudo -D /tmp pwd",
        ] {
            advance_job_cwd(&mut cwd, &mut unknown, text);
            assert_eq!(cwd, root);
            assert!(!unknown);
        }
        assert!(!requires_approval_in_job(
            &operation("cat config/credentials/*.yml.enc"),
            &data,
            Some((cwd.clone(), unknown, false))
        ));
        assert!(requires_approval_in_job(
            &operation("popd; cat */wsmp.json"),
            &data,
            Some((cwd.clone(), false, false))
        ));
        for text in [
            "cd $somewhere",
            "cd -",
            "popd",
            "(cd /tmp)",
            "f() { cd /tmp; }",
        ] {
            advance_job_cwd(&mut cwd, &mut unknown, text);
            assert!(unknown, "{text}");
            assert!(requires_approval_in_job(
                &operation("grep -r refresh ."),
                &data,
                Some((cwd.clone(), unknown, false))
            ));
            advance_job_cwd(&mut cwd, &mut unknown, &format!("cd {}", root.display()));
            assert!(!unknown);
        }
    }
}
