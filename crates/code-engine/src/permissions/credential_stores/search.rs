//! Option-arity tables and path-root extraction for search and recursive utilities.
use super::shell_vars::ExpandedWord;

pub(super) enum SearchPath<'a> {
    Word(&'a ExpandedWord),
    /// Value attached to an option (`-f<path>`, `--file=<path>`, `--ignore-file=<path>`).
    Attached {
        text: &'a str,
        prefix_len: usize,
        parent: &'a ExpandedWord,
    },
}

pub(super) struct SearchRoots<'a> {
    pub(super) paths: Vec<SearchPath<'a>>,
    pub(super) implicit: bool,
    pub(super) uncertain: bool,
    pub(super) recursive: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SearchOption {
    Flag,
    Value,
    Pattern,
    File,
    PatternFile,
    Unknown,
}

pub(super) fn recursive_program(program: &str, args: &[ExpandedWord]) -> bool {
    match program {
        "cp" => args.iter().any(|arg| {
            let text = arg.text.as_str();
            matches!(text, "--recursive" | "--archive")
                || (text.starts_with('-')
                    && !text.starts_with("--")
                    && text[1..].chars().all(|c| c.is_ascii_alphabetic())
                    && text[1..].contains(['r', 'R', 'a']))
        }),
        "tar" | "zip" | "rsync" | "scp" | "find" | "rg" | "ag" | "ack" => true,
        _ => false,
    }
}

fn short_option(program: &str, flag: char) -> SearchOption {
    use SearchOption::*;
    match program {
        "grep" => match flag {
            'e' => Pattern,
            'f' => PatternFile,
            'A' | 'B' | 'C' | 'm' | 'd' | 'D' => Value,
            'E'
            | 'F'
            | 'G'
            | 'P'
            | 'i'
            | 'w'
            | 'x'
            | 'z'
            | 's'
            | 'v'
            | 'V'
            | 'b'
            | 'n'
            | 'H'
            | 'h'
            | 'o'
            | 'q'
            | 'a'
            | 'I'
            | 'r'
            | 'R'
            | 'L'
            | 'l'
            | 'c'
            | 'T'
            | 'Z'
            | 'U'
            | '0'..='9' => Flag,
            _ => Unknown,
        },
        "rg" => match flag {
            'e' => Pattern,
            'f' => PatternFile,
            'A' | 'B' | 'C' | 'm' | 'E' | 'j' | 'g' | 'd' | 't' | 'T' | 'M' | 'r' => Value,
            'z' | 's' | 'F' | 'i' | 'v' | 'x' | 'U' | 'P' | 'S' | 'a' | 'w' | 'L' | '.' | 'u'
            | 'b' | 'h' | 'n' | 'N' | '0' | 'o' | 'p' | 'q' | 'H' | 'I' | 'c' | 'l' | 'V' => Flag,
            _ => Unknown,
        },
        _ => Unknown,
    }
}

fn long_option(program: &str, name: &str) -> SearchOption {
    use SearchOption::*;
    match program {
        "grep" => match name {
            "regexp" => Pattern,
            "file" => PatternFile,
            "exclude-from" => File,
            // grep's color argument is optional and accepted only after '='.
            "color" | "colour" => Flag,
            "max-count" | "after-context" | "before-context" | "context" | "label"
            | "binary-files" | "directories" | "devices" | "include" | "exclude"
            | "exclude-dir" | "group-separator" => Value,
            "extended-regexp"
            | "fixed-strings"
            | "basic-regexp"
            | "perl-regexp"
            | "ignore-case"
            | "no-ignore-case"
            | "word-regexp"
            | "line-regexp"
            | "null-data"
            | "no-messages"
            | "invert-match"
            | "version"
            | "help"
            | "byte-offset"
            | "line-number"
            | "line-buffered"
            | "with-filename"
            | "no-filename"
            | "only-matching"
            | "quiet"
            | "silent"
            | "text"
            | "recursive"
            | "dereference-recursive"
            | "files-without-match"
            | "files-with-matches"
            | "count"
            | "initial-tab"
            | "null"
            | "no-group-separator"
            | "binary" => Flag,
            _ => Unknown,
        },
        "rg" => match name {
            "regexp" => Pattern,
            "file" => PatternFile,
            "ignore-file" => File,
            "dfa-size-limit"
            | "encoding"
            | "engine"
            | "max-count"
            | "regex-size-limit"
            | "threads"
            | "glob"
            | "iglob"
            | "max-depth"
            | "maxdepth"
            | "max-filesize"
            | "type"
            | "type-not"
            | "type-add"
            | "type-clear"
            | "type-del"
            | "after-context"
            | "before-context"
            | "context"
            | "color"
            | "colors"
            | "context-separator"
            | "field-context-separator"
            | "field-match-separator"
            | "hyperlink-format"
            | "max-columns"
            | "path-separator"
            | "replace"
            | "sort"
            | "sortr"
            | "generate" => Value,
            "search-zip"
            | "no-search-zip"
            | "case-sensitive"
            | "crlf"
            | "no-crlf"
            | "fixed-strings"
            | "no-fixed-strings"
            | "ignore-case"
            | "invert-match"
            | "no-invert-match"
            | "line-regexp"
            | "mmap"
            | "no-mmap"
            | "multiline"
            | "no-multiline"
            | "multiline-dotall"
            | "no-multiline-dotall"
            | "unicode"
            | "no-unicode"
            | "null-data"
            | "pcre2"
            | "no-pcre2"
            | "smart-case"
            | "stop-on-nonmatch"
            | "text"
            | "no-text"
            | "word-regexp"
            | "auto-hybrid-regex"
            | "no-auto-hybrid-regex"
            | "pcre2-unicode"
            | "no-pcre2-unicode"
            | "binary"
            | "no-binary"
            | "follow"
            | "no-follow"
            | "glob-case-insensitive"
            | "no-glob-case-insensitive"
            | "hidden"
            | "no-hidden"
            | "ignore-file-case-insensitive"
            | "no-ignore-file-case-insensitive"
            | "ignore"
            | "no-ignore"
            | "ignore-dot"
            | "no-ignore-dot"
            | "ignore-exclude"
            | "no-ignore-exclude"
            | "ignore-files"
            | "no-ignore-files"
            | "ignore-global"
            | "no-ignore-global"
            | "ignore-parent"
            | "no-ignore-parent"
            | "ignore-vcs"
            | "no-ignore-vcs"
            | "require-git"
            | "no-require-git"
            | "one-file-system"
            | "no-one-file-system"
            | "unrestricted"
            | "block-buffered"
            | "no-block-buffered"
            | "byte-offset"
            | "no-byte-offset"
            | "column"
            | "no-column"
            | "heading"
            | "no-heading"
            | "help"
            | "include-zero"
            | "no-include-zero"
            | "line-buffered"
            | "no-line-buffered"
            | "line-number"
            | "no-line-number"
            | "max-columns-preview"
            | "no-max-columns-preview"
            | "no-context-separator"
            | "no-encoding"
            | "no-pre"
            | "null"
            | "only-matching"
            | "passthru"
            | "passthrough"
            | "pretty"
            | "quiet"
            | "trim"
            | "no-trim"
            | "vimgrep"
            | "with-filename"
            | "no-filename"
            | "sort-files"
            | "no-sort-files"
            | "count"
            | "count-matches"
            | "files-with-matches"
            | "files-without-match"
            | "json"
            | "no-json"
            | "debug"
            | "no-ignore-messages"
            | "ignore-messages"
            | "no-messages"
            | "messages"
            | "stats"
            | "no-stats"
            | "trace"
            | "no-config"
            | "pcre2-version"
            | "type-list"
            | "version" => Flag,
            _ => Unknown,
        },
        _ => Unknown,
    }
}

/// Parse a bounded known option vocabulary. Unknown arity keeps every operand
/// and the cwd in scope, so a newly supported utility option cannot hide a read.
pub(super) fn search_roots<'a>(program: &str, args: &'a [ExpandedWord]) -> Option<SearchRoots<'a>> {
    if program == "find" {
        let paths: Vec<_> = args
            .iter()
            .skip_while(|arg| matches!(arg.text.as_str(), "-H" | "-L" | "-P"))
            .take_while(|arg| !arg.text.starts_with('-') && !matches!(arg.text.as_str(), "!" | "("))
            .map(SearchPath::Word)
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
    let mut operands: Vec<&'a ExpandedWord> = Vec::new();
    let mut explicit_pattern = false;
    let mut recursive = false;
    let mut options = true;
    let mut args_iter = args.iter();
    while let Some(arg) = args_iter.next() {
        let text = arg.text.as_str();
        if options && text == "--" {
            options = false;
            continue;
        }
        if !options || !text.starts_with('-') || text == "-" {
            operands.push(arg);
            continue;
        }
        // rg --files reads paths without a positional search pattern.
        if program == "rg" && text == "--files" {
            explicit_pattern = true;
            continue;
        }
        let mut grep_directories = false;
        let (kind, attached) = if let Some(long) = text.strip_prefix("--") {
            let (name, value) = long.split_once('=').map_or((long, None), |(n, v)| {
                let prefix_len = 2 + n.len() + 1;
                (n, Some((v, prefix_len)))
            });
            recursive |= program == "grep" && matches!(name, "recursive" | "dereference-recursive");
            grep_directories = program == "grep" && name == "directories";
            (long_option(program, name), value)
        } else {
            let mut parsed = (SearchOption::Flag, None);
            for (at, flag) in text[1..].char_indices() {
                let kind = short_option(program, flag);
                recursive |= program == "grep" && matches!(flag, 'r' | 'R');
                if program == "grep" && flag == 'd' {
                    grep_directories = true;
                }
                if kind != SearchOption::Flag {
                    let prefix_len = 1 + at + flag.len_utf8();
                    let tail = &text[prefix_len..];
                    parsed = (kind, (!tail.is_empty()).then_some((tail, prefix_len)));
                    break;
                }
            }
            parsed
        };
        if kind == SearchOption::Unknown {
            let mut all_paths = Vec::new();
            for item in args {
                all_paths.push(SearchPath::Word(item));
                if let Some((before, value)) = item.text.split_once('=') {
                    all_paths.push(SearchPath::Attached {
                        text: value,
                        prefix_len: before.len() + 1,
                        parent: item,
                    });
                }
            }
            if let Some((tail, prefix_len)) = attached {
                all_paths.push(SearchPath::Attached {
                    text: tail,
                    prefix_len,
                    parent: arg,
                });
            }
            return Some(SearchRoots {
                paths: all_paths,
                implicit: true,
                uncertain: true,
                recursive: true,
            });
        }
        if kind == SearchOption::Flag {
            continue;
        }
        explicit_pattern |= matches!(kind, SearchOption::Pattern | SearchOption::PatternFile);
        let value = match attached {
            Some((tail, prefix_len)) => Some(SearchPath::Attached {
                text: tail,
                prefix_len,
                parent: arg,
            }),
            None => args_iter.next().map(SearchPath::Word),
        };
        if grep_directories {
            let action = value.as_ref().map(|v| match v {
                SearchPath::Word(w) => w.text.as_str(),
                SearchPath::Attached { text, .. } => *text,
            });
            if !matches!(action, Some("skip" | "read")) {
                recursive = true;
            }
        }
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
    paths.extend(operands.into_iter().map(SearchPath::Word));
    Some(SearchRoots {
        paths,
        implicit,
        uncertain: false,
        recursive,
    })
}
