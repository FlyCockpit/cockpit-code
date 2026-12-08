//! What a command runs or feeds in, read from its words: the one command that
//! names files, and nothing before or beside it that could change them.
use super::{classify, programs};
use std::collections::BTreeSet;

/// What [`scan`] finds.
pub(super) struct Scanned {
    pub words: Vec<String>,
    /// The expanded targets of the redirects that may write.
    pub outputs: Vec<String>,
    /// The word naming the shell that runs the named script or input.
    pub shell: Option<String>,
    /// The script operand of that shell.
    pub script: Option<String>,
    /// The word naming a program run by its path, whose first line may name
    /// the shell it runs in.
    pub executable: Option<String>,
    /// Whether the named script is read into the command's own shell
    /// (`source`, `.`).
    pub sourced: bool,
}

/// The expanded words naming the files `command` runs or feeds in (the
/// script of a shell or of `source`, a program run by path, a file operand of
/// curl or gh and a `<` redirect target), and the expanded targets of the
/// redirects that may write. None when the command does not parse, may change
/// a variable or its directory, has a word that does not expand to one static
/// value, or runs anything besides one command that names files and programs
/// known to write and run nothing: anything else may change a named file
/// before it is used.
pub(super) fn scan(shell: &str, command: &str, env: classify::Env<'_>) -> Option<Scanned> {
    if may_assign(command) {
        return None;
    }
    let inputs = classify::inputs_in(shell, command)?;
    let bash = shell == "bash";
    // The shell sets these itself; the environment does not know them.
    let env = |name: &str| (!shell_managed(name)).then(|| env(name)).flatten();
    let expand = |word: &str| classify::expand_word(word, Some(&env));
    let mut words = Vec::new();
    let mut shell = None;
    let mut executable = None;
    let mut script = None;
    let mut sourced = false;
    let mut naming = None;
    for (index, command) in inputs.commands.iter().enumerate() {
        let program = expand(&command.program)?;
        let args = command
            .raw_args
            .iter()
            .map(|word| expand(word))
            .collect::<Option<Vec<_>>>()?;
        let name = program.rsplit('/').next().unwrap_or(&program);
        let mut found = Vec::new();
        let mut reads_input = false;
        // `source` is bash's; sh and dash look it up in PATH.
        if program == "." || (program == "source" && bash) {
            sourced = true;
            // One `--` ends its options; any other option fails closed. A
            // name without a slash is looked up in PATH.
            let operand = match args.first().map(String::as_str) {
                Some("--") => args.get(1),
                Some(arg) if arg.starts_with('-') => return None,
                _ => args.first(),
            };
            found.extend(operand.filter(|a| a.contains('/')).cloned());
        } else if programs::SHELLS.contains(&name) {
            shell = Some(program.clone());
            script = programs::shell_script(&args).cloned();
            found.extend(script.clone());
            // Without operands it runs what its input feeds in.
            reads_input = args.is_empty();
        } else {
            if program.contains('/') {
                found.push(program.clone());
                executable = Some(program.clone());
            }
            match name {
                "curl" => found.extend(curl_files(&args)?),
                "gh" => found.extend(gh_files(&args)?),
                _ => {}
            }
        }
        if !found.is_empty() || reads_input {
            if naming.replace(index).is_some() {
                return None;
            }
            words.extend(found);
        } else if program.contains('/') || !harmless(name, command, &args) {
            return None;
        }
    }
    // Everything that names files is in one pipeline, and nothing runs before
    // it: that would have time to change them.
    let naming: BTreeSet<usize> = naming
        .map(|index| inputs.pipelines[index])
        .into_iter()
        .chain(inputs.redirect_pipelines.iter().copied())
        .collect();
    if naming.len() > 1
        || naming
            .first()
            .is_some_and(|first| inputs.pipelines.iter().any(|p| p < first))
    {
        return None;
    }
    for word in &inputs.redirects {
        words.push(expand(word)?);
    }
    let outputs = inputs
        .outputs
        .iter()
        .map(|word| expand(word))
        .collect::<Option<Vec<_>>>()?;
    words.retain(|word| !word.is_empty());
    Some(Scanned {
        words,
        outputs,
        shell,
        script,
        executable,
        sourced,
    })
}

/// Whether `command` is a single simple command of words that bash, sh and
/// zsh all read alike: no operators, redirects, globs, history or comments.
pub(crate) fn plain_for_any_shell(command: &str) -> bool {
    !command.contains([
        '<', '>', '|', '&', ';', '(', ')', '`', '*', '?', '[', ']', '^', '#', '!', '\\', '\n', '%',
        '=',
    ])
}

/// Programs that run nothing and write no file whatever their operands, when
/// no option can make them: the only ones beside the command that names files.
fn harmless(name: &str, command: &classify::SimpleCommandInfo, args: &[String]) -> bool {
    const PROGRAMS: &[&str] = &[
        "cat",
        "head",
        "tail",
        "wc",
        "grep",
        "egrep",
        "fgrep",
        "rg",
        "ls",
        "pwd",
        "echo",
        "printf",
        "true",
        "false",
        ":",
        "date",
        "tr",
        "cut",
        "jq",
        "nl",
        "column",
        "md5sum",
        "sha1sum",
        "sha256sum",
        "shasum",
        "diff",
        "cmp",
        "stat",
        "basename",
        "dirname",
        "realpath",
        "readlink",
        "uname",
        "whoami",
        "id",
    ];
    PROGRAMS.contains(&name)
        && !command.wrapper
        && !command.execution_bearing_option
        && command.risk.tier == classify::RiskTier::Ordinary
        && !(name == "printf" && args.iter().any(|a| a.starts_with("-v")))
        && !(name == "rg" && args.iter().any(|a| a.starts_with("--pre")))
}

/// Syntax that may assign a variable inside a word or a test: arithmetic
/// (`$((HOME=0))`, `((…))`, `$[…]`), `[[ … ]]` and `${…}` other than a bare
/// name.
fn may_assign(command: &str) -> bool {
    ["((", "$[", "[["].iter().any(|s| command.contains(s))
        || command.match_indices("${").any(|(index, _)| {
            let rest = &command[index + 2..];
            let name = rest
                .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
                .unwrap_or(rest.len());
            name == 0 || !rest[name..].starts_with('}')
        })
}

/// Variables a shell sets for itself, whatever its environment holds.
fn shell_managed(name: &str) -> bool {
    [
        "PWD",
        "OLDPWD",
        "SHLVL",
        "_",
        "IFS",
        "OPTIND",
        "OPTARG",
        "PPID",
        "RANDOM",
        "SRANDOM",
        "LINENO",
        "SECONDS",
        "EPOCHSECONDS",
        "EPOCHREALTIME",
        "UID",
        "EUID",
        "GROUPS",
        "HOSTNAME",
        "HOSTTYPE",
        "MACHTYPE",
        "OSTYPE",
        "PIPESTATUS",
        "FUNCNAME",
        "COLUMNS",
        "LINES",
        "PS1",
        "PS2",
        "PS3",
        "PS4",
        "ENV",
        "CDPATH",
        "REPLY",
        "SHELLOPTS",
        "OPTERR",
        "MAILCHECK",
        "DIRSTACK",
        "COPROC",
    ]
    .contains(&name)
        || ["BASH", "COMP_", "READLINE_", "HIST"]
            .iter()
            .any(|prefix| name.starts_with(prefix))
}

/// How a program's options are read: every one is known, or nothing is.
struct Options {
    /// Short letters without a value.
    flags: &'static str,
    /// Short letters whose value is the rest of the word or the next word.
    values: &'static str,
    /// Long options without a value.
    long_flags: &'static [&'static str],
    /// Long options with a value, after `=` or as the next word.
    long_values: &'static [&'static str],
}

impl Options {
    /// Each option of `args` that takes a value, with that value. None for
    /// any option not known: whether it takes a value, or reads a file, is
    /// not known.
    fn values<'a>(&self, args: &'a [String]) -> Option<Vec<(String, &'a str)>> {
        let mut found = vec![];
        let mut words = args.iter();
        while let Some(arg) = words.next() {
            if arg == "--" {
                break;
            }
            if let Some(long) = arg.strip_prefix("--") {
                let (name, value) = long.split_once('=').unzip();
                let name = format!("--{}", name.unwrap_or(long));
                if self.long_values.contains(&name.as_str()) {
                    let value = value.or_else(|| words.next().map(String::as_str))?;
                    found.push((name, value));
                } else if value.is_some() || !self.long_flags.contains(&name.as_str()) {
                    return None;
                }
            } else if let Some(cluster) = arg.strip_prefix('-').filter(|c| !c.is_empty()) {
                for (index, letter) in cluster.char_indices() {
                    if self.values.contains(letter) {
                        let rest = &cluster[index + letter.len_utf8()..];
                        let value = if rest.is_empty() {
                            words.next().map(String::as_str)?
                        } else {
                            rest
                        };
                        found.push((format!("-{letter}"), value));
                        break;
                    }
                    if !self.flags.contains(letter) {
                        return None;
                    }
                }
            }
        }
        Some(found)
    }
}

/// The files curl reads: `@file` data and headers, form part files, uploads
/// and config files. None for any option not known, or a value that may name
/// more than one file.
fn curl_files(args: &[String]) -> Option<Vec<String>> {
    const CURL: Options = Options {
        // No option that makes it write a local file (`-o`, `-O`, `-J`, `-D`,
        // `-c`) or read options from one (`-K`): a later transfer of the same
        // command could upload what an earlier one wrote over a named file.
        flags: "sSfLkivIG012346gjlnNqRZ#",
        values: "dFHTAemuXrxyYzCtPQU",
        long_flags: &[
            "--silent",
            "--show-error",
            "--fail",
            "--fail-with-body",
            "--location",
            "--insecure",
            "--compressed",
            "--verbose",
            "--include",
            "--head",
            "--globoff",
            "--no-progress-meter",
            "--http1.1",
            "--http2",
            "--get",
        ],
        long_values: &[
            "--data",
            "--data-ascii",
            "--data-binary",
            "--data-urlencode",
            "--json",
            "--form",
            "--header",
            "--upload-file",
            "--user-agent",
            "--referer",
            "--max-time",
            "--connect-timeout",
            "--user",
            "--request",
            "--retry",
            "--max-redirs",
        ],
    };
    // A `file:` URL is a local file a transfer may write, and a URL glob
    // (`{file,x}:`, `[f-f]ile:`) may make one.
    if args.iter().any(|arg| {
        arg.contains(['{', '}', '[', ']'])
            || arg
                .get(..5)
                .is_some_and(|scheme| scheme.eq_ignore_ascii_case("file:"))
    }) {
        return None;
    }
    let mut files = vec![];
    for (option, value) in CURL.values(args)? {
        let file = match option.as_str() {
            "-d" | "--data" | "--data-ascii" | "--data-binary" | "--json" | "-H" | "--header" => {
                value.strip_prefix('@')
            }
            // `@file` or `name@file` only without any `=`: with one it is
            // `name=content`.
            "--data-urlencode" if value.contains('=') => None,
            "--data-urlencode" => value.split_once('@').map(|(_, file)| file),
            // `name=@file;type=…` or `name=<file`: the name ends at the first
            // `=`. curl strips quotes from it, splits `@a,b` into two files
            // and reads `headers=@file` after a `;`.
            "-F" | "--form" => {
                let (_, part) = value.split_once('=')?;
                let Some(rest) = part.strip_prefix(['@', '<']) else {
                    continue;
                };
                let (file, params) = rest.split_once(';').unwrap_or((rest, ""));
                // curl also trims the spaces around it.
                if file.contains([',', '"']) || file.trim() != file || params.contains(['@', '<']) {
                    return None;
                }
                Some(file)
            }
            // A glob (`{a,b}`, `[1-2]`) is not one file.
            "-T" | "--upload-file" if value.contains(['{', '}', '[', ']']) => return None,
            "-T" | "--upload-file" => Some(value),
            _ => None,
        };
        // `@-` is stdin.
        files.extend(file.filter(|f| *f != "-").map(str::to_owned));
    }
    Some(files)
}

/// The files `gh api` reads: fields `key=@file` and `--input`. None for any
/// other subcommand (they read files their own ways) or option not known.
fn gh_files(args: &[String]) -> Option<Vec<String>> {
    const GH_API: Options = Options {
        flags: "i",
        values: "FfHXqt",
        long_flags: &["--paginate", "--silent", "--include", "--verbose"],
        long_values: &[
            "--field",
            "--raw-field",
            "--input",
            "--header",
            "--method",
            "--jq",
            "--template",
        ],
    };
    if args.first().is_none_or(|a| a != "api") {
        return None;
    }
    let mut files = vec![];
    for (option, value) in GH_API.values(&args[1..])? {
        let file = match option.as_str() {
            // The key ends at the first `=`.
            "-F" | "--field" => value.split_once('=').and_then(|(_, v)| v.strip_prefix('@')),
            "--input" => Some(value),
            _ => None,
        };
        files.extend(file.filter(|f| *f != "-").map(str::to_owned));
    }
    Some(files)
}
