//! Minimal, fail-closed-by-construction shell variable binding and quote-aware
//! word expansion for the wsmp credential permission gate.
//!
//! Only unconditional, top-level, non-reserved literal assignments are bound.
//! Any control-flow construct, function, subshell, dynamic assignment, or
//! mutating builtin clears/taints bindings so checks fall back to the
//! fail-closed scanner.
use brush_parser::ast;
use brush_parser::{
    ParserOptions, Token, TokenizerError, TokenizerOptions, parse_tokens, tokenize_str_with_options,
};
use std::collections::{BTreeMap, BTreeSet};

pub(super) const MAX_AST_DEPTH: usize = 32;
pub(super) const MAX_AST_STEPS: usize = 2048;

/// Reserved environment variables that affect path/tilde/`cd` resolution.
pub(super) fn is_reserved_env(name: &str) -> bool {
    matches!(
        name,
        "HOME" | "XDG_DATA_HOME" | "COCKPIT_CODE_HOME" | "CDPATH"
    )
}

/// Provably exact, unconditional, top-level literal variable bindings.
#[derive(Clone, Default)]
pub(super) struct VarEnv {
    bindings: BTreeMap<String, String>,
    tainted: BTreeSet<String>,
}

impl VarEnv {
    pub(super) fn lookup(&self, name: &str) -> Option<String> {
        if self.tainted.contains(name) {
            return None;
        }
        if let Some(val) = self.bindings.get(name) {
            return Some(val.clone());
        }
        if matches!(name, "COCKPIT_CODE_HOME" | "XDG_DATA_HOME" | "HOME") {
            return std::env::var(name).ok();
        }
        None
    }

    pub(super) fn lookup_home(&self) -> Option<String> {
        if self.tainted.contains("HOME") {
            return None;
        }
        code_config::user_home().and_then(|home| home.into_os_string().into_string().ok())
    }

    pub(super) fn set(&mut self, name: String, value: String) {
        self.tainted.remove(&name);
        self.bindings.insert(name, value);
    }

    pub(super) fn taint(&mut self, name: &str) {
        self.bindings.remove(name);
        self.tainted.insert(name.to_owned());
    }

    pub(super) fn clear_all(&mut self) {
        for key in std::mem::take(&mut self.bindings).into_keys() {
            self.tainted.insert(key);
        }
        for name in ["HOME", "XDG_DATA_HOME", "COCKPIT_CODE_HOME", "CDPATH"] {
            self.tainted.insert(name.to_owned());
        }
    }

    /// Taint any variable added, modified, removed, or tainted in `after`
    /// relative to `self` (used to reflect potential final-stage pipeline
    /// mutations under bash `lastpipe` / zsh without losing untouched vars).
    pub(super) fn taint_diff(&mut self, after: &Self) {
        if self.bindings == after.bindings && self.tainted == after.tainted {
            return;
        }
        for (k, v) in &after.bindings {
            if self.bindings.get(k) != Some(v) {
                self.taint(k);
            }
        }
        for k in &after.tainted {
            if !self.tainted.contains(k) {
                self.taint(k);
            }
        }
        let removed: Vec<String> = self
            .bindings
            .keys()
            .filter(|k| !after.bindings.contains_key(*k))
            .cloned()
            .collect();
        for k in removed {
            self.taint(&k);
        }
    }
}

/// Result of quote-aware shell expansion of one raw word.
#[derive(Clone, Debug)]
pub(super) struct ExpandedWord {
    pub(super) text: String,
    pub(super) raw: String,
    pub(super) dynamic: bool,
    pub(super) first_dynamic_pos: Option<usize>,
    pub(super) multi_component: bool,
    pub(super) unquoted_glob_risk: bool,
    pub(super) has_unexpanded_var: bool,
    pub(super) has_side_effect_assign: bool,
}

impl ExpandedWord {
    pub(super) fn static_prefix(&self) -> &str {
        self.first_dynamic_pos
            .and_then(|pos| self.text.get(..pos))
            .unwrap_or(self.text.as_str())
    }

    /// True if an unexpanded variable/command substitution is followed by a
    /// static suffix naming wsmp credentials (`.../credentials/wsmp.*` or
    /// `wsmp.json`/`wsmp.lock`/`wsmp.gen`), which can target credentials from
    /// any working directory.
    pub(super) fn dynamic_wsmp_suffix(&self) -> bool {
        if !self.has_unexpanded_var {
            return false;
        }
        let suffix = self
            .first_dynamic_pos
            .and_then(|pos| self.text.get(pos..))
            .unwrap_or(&self.text);
        let parts: Vec<&str> = suffix.split('/').filter(|p| !p.is_empty()).collect();
        for (i, part) in parts.iter().enumerate() {
            if matches!(*part, "wsmp.json" | "wsmp.lock" | "wsmp.gen") {
                return true;
            }
            if *part == "credentials" {
                let next = parts.get(i + 1).copied();
                if next.is_none()
                    || next.is_some_and(|n| {
                        n.starts_with("wsmp.")
                            || n.contains(['*', '?', '[', '$', '`'])
                            || n == ".credential-test.tmp"
                    })
                {
                    return true;
                }
            }
        }
        false
    }
}

pub(super) enum ParseOutcome {
    Parsed(ast::Program),
    NestingExceeded,
    Unparseable,
}

/// Tokenize once using `brush_parser`'s bounded iterative tokenizer, verify
/// structural nesting depth (heredoc-aware and comment-aware), and parse.
pub(super) fn parse_program_bounded(text: &str, shell: &str) -> ParseOutcome {
    if !matches!(shell, "sh" | "dash" | "bash" | "zsh" | "") {
        return ParseOutcome::Unparseable;
    }
    let sh_mode = matches!(shell, "sh" | "dash");
    let tok_opts = TokenizerOptions {
        sh_mode,
        ..TokenizerOptions::default()
    };
    let tokens = match tokenize_str_with_options(text, &tok_opts) {
        Ok(tokens) => tokens,
        Err(TokenizerError::ExpansionNestingTooDeep) => return ParseOutcome::NestingExceeded,
        Err(_) => return ParseOutcome::Unparseable,
    };
    if tokens_exceed_nesting_limit(&tokens, MAX_AST_DEPTH) {
        return ParseOutcome::NestingExceeded;
    }
    let parse_opts = ParserOptions {
        sh_mode,
        ..ParserOptions::default()
    };
    match parse_tokens(&tokens, &parse_opts) {
        Ok(program) => ParseOutcome::Parsed(program),
        Err(_) => ParseOutcome::Unparseable,
    }
}

/// Extract words for unparseable or non-POSIX commands without calling
/// `brush_parser`'s recursive grammar.
pub(super) fn loose_scan_words(text: &str) -> Vec<String> {
    let mut words = Vec::new();
    for variant in [text.to_owned()]
        .into_iter()
        .chain(super::super::classify::unquoted_texts(text))
    {
        for part in variant.split(|c: char| {
            c.is_whitespace() || matches!(c, ';' | '|' | '&' | '(' | ')' | '<' | '>' | '`')
        }) {
            if !part.is_empty() {
                words.push(part.to_owned());
            }
        }
    }
    words
}

const MAX_PARSE_TOKENS: usize = 4096;

fn tokens_exceed_nesting_limit(tokens: &[Token], max_depth: usize) -> bool {
    if tokens.len() > MAX_PARSE_TOKENS {
        return true;
    }
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum NestFrame {
        Paren,
        Brace,
        If,
        Case,
        Loop,
    }
    let mut stack: Vec<NestFrame> = Vec::new();
    let mut coproc_total = 0_usize;
    let mut ext_test_ops = 0_usize;
    let mut in_extended_test = false;
    let mut cmd_pos = true;
    let mut coproc_name_pending = false;
    let mut function_name_pending = false;
    let mut time_flag_pending = false;
    let mut idx = 0_usize;
    while let Some(tok) = tokens.get(idx) {
        idx += 1;
        if in_extended_test {
            match tok {
                Token::Operator(op, _) => match op.as_str() {
                    "&&" | "||" => {
                        ext_test_ops += 1;
                        if stack.len() + coproc_total + ext_test_ops > max_depth {
                            return true;
                        }
                    }
                    "(" => {
                        stack.push(NestFrame::Paren);
                        ext_test_ops += 1;
                        if stack.len() + coproc_total + ext_test_ops > max_depth {
                            return true;
                        }
                    }
                    ")" => {
                        if stack.last() == Some(&NestFrame::Paren) {
                            stack.pop();
                        }
                    }
                    ";" | "&" | "|" | "|&" | ";;" | ";&" | ";;&" => {
                        in_extended_test = false;
                        ext_test_ops = 0;
                        cmd_pos = true;
                    }
                    _ => {}
                },
                Token::Word(w, _) => {
                    if word_exceeds_nesting_limit(w, false, max_depth) {
                        return true;
                    }
                    match w.as_str() {
                        "]]" => {
                            in_extended_test = false;
                            ext_test_ops = 0;
                            cmd_pos = false;
                        }
                        "!" => {
                            ext_test_ops += 1;
                            if stack.len() + coproc_total + ext_test_ops > max_depth {
                                return true;
                            }
                        }
                        _ => {}
                    }
                }
            }
            continue;
        }
        match tok {
            Token::Operator(op, _) => match op.as_str() {
                "<<" | "<<-" => {
                    // `brush_parser` emits `[tag, body, end_tag]` immediately after `<<`/`<<-`.
                    let tag = match tokens.get(idx) {
                        Some(Token::Word(tag, _)) => {
                            idx += 1;
                            Some(tag.as_str())
                        }
                        _ => None,
                    };
                    if let Some(Token::Word(body, _)) = tokens.get(idx) {
                        idx += 1;
                        let quoted_tag = tag.is_some_and(|t| t.contains(['\'', '"', '\\']));
                        if !quoted_tag && word_exceeds_nesting_limit(body, true, max_depth) {
                            return true;
                        }
                    }
                    if matches!(tokens.get(idx), Some(Token::Word(_, _))) {
                        idx += 1;
                    }
                }
                "(" | "((" => {
                    stack.push(NestFrame::Paren);
                    cmd_pos = true;
                    coproc_name_pending = false;
                    function_name_pending = false;
                    time_flag_pending = false;
                    if stack.len() + coproc_total > max_depth {
                        return true;
                    }
                }
                ")" | "))" => {
                    if stack.last() == Some(&NestFrame::Paren) {
                        stack.pop();
                    }
                    cmd_pos = true;
                    coproc_name_pending = false;
                    function_name_pending = false;
                    time_flag_pending = false;
                }
                "\n" => {
                    cmd_pos = true;
                    time_flag_pending = false;
                }
                ";" | "&" | "|" | "&&" | "||" | "|&" | ";;" | ";&" | ";;&" => {
                    cmd_pos = true;
                    coproc_name_pending = false;
                    function_name_pending = false;
                    time_flag_pending = false;
                }
                _ => {
                    coproc_name_pending = false;
                    function_name_pending = false;
                    time_flag_pending = false;
                }
            },
            Token::Word(w, _) => {
                if word_exceeds_nesting_limit(w, false, max_depth) {
                    return true;
                }
                if function_name_pending {
                    // `function NAME COMPOUND` accepts any word (even a reserved word) as NAME
                    // and keeps `cmd_pos = true` so the compound body is tracked.
                    function_name_pending = false;
                    continue;
                }
                if time_flag_pending {
                    time_flag_pending = false;
                    if w == "-p" {
                        continue;
                    }
                }
                if cmd_pos {
                    match w.as_str() {
                        "[[" => {
                            in_extended_test = true;
                            ext_test_ops = 0;
                            cmd_pos = false;
                            coproc_name_pending = false;
                        }
                        "{" => {
                            stack.push(NestFrame::Brace);
                            cmd_pos = true;
                            coproc_name_pending = false;
                            if stack.len() + coproc_total > max_depth {
                                return true;
                            }
                        }
                        "if" => {
                            stack.push(NestFrame::If);
                            cmd_pos = true;
                            coproc_name_pending = false;
                            if stack.len() + coproc_total > max_depth {
                                return true;
                            }
                        }
                        "while" | "until" => {
                            stack.push(NestFrame::Loop);
                            cmd_pos = true;
                            coproc_name_pending = false;
                            if stack.len() + coproc_total > max_depth {
                                return true;
                            }
                        }
                        "for" | "select" => {
                            stack.push(NestFrame::Loop);
                            cmd_pos = false;
                            coproc_name_pending = false;
                            if stack.len() + coproc_total > max_depth {
                                return true;
                            }
                        }
                        "case" => {
                            stack.push(NestFrame::Case);
                            cmd_pos = false;
                            coproc_name_pending = false;
                            if stack.len() + coproc_total > max_depth {
                                return true;
                            }
                        }
                        "coproc" => {
                            coproc_total += 1;
                            cmd_pos = true;
                            coproc_name_pending = true;
                            if stack.len() + coproc_total > max_depth {
                                return true;
                            }
                        }
                        "function" => {
                            cmd_pos = true;
                            coproc_name_pending = false;
                            function_name_pending = true;
                        }
                        "time" => {
                            cmd_pos = true;
                            coproc_name_pending = false;
                            time_flag_pending = true;
                        }
                        "}" => {
                            if stack.last() == Some(&NestFrame::Brace) {
                                stack.pop();
                            }
                            cmd_pos = false;
                            coproc_name_pending = false;
                        }
                        "fi" => {
                            if stack.last() == Some(&NestFrame::If) {
                                stack.pop();
                            }
                            cmd_pos = false;
                            coproc_name_pending = false;
                        }
                        "esac" => {
                            if stack.last() == Some(&NestFrame::Case) {
                                stack.pop();
                            }
                            cmd_pos = false;
                            coproc_name_pending = false;
                        }
                        "done" => {
                            if stack.last() == Some(&NestFrame::Loop) {
                                stack.pop();
                            }
                            cmd_pos = false;
                            coproc_name_pending = false;
                        }
                        "then" | "do" | "else" | "elif" | "!" => {
                            cmd_pos = true;
                            coproc_name_pending = false;
                        }
                        _ => {
                            if coproc_name_pending {
                                // Named coproc (`coproc NAME COMPOUND`): consume optional NAME
                                // and keep `cmd_pos = true` so the compound body is tracked.
                                coproc_name_pending = false;
                            } else {
                                cmd_pos = false;
                            }
                        }
                    }
                }
            }
        }
    }
    false
}

/// Check nested expansion/bracket count (`$(...)`, `$((...))`, `${...}`, `$[...]`)
/// inside a single shell word or expanding heredoc body before calling
/// `brush_parser::word::parse` / `parse_heredoc`.
///
/// Once an expansion (`$(`, `${`, `$[`) is entered (outside top-level single quotes
/// `'...'` / `$'...'` when `!heredoc`), every `(`, `{`, `[` byte is counted
/// monotonically so quoted closing brackets (`')'`, `"}"`, `']'`) can never deflate
/// the depth counter.
fn word_exceeds_nesting_limit(word: &str, heredoc: bool, max_depth: usize) -> bool {
    if !word.contains(['$', '`']) {
        return false;
    }
    let bytes = word.as_bytes();
    let mut in_expansion = false;
    let mut openers = 0_usize;
    let mut in_single = false;
    let mut in_double = false;
    let mut i = 0_usize;
    while i < bytes.len() {
        let b = bytes[i];
        if in_single {
            if b == b'\'' {
                in_single = false;
            }
            i += 1;
            continue;
        }
        if b == b'\\' {
            i += 2;
            continue;
        }
        if !heredoc && !in_expansion {
            if !in_double && b == b'$' && bytes.get(i + 1) == Some(&b'\'') {
                // Skip ANSI-C quoted literal `$'...'` (backslash-escaped).
                i += 2;
                while i < bytes.len() {
                    if bytes[i] == b'\\' {
                        i += 2;
                        continue;
                    }
                    let done = bytes[i] == b'\'';
                    i += 1;
                    if done {
                        break;
                    }
                }
                continue;
            }
            if !in_double && b == b'\'' {
                in_single = true;
                i += 1;
                continue;
            }
            if b == b'"' {
                in_double = !in_double;
                i += 1;
                continue;
            }
        }
        if !in_expansion {
            if b == b'$' && matches!(bytes.get(i + 1), Some(b'(' | b'{' | b'[')) {
                in_expansion = true;
                openers = 1;
                if openers > max_depth {
                    return true;
                }
                i += 2;
                continue;
            }
            i += 1;
            continue;
        }
        if matches!(b, b'(' | b'{' | b'[') {
            openers += 1;
            if openers > max_depth {
                return true;
            }
        }
        i += 1;
    }
    false
}

/// Quote-aware expansion of a regular command word.
pub(super) fn expand_word(raw: &str, vars: &VarEnv) -> ExpandedWord {
    expand_inner(raw, vars, false)
}

/// Quote-aware expansion of an assignment RHS (`VAR=rhs`): no globbing or
/// word splitting; unquoted leading tilde and known `$VAR`/`${VAR}` expand.
pub(super) fn expand_assignment_rhs(raw: &str, vars: &VarEnv) -> ExpandedWord {
    expand_inner(raw, vars, true)
}

fn expand_inner(raw: &str, vars: &VarEnv, assignment_rhs: bool) -> ExpandedWord {
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum State {
        Normal,
        Single,
        Double,
    }

    let mut text = String::new();
    let mut dynamic = false;
    let mut first_dynamic_pos: Option<usize> = None;
    let mut multi_component = false;
    let mut unquoted_glob_risk = false;
    let mut has_unexpanded_var = false;
    let mut has_side_effect_assign = false;

    let mut mark_dynamic = |pos: usize, multi: bool, glob: bool, is_var: bool| {
        dynamic = true;
        first_dynamic_pos.get_or_insert(pos);
        multi_component |= multi;
        unquoted_glob_risk |= glob;
        has_unexpanded_var |= is_var;
    };

    let mut chars = raw.chars().peekable();

    // Unquoted leading tilde (`~`, `~/...`, `~user/...`).
    if let Some(rest) = raw.strip_prefix('~') {
        let prefix_end = rest.find('/').unwrap_or(rest.len());
        let user_part = &rest[..prefix_end];
        if !user_part.contains(['\'', '"', '\\']) {
            if user_part.is_empty() {
                chars.next();
                if let Some(home) = vars.lookup_home() {
                    text.push_str(&home);
                } else {
                    mark_dynamic(text.len(), true, !assignment_rhs, true);
                    text.push('~');
                }
            } else if user_part
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.'))
            {
                for _ in 0..=user_part.chars().count() {
                    chars.next();
                }
                if let Some(home) = user_home(user_part) {
                    text.push_str(&home);
                } else {
                    mark_dynamic(text.len(), true, !assignment_rhs, false);
                    text.push('~');
                    text.push_str(user_part);
                }
            } else {
                chars.next();
                mark_dynamic(text.len(), true, !assignment_rhs, false);
                text.push('~');
            }
        }
    }

    let mut state = State::Normal;
    while let Some(ch) = chars.next() {
        match state {
            State::Single => match ch {
                '\'' => state = State::Normal,
                _ => text.push(ch),
            },
            State::Double => match ch {
                '"' => state = State::Normal,
                '\\' => match chars.next() {
                    Some('\n') => {}
                    Some(next @ ('$' | '`' | '"' | '\\')) => text.push(next),
                    Some(next) => {
                        text.push('\\');
                        text.push(next);
                    }
                    None => text.push('\\'),
                },
                '$' => expand_dollar(
                    &mut chars,
                    vars,
                    false,
                    &mut text,
                    &mut mark_dynamic,
                    &mut has_side_effect_assign,
                ),
                '`' => {
                    mark_dynamic(text.len(), true, false, true);
                    text.push('`');
                    consume_backtick(&mut chars, &mut text);
                }
                _ => text.push(ch),
            },
            State::Normal => match ch {
                '\'' => state = State::Single,
                '"' => state = State::Double,
                '\\' => match chars.next() {
                    Some('\n') => {}
                    Some(next) => text.push(next),
                    None => text.push('\\'),
                },
                '$' if chars.peek() == Some(&'\'') => {
                    chars.next();
                    // ANSI-C `$'...'` is a static single-quoted string with C escapes
                    // (no variable expansion, no globbing). Fail closed only if
                    // unclosed or NUL-truncated.
                    if !decode_ansi_c(&mut chars, &mut text) {
                        mark_dynamic(text.len(), true, false, false);
                    }
                }
                '$' if chars.peek() == Some(&'"') => {
                    chars.next();
                    state = State::Double;
                }
                '$' => expand_dollar(
                    &mut chars,
                    vars,
                    !assignment_rhs,
                    &mut text,
                    &mut mark_dynamic,
                    &mut has_side_effect_assign,
                ),
                '`' => {
                    mark_dynamic(text.len(), true, !assignment_rhs, true);
                    text.push('`');
                    consume_backtick(&mut chars, &mut text);
                }
                '*' if !assignment_rhs => {
                    let multi = chars.peek() == Some(&'*');
                    mark_dynamic(text.len(), multi, true, false);
                    text.push('*');
                }
                '?' | '[' if !assignment_rhs => {
                    mark_dynamic(text.len(), false, true, false);
                    text.push(ch);
                }
                '{' if !assignment_rhs => {
                    let rest: String = chars.clone().collect();
                    let multi = rest
                        .find('}')
                        .is_some_and(|end| rest[..end].contains('/') || rest[..end].contains(".."));
                    mark_dynamic(text.len(), multi, false, false);
                    text.push('{');
                }
                '}' if !assignment_rhs => {
                    mark_dynamic(text.len(), false, false, false);
                    text.push('}');
                }
                _ => text.push(ch),
            },
        }
    }

    if state != State::Normal {
        mark_dynamic(text.len(), true, !assignment_rhs, false);
    }

    ExpandedWord {
        text,
        raw: raw.to_owned(),
        dynamic,
        first_dynamic_pos,
        multi_component,
        unquoted_glob_risk,
        has_unexpanded_var,
        has_side_effect_assign,
    }
}

fn expand_dollar(
    chars: &mut std::iter::Peekable<std::str::Chars<'_>>,
    vars: &VarEnv,
    unquoted: bool,
    text: &mut String,
    mark_dynamic: &mut impl FnMut(usize, bool, bool, bool),
    has_side_effect_assign: &mut bool,
) {
    match chars.peek().copied() {
        Some('(') => {
            let start = text.len();
            text.push('$');
            consume_balanced(chars, text, '(', ')');
            let inner = &text[start..];
            // A pure literal arithmetic expansion `$((...))` (digits, whitespace,
            // arithmetic operators, and parens only) always evaluates to an integer
            // and cannot expand globs or multi-component paths.
            let pure_arith = inner
                .strip_prefix("$((")
                .and_then(|s| s.strip_suffix("))"))
                .is_some_and(|body| {
                    !body.is_empty()
                        && body.bytes().all(|b| {
                            b.is_ascii_digit()
                                || matches!(
                                    b,
                                    b' ' | b'\t' | b'+' | b'-' | b'*' | b'/' | b'%' | b'(' | b')'
                                )
                        })
                });
            mark_dynamic(start, !pure_arith, unquoted && !pure_arith, !pure_arith);
        }
        Some('[') => {
            mark_dynamic(text.len(), true, unquoted, true);
            text.push('$');
            consume_balanced(chars, text, '[', ']');
        }
        Some('{') => {
            chars.next();
            let mut inner = String::new();
            consume_braced(chars, &mut inner);
            if is_valid_ident(&inner) {
                emit_lookup(&inner, true, vars, unquoted, text, mark_dynamic);
                return;
            }
            // Resolve `${VAR:-default}` / `${VAR-default}` ONLY when `VAR` is provably
            // known (non-empty for `:-`, any known literal for `-`).
            let name_len = inner
                .bytes()
                .take_while(|b| b.is_ascii_alphanumeric() || *b == b'_')
                .count();
            let name = &inner[..name_len];
            let tail = &inner[name_len..];
            if is_valid_ident(name) {
                if tail.starts_with(":=") || tail.starts_with('=') {
                    *has_side_effect_assign = true;
                } else if let Some(val) = vars.lookup(name)
                    && ((tail.starts_with(":-") && !val.is_empty())
                        || (tail.starts_with('-') && !tail.starts_with("--")))
                {
                    emit_resolved(&val, unquoted, text, mark_dynamic);
                    return;
                }
            }
            mark_dynamic(text.len(), true, unquoted, true);
            text.push_str("${");
            text.push_str(&inner);
            text.push('}');
        }
        Some(c) if c.is_ascii_alphabetic() || c == '_' => {
            let mut name = String::new();
            while let Some(c) = chars.next_if(|c| c.is_ascii_alphanumeric() || *c == '_') {
                name.push(c);
            }
            emit_lookup(&name, false, vars, unquoted, text, mark_dynamic);
        }
        Some(c)
            if c.is_ascii_digit() || matches!(c, '@' | '*' | '#' | '?' | '-' | '$' | '!' | '_') =>
        {
            chars.next();
            mark_dynamic(text.len(), true, unquoted, true);
            text.push('$');
            text.push(c);
        }
        _ => text.push('$'),
    }
}

fn emit_resolved(
    val: &str,
    unquoted: bool,
    text: &mut String,
    mark_dynamic: &mut impl FnMut(usize, bool, bool, bool),
) {
    if unquoted {
        if val.is_empty() {
            mark_dynamic(text.len(), false, true, false);
        } else if let Some(offset) = val.find([' ', '\t', '\n', '*', '?', '[']) {
            mark_dynamic(text.len() + offset, val.contains("**"), true, false);
        }
    }
    text.push_str(val);
}

fn emit_lookup(
    name: &str,
    braced: bool,
    vars: &VarEnv,
    unquoted: bool,
    text: &mut String,
    mark_dynamic: &mut impl FnMut(usize, bool, bool, bool),
) {
    if let Some(val) = vars.lookup(name) {
        emit_resolved(&val, unquoted, text, mark_dynamic);
    } else {
        mark_dynamic(text.len(), true, unquoted, true);
        if braced {
            text.push_str("${");
            text.push_str(name);
            text.push('}');
        } else {
            text.push('$');
            text.push_str(name);
        }
    }
}

fn consume_balanced(
    chars: &mut std::iter::Peekable<std::str::Chars<'_>>,
    out: &mut String,
    open: char,
    close: char,
) {
    let mut depth = 0_u32;
    let mut quote: Option<char> = None;
    let mut escaped = false;
    for ch in chars.by_ref() {
        out.push(ch);
        if escaped {
            escaped = false;
            continue;
        }
        if ch == '\\' && quote != Some('\'') {
            escaped = true;
            continue;
        }
        if let Some(q) = quote {
            if ch == q {
                quote = None;
            }
            continue;
        }
        if ch == '\'' || ch == '"' {
            quote = Some(ch);
        } else if ch == open {
            depth += 1;
        } else if ch == close {
            depth = depth.saturating_sub(1);
            if depth == 0 {
                break;
            }
        }
    }
}

fn consume_braced(chars: &mut std::iter::Peekable<std::str::Chars<'_>>, out: &mut String) {
    let mut depth = 1_u32;
    let mut quote: Option<char> = None;
    let mut escaped = false;
    for ch in chars.by_ref() {
        if escaped {
            escaped = false;
            out.push(ch);
            continue;
        }
        if ch == '\\' && quote != Some('\'') {
            escaped = true;
            out.push(ch);
            continue;
        }
        if let Some(q) = quote {
            if ch == q {
                quote = None;
            }
            out.push(ch);
            continue;
        }
        match ch {
            '\'' | '"' => {
                quote = Some(ch);
                out.push(ch);
            }
            '{' => {
                depth += 1;
                out.push(ch);
            }
            '}' => {
                depth -= 1;
                if depth == 0 {
                    break;
                }
                out.push(ch);
            }
            _ => out.push(ch),
        }
    }
}

fn consume_backtick(chars: &mut std::iter::Peekable<std::str::Chars<'_>>, out: &mut String) {
    let mut escaped = false;
    for ch in chars.by_ref() {
        out.push(ch);
        if escaped {
            escaped = false;
            continue;
        }
        if ch == '\\' {
            escaped = true;
            continue;
        }
        if ch == '`' {
            break;
        }
    }
}

pub(super) fn is_valid_ident(name: &str) -> bool {
    let mut bytes = name.bytes();
    let Some(first) = bytes.next() else {
        return false;
    };
    (first.is_ascii_alphabetic() || first == b'_')
        && bytes.all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

/// Extract command-substitution bodies (`$(...)` and backticks) from a raw word
/// or expanding heredoc body. Returns `None` (fail closed) if expansion nesting
/// exceeds `MAX_AST_DEPTH`.
pub(super) fn command_substitutions(word: &str, heredoc: bool) -> Option<Vec<String>> {
    command_substitutions_bounded(word, heredoc, 0)
}

fn command_substitutions_bounded(word: &str, heredoc: bool, depth: usize) -> Option<Vec<String>> {
    if depth >= MAX_AST_DEPTH || word_exceeds_nesting_limit(word, heredoc, MAX_AST_DEPTH) {
        return None;
    }
    fn collect(
        word: &str,
        pieces: &[brush_parser::word::WordPieceWithSource],
        depth: usize,
        out: &mut Vec<String>,
    ) -> bool {
        use brush_parser::word::WordPiece;
        for piece in pieces {
            match &piece.piece {
                WordPiece::CommandSubstitution(body)
                | WordPiece::BackquotedCommandSubstitution(body) => out.push(body.clone()),
                WordPiece::DoubleQuotedSequence(inner)
                | WordPiece::GettextDoubleQuotedSequence(inner) => {
                    if !collect(word, inner, depth, out) {
                        return false;
                    }
                }
                WordPiece::ArithmeticExpression(expr) => {
                    let Some(nested) = command_substitutions_bounded(&expr.value, false, depth + 1)
                    else {
                        return false;
                    };
                    out.extend(nested);
                }
                WordPiece::ParameterExpansion(_) => {
                    let text = word.get(piece.start_index..piece.end_index).unwrap_or(word);
                    if let Some(inner) = text.strip_prefix("${").and_then(|t| t.strip_suffix('}')) {
                        let Some(nested) = command_substitutions_bounded(inner, false, depth + 1)
                        else {
                            return false;
                        };
                        out.extend(nested);
                    }
                }
                WordPiece::Text(_)
                | WordPiece::SingleQuotedText(_)
                | WordPiece::AnsiCQuotedText(_)
                | WordPiece::TildeExpansion(_)
                | WordPiece::EscapeSequence(_) => {}
            }
        }
        true
    }
    let options = ParserOptions {
        sh_mode: false,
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
            if !collect(word, &pieces, depth, &mut bodies) {
                return None;
            }
            Some(bodies)
        }
        Err(_) => Some(balanced_substitutions(word)),
    }
}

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

/// Decode Bash ANSI-C `$'...'` escapes into literal text. Returns `true` if
/// cleanly closed with no NUL byte; returns `false` (pushing the pre-NUL
/// literal prefix) if unclosed or containing a NUL byte so callers fail closed.
fn decode_ansi_c(chars: &mut std::iter::Peekable<std::str::Chars<'_>>, out: &mut String) -> bool {
    let mut bytes = Vec::new();
    let consume_rest_on_nul =
        |chars: &mut std::iter::Peekable<std::str::Chars<'_>>, bytes: &[u8], out: &mut String| {
            out.push_str(&String::from_utf8_lossy(bytes));
            while let Some(c) = chars.next() {
                if c == '\\' {
                    chars.next();
                } else if c == '\'' {
                    break;
                }
            }
            false
        };
    while let Some(ch) = chars.next() {
        if ch == '\'' {
            out.push_str(&String::from_utf8_lossy(&bytes));
            return true;
        }
        if ch != '\\' {
            let mut buf = [0u8; 4];
            bytes.extend_from_slice(ch.encode_utf8(&mut buf).as_bytes());
            continue;
        }
        let Some(esc) = chars.next() else {
            out.push_str(&String::from_utf8_lossy(&bytes));
            return false;
        };
        match esc {
            'a' => bytes.push(0x07),
            'b' => bytes.push(0x08),
            'e' | 'E' => bytes.push(0x1b),
            'f' => bytes.push(0x0c),
            'n' => bytes.push(b'\n'),
            'r' => bytes.push(b'\r'),
            't' => bytes.push(b'\t'),
            'v' => bytes.push(0x0b),
            '\\' | '\'' | '"' | '?' => bytes.push(esc as u8),
            'c' => {
                let Some(ctrl) = chars.next() else {
                    out.push_str(&String::from_utf8_lossy(&bytes));
                    return false;
                };
                let byte = (ctrl as u8) & 0x1f;
                if byte == 0 {
                    return consume_rest_on_nul(chars, &bytes, out);
                }
                bytes.push(byte);
            }
            'x' | 'X' => {
                let mut val = 0u8;
                let mut digits = 0;
                for _ in 0..2 {
                    let Some(d) = chars.peek().and_then(|c| c.to_digit(16)) else {
                        break;
                    };
                    chars.next();
                    val = (val << 4) | (d as u8);
                    digits += 1;
                }
                if digits == 0 {
                    bytes.push(b'\\');
                    bytes.push(esc as u8);
                } else if val == 0 {
                    return consume_rest_on_nul(chars, &bytes, out);
                } else {
                    bytes.push(val);
                }
            }
            'u' | 'U' => {
                let max = if esc == 'u' { 4 } else { 8 };
                let mut val = 0u32;
                let mut digits = 0;
                for _ in 0..max {
                    let Some(d) = chars.peek().and_then(|c| c.to_digit(16)) else {
                        break;
                    };
                    chars.next();
                    val = (val << 4) | d;
                    digits += 1;
                }
                if digits == 0 {
                    bytes.push(b'\\');
                    bytes.push(esc as u8);
                } else if val == 0 {
                    return consume_rest_on_nul(chars, &bytes, out);
                } else if let Some(c) = char::from_u32(val) {
                    let mut buf = [0u8; 4];
                    bytes.extend_from_slice(c.encode_utf8(&mut buf).as_bytes());
                }
            }
            '0'..='7' => {
                let mut val = esc.to_digit(8).unwrap_or(0);
                for _ in 0..2 {
                    let Some(d) = chars.peek().and_then(|c| c.to_digit(8)) else {
                        break;
                    };
                    chars.next();
                    val = (val << 3) | d;
                }
                let byte = (val & 0xff) as u8;
                if byte == 0 {
                    return consume_rest_on_nul(chars, &bytes, out);
                }
                bytes.push(byte);
            }
            _ => {
                bytes.push(b'\\');
                let mut buf = [0u8; 4];
                bytes.extend_from_slice(esc.encode_utf8(&mut buf).as_bytes());
            }
        }
    }
    out.push_str(&String::from_utf8_lossy(&bytes));
    false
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
