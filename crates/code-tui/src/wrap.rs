//! Word-aware styled wrapping, adapted from FlyCockpit's Cockpit
//! (wrap separators retained for copying; grapheme clustering simplified),
//! and the short display forms of text, paths, byte counts and times.
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

/// One step of a walk over a line's characters or glyphs. Every loop over them
/// takes it, so that the tests see how the work grows with the line.
#[inline]
fn step() {
    #[cfg(test)]
    tests::STEPS.with(|steps| steps.set(steps.get() + 1));
}

/// Cluster zero-width marks, variation selectors and ZWJ sequences onto the
/// preceding scalar so wrapping never splits a visible glyph.
fn graphemes(text: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut join_next = false;
    for ch in text.chars() {
        step();
        let cp = ch as u32;
        let combining = (!ch.is_control() && ch.width().unwrap_or(0) == 0)
            || ch == '\u{200d}'
            || (0xFE00..=0xFE0F).contains(&cp)
            || (0x1F3FB..=0x1F3FF).contains(&cp);
        match out.last_mut() {
            Some(last) if combining || join_next => last.push(ch),
            _ => out.push(ch.to_string()),
        }
        join_next = ch == '\u{200d}';
    }
    out
}

/// Re-wrap styled lines at whitespace, hard-cutting only tokens wider than
/// the available width. `prefix` is prepended to every output row and
/// `cont_prefix` to continuation rows (instead of `prefix`).
pub fn wrap_lines(
    lines: Vec<Line<'static>>,
    width: usize,
    prefix: &[Span<'static>],
    cont_prefix: &[Span<'static>],
) -> Vec<Line<'static>> {
    wrap_lines_with_joins(lines, width, prefix, cont_prefix)
        .into_iter()
        .map(|(line, _)| line)
        .collect()
}

/// Alongside each row, retain whether whitespace separated it from the
/// preceding piece. A hard cut inside a long word needs no copy separator.
pub fn wrap_lines_with_joins(
    lines: Vec<Line<'static>>,
    width: usize,
    prefix: &[Span<'static>],
    cont_prefix: &[Span<'static>],
) -> Vec<(Line<'static>, bool)> {
    let pw = prefix.iter().map(|s| s.content.width()).sum::<usize>();
    let cw = cont_prefix.iter().map(|s| s.content.width()).sum::<usize>();
    let mut out = Vec::with_capacity(lines.len());
    for line in lines {
        let style = line.style;
        let avail = width.saturating_sub(pw).max(1);
        // ASCII measures the same as a string and per glyph.
        let ascii = line.spans.iter().all(|s| s.content.is_ascii());
        if ascii && line.spans.iter().map(|s| s.content.width()).sum::<usize>() <= avail {
            let mut spans = prefix.to_vec();
            spans.extend(line.spans);
            out.push((Line::from(spans).style(style), false));
            continue;
        }
        // Measure the line once and walk it: re-slicing the remaining spans
        // for every row made a long paragraph quadratic.
        let flat = Flat::new(&line.spans);
        if flat.fits(0, avail) {
            let mut spans = prefix.to_vec();
            spans.extend(line.spans);
            out.push((Line::from(spans).style(style), false));
            continue;
        }
        let mut start = Some(0);
        let mut first = true;
        let mut space_before = false;
        while let Some(at) = start {
            let (pre, w) = if first {
                (prefix, pw)
            } else {
                (cont_prefix, cw)
            };
            let (row, space_after, next) = flat.row(at, width.saturating_sub(w).max(1), first);
            let mut spans = pre.to_vec();
            spans.extend(row);
            out.push((Line::from(spans).style(style), space_before));
            first = false;
            space_before = space_after;
            start = next;
        }
    }
    out
}

type Glyph = (String, Vec<(char, Style)>);

/// A line measured once: its glyphs, where each starts among the scalars,
/// suffix widths, and which spaces a continuation row would trim.
struct Flat {
    glyphs: Vec<Glyph>,
    /// The first scalar of each glyph, plus the scalar count at the end.
    starts: Vec<usize>,
    /// A non-space scalar follows (or is) this one in its style run.
    run_has_text: Vec<bool>,
    /// The summed glyph widths from each glyph to the end.
    suffix: Vec<usize>,
}

impl Flat {
    fn new(spans: &[Span<'static>]) -> Self {
        let glyphs = flatten(spans);
        let mut starts = Vec::with_capacity(glyphs.len() + 1);
        let mut scalars = Vec::new();
        for (_, styled) in &glyphs {
            starts.push(scalars.len());
            scalars.extend_from_slice(styled);
        }
        starts.push(scalars.len());
        let mut run_has_text = vec![false; scalars.len()];
        for i in (0..scalars.len()).rev() {
            step();
            let (ch, style) = scalars[i];
            run_has_text[i] = ch != ' '
                || scalars
                    .get(i + 1)
                    .is_some_and(|&(_, next)| next == style && run_has_text[i + 1]);
        }
        let mut suffix = vec![0; glyphs.len() + 1];
        for i in (0..glyphs.len()).rev() {
            step();
            suffix[i] = suffix[i + 1] + glyphs[i].0.width();
        }
        Flat {
            glyphs,
            starts,
            run_has_text,
            suffix,
        }
    }

    /// Whether the glyphs from `start` on fit in `max_width` columns.
    /// Widths are summed per glyph, as the terminal lays them out.
    fn fits(&self, start: usize, max_width: usize) -> bool {
        self.suffix[start] <= max_width
    }

    /// The row starting at glyph `start` (a continuation takes the whole rest
    /// when it fits), whether whitespace ends it or starts the rest, and the
    /// glyph the next row starts at.
    fn row(
        &self,
        start: usize,
        max_width: usize,
        first: bool,
    ) -> (Vec<Span<'static>>, bool, Option<usize>) {
        let end = if !first && self.fits(start, max_width) {
            self.glyphs.len()
        } else {
            self.split_point(start, max_width)
        };
        let (head, tail) = (&self.glyphs[start..end], &self.glyphs[end..]);
        let space_after = head
            .last()
            .and_then(|(g, _)| g.chars().next_back())
            .is_some_and(char::is_whitespace)
            || tail
                .first()
                .and_then(|(g, _)| g.chars().next())
                .is_some_and(char::is_whitespace);
        let next = (!tail.is_empty()).then(|| self.trim_start(end));
        (group_into_spans(head), space_after, next)
    }

    /// Where a row of at most `max_width` columns starting at glyph `start`
    /// ends: after its last whitespace, else at a hard cut.
    fn split_point(&self, start: usize, max_width: usize) -> usize {
        let mut used = 0usize;
        let mut whitespace_split = None;
        for (index, (grapheme, _)) in self.glyphs.iter().enumerate().skip(start) {
            step();
            let width = grapheme.width();
            if index > start && used + width > max_width {
                return whitespace_split.unwrap_or(index);
            }
            used += width;
            if used > max_width {
                return whitespace_split.unwrap_or(index + 1);
            }
            if grapheme.chars().all(char::is_whitespace) {
                whitespace_split = Some(index + 1);
            }
        }
        whitespace_split.unwrap_or(self.glyphs.len())
    }

    /// The glyph a continuation row starts at: past the leading spaces of
    /// its first style run, unless that run is nothing but spaces.
    fn trim_start(&self, end: usize) -> usize {
        if !self.run_has_text[self.starts[end]] {
            return end;
        }
        let mut at = end;
        while self.glyphs[at].0 == " " {
            step();
            at += 1;
        }
        at
    }
}

/// The visible glyphs of `spans`, each with its styled scalars.
fn flatten(spans: &[Span<'static>]) -> Vec<Glyph> {
    let text = spans
        .iter()
        .map(|span| span.content.as_ref())
        .collect::<String>();
    let scalars = spans
        .iter()
        .flat_map(|span| span.content.chars().map(move |ch| (ch, span.style)))
        .collect::<Vec<_>>();
    let mut scalar_offset = 0usize;
    graphemes(&text)
        .into_iter()
        .map(|grapheme| {
            let end = scalar_offset + grapheme.chars().count();
            let styled = scalars.get(scalar_offset..end).unwrap_or_default().to_vec();
            scalar_offset = end;
            (grapheme, styled)
        })
        .collect()
}

fn group_into_spans(graphemes: &[Glyph]) -> Vec<Span<'static>> {
    let mut out = Vec::new();
    let mut current_style = None;
    let mut current_text = String::new();
    for (_, styled) in graphemes {
        for &(ch, style) in styled {
            step();
            match current_style {
                Some(current) if current == style => current_text.push(ch),
                _ => {
                    if let Some(current) = current_style.take() {
                        out.push(Span::styled(std::mem::take(&mut current_text), current));
                    }
                    current_style = Some(style);
                    current_text.push(ch);
                }
            }
        }
    }
    if let Some(style) = current_style
        && !current_text.is_empty()
    {
        out.push(Span::styled(current_text, style));
    }
    out
}

/// Clip already-rendered spans, preserving styles and complete visible glyphs.
pub fn truncate_spans(spans: Vec<Span<'static>>, max: usize) -> Vec<Span<'static>> {
    if max == 0 {
        return vec![];
    }
    if spans.iter().map(|s| s.content.width()).sum::<usize>() <= max {
        return spans;
    }
    let text = spans.iter().map(|s| s.content.as_ref()).collect::<String>();
    let scalars = spans
        .iter()
        .flat_map(|s| s.content.chars().map(move |ch| (ch, s.style)))
        .collect::<Vec<_>>();
    let mut used = 0;
    let mut offset = 0;
    let mut head = vec![];
    for glyph in graphemes(&text) {
        if used + glyph.width() > max - 1 {
            break;
        }
        used += glyph.width();
        let end = offset + glyph.chars().count();
        head.push((glyph, scalars[offset..end].to_vec()));
        offset = end;
    }
    let mut out = group_into_spans(&head);
    let style = out
        .last()
        .or_else(|| spans.first())
        .map_or(Style::default(), |s| s.style);
    out.push(Span::styled("…", style));
    out
}

/// Truncate a string to `max` display columns, appending `…` when cut.
pub fn truncate(s: &str, max: usize) -> String {
    if s.width() <= max {
        return s.to_string();
    }
    let mut out = String::new();
    let mut w = 0;
    for ch in s.chars() {
        let cw = ch.width().unwrap_or(0);
        if w + cw + 1 > max {
            break;
        }
        out.push(ch);
        w += cw;
    }
    out.push('…');
    out
}

/// A message time: "14:05" today, "Oct 27 14:05" on another day.
pub fn fmt_stamp(t: &chrono::DateTime<chrono::Local>) -> String {
    if t.date_naive() == chrono::Local::now().date_naive() {
        t.format("%H:%M").to_string()
    } else {
        t.format("%b %-d %H:%M").to_string()
    }
}

static CWD: std::sync::OnceLock<String> = std::sync::OnceLock::new();

/// Paths under this directory are shown relative to it (tool rows, file lists).
pub fn set_cwd(cwd: &std::path::Path) {
    let _ = CWD.set(format!("{}/", cwd.display()));
}

/// A path relative to the session directory when it is inside it.
pub fn rel_path(p: &std::path::Path) -> String {
    rel(&p.display().to_string())
}

/// [`rel_path`] for a path written as text.
pub fn rel(v: &str) -> String {
    CWD.get()
        .and_then(|c| v.strip_prefix(c.as_str()))
        .unwrap_or(v)
        .to_string()
}

/// A byte count for people: `812 B`, `12.3 kB`, `4.0 MB`.
pub fn fmt_bytes(n: u64) -> String {
    match n {
        n if n >= 1 << 20 => format!("{:.1} MB", n as f64 / (1 << 20) as f64),
        n if n >= 1024 => format!("{:.1} kB", n as f64 / 1024.0),
        n => format!("{n} B"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::style::Color;
    use std::cell::Cell;

    thread_local! {
        /// The steps this thread's walks took: a test wraps on its own thread.
        pub(super) static STEPS: Cell<usize> = const { Cell::new(0) };
    }

    fn text(line: &Line<'_>) -> String {
        line.spans.iter().map(|s| s.content.as_ref()).collect()
    }

    #[test]
    fn rows_break_after_spaces_and_drop_them_on_continuations() {
        let red = Style::default().fg(Color::Red);
        let line = Line::from(vec![
            Span::raw("alpha beta "),
            Span::styled("gamma delta", red),
        ]);
        let rows = wrap_lines_with_joins(vec![line], 12, &[Span::raw("> ")], &[Span::raw("  ")]);
        let texts: Vec<_> = rows.iter().map(|(l, _)| text(l)).collect();
        assert_eq!(texts, ["> alpha ", "  beta ", "  gamma ", "  delta"]);
        assert_eq!(
            rows.iter().map(|r| r.1).collect::<Vec<_>>(),
            [false, true, true, true]
        );
        assert_eq!(rows[2].0.spans[1].style, red);
    }

    #[test]
    fn a_word_wider_than_the_row_is_cut_without_a_join() {
        let rows = wrap_lines_with_joins(vec![Line::from("abcdefghij")], 4, &[], &[]);
        let texts: Vec<_> = rows.iter().map(|(l, _)| text(l)).collect();
        assert_eq!(texts, ["abcd", "efgh", "ij"]);
        assert!(rows.iter().all(|r| !r.1));
    }

    fn rows(spans: Vec<Span<'static>>, width: usize) -> Vec<String> {
        wrap_lines(vec![Line::from(spans)], width, &[], &[])
            .iter()
            .map(text)
            .collect()
    }

    #[test]
    fn rows_are_measured_per_glyph_as_the_terminal_lays_them_out() {
        // A lam-alef pair measures one column as a string but takes two cells.
        assert_eq!(rows(vec![Span::raw("xxلالا")], 2), ["xx", "لا", "لا"]);
        assert_eq!(rows(vec![Span::raw("لالا")], 2), ["لا", "لا"]);
        assert_eq!(rows(vec![Span::raw("لا")], 2), ["لا"]);
    }

    #[test]
    fn continuation_spaces_are_trimmed_per_style_run_of_scalars() {
        let red = Style::default().fg(Color::Red);
        // The run is "  b" although "b" and its red accent form one glyph.
        let spans = vec![Span::raw("a  b"), Span::styled("\u{0301}", red)];
        assert_eq!(rows(spans, 2), ["a ", "b\u{0301}"]);
        // A run of only spaces is kept.
        let spans = vec![Span::raw("ab "), Span::styled("  ", red), Span::raw("cd")];
        assert_eq!(rows(spans, 2), ["ab", "  ", " ", "cd"]);
        // A space carrying an accent is a visible glyph and stays.
        assert_eq!(
            rows(vec![Span::raw("abc \u{0301}de")], 3),
            ["abc", " \u{0301}de"]
        );
    }

    /// Wraps `line(n)` to `width`, checking that the walks over it are linear: a
    /// line eight times as long takes at most eight times the steps, and a few.
    /// A walk of the rest of the line for every row takes up to 64 times as many,
    /// which shows on the shorter lines, before the long one would take minutes.
    fn linear(line: impl Fn(usize) -> String, n: usize, width: usize) -> Vec<String> {
        let mut shorter = None;
        let mut wrap = |n| {
            let line = line(n);
            let length = line.chars().count();
            STEPS.set(0);
            let rows = rows(vec![Span::raw(line)], width);
            let steps = STEPS.get();
            assert!(steps >= length, "{steps} steps for {length} characters");
            if let Some(shorter) = shorter.replace(steps) {
                assert!(
                    steps <= 8 * shorter + 1000,
                    "{steps} steps for {length} characters, {shorter} for an eighth of them"
                );
            }
            rows
        };
        wrap(n / 64);
        wrap(n / 8);
        wrap(n)
    }

    #[test]
    fn a_line_of_spaces_wraps_in_linear_time() {
        let rows = linear(|n| " ".repeat(n), 150_000, 1);
        assert_eq!(rows.len(), 150_000);
        assert!(rows.iter().all(|r| r == " "));
    }

    #[test]
    fn accented_spaces_wrap_in_linear_time() {
        let rows = linear(|n| "a \u{0301}".repeat(n) + "z", 50_000, 1);
        assert_eq!(rows.last().map(String::as_str), Some("z"));
    }

    #[test]
    fn a_long_paragraph_wraps_in_linear_time() {
        // 1,600 soft lines joined into one paragraph (about 150 KB): this took
        // tens of seconds when every row re-sliced the rest of the paragraph.
        let body = |lines: usize| {
            (0..lines)
                .map(|i| {
                    format!(
                        "root context line {i:04} | archival scrollback material xxxxxxxxxxxxxxxxxxxx"
                    )
                })
                .collect::<Vec<_>>()
                .join(" ")
        };
        let rows = linear(body, 1600, 80);
        assert!(rows.iter().all(|l| l.width() <= 80));
        let joined = rows.concat();
        assert_eq!(joined.replace(' ', ""), body(1600).replace(' ', ""));
    }
}
