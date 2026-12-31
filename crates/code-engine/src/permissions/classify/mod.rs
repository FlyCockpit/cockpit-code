//! Deterministic shell-command classifier.
//!
//! Parses a proposed shell-command string into a real bash-grammar AST
//! (`brush-parser`) — **not** a substring scan — and decomposes it into
//! the set of *simple commands* it would actually run, with executable
//! identities, wrapper flags and risk metadata for permission decisions.
//!
//! ## Why a parser, not a scan
//!
//! `echo "a && b"` is **one** simple command — the `&&` lives inside a
//! quoted word, not between two commands. A substring scan for `&&`
//! would wrongly split it; the AST keeps the quoted `&&` as part of a
//! single [`brush_parser::ast::Word`] value (raw text, quotes included),
//! so it never reads as a separator. Same for `|`, `;`, `()`, `$(...)`
//! inside quotes. [`classify_in`] reads a command with the grammar of the
//! shell that runs it — classification matches execution — and a shell
//! whose grammar the parser does not know is never classified.
//!
//! ## The fundamental limit (documented on purpose)
//!
//! Static analysis bounds **syntax, not behavior**. A wrapper like
//! `bash -c "<script>"`, `eval "$x"`, or `xargs rm` carries a *dynamic*
//! command string the grammar cannot inspect — the inner program is data
//! at parse time. The classifier flags these as wrappers so permission
//! decisions can account for the behavior hidden by the command string. This is the same reason
//! command-substitution `$(...)` and process-substitution force a prompt:
//! the substituted program isn't statically knowable.

use std::io::Cursor;

use brush_parser::ast::{
    self, Command, CommandPrefixOrSuffixItem, CompoundCommand, IoFileRedirectTarget, IoRedirect,
    Pipeline, SimpleCommand, SourceLocation,
};
use brush_parser::{Parser, ParserOptions};

mod words;
#[cfg(unix)]
pub(crate) use words::{Env, expand_word};
use words::{literal_prefix, normalize_literal_word};

/// Commands whose first argument is itself an arbitrary program or
/// command string the parser cannot inspect. Flagged so the store
/// refuses to persist grants for them: they re-prompt every run.
///
/// `argv[0]` match only. `sudo`/`env`/`timeout`/`nice` are *prefix*
/// wrappers — they run whatever command follows with altered
/// privilege/environment/limits, so a grant for the wrapper would
/// silently cover anything chained behind it.
const WRAPPER_COMMANDS: &[&str] = &[
    "bash",
    "sh",
    "zsh",
    "dash",
    "ksh",
    "ash",
    "mksh",
    "yash",
    "posh",
    "csh",
    "tcsh",
    "rc",
    "elvish",
    "nu",
    "xonsh",
    "fish", // `-c "<script>"`
    "gdb",
    "lldb", // debuggers run a program and their own command scripts
    "eval",
    "source",
    ".", // evaluate a dynamic string / file
    "command",
    "exec",
    "builtin", // shell builtins that dispatch or alter another command
    "xargs",   // build + run a command from stdin
    "find",    // `-exec` runs an arbitrary command per match
    "ssh",     // runs a remote command string
    "sudo",
    "doas", // privilege escalation prefix
    "env",  // sets env then execs an arbitrary command
    "timeout",
    "nice",
    "nohup",
    "stdbuf",
    "setsid", // exec-prefix wrappers
    "time",
    "flock",
    "run-parts", // wrappers whose operands select commands/scripts
    "watch",     // re-runs an arbitrary command on an interval
    "pwsh",
    "powershell", // shells with `-Command`
    "strace",
    "ltrace", // trace a command they run
    "tmux",
    "screen",
    "script", // run a command inside a terminal session
    "su",
    "runuser",
    "nsenter",
    "systemd-run", // run a command as another user or in another context
    "ionice",
    "taskset",
    "chrt",
    "parallel", // exec-prefix wrappers
    "coproc",
    "select",
    "function", // bash keywords that introduce another command
    "compgen",
    "complete",
    "bind",
    "enable",
    "mapfile",
    "readarray",
    "trap", // shell builtins that run or load code named in an operand
    "let",
    "declare",
    "typeset",
    "local",
    "shopt", // bash builtins that evaluate operands or change the grammar
];

/// Commands that execute under a changed root/namespace or multiplex
/// applet dispatch. They are once-only even when the executable word is
/// static because a broad grant hides privileged execution context.
const PRIVILEGED_NON_PERSISTABLE_COMMANDS: &[&str] = &["chroot", "unshare", "busybox"];

/// One simple command extracted from a (possibly compound) command
/// string, with everything the approval store needs to decide it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SimpleCommandInfo {
    /// `argv[0]` — the program token, verbatim for UI/display (`git`, `"rm"`).
    pub program: String,
    /// Static executable identity after quote/escape reduction, used for
    /// permission decisions instead of raw shell syntax.
    pub normalized_program: String,
    /// First subcommand token, if any (`pr` for `gh pr create`). `None`
    /// for no-subcommand commands (`ls`, `./script`).
    pub subcommand: Option<String>,
    /// Suffix argv words after `argv[0]`, in source order, as the shell
    /// passes them: quotes and escapes removed (`''--pre=sh` is `--pre=sh`).
    /// Every consumer (risk, flags, static read-only, path checks, grant
    /// keys) reads these, so no check can see a different word than the
    /// program does. A word whose value is not static (expansion, glob,
    /// tilde) keeps its source text and sets `dynamic_args`.
    pub args: Vec<String>,
    /// The same suffix words verbatim, as the source spells them: what
    /// [`expand_word`] reads with the environment the command runs with.
    pub raw_args: Vec<String>,
    /// Whether any suffix word's value depends on expansion, so `args` is
    /// not the exact argv. Such commands are never static read-only and get
    /// no grant key.
    pub dynamic_args: bool,
    /// Whether this command is a wrapper/eval that hides behavior the
    /// parser can't inspect. Wrappers are never persistable.
    pub wrapper: bool,
    /// Whether an option value can name executable behavior. These commands
    /// require review even when the executable name is recognized.
    pub execution_bearing_option: bool,
    /// Structured risk/effect metadata used by the approval policy and
    /// prompt. This is conservative static analysis: only literal operands
    /// become affected paths; dynamic/globbed operands become risk reasons.
    pub risk: RiskMetadata,
    /// Char range `[start, end)` (0-based, end-exclusive) of this simple
    /// command within the original command string, from `brush-parser`'s
    /// AST source spans. Used by the approval dialog to highlight the
    /// constituent this prompt decides inside the full verbatim command.
    /// `None` when the parser did not place this command (no span info on
    /// the node — e.g. a degenerate construct); the dialog then falls back
    /// to a step indicator without an inline highlight.
    pub span: Option<CharSpan>,
}

/// A 0-based, end-exclusive **char** range into the original command
/// string, converted from `brush-parser`'s UTF-8 `byte_offset` spans so
/// multi-byte input slices correctly.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CharSpan {
    pub start: usize,
    pub end: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct RiskMetadata {
    pub tier: RiskTier,
    pub reasons: Vec<String>,
    pub affected_paths: Vec<String>,
    pub native_tool_hints: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Default)]
pub enum RiskTier {
    #[default]
    Ordinary,
    Mutating,
    Destructive,
    Privileged,
    Dynamic,
}

impl RiskTier {
    pub fn as_str(self) -> &'static str {
        match self {
            RiskTier::Ordinary => "ordinary",
            RiskTier::Mutating => "mutating",
            RiskTier::Destructive => "destructive",
            RiskTier::Privileged => "privileged",
            RiskTier::Dynamic => "dynamic",
        }
    }
}

/// Outcome of classifying a command string.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Classification {
    /// Parsed into one or more simple commands. `simple_commands` lists
    /// each, in source order. A string that decomposes to a single
    /// element was a single simple command; more than one means it was
    /// compound (`&&`, `|`, `;`, subshell, …) and every constituent must
    /// be granted independently.
    Parsed {
        simple_commands: Vec<SimpleCommandInfo>,
        /// True if the source was compound (chained/piped/grouped/
        /// backgrounded/redirected/substituted/assignment-prefixed) rather than one bare
        /// simple command. Surfaced for callers that want to message it.
        compound: bool,
    },
    /// Valid shell grammar that executes effects the decomposer cannot
    /// attribute to any runnable simple command, so the old
    /// "no simple command ⇒ nothing happens" reading would be wrong:
    /// a redirect-only line (`>important-file`) opens or truncates a
    /// file, an assignment-only line (`PATH=/evil/bin`,
    /// `PROMPT_COMMAND=…`, `FOO=bar`) mutates interactive-shell state
    /// even without substitution, an assignment carrying command
    /// substitution (`EVIL=$(curl … | sh)`) runs the substituted
    /// pipeline, and other commandless structure (`{ >out; }`, `coproc`,
    /// function definitions) keeps command-shaped syntax out of prose.
    /// Nothing here can ever be auto-run: approval consumers treat it
    /// exactly like [`Classification::Unparseable`] — deny/prompt, never
    /// grant.
    EffectsOnly,
    /// Empty, whitespace-only, or comment-only input — nothing to run,
    /// treated as not-granted by the store (never silently auto-allowed).
    /// Assignments are not empty: they mutate shell state.
    Empty,
    /// The string could not be parsed as a shell program. Treated as
    /// not-granted; the caller surfaces the error and prompts.
    Unparseable(String),
}

impl Classification {
    /// The simple commands, or an empty slice for
    /// `EffectsOnly`/`Empty`/`Unparseable`.
    pub fn simple_commands(&self) -> &[SimpleCommandInfo] {
        match self {
            Classification::Parsed {
                simple_commands, ..
            } => simple_commands,
            _ => &[],
        }
    }
}

/// Classify a proposed shell-command string. Pure and synchronous —
/// the standalone-testable core of the subsystem.
pub fn classify(command: &str) -> Classification {
    analyze(command, true).classification
}

/// [`classify`] for the shell that runs `command`. Fails closed: bash
/// commands must mean the same in the POSIX and the bash grammar, and
/// commands for any other shell than sh and dash are never parsed.
pub fn classify_in(shell: &str, command: &str) -> Classification {
    if cfg!(windows) {
        return Classification::Unparseable(format!(
            "not analyzed as a {shell} command on Windows"
        ));
    }
    let posix = classify(command);
    match shell {
        "sh" | "dash" => posix,
        "bash" if analyze(command, false).classification == posix => posix,
        _ => Classification::Unparseable(format!("not analyzed as a {shell} command")),
    }
}

/// A word and the paths it can carry inside it: the value after the first
/// `=` (`--output=/x`, `of=/x`) and, for a short-option cluster, every
/// possible attached value (`-ro/x` may be `-r -o /x`).
pub(super) fn path_candidates(word: &str) -> impl Iterator<Item = &str> {
    let value = word.split_once('=').map(|(_, value)| value);
    let cluster = word
        .strip_prefix('-')
        .filter(|rest| !rest.starts_with('-'))
        .unwrap_or("");
    let attached = cluster
        .char_indices()
        .skip(1)
        .map(move |(index, _)| &cluster[index..]);
    std::iter::once(word).chain(value).chain(attached)
}

/// [`path_words`] for the shell that runs `command`. Where the POSIX grammar
/// may not read the words that shell does, text the parser missed counts too.
pub fn path_words_in(shell: &str, command: &str) -> Vec<String> {
    let mut words = path_words(command);
    if !matches!(shell, "sh" | "dash" | "") {
        words.extend(analyze(command, false).path_words);
        words.extend(loose_words(command));
    }
    words
}

/// `command` without its quotes, with backslashes dropped and decoded: how a
/// shell may join quoted text anywhere, also inside nested substitutions.
pub fn unquoted_texts(command: &str) -> [String; 2] {
    let bare = command.replace("$'", "").replace(['\'', '"'], "");
    let dropped = bare.replace("\\\n", "").replace('\\', "");
    let mut decoded = LooseLexer::default();
    decoded.read(&bare, true, false);
    [dropped, decoded.text()]
}

/// The words of `command` by quoting rules alone, over-approximated: with its
/// quotes and without them, and with plain backslashes dropped or decoded (fish).
fn loose_words(command: &str) -> Vec<String> {
    let bare = command.replace("$'", "").replace(['\'', '"'], "");
    let mut words = Vec::new();
    for text in [command, bare.as_str()] {
        for decode_plain in [false, true] {
            let mut lexer = LooseLexer::default();
            lexer.read(text, decode_plain, true);
            words.extend(lexer.into_words());
        }
    }
    words
}

#[derive(Default)]
struct LooseLexer {
    words: Vec<String>,
    word: Vec<u8>,
    /// Where the word's first NUL was: what a C string of it keeps.
    cut: Option<usize>,
}

impl LooseLexer {
    fn read(&mut self, command: &str, decode_plain: bool, split: bool) {
        let mut quote = None;
        // Bash drops the rest of a `$'...'` segment after a NUL.
        let mut dropping = false;
        let mut ansi = false;
        let mut chars = command.chars().peekable();
        while let Some(c) = chars.next() {
            match (quote, c) {
                (None, '$') if chars.next_if_eq(&'\'').is_some() => {
                    quote = Some('\'');
                    ansi = true;
                }
                (None, '\'' | '"') => quote = Some(c),
                (Some(q), _) if q == c => {
                    quote = None;
                    (ansi, dropping) = (false, false);
                }
                (Some('\''), '\\') if !ansi && !decode_plain => self.push(c),
                (_, '\\') if chars.next_if_eq(&'\n').is_some() => {}
                (_, '\\') if ansi || decode_plain => {
                    let decoded = decode_escape(&mut chars);
                    if decoded == [0] {
                        self.cut.get_or_insert(self.word.len());
                        dropping = ansi;
                    } else if !dropping {
                        self.word.extend(decoded);
                    }
                }
                (_, '\\') => chars.next().into_iter().for_each(|c| self.push(c)),
                (None, _) if split && is_separator(c) => self.flush(),
                _ if dropping => {}
                _ => self.push(c),
            }
        }
    }
    fn push(&mut self, c: char) {
        self.word
            .extend_from_slice(c.encode_utf8(&mut [0; 4]).as_bytes());
    }
    fn flush(&mut self) {
        if let Some(cut) = self.cut.take() {
            let start = String::from_utf8_lossy(&self.word[..cut]).into_owned();
            self.words.push(start);
        }
        let word = self.text();
        if !word.is_empty() {
            self.words.push(word);
        }
        self.word.clear();
    }
    fn into_words(mut self) -> Vec<String> {
        self.flush();
        self.words
    }
    fn text(&self) -> String {
        String::from_utf8_lossy(&self.word).into_owned()
    }
}

fn is_separator(c: char) -> bool {
    c.is_whitespace() || "`();|&<>=,{}$".contains(c)
}

/// The bytes of one escape after its backslash: `\xHH` (also `\x{HH}`) and octal
/// `\NNN` are single bytes, `\uHHHH` and `\UHHHHHHHH` characters, `\cX` a control
/// character; any other keeps its character.
fn decode_escape(chars: &mut std::iter::Peekable<std::str::Chars<'_>>) -> Vec<u8> {
    let Some(kind) = chars.peek().copied() else {
        return vec![];
    };
    let (radix, max) = match kind {
        'x' | 'X' => (16, 2),
        'u' => (16, 4),
        'U' => (16, 8),
        '0'..='7' => (8, 3),
        'c' => {
            chars.next();
            return chars.next().map(|c| c as u8 & 0x1f).into_iter().collect();
        }
        _ => {
            chars.next();
            return kind.to_string().into_bytes();
        }
    };
    if radix == 16 {
        chars.next();
    }
    let braced = radix == 16 && chars.next_if_eq(&'{').is_some();
    let mut value = 0_u32;
    for _ in 0..if braced { 8 } else { max } {
        let Some(digit) = chars.peek().and_then(|c| c.to_digit(radix)) else {
            break;
        };
        chars.next();
        value = (value << if radix == 16 { 4 } else { 3 }) | digit;
    }
    if braced {
        chars.next_if_eq(&'}');
    }
    match kind {
        'u' | 'U' => char::from_u32(value).map_or(vec![], |c| c.to_string().into_bytes()),
        _ => vec![value as u8],
    }
}

/// File targets of every redirect in `command`, including commandless
/// lines and substitution bodies, as the shell passes them (quotes and
/// escapes removed; a dynamic target keeps its source text). Fd duplication
/// targets are included; they resolve to harmless names.
pub fn redirect_targets(command: &str) -> Vec<String> {
    analyze(command, true).redirect_targets
}

/// Every word that can name a path anywhere `command` runs: normalized argv
/// words of every simple command (including those inside substitutions in
/// prefix assignments, redirect words and expanding heredocs, even on
/// commandless lines), redirect targets, and for a dynamic word the literal
/// text before its first expansion and that prefix's directory.
pub fn path_words(command: &str) -> Vec<String> {
    analyze(command, true).path_words
}

#[cfg(test)]
thread_local! {
    /// How many commands and words this thread parsed: the work of an analysis.
    pub(super) static PARSED: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Parses the POSIX (`sh_mode`) or the bash grammar.
fn parse(command: &str, sh_mode: bool) -> Result<ast::Program, String> {
    #[cfg(test)]
    PARSED.set(PARSED.get() + 1);
    let opts = ParserOptions {
        sh_mode,
        ..ParserOptions::default()
    };
    Parser::new(Cursor::new(command.as_bytes().to_vec()), &opts)
        .parse_program()
        .map_err(|e| e.to_string())
}

/// Pipelines joined by `&&` and `||`; each pipeline is its simple commands.
#[derive(PartialEq)]
pub(crate) struct PlainList {
    pub pipelines: Vec<Vec<SimpleCommandInfo>>,
    /// Whether any of them follows `||`.
    pub has_or: bool,
}

/// The lists of a command with no other structure: pipelines joined by `&&`,
/// `||`, `;` or newlines, static words only, and no redirect except
/// `2>/dev/null` and `2>&1`. None for anything else: substitutions,
/// assignments, other redirects, `&`, groups, loops, functions, `!`. Like
/// [`classify_in`], None unless the shell that runs it is known to agree.
pub(crate) fn plain_lists_in(shell: &str, command: &str) -> Option<Vec<PlainList>> {
    if cfg!(windows) {
        return None;
    }
    let posix = plain_lists(command, true)?;
    match shell {
        "sh" | "dash" => Some(posix),
        "bash" if plain_lists(command, false)? == posix => Some(posix),
        _ => None,
    }
}

fn plain_lists(command_source: &str, sh_mode: bool) -> Option<Vec<PlainList>> {
    let mut lists = vec![];
    for list in &parse(command_source, sh_mode).ok()?.complete_commands {
        for ast::CompoundListItem(and_or, separator) in &list.0 {
            if !matches!(separator, ast::SeparatorOperator::Sequence) {
                return None;
            }
            let mut plain = PlainList {
                pipelines: vec![],
                has_or: false,
            };
            for (operator, pipeline) in and_or {
                plain.has_or |= matches!(operator, ast::PipelineOperator::Or);
                if pipeline.bang || pipeline.timed.is_some() {
                    return None;
                }
                let commands = pipeline.seq.iter().map(|command| match command {
                    Command::Simple(simple) => plain_simple(simple, command_source, sh_mode),
                    _ => None,
                });
                plain.pipelines.push(commands.collect::<Option<_>>()?);
            }
            lists.push(plain);
        }
    }
    (!lists.is_empty()).then_some(lists)
}

fn plain_simple(simple: &SimpleCommand, source: &str, sh_mode: bool) -> Option<SimpleCommandInfo> {
    let mut simple = simple.clone();
    if simple.prefix.as_ref().is_some_and(|p| !p.0.is_empty()) {
        return None;
    }
    if let Some(suffix) = &mut simple.suffix {
        suffix.0.retain(|item| {
            !matches!(
                item,
                CommandPrefixOrSuffixItem::IoRedirect(IoRedirect::File(Some(2), kind, target))
                    if matches!((kind, target),
                        (ast::IoFileRedirectKind::Write, IoFileRedirectTarget::Filename(word))
                            if word.value == "/dev/null")
                        || matches!((kind, target),
                            (ast::IoFileRedirectKind::DuplicateOutput, IoFileRedirectTarget::Duplicate(word))
                                if word.value == "1")
            )
        });
    }
    let mut acc = Decomposer {
        source,
        sh_mode,
        ..Decomposer::default()
    };
    acc.push_simple(&simple);
    acc.into_bare_command()
}

struct Analysis {
    classification: Classification,
    redirect_targets: Vec<String>,
    path_words: Vec<String>,
    input_redirects: Vec<String>,
    output_redirects: Vec<String>,
    #[cfg(unix)]
    pipelines: Vec<usize>,
    #[cfg(unix)]
    input_pipelines: Vec<usize>,
    #[cfg(unix)]
    state_change: bool,
}

fn analyze(command: &str, sh_mode: bool) -> Analysis {
    let done = |classification| Analysis {
        classification,
        redirect_targets: vec![],
        path_words: vec![],
        input_redirects: vec![],
        output_redirects: vec![],
        #[cfg(unix)]
        pipelines: vec![],
        #[cfg(unix)]
        input_pipelines: vec![],
        #[cfg(unix)]
        state_change: false,
    };
    if command.trim().is_empty() {
        return done(Classification::Empty);
    }

    let program = match parse(command, sh_mode) {
        Ok(p) => p,
        Err(e) => return done(Classification::Unparseable(e)),
    };

    // A parse that yields no complete commands (e.g. only comments) has
    // nothing to run.
    if program.complete_commands.is_empty() {
        return done(Classification::Empty);
    }

    let mut acc = Decomposer {
        source: command,
        sh_mode,
        ..Decomposer::default()
    };
    for complete_command in &program.complete_commands {
        acc.walk_compound_list(complete_command);
    }
    let finish = |classification| Analysis {
        classification,
        redirect_targets: acc.redirect_targets.clone(),
        path_words: acc.path_words.clone(),
        input_redirects: acc.input_redirects.clone(),
        output_redirects: acc.output_redirects.clone(),
        #[cfg(unix)]
        pipelines: acc.pipelines.clone(),
        #[cfg(unix)]
        input_pipelines: acc.input_pipelines.clone(),
        #[cfg(unix)]
        state_change: acc.state_change,
    };

    if acc.simple_commands.is_empty() {
        // No runnable simple command — but "nothing to run" is not "no
        // effect": a redirect-only line (`>important-file`) opens or
        // truncates a file when the receiver executes it, an
        // assignment-only line (`PATH=/evil/bin`, `PROMPT_COMMAND=…`)
        // mutates interactive-shell state (and can run later, at prompt
        // render or via a redirected PATH), and structure the decomposer
        // could not attribute to a simple command (substitution-bearing
        // assignments, commandless groups, `coproc`) keeps shell syntax
        // with real effects out of the benign `Empty` bucket. Only a
        // genuinely effect-free line (whitespace, comments) stays
        // `Empty`.
        if acc.effects_only || acc.compound {
            return finish(Classification::EffectsOnly);
        }
        return finish(Classification::Empty);
    }

    finish(Classification::Parsed {
        compound: acc.compound,
        simple_commands: acc.simple_commands.clone(),
    })
}

/// Accumulates simple commands while walking the AST, tracking whether
/// the source turned out to be compound.
#[derive(Default)]
struct Decomposer<'a> {
    source: &'a str,
    sh_mode: bool,
    simple_commands: Vec<SimpleCommandInfo>,
    compound: bool,
    /// True when any I/O redirect or assignment was noted anywhere in
    /// the program. Redirects are filesystem/child-process effects even
    /// on a line with no program word; assignments mutate shell state
    /// (`PATH`, `PROMPT_COMMAND`, …) even without substitution. Either
    /// must keep such lines out of the benign `Empty` bucket.
    effects_only: bool,
    /// Normalized file targets of every redirect seen.
    redirect_targets: Vec<String>,
    /// Verbatim targets of every `<` redirect seen.
    input_redirects: Vec<String>,
    /// The pipeline being walked, numbered from 1 in the order the walk
    /// reaches them, that of each simple command and that of each `<`
    /// redirect.
    pipeline: usize,
    pipelines_seen: usize,
    pipelines: Vec<usize>,
    input_pipelines: Vec<usize>,
    /// Verbatim targets of every redirect seen that may write a file.
    output_redirects: Vec<String>,
    /// Whether syntax can change a variable, function or the directory a
    /// later word is expanded or resolved with: a commandless assignment, a
    /// function definition, a `for` loop or arithmetic.
    state_change: bool,
    /// See [`path_words`].
    path_words: Vec<String>,
    /// Whether the simple command being walked has no program word. Its
    /// substitution bodies still contribute path words, but not simple
    /// commands, so the line stays `EffectsOnly`.
    commandless: bool,
}

impl Decomposer<'_> {
    /// The one simple command walked, when nothing around it has effects.
    fn into_bare_command(mut self) -> Option<SimpleCommandInfo> {
        let info = self.simple_commands.pop()?;
        (!self.compound && self.simple_commands.is_empty()).then_some(info)
    }
    /// Walk a `CompoundList` — a `;`/`&`-separated sequence of and-or
    /// lists. More than one item, or any async (`&`) item, is compound.
    fn walk_compound_list(&mut self, list: &ast::CompoundList) {
        if list.0.len() > 1 {
            self.compound = true;
        }
        for item in &list.0 {
            if matches!(item.1, ast::SeparatorOperator::Async) {
                self.compound = true;
            }
            self.walk_and_or_list(&item.0);
        }
    }

    /// Walk an and-or list — pipelines joined by `&&`/`||`. More than one
    /// pipeline is compound.
    fn walk_and_or_list(&mut self, list: &ast::AndOrList) {
        if !list.additional.is_empty() {
            self.compound = true;
        }
        for (_op, pipeline) in list {
            self.walk_pipeline(pipeline);
        }
    }

    /// Walk a pipeline. More than one command in the pipe is compound.
    fn walk_pipeline(&mut self, pipeline: &Pipeline) {
        if pipeline.seq.len() > 1 {
            self.compound = true;
        }
        self.pipelines_seen += 1;
        let outer = std::mem::replace(&mut self.pipeline, self.pipelines_seen);
        for command in &pipeline.seq {
            self.walk_command(command);
        }
        self.pipeline = outer;
    }

    fn walk_command(&mut self, command: &Command) {
        match command {
            Command::Simple(sc) => self.push_simple(sc),
            Command::Compound(compound, redirects) => {
                // A grouping/loop/conditional construct is inherently
                // compound; recurse into the commands it contains so each
                // is evaluated independently.
                self.compound = true;
                self.walk_compound_command(compound);
                if let Some(list) = redirects {
                    self.note_redirects(&list.0);
                }
            }
            // A function *definition* runs nothing on its own; its body
            // only executes when later called (and that call would be its
            // own simple command). Flag as compound so the chain can't be
            // remembered, but extract nothing to grant.
            Command::Function(_) => {
                self.compound = true;
                self.state_change = true;
            }
        }
    }

    fn walk_compound_command(&mut self, compound: &CompoundCommand) {
        match compound {
            CompoundCommand::Subshell(s) => self.walk_compound_list(&s.list),
            CompoundCommand::BraceGroup(b) => self.walk_compound_list(&b.list),
            CompoundCommand::ForClause(f) => {
                self.state_change = true;
                for value in f.values.iter().flatten() {
                    self.note_substitutions(&value.value, false);
                }
                if let Some(body) = for_body(f) {
                    self.walk_compound_list(body);
                }
            }
            // A loop may run its commands again, after any check made
            // before it started.
            CompoundCommand::WhileClause(w) | CompoundCommand::UntilClause(w) => {
                self.state_change = true;
                self.walk_compound_list(&w.0);
                self.walk_compound_list(&w.1.list);
            }
            CompoundCommand::IfClause(i) => self.walk_if(i),
            CompoundCommand::CaseClause(c) => {
                self.note_substitutions(&c.value.value, false);
                for item in &c.cases {
                    for pattern in &item.patterns {
                        self.note_substitutions(&pattern.value, false);
                    }
                    if let Some(cmd) = &item.cmd {
                        self.walk_compound_list(cmd);
                    }
                }
            }
            // Arithmetic / arithmetic-for / coprocess run no statically
            // knowable external program from the loop scaffolding itself;
            // any embedded command list is handled where it appears. The
            // `compound` flag is already set by the caller, so these can't
            // be auto-granted regardless.
            CompoundCommand::Arithmetic(_)
            | CompoundCommand::ArithmeticForClause(_)
            | CompoundCommand::Coprocess(_)
            | CompoundCommand::ExtendedTest(_) => self.state_change = true,
        }
    }

    fn walk_if(&mut self, clause: &ast::IfClauseCommand) {
        self.walk_compound_list(&clause.condition);
        self.walk_compound_list(&clause.then);
        if let Some(elses) = &clause.elses {
            for else_clause in elses {
                if let Some(cond) = &else_clause.condition {
                    self.walk_compound_list(cond);
                }
                self.walk_compound_list(&else_clause.body);
            }
        }
    }

    /// Extract argv[0], first subcommand, arguments and risk from a simple command and
    /// record it. Command/process substitution anywhere in the command
    /// marks the source compound (a substituted program isn't statically
    /// knowable) but the outer program is still keyed and evaluated.
    fn push_simple(&mut self, sc: &SimpleCommand) {
        // Prefix items are assignments / redirects only. Every one
        // changes execution context or I/O, with or without substitution.
        self.commandless = sc.word_or_name.is_none();
        let assigns = sc.prefix.as_ref().is_some_and(|prefix| {
            prefix
                .0
                .iter()
                .any(|item| matches!(item, CommandPrefixOrSuffixItem::AssignmentWord(..)))
        });
        // Assignments persist without a command, and before a special
        // builtin; before any other command they change what it runs
        // (`PATH`, `LD_PRELOAD`, `BASH_ENV`).
        self.state_change |= assigns;
        if let Some(prefix) = &sc.prefix
            && !prefix.0.is_empty()
        {
            self.note_effect();
            for item in &prefix.0 {
                match item {
                    CommandPrefixOrSuffixItem::IoRedirect(redirect) => self.note_redirect(redirect),
                    CommandPrefixOrSuffixItem::AssignmentWord(_, word) => {
                        self.note_substitutions(&word.value, false);
                    }
                    _ => {}
                }
            }
        }
        let Some(name_word) = &sc.word_or_name else {
            // No program word — a commandless line still executes: a
            // redirect (`>out`, `FOO=bar >out`) opens/truncates a file,
            // and a bare assignment (`FOO=bar`, `PATH=/evil/bin`,
            // `PROMPT_COMMAND=…`) mutates interactive-shell state. The
            // prefix check above already recorded prefix redirects and
            // assignments; the grammar never produces a suffix without a
            // program word, but scanning it keeps that true by
            // construction instead of by assumption.
            if let Some(suffix) = &sc.suffix {
                self.note_suffix(&suffix.0);
            }
            self.commandless = false;
            return;
        };
        let program = name_word.value.clone();
        let literal_program = normalize_literal_word(&program);
        let dynamic_program = literal_program
            .as_ref()
            .is_none_or(|p| p.is_empty() || p.chars().any(char::is_whitespace));
        let normalized_program = literal_program.unwrap_or_else(|| program.clone());
        if word_has_substitution(&program) || dynamic_program {
            self.compound = true;
        }

        // Every decision reads the quote/escape-reduced argv the program
        // receives. Raw source words would let '--hard' or ''--pre=sh read
        // as operands while the program sees options.
        let mut raw_args = Vec::new();
        if let Some(suffix) = &sc.suffix {
            self.note_suffix(&suffix.0);
            for item in &suffix.0 {
                match item {
                    CommandPrefixOrSuffixItem::Word(w)
                    | CommandPrefixOrSuffixItem::AssignmentWord(_, w) => {
                        raw_args.push(w.value.clone());
                    }
                    _ => {}
                }
            }
        }
        let mut dynamic_args = false;
        let args: Vec<String> = raw_args
            .iter()
            .map(|raw| {
                normalize_literal_word(raw).unwrap_or_else(|| {
                    dynamic_args = true;
                    self.note_dynamic_path(raw);
                    raw.clone()
                })
            })
            .collect();
        self.path_words.extend(args.iter().cloned());
        // The first non-option operand is a subcommand only when it is
        // an identifier. Never skip a path/value to key on a later word.
        let subcommand = args
            .iter()
            .find(|arg| !arg.starts_with('-'))
            .filter(|arg| is_subcommand_token(arg))
            .cloned();
        // Case-insensitive file systems run `ENV` as `env` and `RM` as
        // `rm`, so names are classified in lowercase (the grant key keeps
        // the spelling).
        let class_name = normalized_program.to_ascii_lowercase();
        let wrapper = dynamic_program
            || is_wrapper(&class_name)
            || is_privileged_non_persistable(&class_name);
        let mut risk = classify_risk(
            &class_name,
            subcommand.as_deref(),
            &args,
            wrapper,
            dynamic_program,
        );
        if dynamic_args {
            self.compound = true;
            risk.tier = RiskTier::Dynamic;
            risk.reasons.push("dynamic command arguments".into());
        }
        let substitution_sources: Vec<String> = std::iter::once(program.as_str())
            .chain(raw_args.iter().map(String::as_str))
            .flat_map(|word| command_substitutions(word, false))
            .collect();

        let execution_bearing_option =
            has_execution_bearing_option(&args, program_basename(&class_name));
        // Source span of this simple command within the original string,
        // converted from the AST's UTF-8 `byte_offset` `SourceSpan` to char
        // offsets so the range slices a `char`-indexed view correctly. `end`
        // is exclusive.
        let span = sc.location().and_then(|loc| {
            let start = self.source.get(..loc.start.byte_offset)?.chars().count();
            let end = self.source.get(..loc.end.byte_offset)?.chars().count();
            Some(CharSpan { start, end })
        });
        self.pipelines.push(self.pipeline);
        self.simple_commands.push(SimpleCommandInfo {
            program,
            normalized_program,
            subcommand,
            args,
            raw_args,
            dynamic_args,
            wrapper,
            execution_bearing_option,
            risk,
            span,
        });

        for source in substitution_sources {
            self.note_substitution(&source);
        }
    }

    fn note_substitutions(&mut self, raw: &str, heredoc: bool) {
        for source in command_substitutions(raw, heredoc) {
            self.note_substitution(&source);
        }
        if word_has_substitution(raw) {
            self.compound = true;
        }
    }

    /// Command substitutions execute their bodies before the outer command.
    /// Parse every statically recoverable body so grants for the outer
    /// command never authorize an embedded program. An unparseable body
    /// remains compound and therefore still fails closed by prompting.
    fn note_substitution(&mut self, source: &str) {
        self.compound = true;
        // It runs before what it is part of, where nothing tracks its effects.
        self.state_change = true;
        let inner = analyze(source, self.sh_mode);
        self.output_redirects.extend(inner.output_redirects);
        self.input_pipelines
            .extend(inner.input_redirects.iter().map(|_| self.pipeline));
        self.input_redirects.extend(inner.input_redirects);
        self.redirect_targets.extend(inner.redirect_targets);
        self.path_words.extend(inner.path_words);
        if let Classification::Parsed {
            simple_commands, ..
        } = inner.classification
            && !self.commandless
        {
            self.simple_commands.extend(simple_commands);
        }
    }

    fn note_dynamic_path(&mut self, raw: &str) {
        let prefix = literal_prefix(raw);
        if let Some(parent) = std::path::Path::new(&prefix).parent() {
            self.path_words.push(parent.to_string_lossy().into_owned());
        }
        self.path_words.push(prefix);
    }

    /// Suffix assignments are argv operands (`dd of=out`), not environment
    /// prefixes. Scan them like words; redirects always carry I/O effects.
    fn note_suffix(&mut self, items: &[CommandPrefixOrSuffixItem]) {
        for item in items {
            match item {
                CommandPrefixOrSuffixItem::Word(w)
                | CommandPrefixOrSuffixItem::AssignmentWord(_, w) => {
                    if word_has_substitution(&w.value) {
                        self.compound = true;
                    }
                }
                CommandPrefixOrSuffixItem::IoRedirect(redirect) => self.note_redirect(redirect),
                CommandPrefixOrSuffixItem::ProcessSubstitution(_, _) => {
                    self.compound = true;
                    self.state_change = true;
                }
            }
        }
    }

    fn note_redirects(&mut self, redirects: &[IoRedirect]) {
        for redirect in redirects {
            self.note_redirect(redirect);
        }
    }

    fn note_redirect(&mut self, redirect: &IoRedirect) {
        self.note_effect();
        match redirect {
            IoRedirect::File(
                _,
                ast::IoFileRedirectKind::Read,
                IoFileRedirectTarget::Filename(word),
            ) => {
                self.input_redirects.push(word.value.clone());
                self.input_pipelines.push(self.pipeline);
            }
            IoRedirect::File(_, _, IoFileRedirectTarget::Filename(word))
            | IoRedirect::OutputAndError(word, _) => self.output_redirects.push(word.value.clone()),
            // `>&file` writes a file unless the word is a descriptor or `-`.
            IoRedirect::File(_, _, IoFileRedirectTarget::Duplicate(word))
                if !(word.value == "-" || word.value.chars().all(|c| c.is_ascii_digit())) =>
            {
                self.output_redirects.push(word.value.clone())
            }
            _ => {}
        }
        let target = match redirect {
            IoRedirect::File(_, _, IoFileRedirectTarget::Filename(word))
            | IoRedirect::File(_, _, IoFileRedirectTarget::Duplicate(word))
            | IoRedirect::OutputAndError(word, _) => word,
            IoRedirect::HereString(_, word) => return self.note_substitutions(&word.value, false),
            IoRedirect::HereDocument(_, doc) => {
                if doc.requires_expansion {
                    self.note_substitutions(&doc.doc.value, true);
                }
                return;
            }
            IoRedirect::File(..) => return,
        };
        self.note_substitutions(&target.value, false);
        let normalized = normalize_literal_word(&target.value).unwrap_or_else(|| {
            self.note_dynamic_path(&target.value);
            target.value.clone()
        });
        self.path_words.push(normalized.clone());
        self.redirect_targets.push(normalized);
    }

    fn note_effect(&mut self) {
        // Keep commandless effects out of Empty, and effects attached to
        // a runnable command out of the bare-command approval/grant path.
        self.effects_only = true;
        self.compound = true;
    }
}

/// `for` loops: the do-group body. `body` is a `DoGroupCommand` whose
/// `list` holds the per-iteration commands.
fn for_body(f: &ast::ForClauseCommand) -> Option<&ast::CompoundList> {
    Some(&f.body.list)
}

/// Detect `$(...)` command substitution or backtick substitution inside
/// a word's raw text. The parser keeps these inline in the word value
/// (it doesn't expand them), so a textual scan is correct *and*
/// quote-aware: a `$(` inside a single-quoted segment is still a literal
/// the shell won't expand, but we conservatively flag any `$(`/backtick
/// since distinguishing single- from double-quote context here would
/// re-implement the tokenizer. Over-flagging only forces a prompt — the
/// safe direction.
fn word_has_substitution(word: &str) -> bool {
    word.contains("$(") || word.contains('`')
}

/// Bodies of every `$(...)` and backquoted substitution in a raw word (or an
/// expanding heredoc body), found by the shell's own word grammar so quoted
/// parentheses cannot end a body early. Unparsable words fall back to a
/// balanced `$(` scan; they stay compound either way.
fn command_substitutions(word: &str, heredoc: bool) -> Vec<String> {
    fn collect(
        word: &str,
        pieces: &[brush_parser::word::WordPieceWithSource],
        out: &mut Vec<String>,
    ) {
        use brush_parser::word::WordPiece;
        for piece in pieces {
            match &piece.piece {
                WordPiece::CommandSubstitution(body)
                | WordPiece::BackquotedCommandSubstitution(body) => out.push(body.clone()),
                WordPiece::DoubleQuotedSequence(inner)
                | WordPiece::GettextDoubleQuotedSequence(inner) => collect(word, inner, out),
                // Operands of `${v:-...}` and `$((...))` stay unparsed text:
                // parse what is inside the delimiters as a word again.
                WordPiece::ParameterExpansion(_) | WordPiece::ArithmeticExpression(_) => {
                    let text = word.get(piece.start_index..piece.end_index).unwrap_or(word);
                    let inner = text
                        .strip_prefix("$((")
                        .and_then(|t| t.strip_suffix("))"))
                        .or_else(|| text.strip_prefix("${").and_then(|t| t.strip_suffix('}')));
                    match inner {
                        Some(inner) => out.extend(command_substitutions(inner, false)),
                        None => out.extend(balanced_substitutions(text)),
                    }
                }
                _ => {}
            }
        }
    }
    #[cfg(test)]
    PARSED.set(PARSED.get() + 1);
    let options = ParserOptions {
        sh_mode: true,
        ..ParserOptions::default()
    };
    let parsed = if heredoc {
        brush_parser::word::parse_heredoc(word, &options)
    } else {
        brush_parser::word::parse(word, &options)
    };
    match parsed {
        Ok(pieces) => {
            let mut bodies = Vec::new();
            collect(word, &pieces, &mut bodies);
            bodies
        }
        Err(_) => balanced_substitutions(word),
    }
}

/// Fallback: balanced `$(...)` bodies by byte scan.
fn balanced_substitutions(word: &str) -> Vec<String> {
    let bytes = word.as_bytes();
    let mut bodies = Vec::new();
    let mut index = 0;
    while index + 1 < bytes.len() {
        if bytes[index] != b'$' || bytes[index + 1] != b'(' {
            index += 1;
            continue;
        }
        let start = index + 2;
        let mut depth = 1_u32;
        let mut cursor = start;
        while cursor < bytes.len() {
            match bytes[cursor] {
                b'(' => depth += 1,
                b')' => {
                    depth -= 1;
                    if depth == 0 {
                        bodies.push(word[start..cursor].to_owned());
                        index = cursor;
                        break;
                    }
                }
                _ => {}
            }
            cursor += 1;
        }
        if depth != 0 {
            break;
        }
        index += 1;
    }
    bodies
}

/// Whether a suffix word reads as a clean subcommand verb rather than an
/// operand. A subcommand is a short bare identifier — letters, digits,
/// `-`, `_` — with no path separator, no quotes, no shell
/// metacharacters, and not empty. `pr`/`push`/`build` qualify; `/tmp`,
/// `./x`, `a/b`, `file.txt`, and any quoted/substituted word do not. The
/// raw word value is what the parser kept (quotes included), so a quoted
/// arg fails the predicate naturally.
fn is_subcommand_token(word: &str) -> bool {
    !word.is_empty()
        && word
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

/// Whether the argv can make the program run code or write a target named
/// by the model: option values that install a command, a pager, a config or
/// a repository, inline interpreter programs, and git's `--output`. A session
/// grant for the bare program must never cover these spellings, and they are
/// never static read-only. `args` are normalized words, so quoting cannot
/// hide an option. GNU-style programs accept unambiguous long-option
/// prefixes, so any prefix of a listed long option counts. Words after `--`
/// are scanned too: without each option's arity, `--` may be an option value
/// (`python3 -W -- -c ...`), so stopping there would fail open. `program`
/// is lowercase: case-insensitive file systems run `RENAME.UL` as
/// `rename.ul`.
fn has_execution_bearing_option(args: &[String], program: &str) -> bool {
    let family = interpreter_family(program);
    if matches!(
        family,
        "awk"
            | "gawk"
            | "mawk"
            | "nawk"
            | "sed"
            | "gsed"
            | "sqlite3"
            | "vim"
            | "vi"
            | "nvim"
            | "view"
            | "ex"
            | "emacs"
            | "rename"
            | "rename.ul"
            | "prename"
            | "file-rename"
            | "perl-rename"
            | "mmv"
    ) {
        // Operands or many option spellings are programs: awk system(), sed
        // `e`/`w`, SQLite dot commands and writefile(), editor ex commands
        // and Lisp (`-c`, `+cmd`, `-eval`, `--execute`). Renamers compute
        // each destination by substituting model-written text into the
        // operand (`rename.ul repo/x out /r/repo/x` moves to `/r/out`), so
        // no operand names where they write.
        return true;
    }
    let operands = || args.iter().filter(|arg| !arg.starts_with('-'));
    for (index, arg) in args.iter().enumerate() {
        let short = arg
            .strip_prefix('-')
            .filter(|rest| !rest.is_empty() && !rest.starts_with('-'));
        let short_has = |flags: &[char]| short.is_some_and(|s| s.contains(flags));
        let long = |names: &[&str]| long_option_prefix(arg, names);
        let hit = match family {
            "git" => {
                arg.starts_with("-c")
                    || arg.starts_with("-C")
                    // grep -O<pager> runs the pager on matching files.
                    || short_has(&['O'])
                    || long(&[
                        "config",
                        "open-files-in-pager",
                        "sendmail-cmd",
                        "smtp-server",
                        "to-cmd",
                        "cc-cmd",
                        "header-cmd",
                        "template",
                        "config-env",
                        "exec-path",
                        "git-dir",
                        "work-tree",
                        "output",
                        "exec",
                        "upload-pack",
                        "receive-pack",
                        "extcmd",
                        "ext-diff",
                        "textconv",
                    ])
                    // `-x<cmd>` and clusters (`-ix<cmd>`) for rebase/difftool.
                    || (short_has(&['x'])
                        && operands()
                            .next()
                            .is_some_and(|s| s == "rebase" || s == "difftool"))
            }
            "rg" => long(&["pre", "pre-glob", "hostname-bin"]),
            "rsync" => short_has(&['e']) || long(&["rsh", "rsync-path"]),
            "scp" | "sftp" => short_has(&['S', 'o', 'F']),
            "ssh" => {
                let value = arg.strip_prefix("-o").map(|v| {
                    if v.is_empty() {
                        args.get(index + 1).map_or("", String::as_str)
                    } else {
                        v
                    }
                });
                value.is_some_and(|v| {
                    v.starts_with("ProxyCommand=") || v.starts_with("LocalCommand=")
                })
            }
            // `-s` (BSD tar) and `--transform` rewrite member names with a
            // substitution whose delimiter the model picks, so the written
            // path (`-s _x_/abs_`) is hidden from the scope check.
            "tar" | "bsdtar" | "gtar" => {
                // Old-style `tar xIf ...` bundles options without a dash.
                short_has(&['I', 'F', 's'])
                    || (index == 0 && !arg.starts_with('-') && arg.contains(['I', 'F', 's']))
                    || long(&[
                        "transform",
                        "xform",
                        "use-compress-program",
                        "to-command",
                        "checkpoint-action",
                        "info-script",
                        "new-volume-script",
                        "rsh-command",
                        "rmt-command",
                    ])
            }
            "pax" => short_has(&['s']),
            "sort" => long(&["compress-program"]),
            // GNU split pipes each chunk into `$SHELL -c <filter>`.
            "split" => long(&["filter"]),
            "python" | "pypy" => short_has(&['c']),
            // Loaders and preloads accept inline code (`--import=data:...`).
            "node" | "nodejs" | "bun" => {
                short_has(&['e', 'p', 'r'])
                    || long(&[
                        "eval",
                        "print",
                        "import",
                        "require",
                        "loader",
                        "experimental-loader",
                        "env-file",
                        "run",
                    ])
            }
            "ruby" | "lua" | "luajit" | "rscript" | "osascript" => short_has(&['e']),
            // `-M'strict;system(...)'` runs inline code as a `use` line.
            "perl" => short_has(&['e', 'E', 'M', 'm']),
            "php" => {
                short_has(&['r', 'B', 'R', 'E', 'F', 'd', 'z'])
                    || long(&[
                        "run",
                        "process-begin",
                        "process-code",
                        "process-end",
                        "process-file",
                        "define",
                        "zend-extension",
                    ])
            }
            "tclsh" | "wish" | "expect" | "guile" => short_has(&['c']),
            "r" | "julia" | "racket" | "elixir" | "erl" | "groovy" | "clojure" | "clj" => {
                short_has(&['e', 'E']) || long(&["eval", "print", "expr"])
            }
            "sbcl" | "ecl" | "clisp" => long(&["eval", "load"]) || short_has(&['x']),
            "psql" => short_has(&['c', 'f']) || long(&["command", "file"]),
            "mysql" | "mariadb" => short_has(&['e']) || long(&["execute"]),
            "man" => short_has(&['P', 'H']) || long(&["pager", "html"]),
            // `--eval` adds rules; `VAR=value` operands override recipe
            // variables (`CC`, `SHELL`), so either can run any command.
            "make" => short_has(&['E']) || long(&["eval"]) || arg.contains('='),
            _ => false,
        };
        if hit {
            return true;
        }
    }
    // Subcommands whose operands are commands to run.
    match family {
        // Global options can take values (`git --namespace status reset`,
        // `docker --context default rm`), so with one before it the
        // subcommand is unknown: no grant, no static read-only.
        _ if SUBCOMMAND_PROGRAMS.contains(&family)
            && args.first().is_some_and(|arg| arg.starts_with('-')) =>
        {
            true
        }
        "git" => {
            let mut ops = operands();
            match ops.next().map(String::as_str) {
                Some("filter-branch") => true,
                // Config values install pagers, editors, hooks and helpers;
                // only a proven read keeps a grant.
                Some("config") => !git_config_read(args),
                Some("bisect") => ops.next().is_some_and(|s| s == "run"),
                Some("submodule") => ops.any(|s| s == "foreach"),
                _ => false,
            }
        }
        "deno" => operands().next().is_some_and(|s| s == "eval"),
        _ => false,
    }
}

/// `git config` whose action (the word right after `config`) is a read and
/// whose argv carries no write action anywhere.
fn git_config_read(args: &[String]) -> bool {
    let read = matches!(
        args.get(1).map(String::as_str),
        Some("get" | "list" | "--get" | "--get-all" | "--get-regexp" | "--list" | "-l")
    );
    let writes = args.iter().any(|arg| {
        matches!(
            arg.as_str(),
            "set"
                | "unset"
                | "rename-section"
                | "remove-section"
                | "edit"
                | "-e"
                | "--add"
                | "--replace-all"
                | "--unset"
                | "--unset-all"
                | "--rename-section"
                | "--remove-section"
                | "--edit"
        ) || long_option_prefix(arg, &["add", "replace-all", "unset", "unset-all", "edit"])
    });
    read && !writes
}

/// Programs whose first operand is a subcommand that grant keys and risk
/// rules key on.
const SUBCOMMAND_PROGRAMS: &[&str] = &[
    "git",
    "docker",
    "podman",
    "kubectl",
    "helm",
    "npm",
    "pnpm",
    "yarn",
    "bun",
    "deno",
    "gh",
    "glab",
    "cargo",
    "rustup",
    "go",
    "terraform",
    "tofu",
    "systemctl",
    "journalctl",
    "apt",
    "apt-get",
    "dnf",
    "yum",
    "brew",
    "pip",
    "pip3",
    "uv",
    "poetry",
    "pipx",
    "conda",
    "gem",
    "bundle",
    "composer",
    "dotnet",
    "mvn",
    "gradle",
    "aws",
    "gcloud",
    "az",
    "nix",
    "snap",
    "flatpak",
    "launchctl",
    "defaults",
    "kind",
    "minikube",
    "docker-compose",
    "compose",
];

/// Whether `arg` is `--<prefix>[=value]` for a non-empty prefix of a name.
fn long_option_prefix(arg: &str, names: &[&str]) -> bool {
    let Some(option) = arg.strip_prefix("--") else {
        return false;
    };
    let option = option.split_once('=').map_or(option, |(name, _)| name);
    !option.is_empty() && names.iter().any(|name| name.starts_with(option))
}

/// Interpreter basename without a version suffix (`python3.12` is
/// `python`, `perl5.36` is `perl`, `Rscript4.4` is `rscript`), for a
/// lowercase program name.
fn interpreter_family(program: &str) -> &str {
    let trimmed = program.trim_end_matches(|c: char| c.is_ascii_digit() || c == '.');
    match trimmed {
        "python" | "pypy" | "perl" | "ruby" | "lua" | "php" | "node" | "emacs" | "vim" | "nvim"
        | "rscript" | "r" => trimmed,
        "gmake" => "make",
        _ => {
            // Packaged editor builds: `vim.tiny`, `vim.basic`, `emacs-nox`.
            let stem = program.split(['.', '-']).next().unwrap_or(program);
            let stem = stem.trim_end_matches(|c: char| c.is_ascii_digit());
            match stem {
                "vim" | "vi" | "nvim" | "gvim" | "rvim" | "vimdiff" | "evim" | "view" | "gview"
                | "rview" | "ex" => "vim",
                "emacs" | "emacsclient" => "emacs",
                _ => program,
            }
        }
    }
}

/// Whether `program` (argv[0]) is a wrapper/eval command. Matches the
/// trailing path component too, so `/bin/bash` and `/usr/bin/sudo` are
/// caught, not just the bare names.
fn is_wrapper(program: &str) -> bool {
    let base = program_basename(program);
    WRAPPER_COMMANDS.contains(&base)
}

fn is_privileged_non_persistable(program: &str) -> bool {
    let base = program_basename(program);
    PRIVILEGED_NON_PERSISTABLE_COMMANDS.contains(&base)
}

fn program_basename(program: &str) -> &str {
    program.rsplit(['/', '\\']).next().unwrap_or(program)
}

/// What a command runs or feeds in, for the files it names: its simple
/// commands and the verbatim targets of its `<` redirects. None when it is
/// not parsed, or syntax can change what a later word expands or resolves to.
#[cfg(unix)]
pub(crate) struct Inputs {
    pub commands: Vec<SimpleCommandInfo>,
    pub redirects: Vec<String>,
    /// Verbatim targets of the redirects that may write a file.
    pub outputs: Vec<String>,
    /// The pipeline of each command and of each `<` redirect, numbered in
    /// source order: what is in an earlier pipeline may run before.
    pub pipelines: Vec<usize>,
    pub redirect_pipelines: Vec<usize>,
}

/// [`Inputs`] of `command`, read like [`classify_in`] does.
#[cfg(unix)]
pub(crate) fn inputs_in(shell: &str, command: &str) -> Option<Inputs> {
    let posix = analyze(command, true);
    let agrees = |other: Analysis| {
        other.classification == posix.classification
            && other.input_redirects == posix.input_redirects
            && other.output_redirects == posix.output_redirects
            && other.state_change == posix.state_change
    };
    match shell {
        "sh" | "dash" => {}
        "bash" if agrees(analyze(command, false)) => {}
        _ => return None,
    }
    let Classification::Parsed {
        simple_commands, ..
    } = posix.classification
    else {
        return None;
    };
    (!posix.state_change).then_some(Inputs {
        commands: simple_commands,
        redirects: posix.input_redirects,
        outputs: posix.output_redirects,
        pipelines: posix.pipelines,
        redirect_pipelines: posix.input_pipelines,
    })
}

fn classify_risk(
    program: &str,
    subcommand: Option<&str>,
    args: &[String],
    wrapper: bool,
    dynamic_program: bool,
) -> RiskMetadata {
    let base = program_basename(program);
    let mut risk = RiskMetadata::default();

    if dynamic_program {
        risk.tier = RiskTier::Dynamic;
        risk.reasons.push("dynamic executable name".to_string());
    } else if is_privileged_non_persistable(program) {
        risk.tier = RiskTier::Privileged;
        match base {
            "busybox" => risk
                .reasons
                .push("privileged applet dispatcher".to_string()),
            _ => risk
                .reasons
                .push("privileged execution context".to_string()),
        }
    } else if wrapper {
        risk.tier = match base {
            "sudo" | "doas" => RiskTier::Privileged,
            _ => RiskTier::Dynamic,
        };
        match base {
            "sudo" | "doas" => risk.reasons.push("privilege escalation".to_string()),
            "ssh" => risk.reasons.push("remote execution".to_string()),
            "find" if args.iter().any(|arg| arg == "-exec" || arg == "-execdir") => {
                risk.reasons.push("find -exec dynamic command".to_string());
            }
            "find" => risk
                .reasons
                .push("dynamic file traversal command".to_string()),
            "bash" | "sh" | "zsh" if shell_reads_script_from_stdin(args) => risk
                .reasons
                .push("shell reads script from stdin".to_string()),
            _ => risk.reasons.push("dynamic command string".to_string()),
        }
    }

    match base {
        "rm" => {
            risk.tier = max_tier(risk.tier, RiskTier::Destructive);
            risk.reasons.push("removes files".to_string());
            if args.iter().any(|arg| rm_recursive_arg(arg)) {
                risk.reasons.push("recursive".to_string());
            }
            if args.iter().any(|arg| rm_force_arg(arg)) {
                risk.reasons.push("force".to_string());
            }
            collect_literal_paths(args, OperandShape::AllNonOptions, &mut risk);
        }
        "mv" => {
            risk.tier = max_tier(risk.tier, RiskTier::Mutating);
            risk.reasons.push("moves or renames paths".to_string());
            collect_literal_paths(args, OperandShape::AllNonOptions, &mut risk);
        }
        "cp" => {
            risk.tier = max_tier(risk.tier, RiskTier::Mutating);
            risk.reasons.push("copies files".to_string());
            if args.iter().any(|arg| cp_recursive_arg(arg)) {
                risk.reasons.push("recursive".to_string());
            }
            collect_literal_paths(args, OperandShape::AllNonOptions, &mut risk);
        }
        "mkdir" => {
            risk.tier = max_tier(risk.tier, RiskTier::Mutating);
            risk.reasons.push("creates directories".to_string());
            collect_literal_paths(args, OperandShape::Mkdir, &mut risk);
        }
        "chmod" => {
            risk.tier = max_tier(risk.tier, RiskTier::Mutating);
            risk.reasons.push("changes file permissions".to_string());
            if args.iter().any(|arg| arg == "777" || arg.ends_with("=rwx")) {
                risk.reasons.push("broad permissions".to_string());
            }
            collect_literal_paths(args, OperandShape::ModeThenPaths, &mut risk);
        }
        "chown" => {
            risk.tier = max_tier(risk.tier, RiskTier::Privileged);
            risk.reasons.push("changes file ownership".to_string());
            collect_literal_paths(args, OperandShape::ModeThenPaths, &mut risk);
        }
        "cat" if args.iter().any(|arg| !arg.starts_with('-')) => {
            risk.native_tool_hints
                .push("Use `read` for precise file reads.".to_string());
        }
        "grep" | "rg" => {
            risk.native_tool_hints.push(
                "Use `grep`/`search` tools for scoped project search when possible.".to_string(),
            );
        }
        _ => {}
    }

    apply_builtin_dangerous_flag_rules(base, subcommand, args, &mut risk);

    dedup(&mut risk.reasons);
    dedup(&mut risk.affected_paths);
    dedup(&mut risk.native_tool_hints);
    risk
}

#[derive(Clone, Copy)]
struct BuiltinDangerousFlagRule {
    program: &'static str,
    subcommand: Option<&'static str>,
    tier: RiskTier,
    reason: &'static str,
    matches: fn(&[String]) -> bool,
}

const BUILTIN_DANGEROUS_FLAG_RULES: &[BuiltinDangerousFlagRule] = &[
    BuiltinDangerousFlagRule {
        program: "git",
        subcommand: Some("push"),
        tier: RiskTier::Destructive,
        reason: "dangerous git push flag",
        matches: git_push_dangerous_flag,
    },
    BuiltinDangerousFlagRule {
        program: "git",
        subcommand: Some("reset"),
        tier: RiskTier::Destructive,
        reason: "hard reset",
        matches: git_reset_hard_flag,
    },
    BuiltinDangerousFlagRule {
        program: "git",
        subcommand: Some("clean"),
        tier: RiskTier::Destructive,
        reason: "force clean",
        matches: git_clean_force_flag,
    },
    BuiltinDangerousFlagRule {
        program: "rm",
        subcommand: None,
        tier: RiskTier::Destructive,
        reason: "recursive or force removal",
        matches: rm_recursive_or_force_flag,
    },
    BuiltinDangerousFlagRule {
        program: "chmod",
        subcommand: None,
        tier: RiskTier::Destructive,
        reason: "broad permissions",
        matches: chmod_broad_permissions_flag,
    },
    BuiltinDangerousFlagRule {
        program: "dd",
        subcommand: None,
        tier: RiskTier::Destructive,
        reason: "writes output operand",
        matches: dd_output_operand,
    },
    BuiltinDangerousFlagRule {
        program: "kubectl",
        subcommand: Some("delete"),
        tier: RiskTier::Destructive,
        reason: "kubectl delete",
        matches: always_matches,
    },
    BuiltinDangerousFlagRule {
        program: "docker",
        subcommand: Some("rm"),
        tier: RiskTier::Destructive,
        reason: "force container or image removal",
        matches: container_force_removal_flag,
    },
    BuiltinDangerousFlagRule {
        program: "docker",
        subcommand: Some("rmi"),
        tier: RiskTier::Destructive,
        reason: "force container or image removal",
        matches: container_force_removal_flag,
    },
    BuiltinDangerousFlagRule {
        program: "docker",
        subcommand: Some("system"),
        tier: RiskTier::Destructive,
        reason: "system prune",
        matches: container_system_prune,
    },
    BuiltinDangerousFlagRule {
        program: "podman",
        subcommand: Some("rm"),
        tier: RiskTier::Destructive,
        reason: "force container or image removal",
        matches: container_force_removal_flag,
    },
    BuiltinDangerousFlagRule {
        program: "podman",
        subcommand: Some("rmi"),
        tier: RiskTier::Destructive,
        reason: "force container or image removal",
        matches: container_force_removal_flag,
    },
    BuiltinDangerousFlagRule {
        program: "podman",
        subcommand: Some("system"),
        tier: RiskTier::Destructive,
        reason: "system prune",
        matches: container_system_prune,
    },
    BuiltinDangerousFlagRule {
        program: "npm",
        subcommand: Some("publish"),
        tier: RiskTier::Destructive,
        reason: "package publish",
        matches: always_matches,
    },
    BuiltinDangerousFlagRule {
        program: "pnpm",
        subcommand: Some("publish"),
        tier: RiskTier::Destructive,
        reason: "package publish",
        matches: always_matches,
    },
    BuiltinDangerousFlagRule {
        program: "yarn",
        subcommand: Some("publish"),
        tier: RiskTier::Destructive,
        reason: "package publish",
        matches: always_matches,
    },
];

fn apply_builtin_dangerous_flag_rules(
    program: &str,
    subcommand: Option<&str>,
    args: &[String],
    risk: &mut RiskMetadata,
) {
    for rule in BUILTIN_DANGEROUS_FLAG_RULES {
        if rule.program == program
            && rule
                .subcommand
                .is_none_or(|rule_subcommand| Some(rule_subcommand) == subcommand)
            && (rule.matches)(args)
        {
            risk.tier = max_tier(risk.tier, rule.tier);
            risk.reasons.push(rule.reason.to_string());
        }
    }
}

/// A short-option cluster (`-xdf`) containing any of `flags`.
fn short_cluster_has(arg: &str, flags: &[char]) -> bool {
    arg.strip_prefix('-')
        .filter(|rest| !rest.is_empty() && !rest.starts_with('-'))
        .is_some_and(|rest| rest.contains(flags))
}

fn git_push_dangerous_flag(args: &[String]) -> bool {
    args.iter().any(|arg| {
        short_cluster_has(arg, &['f', 'd'])
            || long_option_prefix(
                arg,
                &["force", "force-with-lease", "force-if-includes", "delete", "mirror", "prune"],
            )
            // `+ref` force-pushes and `:ref` deletes a remote ref.
            || arg.starts_with('+')
            || arg.starts_with(':')
    })
}

fn git_reset_hard_flag(args: &[String]) -> bool {
    args.iter().any(|arg| long_option_prefix(arg, &["hard"]))
}

fn git_clean_force_flag(args: &[String]) -> bool {
    args.iter()
        .any(|arg| short_cluster_has(arg, &['f']) || long_option_prefix(arg, &["force"]))
}

fn rm_recursive_or_force_flag(args: &[String]) -> bool {
    args.iter()
        .any(|arg| rm_recursive_arg(arg) || rm_force_arg(arg))
}

fn chmod_broad_permissions_flag(args: &[String]) -> bool {
    args.iter().any(|arg| arg == "777" || arg.ends_with("=rwx"))
}

fn dd_output_operand(args: &[String]) -> bool {
    args.iter().any(|arg| arg.starts_with("of="))
}

fn always_matches(_: &[String]) -> bool {
    true
}

fn container_force_removal_flag(args: &[String]) -> bool {
    args.iter()
        .any(|arg| short_cluster_has(arg, &['f']) || long_option_prefix(arg, &["force"]))
}

fn container_system_prune(args: &[String]) -> bool {
    args.get(1).is_some_and(|arg| arg == "prune")
}

fn shell_reads_script_from_stdin(args: &[String]) -> bool {
    // Pipelines do not preserve edge metadata in `SimpleCommandInfo`, so a
    // bare shell stage is classified by its own argv shape: no script operand
    // means the shell may read its program from stdin.
    args.is_empty()
}

#[derive(Debug, Clone, Copy)]
enum OperandShape {
    AllNonOptions,
    ModeThenPaths,
    Mkdir,
}

fn collect_literal_paths(args: &[String], shape: OperandShape, risk: &mut RiskMetadata) {
    let mut skip_next = false;
    let mut skipped_mode = false;
    for arg in args {
        if skip_next {
            skip_next = false;
            continue;
        }
        if arg == "--" {
            continue;
        }
        if arg.starts_with('-') && arg != "-" {
            if matches!(shape, OperandShape::Mkdir) && (arg == "-m" || arg == "--mode") {
                skip_next = true;
            }
            continue;
        }
        if matches!(shape, OperandShape::ModeThenPaths) && !skipped_mode {
            skipped_mode = true;
            continue;
        }
        if dynamic_path_operand(arg) {
            risk.tier = max_tier(risk.tier, RiskTier::Dynamic);
            risk.reasons
                .push("dynamic or globbed path operand".to_string());
            continue;
        }
        risk.affected_paths.push(arg.clone());
    }
}

fn dynamic_path_operand(arg: &str) -> bool {
    arg.contains('$')
        || arg.contains('`')
        || arg.contains('*')
        || arg.contains('?')
        || arg.contains('[')
        || arg.contains(']')
        || arg.starts_with('~')
        || arg.contains('{')
        || arg.contains('}')
}

fn rm_recursive_arg(arg: &str) -> bool {
    arg == "-r"
        || arg == "-R"
        || arg == "--recursive"
        || (arg.starts_with('-') && !arg.starts_with("--") && arg.contains('r'))
}

fn rm_force_arg(arg: &str) -> bool {
    arg == "-f"
        || arg == "--force"
        || (arg.starts_with('-') && !arg.starts_with("--") && arg.contains('f'))
}

fn cp_recursive_arg(arg: &str) -> bool {
    arg == "-r"
        || arg == "-R"
        || arg == "-a"
        || arg == "--recursive"
        || arg == "--archive"
        || (arg.starts_with('-')
            && !arg.starts_with("--")
            && (arg.contains('r') || arg.contains('R')))
}

fn max_tier(a: RiskTier, b: RiskTier) -> RiskTier {
    a.max(b)
}

fn dedup(values: &mut Vec<String>) {
    let mut seen = std::collections::HashSet::new();
    values.retain(|value| seen.insert(value.clone()));
}

#[cfg(all(test, windows))]
mod windows_tests;
