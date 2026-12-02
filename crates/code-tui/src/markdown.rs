//! Markdown → styled lines, adapted from FlyCockpit's Cockpit.
//! Removed: copy provenance, math typesetting. Added: fenced-code
//! highlighting through [`crate::highlight`]. Soft wrapping is the caller's
//! job (see [`crate::wrap`]); table layout uses `width` to fit columns.
use crate::highlight::Highlighter;
use crate::rows::{Btn, Meta, Row};
use crate::theme::theme;
use pulldown_cmark::{Alignment, CodeBlockKind, Event, HeadingLevel, Options, Parser, Tag, TagEnd};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

const TAB_STOP: usize = 4;

fn expand_tabs(text: &str, start_col: usize) -> String {
    let mut out = String::with_capacity(text.len());
    let mut col = start_col;
    for ch in text.chars() {
        if ch == '\t' {
            let spaces = TAB_STOP - col % TAB_STOP;
            out.push_str(&" ".repeat(spaces));
            col += spaces;
        } else {
            out.push(ch);
            col += ch.width().unwrap_or(0);
        }
    }
    out
}

fn options() -> Options {
    let mut opts = Options::empty();
    opts.insert(Options::ENABLE_STRIKETHROUGH);
    opts.insert(Options::ENABLE_TABLES);
    opts.insert(Options::ENABLE_TASKLISTS);
    opts
}

/// A rendered message: rows with metadata, plus its code blocks and the
/// source ranges of its tables (for the copy buttons).
#[derive(Default)]
pub struct Md {
    pub rows: Vec<Row>,
    pub codes: Vec<String>,
    pub tables: Vec<std::ops::Range<usize>>,
}

/// Parse `src` and return its rows wrapped to `width` (list items and
/// quotes with their hanging indent).
pub fn render(src: &str, width: usize) -> Vec<Line<'static>> {
    crate::rows::wrap_rows(render_md(src, width, false).rows, width, &[], &[])
        .into_iter()
        .map(|(l, _)| l)
        .collect()
}

/// Parse `src` into rows with metadata; `buttons` adds copy labels to code
/// fences and tables.
pub fn render_md(src: &str, width: usize, buttons: bool) -> Md {
    if src.trim().is_empty() {
        return Md::default();
    }
    let mut emitter = Emitter {
        width,
        buttons,
        number_widths: number_widths(src),
        ..Emitter::default()
    };
    for (event, range) in Parser::new_ext(src, options()).into_offset_iter() {
        emitter.handle_at(event, range);
    }
    emitter.finish()
}

/// For each list in document order, the display width of its largest
/// item number (1 for bullet lists).
fn number_widths(src: &str) -> Vec<usize> {
    let mut out = vec![];
    let mut stack: Vec<(usize, Option<u64>, u64)> = vec![];
    for event in Parser::new_ext(src, options()) {
        match event {
            Event::Start(Tag::List(start)) => {
                stack.push((out.len(), start, 0));
                out.push(1);
            }
            Event::Start(Tag::Item) => {
                if let Some(top) = stack.last_mut() {
                    top.2 += 1;
                }
            }
            Event::End(TagEnd::List(_)) => {
                if let Some((i, Some(start), n)) = stack.pop() {
                    out[i] = (start + n.saturating_sub(1)).to_string().len();
                }
            }
            _ => {}
        }
    }
    out
}

/// Plain text with `code` spans styled as inline code (backticks dropped);
/// for short labels that are not rendered as full markdown.
pub fn inline_code(text: &str, base: Style) -> Vec<Span<'static>> {
    let t = theme();
    let code = Style::default().fg(t.code_fg).bg(t.code_bg);
    let parts: Vec<&str> = text.split('`').collect();
    // An unpaired backtick leaves the text as it is.
    if parts.len().is_multiple_of(2) {
        return vec![Span::styled(text.to_string(), base)];
    }
    parts
        .iter()
        .enumerate()
        .filter(|(_, p)| !p.is_empty())
        .map(|(i, p)| Span::styled(p.to_string(), if i % 2 == 1 { code } else { base }))
        .collect()
}

/// Inline formatting for labels and notices, without block layout or copy buttons.
pub fn inline(text: &str, base: Style) -> Vec<Span<'static>> {
    let t = theme();
    let mut styles = vec![base];
    let mut spans = vec![];
    for event in Parser::new_ext(text, options()) {
        let current = *styles.last().unwrap();
        match event {
            Event::Start(tag) => {
                let style = match tag {
                    Tag::Strong => current.add_modifier(Modifier::BOLD),
                    Tag::Emphasis => current.add_modifier(Modifier::ITALIC),
                    Tag::Strikethrough => current.add_modifier(Modifier::CROSSED_OUT),
                    Tag::Link { .. } => current.fg(t.link).add_modifier(Modifier::UNDERLINED),
                    _ => continue,
                };
                styles.push(style);
            }
            Event::End(
                TagEnd::Strong | TagEnd::Emphasis | TagEnd::Strikethrough | TagEnd::Link,
            ) => {
                styles.pop();
            }
            Event::Text(text) | Event::Html(text) | Event::InlineHtml(text) => {
                spans.push(Span::styled(text.into_string(), current));
            }
            Event::Code(text) => spans.push(Span::styled(
                text.into_string(),
                current.fg(t.code_fg).bg(t.code_bg),
            )),
            Event::SoftBreak | Event::HardBreak => spans.push(Span::styled(" ", current)),
            _ => {}
        }
    }
    spans
}

/// Parse complete inline syntax before clipping the rendered display columns.
pub fn inline_truncated(text: &str, base: Style, width: usize) -> Vec<Span<'static>> {
    crate::wrap::truncate_spans(inline(text, base), width)
}

/// HTML for `src` (copy rich / copy html).
pub fn html(src: &str) -> String {
    let mut out = String::new();
    pulldown_cmark::html::push_html(&mut out, Parser::new_ext(src, options()));
    out
}

/// Markdown rendered to plain text: no wraps, no borders or fences.
pub fn plain(src: &str) -> String {
    crate::rows::rows_text(&render_md(src, 100_000, false).rows)
}

#[derive(Default)]
struct Emitter {
    width: usize,
    buttons: bool,
    codes: Vec<String>,
    tables: Vec<std::ops::Range<usize>>,
    lines: Vec<Row>,
    current: Vec<Span<'static>>,
    style_stack: Vec<Style>,
    code: Option<Highlighter>,
    quote: Option<Quote>,
    list_stack: Vec<Option<u64>>,
    /// Hanging indent (indent + marker width) of each open list item, inside
    /// the quote for items opened in one.
    item_hangs: Vec<usize>,
    /// The next flushed line starts with its item's marker.
    item_first: bool,
    /// Per list, in document order: the width of its largest number
    /// (ordered lists right-align "9." under "10.").
    number_widths: Vec<usize>,
    lists_seen: usize,
    /// The open lists' number widths.
    list_widths: Vec<usize>,
    table: Option<TableState>,
    /// The open link: its target and the text seen so far.
    link: Option<(String, String)>,
}

/// The outermost open block quote: its bar starts every row inside it.
struct Quote {
    /// The bar, under the text of the item the quote sits in.
    bar: Vec<Span<'static>>,
    /// Quotes open inside it, which share its bar.
    nested: usize,
    /// Lists and items open around it.
    lists: usize,
    items: usize,
}

#[derive(Default)]
struct TableState {
    alignments: Vec<Alignment>,
    rows: Vec<TableRow>,
    current_row: Option<TableRow>,
    current_cell: Option<Vec<Span<'static>>>,
    in_head: bool,
}

struct TableRow {
    cells: Vec<Vec<Span<'static>>>,
    is_header: bool,
}

impl Emitter {
    /// `event` at source `range` (a table's range backs its copy button).
    fn handle_at(&mut self, event: Event, range: std::ops::Range<usize>) {
        if let Event::Start(Tag::Table(_)) = &event {
            self.tables.push(range);
        }
        self.handle(event);
    }

    fn handle(&mut self, event: Event) {
        match event {
            Event::Start(tag) => self.start(tag),
            Event::End(tag) => self.end(tag),
            Event::Text(s) => {
                if let Some((_, text)) = &mut self.link {
                    text.push_str(&s);
                }
                self.text(s.into_string())
            }
            Event::Code(s) => {
                if let Some((_, text)) = &mut self.link {
                    text.push_str(&s);
                }
                self.inline_code(s.into_string())
            }
            Event::SoftBreak => self.text(" ".to_string()),
            Event::HardBreak => self.flush_line(),
            Event::Rule => self.horizontal_rule(),
            Event::Html(s) | Event::InlineHtml(s) => self.text(s.into_string()),
            Event::InlineMath(s) => self.text(format!("${s}$")),
            Event::DisplayMath(s) => self.text(format!("$${s}$$")),
            Event::TaskListMarker(done) => {
                let t = theme();
                let (mark, style) = if done {
                    ("☑ ", Style::default().fg(t.green))
                } else {
                    ("☐ ", Style::default().fg(t.fog))
                };
                // Replace the bullet just pushed by the list item.
                if let Some(last) = self.current.last_mut()
                    && last.content.ends_with("• ")
                {
                    let indent = last.content.trim_end_matches("• ").to_string();
                    *last = Span::raw(indent);
                }
                self.current.push(Span::styled(mark, style));
            }
            Event::FootnoteReference(_) => {}
        }
    }

    fn start(&mut self, tag: Tag) {
        let t = theme();
        match tag {
            Tag::Paragraph => {}
            Tag::Heading { level, .. } => {
                self.flush_line();
                let style = Style::default().fg(t.heading).add_modifier(Modifier::BOLD);
                // The level marks stay (they say the depth) but recede, so
                // the heading text reads first.
                if heading_depth(level) > 1 {
                    self.current.push(Span::styled(
                        "#".repeat(heading_depth(level)) + " ",
                        Style::default().fg(t.dim),
                    ));
                }
                self.push_style(style);
            }
            Tag::BlockQuote(_) => {
                self.flush_line();
                self.open_quote();
            }
            Tag::CodeBlock(kind) => {
                self.flush_line();
                let lang = match kind {
                    CodeBlockKind::Fenced(lang) => lang.to_string(),
                    CodeBlockKind::Indented => String::new(),
                };
                let label = format!("╭ {}", if lang.is_empty() { "code" } else { &lang });
                let mut meta = Meta::skip();
                let mut spans = vec![Span::styled(label.clone(), Style::default().fg(t.dim))];
                if self.buttons {
                    let x = label.width() + 2;
                    let b = Btn::Code(self.codes.len());
                    spans.push(Span::raw("  "));
                    spans.push(Span::styled(b.label(), Style::default().fg(t.dim)));
                    meta.buttons
                        .push((x as u16, (x + b.label().width()) as u16, b));
                }
                self.push(Line::from(spans), meta);
                self.codes.push(String::new());
                self.code = Some(Highlighter::new(&lang));
            }
            Tag::List(start) => {
                self.flush_line();
                self.list_stack.push(start);
                let w = self
                    .number_widths
                    .get(self.lists_seen)
                    .copied()
                    .unwrap_or(1);
                self.list_widths.push(w);
                self.lists_seen += 1;
            }
            Tag::Table(alignments) => {
                self.flush_line();
                self.table = Some(TableState {
                    alignments,
                    ..TableState::default()
                });
            }
            Tag::TableHead => {
                if let Some(table) = &mut self.table {
                    table.in_head = true;
                    table.current_row = Some(TableRow {
                        cells: Vec::new(),
                        is_header: true,
                    });
                }
            }
            Tag::TableRow => {
                if let Some(table) = &mut self.table
                    && table.current_row.is_none()
                {
                    table.current_row = Some(TableRow {
                        cells: Vec::new(),
                        is_header: table.in_head,
                    });
                }
            }
            Tag::TableCell => {
                if let Some(table) = &mut self.table {
                    table.current_cell = Some(Vec::new());
                }
            }
            Tag::Item => {
                self.flush_line();
                let outside = self.quote.as_ref().map_or(0, |q| q.lists);
                let depth = self.list_stack.len().saturating_sub(outside + 1);
                let indent = "  ".repeat(depth);
                let marker = match self.list_stack.last_mut() {
                    Some(Some(n)) => {
                        let w = self.list_widths.last().copied().unwrap_or(1);
                        let m = format!("{n:>w$}. ");
                        *n += 1;
                        m
                    }
                    _ => "• ".to_string(),
                };
                let lead = format!("{indent}{marker}");
                self.item_hangs.push(lead.width());
                self.item_first = true;
                self.current
                    .push(Span::styled(lead, Style::default().fg(t.fog)));
            }
            Tag::Emphasis => self.push_style(Style::default().add_modifier(Modifier::ITALIC)),
            Tag::Strong => self.push_style(Style::default().add_modifier(Modifier::BOLD)),
            Tag::Strikethrough => {
                self.push_style(Style::default().add_modifier(Modifier::CROSSED_OUT))
            }
            Tag::Link { dest_url, .. } => {
                self.link = Some((dest_url.into_string(), String::new()));
                self.push_style(
                    Style::default()
                        .fg(t.link)
                        .add_modifier(Modifier::UNDERLINED),
                )
            }
            Tag::Image { .. } => self.push_style(Style::default().fg(t.fog)),
            _ => {}
        }
    }

    fn end(&mut self, tag: TagEnd) {
        match tag {
            TagEnd::Paragraph => self.flush_line_then_blank(),
            TagEnd::Heading(_) => {
                self.pop_style();
                self.flush_line_then_blank();
            }
            TagEnd::BlockQuote(_) => {
                self.flush_line();
                self.close_quote();
            }
            TagEnd::CodeBlock => {
                self.flush_line();
                self.code = None;
                self.blank();
            }
            TagEnd::List(_) => {
                self.list_stack.pop();
                self.list_widths.pop();
                self.flush_line_then_blank();
            }
            TagEnd::Table => {
                if let Some(table) = self.table.take() {
                    self.emit_table(table);
                    self.blank();
                }
            }
            TagEnd::TableHead => {
                if let Some(table) = &mut self.table {
                    if let Some(row) = table.current_row.take() {
                        table.rows.push(row);
                    }
                    table.in_head = false;
                }
            }
            TagEnd::TableRow => {
                if let Some(table) = &mut self.table
                    && let Some(row) = table.current_row.take()
                {
                    table.rows.push(row);
                }
            }
            TagEnd::TableCell => {
                if let Some(table) = &mut self.table
                    && let Some(cell) = table.current_cell.take()
                    && let Some(row) = &mut table.current_row
                {
                    row.cells.push(cell);
                }
            }
            TagEnd::Item => {
                self.flush_line();
                self.item_hangs.pop();
                self.item_first = false;
            }
            TagEnd::Link => {
                self.pop_style();
                // The target, dim, when the text does not already say it
                // (it is what a click opens, and stays readable when copied).
                if let Some((url, text)) = self.link.take()
                    && !url.is_empty()
                    && !url.starts_with('#')
                    && url.trim_start_matches("mailto:") != text.trim()
                    && url != text.trim()
                {
                    let t = theme();
                    self.text_styled(format!(" ({url})"), Style::default().fg(t.dim));
                }
            }
            TagEnd::Emphasis | TagEnd::Strong | TagEnd::Strikethrough | TagEnd::Image => {
                self.pop_style()
            }
            _ => {}
        }
    }

    fn text(&mut self, s: String) {
        if let Some(table) = &mut self.table {
            let style = self.style_stack.last().copied().unwrap_or_default();
            if let Some(cell) = &mut table.current_cell {
                let start: usize = cell.iter().map(|s| s.content.width()).sum();
                cell.push(Span::styled(
                    expand_tabs(&s.replace('\n', " "), start),
                    style,
                ));
            }
            return;
        }
        if let Some(hl) = &mut self.code {
            if let Some(code) = self.codes.last_mut() {
                code.push_str(&s);
            }
            let t = theme();
            let gutter = Span::styled("│ ", Style::default().fg(t.dim));
            let rows: Vec<Vec<Span>> = s
                .split_inclusive('\n')
                .map(|raw| {
                    let line = raw.strip_suffix('\n').unwrap_or(raw);
                    let mut spans = vec![gutter.clone()];
                    spans.extend(hl.line(&expand_tabs(line, 0), Style::default()));
                    spans
                })
                .collect();
            for spans in rows {
                // A wrapped code line keeps the fence gutter.
                self.push(
                    Line::from(spans),
                    Meta {
                        cont: vec![gutter.clone()],
                        ..Meta::gutter(2)
                    },
                );
            }
            return;
        }
        // An item whose text starts with its own status mark ("☐ …") shows
        // the mark in place of the bullet, like a task list.
        if self.item_first
            && self.current.len() == 1
            && self.current[0].content.ends_with("• ")
            && s.starts_with(['☐', '☑', '☒', '✓', '✗', '◐', '⊘', '◆'])
        {
            let indent = self.current[0].content.trim_end_matches("• ").to_string();
            self.current[0] = Span::raw(indent);
        }
        let style = self.current_style();
        let mut first = true;
        for piece in s.split('\n') {
            if !first {
                self.flush_line();
            }
            if !piece.is_empty() {
                let start = self.current.iter().map(|span| span.content.width()).sum();
                self.current
                    .push(Span::styled(expand_tabs(piece, start), style));
            }
            first = false;
        }
    }

    fn inline_code(&mut self, s: String) {
        let t = theme();
        let style = Style::default().fg(t.code_fg).bg(t.code_bg);
        if let Some(table) = &mut self.table {
            if let Some(cell) = &mut table.current_cell {
                cell.push(Span::styled(s, style));
            }
            return;
        }
        self.current.push(Span::styled(s, style));
    }

    fn horizontal_rule(&mut self) {
        self.flush_line();
        let w = self.width.saturating_sub(self.bar_width()).clamp(1, 40);
        self.push(
            Line::from(Span::styled(
                "─".repeat(w),
                Style::default().fg(theme().rule),
            )),
            Meta::skip(),
        );
        self.blank();
    }

    /// Text in a given style (not the current one).
    fn text_styled(&mut self, s: String, style: Style) {
        if let Some(table) = &mut self.table {
            if let Some(cell) = &mut table.current_cell {
                cell.push(Span::styled(s, style));
            }
            return;
        }
        self.style_stack.push(style);
        self.text(s);
        self.style_stack.pop();
    }

    fn push_style(&mut self, style: Style) {
        let merged = self.current_style().patch(style);
        self.style_stack.push(merged);
    }

    fn pop_style(&mut self) {
        self.style_stack.pop();
    }

    fn current_style(&self) -> Style {
        self.style_stack.last().copied().unwrap_or_default()
    }

    fn emit_table(&mut self, table: TableState) {
        let column_count = table
            .rows
            .iter()
            .map(|row| row.cells.len())
            .max()
            .unwrap_or(0)
            .max(table.alignments.len());
        if column_count == 0 {
            return;
        }
        let available = self.width.saturating_sub(self.bar_width());
        let widths = table_column_widths(&table, column_count, available);
        self.push_border("┌", "┬", "┐", &widths);
        for (idx, row) in table.rows.iter().enumerate() {
            if idx > 0 && !table.rows[idx - 1].is_header {
                self.push_row_gap(&widths);
            }
            self.push_table_row(row, &table.alignments, &widths);
            if row.is_header && table.rows.get(idx + 1).is_some() {
                self.push_border("├", "┼", "┤", &widths);
            }
        }
        self.push_border("└", "┴", "┘", &widths);
        if self.buttons {
            let t = theme();
            let n = self.tables.len().saturating_sub(1);
            let row = crate::rows::button_row(
                " ",
                &[Btn::TableMd(n), Btn::TableHtml(n)],
                Style::default().fg(t.dim),
            );
            let used = crate::rows::width(&self.lines.last().unwrap().0.spans);
            let extra = crate::rows::width(&row.0.spans);
            if used + extra <= self.width {
                // On the bottom border when it fits.
                let (line, meta) = self.lines.last_mut().unwrap();
                line.spans.extend(row.0.spans);
                meta.buttons = row
                    .1
                    .buttons
                    .iter()
                    .map(|&(a, b, x)| (a + used as u16, b + used as u16, x))
                    .collect();
            } else {
                self.push(row.0, row.1);
            }
        }
    }

    fn push_border(&mut self, left: &str, junction: &str, right: &str, widths: &[usize]) {
        let mut text = String::from(left);
        for (idx, width) in widths.iter().enumerate() {
            text.push_str(&"─".repeat(width + 2));
            text.push_str(if idx + 1 == widths.len() {
                right
            } else {
                junction
            });
        }
        self.push(
            Line::from(Span::styled(text, Style::default().fg(theme().rule))),
            Meta::skip(),
        );
    }

    /// A blank line between body rows: a row whose tallest cell fills every
    /// line would otherwise run into the next one. Not copied.
    fn push_row_gap(&mut self, widths: &[usize]) {
        let border = Span::styled("│", Style::default().fg(theme().rule));
        let mut spans = vec![border.clone()];
        for width in widths {
            spans.push(Span::raw(" ".repeat(width + 2)));
            spans.push(border.clone());
        }
        self.push(Line::from(spans), Meta::skip());
    }

    fn push_table_row(&mut self, row: &TableRow, alignments: &[Alignment], widths: &[usize]) {
        let border = Style::default().fg(theme().rule);
        let header = if row.is_header {
            Style::default().add_modifier(Modifier::BOLD)
        } else {
            Style::default()
        };
        let wrapped: Vec<Vec<Vec<Span<'static>>>> = widths
            .iter()
            .enumerate()
            .map(|(idx, w)| {
                let cell = row.cells.get(idx).cloned().unwrap_or_default();
                wrap_spans_to_width(&cell, *w)
            })
            .collect();
        let height = wrapped.iter().map(Vec::len).max().unwrap_or(1).max(1);
        for visual in 0..height {
            let mut spans = vec![Span::styled("│", border)];
            for (col, width) in widths.iter().enumerate() {
                let cell_line = wrapped[col].get(visual).cloned().unwrap_or_default();
                let cell_width = spans_width(&cell_line);
                let slack = width.saturating_sub(cell_width);
                let (lp, rp) = match alignments.get(col).copied().unwrap_or(Alignment::None) {
                    Alignment::Right => (slack, 0),
                    Alignment::Center => (slack / 2, slack - slack / 2),
                    Alignment::Left | Alignment::None => (0, slack),
                };
                spans.push(Span::raw(" ".repeat(lp + 1)));
                spans.extend(cell_line.into_iter().map(|s| {
                    let style = s.style.patch(header);
                    s.style(style)
                }));
                spans.push(Span::raw(" ".repeat(rp + 1)));
                spans.push(Span::styled("│", border));
            }
            self.push(
                Line::from(spans),
                Meta {
                    table: true,
                    ..Meta::default()
                },
            );
        }
    }

    fn open_quote(&mut self) {
        if let Some(quote) = &mut self.quote {
            quote.nested += 1;
            return;
        }
        let mut bar = vec![];
        if let Some(&hang) = self.item_hangs.last() {
            bar.push(Span::raw(" ".repeat(hang)));
        }
        bar.push(Span::styled("▌ ", Style::default().fg(theme().fog)));
        self.quote = Some(Quote {
            bar,
            nested: 0,
            lists: self.list_stack.len(),
            items: self.item_hangs.len(),
        });
    }

    fn close_quote(&mut self) {
        let Some(quote) = &mut self.quote else { return };
        if quote.nested > 0 {
            quote.nested -= 1;
            return;
        }
        // The bar ends with the last text row, not on the blank line after it.
        if matches!(self.lines.last(), Some((l, _)) if l.spans == quote.bar) {
            self.lines.pop();
        }
        self.quote = None;
        if self.list_stack.is_empty() {
            self.blank();
        }
    }

    /// Columns the open quote's bar takes.
    fn bar_width(&self) -> usize {
        self.quote
            .as_ref()
            .map_or(0, |q| crate::rows::width(&q.bar))
    }

    /// Add a row, with the open quote's bar on it and its wraps.
    fn push(&mut self, mut line: Line<'static>, mut meta: Meta) {
        let shift = self.bar_width() as u16;
        if let Some(quote) = &self.quote {
            line.spans.splice(0..0, quote.bar.iter().cloned());
            meta.cont.splice(0..0, quote.bar.iter().cloned());
            meta.gutter += shift;
            for (start, end, _) in &mut meta.buttons {
                *start += shift;
                *end += shift;
            }
        }
        self.lines.push((line, meta));
    }

    fn flush_line(&mut self) {
        if self.current.is_empty() {
            return;
        }
        let mut spans = std::mem::take(&mut self.current);
        let mut meta = Meta::default();
        // List text wraps under its marker; later lines of an item (a
        // second paragraph, a hard break) align with it too.
        let outside = self.quote.as_ref().map_or(0, |q| q.items);
        if let Some(&hang) = self.item_hangs[outside..].last() {
            let indent = Span::raw(" ".repeat(hang));
            if !self.item_first {
                spans.insert(0, indent.clone());
                meta.gutter = hang as u16;
            }
            meta.cont.push(indent);
            self.item_first = false;
        }
        self.push(Line::from(spans), meta);
    }

    fn blank(&mut self) {
        let bar = self.quote.as_ref().map_or(&[][..], |q| &q.bar);
        if !matches!(self.lines.last(), Some((l, _)) if l.spans.is_empty() || l.spans == bar) {
            self.push(Line::default(), Meta::default());
        }
    }

    fn flush_line_then_blank(&mut self) {
        self.flush_line();
        let outside = self.quote.as_ref().map_or(0, |q| q.lists);
        if self.list_stack.len() == outside {
            self.blank();
        }
    }

    fn finish(mut self) -> Md {
        let tables = std::mem::take(&mut self.tables);
        let codes = std::mem::take(&mut self.codes);
        self.flush_line();
        while matches!(self.lines.last(), Some((l, _)) if l.spans.is_empty()) {
            self.lines.pop();
        }
        Md {
            rows: self.lines,
            codes,
            tables,
        }
    }
}

fn table_column_widths(table: &TableState, column_count: usize, available: usize) -> Vec<usize> {
    let natural: Vec<usize> = (0..column_count)
        .map(|idx| {
            table
                .rows
                .iter()
                .filter_map(|row| row.cells.get(idx))
                .map(|cell| spans_width(cell))
                .max()
                .unwrap_or(1)
                .max(1)
        })
        .collect();
    let budget = available.saturating_sub(column_count * 3 + 1);
    if budget >= natural.iter().sum::<usize>() {
        return natural;
    }
    if budget < column_count {
        return vec![1; column_count];
    }
    let mut widths = vec![1; column_count];
    let mut remaining = budget - column_count;
    while remaining > 0 {
        let mut grown = false;
        for idx in 0..column_count {
            if remaining == 0 {
                break;
            }
            if widths[idx] < natural[idx] {
                widths[idx] += 1;
                remaining -= 1;
                grown = true;
            }
        }
        if !grown {
            break;
        }
    }
    widths
}

fn spans_width(spans: &[Span<'static>]) -> usize {
    spans.iter().map(|s| s.content.width()).sum()
}

fn wrap_spans_to_width(spans: &[Span<'static>], width: usize) -> Vec<Vec<Span<'static>>> {
    let line = Line::from(spans.to_vec());
    crate::wrap::wrap_lines(vec![line], width.max(1), &[], &[])
        .into_iter()
        .map(|l| l.spans)
        .collect()
}

fn heading_depth(level: HeadingLevel) -> usize {
    match level {
        HeadingLevel::H1 => 1,
        HeadingLevel::H2 => 2,
        HeadingLevel::H3 => 3,
        HeadingLevel::H4 => 4,
        HeadingLevel::H5 => 5,
        HeadingLevel::H6 => 6,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The rendered rows as text, without trailing spaces.
    fn shown(src: &str, width: usize) -> String {
        render(src, width)
            .iter()
            .map(|line| {
                let text: String = line.spans.iter().map(|s| s.content.as_ref()).collect();
                text.trim_end().to_string()
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn one_line_table_rows_are_set_apart() {
        assert_eq!(
            shown("| a | b |\n|---|---|\n| 1 | 2 |\n| 3 | 4 |\n| 5 | 6 |", 40),
            "\
┌───┬───┐
│ a │ b │
├───┼───┤
│ 1 │ 2 │
│   │   │
│ 3 │ 4 │
│   │   │
│ 5 │ 6 │
└───┴───┘"
        );
    }

    #[test]
    fn table_row_gap_follows_the_tallest_cell_in_the_last_column() {
        assert_eq!(
            shown(
                "| # | is | why |\n|---|---|---|\n| 1 | x | one two three |\n| 2 | y | four five six |",
                21
            ),
            "\
┌───┬────┬──────────┐
│ # │ is │ why      │
├───┼────┼──────────┤
│ 1 │ x  │ one two  │
│   │    │ three    │
│   │    │          │
│ 2 │ y  │ four     │
│   │    │ five six │
└───┴────┴──────────┘"
        );
    }

    #[test]
    fn table_row_gap_follows_the_tallest_cell_in_a_middle_column() {
        assert_eq!(
            shown(
                "| # | why | is |\n|---|---|---|\n| 1 | one two three | x |\n| 2 | four five six | y |",
                21
            ),
            "\
┌───┬──────────┬────┐
│ # │ why      │ is │
├───┼──────────┼────┤
│ 1 │ one two  │ x  │
│   │ three    │    │
│   │          │    │
│ 2 │ four     │ y  │
│   │ five six │    │
└───┴──────────┴────┘"
        );
    }

    #[test]
    fn narrow_table_keeps_its_row_gaps() {
        assert_eq!(
            shown("| a | b |\n|---|---|\n| abcd | xyz |\n| ef | g |", 11),
            "\
┌────┬────┐
│ a  │ b  │
├────┼────┤
│ ab │ xy │
│ cd │ z  │
│    │    │
│ ef │ g  │
└────┴────┘"
        );
    }

    #[test]
    fn header_only_and_single_row_tables_have_no_gap() {
        assert_eq!(
            shown("| a | b |\n|---|---|", 40),
            "┌───┬───┐\n│ a │ b │\n└───┴───┘"
        );
        assert_eq!(
            shown("| a | b |\n|---|---|\n| 1 | 2 |", 40),
            "┌───┬───┐\n│ a │ b │\n├───┼───┤\n│ 1 │ 2 │\n└───┴───┘"
        );
    }

    #[test]
    fn table_row_gaps_are_not_copied() {
        assert_eq!(
            plain("| a | b |\n|---|---|\n| 1 | 2 |\n| 3 | 4 |"),
            "a\tb\n1\t2\n3\t4"
        );
    }

    #[test]
    fn a_streamed_row_leaves_the_earlier_rows_in_place() {
        let one = shown("| a | b |\n|---|---|\n| 1 | 2 |", 40);
        let two = shown("| a | b |\n|---|---|\n| 1 | 2 |\n| 3 | 4 |", 40);
        let kept = one.rsplit_once('\n').unwrap().0;
        assert!(two.starts_with(kept), "{two}");
    }

    #[test]
    fn quote_paragraphs_share_one_unbroken_bar() {
        assert_eq!(
            shown("before\n\n> one two three four\n>\n> five\n\nafter", 14),
            "before\n\n▌ one two\n▌ three four\n▌\n▌ five\n\nafter"
        );
    }

    #[test]
    fn quoted_bullets_hang_under_their_text_with_one_bar() {
        assert_eq!(
            shown(
                "> intro\n>\n> - one two three four\n>   - five six seven eight\n> - nine",
                16
            ),
            "\
▌ intro
▌
▌ • one two
▌   three four
▌   • five six
▌     seven
▌     eight
▌ • nine"
        );
    }

    #[test]
    fn quoted_numbers_hang_under_their_text_with_one_bar() {
        assert_eq!(
            shown("> 9. one two three\n> 10. four five six", 14),
            "▌  9. one two\n▌     three\n▌ 10. four\n▌     five six"
        );
    }

    #[test]
    fn quote_text_is_upright_and_keeps_inline_styles() {
        let rows = render("> plain **bold** *slanted* `code`", 60);
        let t = theme();
        let style = |text: &str| {
            let spans = rows[0].spans.iter();
            spans
                .clone()
                .find(|s| s.content.trim() == text)
                .unwrap()
                .style
        };
        assert_eq!(style("▌"), Style::default().fg(t.fog));
        assert_eq!(style("plain"), Style::default());
        assert_eq!(style("bold"), Style::default().add_modifier(Modifier::BOLD));
        assert_eq!(
            style("slanted"),
            Style::default().add_modifier(Modifier::ITALIC)
        );
        assert_eq!(style("code"), Style::default().fg(t.code_fg).bg(t.code_bg));
    }

    #[test]
    fn narrow_quote_wraps_inside_its_bar() {
        assert_eq!(
            shown("> one **two** three\n>\n> - four five", 9),
            "▌ one\n▌ two\n▌ three\n▌\n▌ • four\n▌   five"
        );
    }

    #[test]
    fn quoted_code_and_tables_keep_the_bar() {
        assert_eq!(
            shown(
                "> a\n>\n> ```sh\n> ls\n> ```\n>\n> | a |\n> |---|\n> | 1 |\n> | 2 |",
                20
            ),
            "\
▌ a
▌
▌ ╭ sh
▌ │ ls
▌
▌ ┌───┐
▌ │ a │
▌ ├───┤
▌ │ 1 │
▌ │   │
▌ │ 2 │
▌ └───┘"
        );
    }

    #[test]
    fn a_quote_in_a_list_item_sits_under_its_text() {
        assert_eq!(
            shown("- item\n  > one two three\n  > - four five six\n- next", 14),
            "\
• item
  ▌ one two
  ▌ three
  ▌
  ▌ • four
  ▌   five six
• next"
        );
    }

    #[test]
    fn quote_paragraphs_in_a_list_item_share_one_unbroken_bar() {
        assert_eq!(
            shown("- item\n  > first\n  >\n  > second\n- next", 20),
            "• item\n  ▌ first\n  ▌\n  ▌ second\n• next"
        );
    }

    #[test]
    fn a_nested_quote_leaves_the_outer_bar_on() {
        assert_eq!(shown("> a\n>\n> > b\n>\n> c", 20), "▌ a\n▌\n▌ b\n▌\n▌ c");
    }

    #[test]
    fn quote_bars_are_not_copied() {
        assert_eq!(plain("> a\n>\n> - b\n\nc"), "a\n\n• b\n\nc");
    }

    #[test]
    fn a_quoted_copy_button_is_where_it_shows() {
        let md = render_md("> ```sh\n> ls\n> ```", 40, true);
        let (line, meta) = &md.rows[0];
        let text: String = line.spans.iter().map(|s| s.content.as_ref()).collect();
        let start = text.chars().position(|c| c == 'y').unwrap() - 3;
        assert_eq!(meta.buttons[0].0 as usize, start, "{text}");
    }
}
