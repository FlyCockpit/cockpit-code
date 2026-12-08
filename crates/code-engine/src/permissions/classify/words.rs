//! Shell words as the program receives them: quotes and escapes removed,
//! and expanded from an environment where that is static.

/// Reduce literal shell quoting/escaping without performing expansion.
/// Unknown expansion must never hide flags behind an ordinary grant.
pub(super) fn normalize_literal_word(word: &str) -> Option<String> {
    expand_word(word, None)
}

/// The value of an environment variable, as the command gets it.
pub(crate) type Env<'a> = &'a dyn Fn(&str) -> Option<String>;

/// The value of `word` as the shell passes it, with `$NAME`, `${NAME}` and a
/// leading `~` expanded from `env` when given. None for any other expansion,
/// an unset variable, an empty unquoted value, or an unquoted value that
/// field splitting or globbing would change: then the word has no single
/// static value.
pub(crate) fn expand_word(word: &str, env: Option<Env<'_>>) -> Option<String> {
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum State {
        Normal,
        Single,
        Double,
    }

    let mut state = State::Normal;
    let mut out = String::new();
    let mut chars = word.chars().peekable();
    // zsh expands a leading `=cmd` to the command's path.
    if env.is_some() && word.starts_with('=') {
        return None;
    }
    if let Some(env) = env
        && word.starts_with('~')
    {
        chars.next();
        if !matches!(chars.peek(), None | Some('/')) {
            return None;
        }
        out.push_str(&env("HOME").filter(|home| !home.is_empty())?);
    }
    while let Some(ch) = chars.next() {
        match state {
            State::Normal => match ch {
                '\'' => state = State::Single,
                '"' => state = State::Double,
                '\\' => match chars.next() {
                    Some('\n') => {}
                    Some(next) => out.push(next),
                    None => return None,
                },
                '$' if env.is_some() => {
                    let value = variable(&mut chars, env?)?;
                    if value.is_empty() || value.contains([' ', '\t', '\n', '*', '?', '[', ']']) {
                        return None;
                    }
                    out.push_str(&value);
                }
                '$' | '`' | '*' | '?' | '[' | ']' | '{' | '}' | '~' => {
                    return None;
                }
                _ => out.push(ch),
            },
            State::Single => match ch {
                '\'' => state = State::Normal,
                _ => out.push(ch),
            },
            State::Double => match ch {
                '"' => state = State::Normal,
                '$' if env.is_some() => out.push_str(&variable(&mut chars, env?)?),
                '$' | '`' => {
                    return None;
                }
                '\\' => match chars.next() {
                    Some('\n') => {}
                    Some(next @ ('$' | '`' | '"' | '\\')) => out.push(next),
                    Some(next) => {
                        out.push('\\');
                        out.push(next);
                    }
                    None => return None,
                },
                _ => out.push(ch),
            },
        }
    }

    (state == State::Normal).then_some(out)
}

/// The value of the `NAME` or `{NAME}` after a `$`; None for special
/// parameters, operators and unset variables.
fn variable(
    chars: &mut std::iter::Peekable<std::str::Chars<'_>>,
    env: &dyn Fn(&str) -> Option<String>,
) -> Option<String> {
    let braced = chars.next_if_eq(&'{').is_some();
    let mut name = String::new();
    while let Some(ch) = chars.next_if(|c| c.is_ascii_alphanumeric() || *c == '_') {
        name.push(ch);
    }
    if name.is_empty()
        || name.starts_with(|c: char| c.is_ascii_digit())
        || (braced && chars.next() != Some('}'))
        // zsh reads `$x:h` and `$x[1]` as modifiers and subscripts.
        || (!braced && matches!(chars.peek(), Some(':' | '[')))
    {
        return None;
    }
    env(&name)
}

/// The quote-reduced text of `word` before its first expansion or glob:
/// `/a/out''puts/x.t?` gives `/a/outputs/x.t`. The path that word names
/// starts with this text whatever the expansion yields.
pub(super) fn literal_prefix(word: &str) -> String {
    let mut out = String::new();
    let mut single = false;
    let mut double = false;
    let mut chars = word.chars();
    while let Some(ch) = chars.next() {
        match ch {
            '\'' if !double => single = !single,
            _ if single => out.push(ch),
            '"' => double = !double,
            '$' | '`' => break,
            '*' | '?' | '[' | ']' | '{' | '}' | '~' if !double => break,
            '\\' => match chars.next() {
                Some('\n') => {}
                Some(next) if !double || matches!(next, '$' | '`' | '"' | '\\') => out.push(next),
                Some(next) => {
                    out.push('\\');
                    out.push(next);
                }
                None => break,
            },
            _ => out.push(ch),
        }
    }
    out
}
