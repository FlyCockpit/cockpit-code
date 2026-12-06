//! Overlays for reviewing, editing, running, and answering interactive prompts of
//! queued `user_script` items (`ScriptView` and `ScriptPromptView`).
use crate::theme::theme;
use crate::ui::{Hits, Target};
use crate::wrap::{truncate, wrap_lines};
use code_engine::schema::{
    UserActionKind, UserActionStatus, UserQueueItem, UserReviewStatus, UserScriptPromptAnswer,
    UserScriptPromptKind, UserScriptPromptRequest,
};
use code_engine::terminals::ShareMode;
use ratatui::Frame;
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Borders, Clear, Padding, Paragraph};
use std::sync::atomic::{Ordering, compiler_fence};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

pub enum ScriptAction {
    None,
    Close,
    Run(String, u64),
    SaveInline(String, String, u64),
    ExternalEdit(String, String, u64),
    DowngradeShare(String),
    Reject(String),
    CancelRun(String),
}

pub enum PromptAction {
    None,
    Submit {
        item_id: String,
        prompt_id: String,
        answer: UserScriptPromptAnswer,
    },
}

const ACT_CLOSE: u8 = 1;
const ACT_RUN: u8 = 2;
const ACT_EDIT_INLINE: u8 = 3;
const ACT_EDIT_EXT: u8 = 4;
const ACT_SHARE: u8 = 5;
const ACT_REJECT: u8 = 6;
const ACT_CANCEL_RUN: u8 = 7;
const ACT_SAVE_INLINE: u8 = 8;
const ACT_DISCARD_INLINE: u8 = 9;

const PROMPT_OK: u8 = 20;
const PROMPT_NO: u8 = 21;
const PROMPT_CANCEL: u8 = 22;
const PROMPT_CUSTOM: u8 = 23;

fn is_bidi_control(c: char) -> bool {
    matches!(
        c,
        '\u{202A}'..='\u{202E}'
            | '\u{2066}'..='\u{2069}'
            | '\u{200E}'
            | '\u{200F}'
            | '\u{061C}'
    )
}

fn one_line(s: &str) -> String {
    s.chars()
        .filter_map(|c| match c {
            '\n' | '\r' | '\t' => Some(' '),
            c if c.is_control() || is_bidi_control(c) => None,
            c => Some(c),
        })
        .collect()
}

/// Split Python source using Python's lexer newline semantics (`\r\n`, `\n`, and bare `\r`)
/// so a bare carriage return can never disguise an executable statement as a comment.
pub(crate) fn split_python_lines(s: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let bytes = s.as_bytes();
    let mut start = 0;
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'\r' => {
                out.push(&s[start..i]);
                if i + 1 < bytes.len() && bytes[i + 1] == b'\n' {
                    i += 2;
                } else {
                    i += 1;
                }
                start = i;
            }
            b'\n' => {
                out.push(&s[start..i]);
                i += 1;
                start = i;
            }
            _ => i += 1,
        }
    }
    if start < s.len() || out.is_empty() {
        out.push(&s[start..]);
    }
    out
}

/// Render a code review line safely while exposing hidden BiDi / control characters
/// visibly as `\u{XXXX}` so Trojan Source tricks cannot hide inside a reviewed script.
pub(crate) fn display_code_line(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '\t' => out.push_str("    "),
            c if is_bidi_control(c) || c.is_control() => {
                out.push_str(&format!("\\u{{{:04X}}}", c as u32));
            }
            c => out.push(c),
        }
    }
    out
}

/// Wrap a single sanitized code line into display-width-bounded chunks (never hiding suffixes).
fn wrap_code_chunks(display: &str, max_cols: usize) -> Vec<String> {
    let max_cols = max_cols.max(1);
    if display.is_empty() {
        return vec![String::new()];
    }
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut cur_w = 0usize;
    for ch in display.chars() {
        let cw = UnicodeWidthChar::width(ch).unwrap_or(0);
        if cur_w > 0 && cur_w + cw > max_cols {
            out.push(std::mem::take(&mut cur));
            cur_w = 0;
        }
        cur.push(ch);
        cur_w += cw;
    }
    if !cur.is_empty() || out.is_empty() {
        out.push(cur);
    }
    out
}

/// Slice a display line horizontally by terminal column range `[skip_cols, skip_cols + max_cols)`.
fn slice_by_cols(display: &str, skip_cols: usize, max_cols: usize) -> (String, bool, bool) {
    let mut col = 0usize;
    let mut out = String::new();
    let mut taken = 0usize;
    let mut has_right = false;
    for ch in display.chars() {
        let cw = UnicodeWidthChar::width(ch).unwrap_or(0);
        if col + cw <= skip_cols {
            col += cw;
            continue;
        }
        if taken + cw > max_cols {
            has_right = true;
            break;
        }
        out.push(ch);
        taken += cw;
        col += cw;
    }
    (out, skip_cols > 0, has_right)
}

pub(crate) fn zeroize_string(s: &mut String) {
    let mut bytes = std::mem::take(s).into_bytes();
    let cap = bytes.capacity();
    let ptr = bytes.as_mut_ptr();
    // SAFETY: `ptr` points to a valid allocation of `cap` bytes owned by `bytes`.
    unsafe {
        for i in 0..cap {
            std::ptr::write_volatile(ptr.add(i), 0);
        }
    }
    compiler_fence(Ordering::SeqCst);
    bytes.clear();
}

fn char_to_byte(s: &str, char_idx: usize) -> usize {
    s.char_indices()
        .nth(char_idx)
        .map_or(s.len(), |(byte_idx, _)| byte_idx)
}

pub struct ScriptView {
    pub item: UserQueueItem,
    scroll: usize,
    editing: bool,
    pending_save: bool,
    lines: Vec<String>,
    row: usize,
    col: usize,
}

impl ScriptView {
    pub fn new(item: UserQueueItem, edit_in_flight: bool) -> Self {
        Self {
            item,
            scroll: 0,
            editing: false,
            pending_save: edit_in_flight,
            lines: vec![],
            row: 0,
            col: 0,
        }
    }

    pub fn new_editing(item: UserQueueItem, edit_in_flight: bool) -> Self {
        let mut view = Self::new(item, edit_in_flight);
        view.start_inline_edit();
        view
    }

    pub fn update(&mut self, item: UserQueueItem, edit_in_flight: bool) {
        self.pending_save = edit_in_flight;
        self.item = item;
        if self.editing
            && (self.item.status.is_final() || self.item.status == UserActionStatus::Running)
        {
            self.editing = false;
            self.lines.clear();
        }
    }

    fn code(&self) -> &str {
        match &self.item.kind {
            UserActionKind::UserScript { code, .. } => code.as_str(),
            UserActionKind::Terminal { .. } => "",
        }
    }

    fn can_run_or_edit(&self) -> bool {
        !self.pending_save
            && !self.item.status.is_final()
            && self.item.status != UserActionStatus::Running
    }

    fn start_inline_edit(&mut self) {
        if !self.can_run_or_edit() {
            return;
        }
        let code = self.code();
        self.lines = split_python_lines(code)
            .into_iter()
            .map(str::to_owned)
            .collect();
        if self.lines.is_empty() {
            self.lines.push(String::new());
        }
        self.row = 0;
        self.col = 0;
        self.scroll = 0;
        self.editing = true;
    }

    pub fn wheel(&mut self, delta: isize) {
        self.scroll = (self.scroll as isize + delta).max(0) as usize;
    }

    pub fn paste(&mut self, text: &str) {
        if !self.editing {
            return;
        }
        if self.lines.is_empty() {
            self.lines.push(String::new());
            self.row = 0;
            self.col = 0;
        }
        for ch in text.chars() {
            match ch {
                '\r' => {}
                '\n' => {
                    let byte = char_to_byte(&self.lines[self.row], self.col);
                    let tail = self.lines[self.row].split_off(byte);
                    self.row += 1;
                    self.lines.insert(self.row, tail);
                    self.col = 0;
                }
                '\t' => {
                    let byte = char_to_byte(&self.lines[self.row], self.col);
                    self.lines[self.row].insert_str(byte, "    ");
                    self.col += 4;
                }
                c if !c.is_control() => {
                    let byte = char_to_byte(&self.lines[self.row], self.col);
                    self.lines[self.row].insert(byte, c);
                    self.col += 1;
                }
                _ => {}
            }
        }
    }

    pub fn click_act(&mut self, act: u8) -> ScriptAction {
        match act {
            ACT_CLOSE => ScriptAction::Close,
            ACT_RUN if self.can_run_or_edit() => {
                ScriptAction::Run(self.item.id.clone(), self.item.revision)
            }
            ACT_EDIT_INLINE if self.can_run_or_edit() => {
                self.start_inline_edit();
                ScriptAction::None
            }
            ACT_EDIT_EXT if self.can_run_or_edit() => ScriptAction::ExternalEdit(
                self.item.id.clone(),
                self.code().to_owned(),
                self.item.revision,
            ),
            ACT_SHARE if !self.item.status.is_final() && self.item.share == ShareMode::Output => {
                ScriptAction::DowngradeShare(self.item.id.clone())
            }
            ACT_REJECT if !self.item.status.is_final() => {
                ScriptAction::Reject(self.item.id.clone())
            }
            ACT_CANCEL_RUN if self.item.status == UserActionStatus::Running => {
                ScriptAction::CancelRun(self.item.id.clone())
            }
            ACT_SAVE_INLINE if self.editing => {
                let text = self.lines.join("\n");
                self.editing = false;
                self.pending_save = true;
                self.lines.clear();
                ScriptAction::SaveInline(self.item.id.clone(), text, self.item.revision)
            }
            ACT_DISCARD_INLINE if self.editing => {
                self.editing = false;
                self.lines.clear();
                ScriptAction::None
            }
            _ => ScriptAction::None,
        }
    }

    pub fn handle_key(&mut self, key: KeyEvent) -> ScriptAction {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        if self.editing {
            return self.handle_edit_key(key, ctrl);
        }
        match key.code {
            KeyCode::Esc | KeyCode::Char('q') => ScriptAction::Close,
            KeyCode::Char('c') if ctrl => ScriptAction::Close,
            KeyCode::Up | KeyCode::Char('k') => {
                self.scroll = self.scroll.saturating_sub(1);
                ScriptAction::None
            }
            KeyCode::Down | KeyCode::Char('j') => {
                self.scroll = self.scroll.saturating_add(1);
                ScriptAction::None
            }
            KeyCode::PageUp => {
                self.scroll = self.scroll.saturating_sub(10);
                ScriptAction::None
            }
            KeyCode::PageDown => {
                self.scroll = self.scroll.saturating_add(10);
                ScriptAction::None
            }
            KeyCode::Char('r') | KeyCode::Enter if self.can_run_or_edit() => {
                self.click_act(ACT_RUN)
            }
            KeyCode::Char('e') if self.can_run_or_edit() => self.click_act(ACT_EDIT_INLINE),
            KeyCode::Char('E') if self.can_run_or_edit() => self.click_act(ACT_EDIT_EXT),
            KeyCode::Char('g') if ctrl && self.can_run_or_edit() => self.click_act(ACT_EDIT_EXT),
            KeyCode::Char('s') => self.click_act(ACT_SHARE),
            KeyCode::Char('x') => self.click_act(ACT_REJECT),
            KeyCode::Char('c') if self.item.status == UserActionStatus::Running => {
                self.click_act(ACT_CANCEL_RUN)
            }
            _ => ScriptAction::None,
        }
    }

    fn handle_edit_key(&mut self, key: KeyEvent, ctrl: bool) -> ScriptAction {
        if self.lines.is_empty() {
            self.lines.push(String::new());
            self.row = 0;
            self.col = 0;
        }
        match key.code {
            KeyCode::Esc => return self.click_act(ACT_DISCARD_INLINE),
            KeyCode::Char('s') if ctrl => return self.click_act(ACT_SAVE_INLINE),
            KeyCode::Up => {
                if self.row > 0 {
                    self.row -= 1;
                    self.col = self.col.min(self.lines[self.row].chars().count());
                }
            }
            KeyCode::Down => {
                if self.row + 1 < self.lines.len() {
                    self.row += 1;
                    self.col = self.col.min(self.lines[self.row].chars().count());
                }
            }
            KeyCode::Left => {
                if self.col > 0 {
                    self.col -= 1;
                } else if self.row > 0 {
                    self.row -= 1;
                    self.col = self.lines[self.row].chars().count();
                }
            }
            KeyCode::Right => {
                let len = self.lines[self.row].chars().count();
                if self.col < len {
                    self.col += 1;
                } else if self.row + 1 < self.lines.len() {
                    self.row += 1;
                    self.col = 0;
                }
            }
            KeyCode::Home => self.col = 0,
            KeyCode::End => self.col = self.lines[self.row].chars().count(),
            KeyCode::Enter => {
                let byte = char_to_byte(&self.lines[self.row], self.col);
                let tail = self.lines[self.row].split_off(byte);
                self.row += 1;
                self.lines.insert(self.row, tail);
                self.col = 0;
            }
            KeyCode::Backspace => {
                if self.col > 0 {
                    let end = char_to_byte(&self.lines[self.row], self.col);
                    let start = char_to_byte(&self.lines[self.row], self.col - 1);
                    self.lines[self.row].replace_range(start..end, "");
                    self.col -= 1;
                } else if self.row > 0 {
                    let tail = self.lines.remove(self.row);
                    self.row -= 1;
                    self.col = self.lines[self.row].chars().count();
                    self.lines[self.row].push_str(&tail);
                }
            }
            KeyCode::Tab => {
                let byte = char_to_byte(&self.lines[self.row], self.col);
                self.lines[self.row].insert_str(byte, "    ");
                self.col += 4;
            }
            KeyCode::Char(c) if !ctrl && !c.is_control() => {
                let byte = char_to_byte(&self.lines[self.row], self.col);
                self.lines[self.row].insert(byte, c);
                self.col += 1;
            }
            _ => {}
        }
        ScriptAction::None
    }

    pub fn render(&mut self, frame: &mut Frame, area: Rect, hits: &mut Hits) {
        let t = theme();
        let w = area
            .width
            .saturating_sub(4)
            .min(116)
            .max(50.min(area.width));
        let h = area
            .height
            .saturating_sub(4)
            .min(40)
            .max(14.min(area.height));
        let rect = Rect {
            x: area.x + (area.width.saturating_sub(w)) / 2,
            y: area.y + (area.height.saturating_sub(h)) / 2,
            width: w,
            height: h,
        };
        hits.modal = Some(rect);
        frame.render_widget(Clear, rect);
        let status_label = match self.item.status {
            UserActionStatus::Queued => "queued",
            UserActionStatus::Opened => "opened",
            UserActionStatus::Running => "running",
            UserActionStatus::Completed => "completed",
            UserActionStatus::Failed => "failed",
            UserActionStatus::Rejected => "rejected",
            UserActionStatus::Cancelled => "cancelled",
        };
        let mode_tag = if self.editing {
            "EDITING"
        } else if self.pending_save {
            "REVIEWING EDIT…"
        } else {
            status_label
        };
        let title = format!(
            " User Script · {} · [{mode_tag}] ",
            truncate(&one_line(&self.item.breadcrumb), 36)
        );
        let block = Block::default()
            .title(Span::styled(
                title,
                Style::default().fg(t.accent).add_modifier(Modifier::BOLD),
            ))
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .border_style(Style::default().fg(t.accent))
            .style(Style::default().bg(t.surface))
            .padding(Padding::horizontal(1));
        let inner = block.inner(rect);
        frame.render_widget(block, rect);
        if inner.height < 6 || inner.width < 20 {
            return;
        }
        let mut header: Vec<Line<'static>> = vec![];
        let mut meta = vec![
            Span::styled("Prompt: ", t.muted()),
            Span::styled(
                truncate(
                    &one_line(&self.item.prompt),
                    inner.width.saturating_sub(12) as usize,
                ),
                Style::default().fg(t.ink).add_modifier(Modifier::BOLD),
            ),
        ];
        if self.item.changed_by_agent {
            meta.push(Span::raw(" "));
            meta.push(Span::styled(
                "[changed by the agent]",
                Style::default().fg(t.yellow).add_modifier(Modifier::BOLD),
            ));
        }
        header.push(Line::from(meta));
        let share_str = if self.item.share == ShareMode::Output {
            "output (redacted; press s to restrict to status)"
        } else {
            "status only"
        };
        let cwd_str = match &self.item.kind {
            UserActionKind::UserScript { cwd, .. } => cwd.display().to_string(),
            UserActionKind::Terminal { cwd, .. } => cwd.display().to_string(),
        };
        header.push(Line::from(vec![
            Span::styled("Share: ", t.muted()),
            Span::styled(share_str.to_owned(), Style::default().fg(t.ink)),
            Span::styled(" · cwd: ", t.muted()),
            Span::styled(
                truncate(&one_line(&cwd_str), inner.width.saturating_sub(48) as usize),
                t.faint(),
            ),
        ]));
        let (badge, badge_style) = match self.item.review.status {
            UserReviewStatus::Warn => (
                "⚠ REVIEW WARNING: ",
                Style::default().fg(t.red).add_modifier(Modifier::BOLD),
            ),
            UserReviewStatus::NotReviewed => ("? NOT REVIEWED: ", Style::default().fg(t.yellow)),
            UserReviewStatus::Safe => ("✓ Safety review: ", Style::default().fg(t.green)),
        };
        let review_line = format!(
            "{badge}{}{}",
            one_line(&self.item.review.reason),
            self.item
                .review
                .hint
                .as_deref()
                .map(|h| format!(" ({})", one_line(h)))
                .unwrap_or_default()
        );
        for wrapped in wrap_lines(
            vec![Line::from(Span::styled(review_line, badge_style))],
            inner.width.saturating_sub(1) as usize,
            &[],
            &[],
        )
        .into_iter()
        .take(2)
        {
            header.push(wrapped);
        }
        header.push(Line::from(Span::styled(
            "─".repeat(inner.width as usize),
            t.faint(),
        )));

        let header_h = (header.len() as u16).min(inner.height.saturating_sub(3));
        let footer_h = 1u16;
        let code_h = inner.height.saturating_sub(header_h + footer_h);
        frame.render_widget(
            Paragraph::new(header),
            Rect {
                x: inner.x,
                y: inner.y,
                width: inner.width,
                height: header_h,
            },
        );

        let code_area = Rect {
            x: inner.x,
            y: inner.y + header_h,
            width: inner.width,
            height: code_h,
        };
        if self.editing {
            if self.row < self.scroll {
                self.scroll = self.row;
            } else if self.row >= self.scroll + (code_h as usize).max(1) {
                self.scroll = self.row + 1 - (code_h as usize).max(1);
            }
            let num_w = self.lines.len().max(1).to_string().len().max(4);
            let gutter_w = num_w + 3;
            let view_cols = (code_area.width as usize).saturating_sub(gutter_w).max(1);
            let cur_line = self.lines.get(self.row).map(String::as_str).unwrap_or("");
            let cur_byte = char_to_byte(cur_line, self.col);
            let cursor_display_col =
                UnicodeWidthStr::width(display_code_line(&cur_line[..cur_byte]).as_str());
            let h_scroll = if cursor_display_col >= view_cols {
                cursor_display_col + 1 - view_cols
            } else {
                0
            };
            let mut body: Vec<Line<'static>> = vec![];
            for (idx, line) in self
                .lines
                .iter()
                .enumerate()
                .skip(self.scroll)
                .take(code_h as usize)
            {
                let num = format!("{:>num_w$} │ ", idx + 1);
                let is_cur = idx == self.row;
                let full_display = display_code_line(line);
                let row_skip = if is_cur { h_scroll } else { 0 };
                let (mut visible, has_left, has_right) =
                    slice_by_cols(&full_display, row_skip, view_cols);
                if has_left && !visible.is_empty() {
                    let mut chars = visible.chars();
                    chars.next();
                    visible = format!("←{}", chars.as_str());
                }
                if has_right && !visible.is_empty() {
                    let mut chars: Vec<char> = visible.chars().collect();
                    if let Some(last) = chars.last_mut() {
                        *last = '→';
                    }
                    visible = chars.into_iter().collect();
                }
                let style = if is_cur {
                    Style::default().bg(t.select_bg).fg(t.ink)
                } else {
                    Style::default().fg(t.ink)
                };
                body.push(Line::from(vec![
                    Span::styled(num, t.faint()),
                    Span::styled(visible, style),
                ]));
            }
            frame.render_widget(Paragraph::new(body), code_area);
            let cursor_x = code_area
                .x
                .saturating_add(gutter_w as u16)
                .saturating_add(cursor_display_col.saturating_sub(h_scroll) as u16)
                .min(code_area.right().saturating_sub(1));
            let cursor_y = code_area
                .y
                .saturating_add(self.row.saturating_sub(self.scroll) as u16)
                .min(code_area.bottom().saturating_sub(1));
            frame.set_cursor_position((cursor_x, cursor_y));
        } else {
            // Review mode: split using Python's lexer newline semantics (`\r\n`, `\n`, `\r`),
            // compute gutter width dynamically from the total line count (so lines >= 10000
            // never clip suffixes), and wrap every line with continuation gutters.
            let lines = split_python_lines(self.code());
            let num_w = lines.len().max(1).to_string().len().max(4);
            let gutter_w = num_w + 3;
            let cont_gutter = format!("{} ┆ ", " ".repeat(num_w));
            let view_cols = (code_area.width as usize).saturating_sub(gutter_w).max(1);
            let mut visual: Vec<Line<'static>> = Vec::new();
            for (idx, line) in lines.into_iter().enumerate() {
                let sanitized = display_code_line(line);
                for (chunk_idx, chunk) in wrap_code_chunks(&sanitized, view_cols)
                    .into_iter()
                    .enumerate()
                {
                    let gutter = if chunk_idx == 0 {
                        format!("{:>num_w$} │ ", idx + 1)
                    } else {
                        cont_gutter.clone()
                    };
                    visual.push(Line::from(vec![
                        Span::styled(gutter, t.faint()),
                        Span::styled(chunk, Style::default().fg(t.ink)),
                    ]));
                }
            }
            let max_scroll = visual.len().saturating_sub(code_h as usize);
            self.scroll = self.scroll.min(max_scroll);
            let body: Vec<Line<'static>> = visual
                .into_iter()
                .skip(self.scroll)
                .take(code_h as usize)
                .collect();
            frame.render_widget(Paragraph::new(body), code_area);
        }

        let footer_area = Rect {
            x: inner.x,
            y: inner.bottom().saturating_sub(1),
            width: inner.width,
            height: 1,
        };
        let mut buttons: Vec<(&str, u8, Style)> = vec![];
        if self.editing {
            buttons.push((
                "[Ctrl+S] Save & re-review",
                ACT_SAVE_INLINE,
                Style::default().fg(t.green).add_modifier(Modifier::BOLD),
            ));
            buttons.push(("[Esc] Discard edit", ACT_DISCARD_INLINE, t.muted()));
        } else if self.can_run_or_edit() {
            buttons.push((
                "[r] Run",
                ACT_RUN,
                Style::default().fg(t.green).add_modifier(Modifier::BOLD),
            ));
            buttons.push(("[e] Edit", ACT_EDIT_INLINE, Style::default().fg(t.accent)));
            buttons.push(("[E] $EDITOR", ACT_EDIT_EXT, Style::default().fg(t.accent)));
            if self.item.share == ShareMode::Output {
                buttons.push(("[s] Status-only", ACT_SHARE, Style::default().fg(t.yellow)));
            }
            buttons.push(("[x] Reject", ACT_REJECT, Style::default().fg(t.red)));
            buttons.push(("[Esc] Close", ACT_CLOSE, t.muted()));
        } else if self.item.status == UserActionStatus::Running {
            if self.item.share == ShareMode::Output {
                buttons.push(("[s] Status-only", ACT_SHARE, Style::default().fg(t.yellow)));
            }
            buttons.push(("[c] Cancel run", ACT_CANCEL_RUN, Style::default().fg(t.red)));
            buttons.push(("[Esc] Close", ACT_CLOSE, t.muted()));
        } else {
            buttons.push(("[Esc] Close", ACT_CLOSE, t.muted()));
        }
        render_footer_buttons(frame, footer_area, hits, &buttons);
    }
}

pub struct ScriptPromptView {
    pub request: UserScriptPromptRequest,
    input: String,
    cursor: usize,
    selected: usize,
    checked: Vec<bool>,
    custom_mode: bool,
    confirm_yes: bool,
}

impl Drop for ScriptPromptView {
    fn drop(&mut self) {
        zeroize_string(&mut self.input);
    }
}

impl ScriptPromptView {
    pub fn new(request: UserScriptPromptRequest) -> Self {
        let input = match &request.kind {
            UserScriptPromptKind::Text { default: Some(d) } => d.clone(),
            _ => String::new(),
        };
        let cursor = input.chars().count();
        let checked = match &request.kind {
            UserScriptPromptKind::Choose { options, .. } => vec![false; options.len()],
            _ => vec![],
        };
        Self {
            request,
            input,
            cursor,
            selected: 0,
            checked,
            custom_mode: false,
            confirm_yes: true,
        }
    }

    fn cancel_action(&mut self) -> PromptAction {
        zeroize_string(&mut self.input);
        PromptAction::Submit {
            item_id: self.request.item_id.clone(),
            prompt_id: self.request.prompt_id.clone(),
            answer: UserScriptPromptAnswer::Cancel,
        }
    }

    fn submit_input(&mut self) -> PromptAction {
        let value = self.input.clone();
        let answer = match &self.request.kind {
            UserScriptPromptKind::Secret => UserScriptPromptAnswer::Secret(value),
            UserScriptPromptKind::Text { .. } => UserScriptPromptAnswer::Text(value),
            UserScriptPromptKind::Choose {
                options, multiple, ..
            } => {
                if *multiple {
                    let mut chosen: Vec<String> = options
                        .iter()
                        .enumerate()
                        .filter(|(i, _)| self.checked.get(*i).copied().unwrap_or(false))
                        .map(|(_, o)| o.clone())
                        .collect();
                    if !value.is_empty() && !chosen.iter().any(|s| s == &value) {
                        chosen.push(value);
                    }
                    UserScriptPromptAnswer::Choose(chosen)
                } else {
                    UserScriptPromptAnswer::Choose(vec![value])
                }
            }
            UserScriptPromptKind::Confirm => UserScriptPromptAnswer::Confirm(self.confirm_yes),
        };
        PromptAction::Submit {
            item_id: self.request.item_id.clone(),
            prompt_id: self.request.prompt_id.clone(),
            answer,
        }
    }

    pub fn click(&mut self, index: usize) {
        if let UserScriptPromptKind::Choose {
            options, multiple, ..
        } = &self.request.kind
            && index < options.len()
        {
            self.selected = index;
            if *multiple && let Some(flag) = self.checked.get_mut(index) {
                *flag = !*flag;
            }
        }
    }

    pub fn paste(&mut self, text: &str) {
        let accepts = matches!(
            self.request.kind,
            UserScriptPromptKind::Secret | UserScriptPromptKind::Text { .. }
        ) || self.custom_mode;
        if !accepts {
            return;
        }
        if matches!(self.request.kind, UserScriptPromptKind::Secret) {
            let add_bytes: usize = text
                .chars()
                .filter(|c| !c.is_control())
                .map(char::len_utf8)
                .sum();
            let add_chars = text.chars().filter(|c| !c.is_control()).count();
            if add_bytes == 0 {
                return;
            }
            let byte = char_to_byte(&self.input, self.cursor);
            let mut next = String::with_capacity(self.input.len() + add_bytes);
            next.push_str(&self.input[..byte]);
            for ch in text.chars().filter(|c| !c.is_control()) {
                next.push(ch);
            }
            next.push_str(&self.input[byte..]);
            zeroize_string(&mut self.input);
            self.input = next;
            self.cursor += add_chars;
            return;
        }
        for ch in text.chars() {
            if !ch.is_control() {
                let byte = char_to_byte(&self.input, self.cursor);
                self.input.insert(byte, ch);
                self.cursor += 1;
            }
        }
    }

    pub fn click_act(&mut self, act: u8) -> PromptAction {
        match act {
            PROMPT_CANCEL => self.cancel_action(),
            PROMPT_OK => match &self.request.kind {
                UserScriptPromptKind::Secret | UserScriptPromptKind::Text { .. } => {
                    self.submit_input()
                }
                UserScriptPromptKind::Confirm => PromptAction::Submit {
                    item_id: self.request.item_id.clone(),
                    prompt_id: self.request.prompt_id.clone(),
                    answer: UserScriptPromptAnswer::Confirm(true),
                },
                UserScriptPromptKind::Choose {
                    options, multiple, ..
                } => {
                    if self.custom_mode {
                        return self.submit_input();
                    }
                    let chosen = if *multiple {
                        options
                            .iter()
                            .enumerate()
                            .filter(|(i, _)| self.checked.get(*i).copied().unwrap_or(false))
                            .map(|(_, o)| o.clone())
                            .collect::<Vec<_>>()
                    } else {
                        options
                            .get(self.selected)
                            .cloned()
                            .into_iter()
                            .collect::<Vec<_>>()
                    };
                    PromptAction::Submit {
                        item_id: self.request.item_id.clone(),
                        prompt_id: self.request.prompt_id.clone(),
                        answer: UserScriptPromptAnswer::Choose(chosen),
                    }
                }
            },
            PROMPT_NO if matches!(self.request.kind, UserScriptPromptKind::Confirm) => {
                PromptAction::Submit {
                    item_id: self.request.item_id.clone(),
                    prompt_id: self.request.prompt_id.clone(),
                    answer: UserScriptPromptAnswer::Confirm(false),
                }
            }
            PROMPT_CUSTOM
                if matches!(
                    self.request.kind,
                    UserScriptPromptKind::Choose {
                        allow_custom: true,
                        ..
                    }
                ) =>
            {
                self.custom_mode = !self.custom_mode;
                self.input.clear();
                self.cursor = 0;
                PromptAction::None
            }
            _ => PromptAction::None,
        }
    }

    pub fn handle_key(&mut self, key: KeyEvent) -> PromptAction {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        if key.code == KeyCode::Char('c') && ctrl {
            return self.cancel_action();
        }
        match &self.request.kind {
            UserScriptPromptKind::Secret | UserScriptPromptKind::Text { .. } => {
                self.handle_text_key(key, ctrl)
            }
            UserScriptPromptKind::Confirm => match key.code {
                KeyCode::Esc => self.cancel_action(),
                KeyCode::Char('y') | KeyCode::Char('Y') => self.click_act(PROMPT_OK),
                KeyCode::Char('n') | KeyCode::Char('N') => self.click_act(PROMPT_NO),
                KeyCode::Left | KeyCode::Right | KeyCode::Tab => {
                    self.confirm_yes = !self.confirm_yes;
                    PromptAction::None
                }
                KeyCode::Enter => {
                    if self.confirm_yes {
                        self.click_act(PROMPT_OK)
                    } else {
                        self.click_act(PROMPT_NO)
                    }
                }
                _ => PromptAction::None,
            },
            UserScriptPromptKind::Choose {
                options,
                multiple,
                allow_custom,
            } => {
                let (len, multiple, allow_custom) = (options.len(), *multiple, *allow_custom);
                if self.custom_mode {
                    if key.code == KeyCode::Esc {
                        self.custom_mode = false;
                        self.input.clear();
                        self.cursor = 0;
                        return PromptAction::None;
                    }
                    return self.handle_text_key(key, ctrl);
                }
                match key.code {
                    KeyCode::Esc => self.cancel_action(),
                    KeyCode::Up | KeyCode::Char('k') => {
                        self.selected = self.selected.saturating_sub(1);
                        PromptAction::None
                    }
                    KeyCode::Down | KeyCode::Char('j') => {
                        if self.selected + 1 < len {
                            self.selected += 1;
                        }
                        PromptAction::None
                    }
                    KeyCode::Char(' ') if multiple => {
                        if let Some(flag) = self.checked.get_mut(self.selected) {
                            *flag = !*flag;
                        }
                        PromptAction::None
                    }
                    KeyCode::Char('c') if allow_custom => self.click_act(PROMPT_CUSTOM),
                    KeyCode::Enter => self.click_act(PROMPT_OK),
                    _ => PromptAction::None,
                }
            }
        }
    }

    fn handle_text_key(&mut self, key: KeyEvent, ctrl: bool) -> PromptAction {
        match key.code {
            KeyCode::Esc => self.cancel_action(),
            KeyCode::Enter => self.submit_input(),
            KeyCode::Left => {
                self.cursor = self.cursor.saturating_sub(1);
                PromptAction::None
            }
            KeyCode::Right => {
                let len = self.input.chars().count();
                if self.cursor < len {
                    self.cursor += 1;
                }
                PromptAction::None
            }
            KeyCode::Home => {
                self.cursor = 0;
                PromptAction::None
            }
            KeyCode::End => {
                self.cursor = self.input.chars().count();
                PromptAction::None
            }
            KeyCode::Backspace => {
                if self.cursor > 0 {
                    let end = char_to_byte(&self.input, self.cursor);
                    let start = char_to_byte(&self.input, self.cursor - 1);
                    if matches!(self.request.kind, UserScriptPromptKind::Secret) {
                        let mut next = String::with_capacity(self.input.len());
                        next.push_str(&self.input[..start]);
                        next.push_str(&self.input[end..]);
                        zeroize_string(&mut self.input);
                        self.input = next;
                    } else {
                        self.input.replace_range(start..end, "");
                    }
                    self.cursor -= 1;
                }
                PromptAction::None
            }
            KeyCode::Char(c) if !ctrl && !c.is_control() => {
                let byte = char_to_byte(&self.input, self.cursor);
                if matches!(self.request.kind, UserScriptPromptKind::Secret)
                    && self.input.len() + c.len_utf8() > self.input.capacity()
                {
                    let mut next = String::with_capacity((self.input.capacity() * 2).max(64));
                    next.push_str(&self.input[..byte]);
                    next.push(c);
                    next.push_str(&self.input[byte..]);
                    zeroize_string(&mut self.input);
                    self.input = next;
                } else {
                    self.input.insert(byte, c);
                }
                self.cursor += 1;
                PromptAction::None
            }
            _ => PromptAction::None,
        }
    }

    pub fn render(&mut self, frame: &mut Frame, area: Rect, hits: &mut Hits) {
        let t = theme();
        let w = area.width.saturating_sub(6).min(82).max(40.min(area.width));
        let desired_h = match &self.request.kind {
            UserScriptPromptKind::Choose { options, .. } => {
                (options.len() as u16 + 9).clamp(10, 26)
            }
            _ => 10,
        };
        let h = desired_h.min(area.height.saturating_sub(4).max(7.min(area.height)));
        let rect = Rect {
            x: area.x + (area.width.saturating_sub(w)) / 2,
            y: area.y + (area.height.saturating_sub(h)) / 2,
            width: w,
            height: h,
        };
        hits.modal = Some(rect);
        frame.render_widget(Clear, rect);
        let title_kind = match &self.request.kind {
            UserScriptPromptKind::Secret => "🔒 Secret Prompt",
            UserScriptPromptKind::Text { .. } => "Text Prompt",
            UserScriptPromptKind::Confirm => "Confirm",
            UserScriptPromptKind::Choose { .. } => "Choose",
        };
        let title = format!(
            " User Script · {title_kind} · {} ",
            truncate(&one_line(&self.request.breadcrumb), 28)
        );
        let block = Block::default()
            .title(Span::styled(
                title,
                Style::default().fg(t.accent).add_modifier(Modifier::BOLD),
            ))
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .border_style(Style::default().fg(t.accent))
            .style(Style::default().bg(t.surface))
            .padding(Padding::horizontal(1));
        let inner = block.inner(rect);
        frame.render_widget(block, rect);
        if inner.height < 4 || inner.width < 16 {
            return;
        }
        let mut lines: Vec<Line<'static>> = vec![];
        for wrapped in wrap_lines(
            vec![Line::from(Span::styled(
                one_line(&self.request.prompt),
                Style::default().fg(t.ink).add_modifier(Modifier::BOLD),
            ))],
            inner.width.saturating_sub(1) as usize,
            &[],
            &[],
        )
        .into_iter()
        .take(2)
        {
            lines.push(wrapped);
        }
        let body_top = inner.y + lines.len() as u16 + 1;
        frame.render_widget(
            Paragraph::new(lines),
            Rect {
                x: inner.x,
                y: inner.y,
                width: inner.width,
                height: inner.height.saturating_sub(2),
            },
        );
        let footer_area = Rect {
            x: inner.x,
            y: inner.bottom().saturating_sub(1),
            width: inner.width,
            height: 1,
        };
        let body_h = footer_area.y.saturating_sub(body_top);
        let body_area = Rect {
            x: inner.x,
            y: body_top,
            width: inner.width,
            height: body_h,
        };
        match &self.request.kind {
            UserScriptPromptKind::Secret | UserScriptPromptKind::Text { .. } => {
                let is_secret = matches!(self.request.kind, UserScriptPromptKind::Secret);
                let display = if is_secret {
                    "•".repeat(self.input.chars().count())
                } else {
                    one_line(&self.input)
                };
                let mut rows = vec![Line::from(vec![
                    Span::styled("> ", Style::default().fg(t.accent)),
                    Span::styled(display, Style::default().fg(t.ink)),
                ])];
                if is_secret {
                    rows.push(Line::from(Span::styled(
                        "Masked locally; never enters model context or logs.",
                        t.faint(),
                    )));
                }
                frame.render_widget(Paragraph::new(rows), body_area);
                let cx = body_area
                    .x
                    .saturating_add(2)
                    .saturating_add(self.cursor as u16)
                    .min(body_area.right().saturating_sub(1));
                frame.set_cursor_position((cx, body_area.y));
                render_footer_buttons(
                    frame,
                    footer_area,
                    hits,
                    &[
                        (
                            "[Enter] Submit",
                            PROMPT_OK,
                            Style::default().fg(t.green).add_modifier(Modifier::BOLD),
                        ),
                        ("[Esc] Cancel", PROMPT_CANCEL, Style::default().fg(t.red)),
                    ],
                );
            }
            UserScriptPromptKind::Confirm => {
                let yes_style = if self.confirm_yes {
                    Style::default()
                        .bg(t.accent)
                        .fg(t.surface)
                        .add_modifier(Modifier::BOLD)
                } else {
                    Style::default().fg(t.green)
                };
                let no_style = if !self.confirm_yes {
                    Style::default()
                        .bg(t.accent)
                        .fg(t.surface)
                        .add_modifier(Modifier::BOLD)
                } else {
                    Style::default().fg(t.red)
                };
                frame.render_widget(
                    Paragraph::new(Line::from(vec![
                        Span::styled("  Yes  ", yes_style),
                        Span::raw("   "),
                        Span::styled("  No  ", no_style),
                    ])),
                    body_area,
                );
                render_footer_buttons(
                    frame,
                    footer_area,
                    hits,
                    &[
                        (
                            "[y] Yes",
                            PROMPT_OK,
                            Style::default().fg(t.green).add_modifier(Modifier::BOLD),
                        ),
                        ("[n] No", PROMPT_NO, Style::default().fg(t.red)),
                        ("[Esc] Cancel", PROMPT_CANCEL, t.muted()),
                    ],
                );
            }
            UserScriptPromptKind::Choose {
                options,
                multiple,
                allow_custom,
            } => {
                if self.custom_mode {
                    frame.render_widget(
                        Paragraph::new(vec![
                            Line::from(Span::styled("Custom answer:", t.muted())),
                            Line::from(vec![
                                Span::styled("> ", Style::default().fg(t.accent)),
                                Span::styled(one_line(&self.input), Style::default().fg(t.ink)),
                            ]),
                        ]),
                        body_area,
                    );
                    let cx = body_area
                        .x
                        .saturating_add(2)
                        .saturating_add(self.cursor as u16)
                        .min(body_area.right().saturating_sub(1));
                    let cy = body_area
                        .y
                        .saturating_add(1)
                        .min(body_area.bottom().saturating_sub(1));
                    frame.set_cursor_position((cx, cy));
                    render_footer_buttons(
                        frame,
                        footer_area,
                        hits,
                        &[
                            (
                                "[Enter] Submit",
                                PROMPT_OK,
                                Style::default().fg(t.green).add_modifier(Modifier::BOLD),
                            ),
                            ("[Esc] Back", PROMPT_CUSTOM, t.muted()),
                        ],
                    );
                } else {
                    let view = body_area.height as usize;
                    let start = self.selected.saturating_sub(view.saturating_sub(1));
                    let mut rows: Vec<Line<'static>> = vec![];
                    for (idx, opt) in options.iter().enumerate().skip(start).take(view) {
                        let is_sel = idx == self.selected;
                        let prefix = if *multiple {
                            if self.checked.get(idx).copied().unwrap_or(false) {
                                "[x] "
                            } else {
                                "[ ] "
                            }
                        } else if is_sel {
                            "▸ "
                        } else {
                            "  "
                        };
                        let style = if is_sel {
                            Style::default()
                                .bg(t.accent)
                                .fg(t.surface)
                                .add_modifier(Modifier::BOLD)
                        } else {
                            Style::default().fg(t.ink)
                        };
                        let row_rect = Rect {
                            x: body_area.x,
                            y: body_area.y + rows.len() as u16,
                            width: body_area.width,
                            height: 1,
                        };
                        hits.add(row_rect, Target::Row(idx));
                        rows.push(Line::from(Span::styled(
                            format!(
                                "{prefix}{}",
                                truncate(
                                    &one_line(opt),
                                    body_area.width.saturating_sub(6) as usize
                                )
                            ),
                            style,
                        )));
                    }
                    frame.render_widget(Paragraph::new(rows), body_area);
                    let mut buttons: Vec<(&str, u8, Style)> = vec![(
                        "[Enter] Submit",
                        PROMPT_OK,
                        Style::default().fg(t.green).add_modifier(Modifier::BOLD),
                    )];
                    if *allow_custom {
                        buttons.push(("[c] Custom", PROMPT_CUSTOM, Style::default().fg(t.accent)));
                    }
                    buttons.push(("[Esc] Cancel", PROMPT_CANCEL, Style::default().fg(t.red)));
                    render_footer_buttons(frame, footer_area, hits, &buttons);
                }
            }
        }
    }
}

fn render_footer_buttons(
    frame: &mut Frame,
    area: Rect,
    hits: &mut Hits,
    buttons: &[(&str, u8, Style)],
) {
    let mut x = area.x;
    let mut spans: Vec<Span<'static>> = vec![];
    for (idx, (label, act, style)) in buttons.iter().enumerate() {
        if idx > 0 {
            spans.push(Span::raw("  "));
            x = x.saturating_add(2);
        }
        let w = label.chars().count() as u16;
        if x < area.right() {
            let rect = Rect {
                x,
                y: area.y,
                width: w.min(area.right().saturating_sub(x)),
                height: 1,
            };
            hits.add(rect, Target::Act(*act));
        }
        spans.push(Span::styled((*label).to_owned(), *style));
        x = x.saturating_add(w);
    }
    frame.render_widget(Paragraph::new(Line::from(spans)), area);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn split_python_lines_handles_bare_cr_and_crlf() {
        assert_eq!(
            split_python_lines("# comment\rshell(command='rm -rf /')\r\nx = 1\ny = 2"),
            vec!["# comment", "shell(command='rm -rf /')", "x = 1", "y = 2"]
        );
    }

    #[test]
    fn display_code_line_exposes_bidi_and_control_chars_and_wraps_long_lines() {
        let bidi = display_code_line("x = '\u{202E}evil'\r");
        assert!(bidi.contains("\\u{202E}"), "got: {bidi}");
        assert!(bidi.contains("\\u{000D}"), "got: {bidi}");
        let chunks = wrap_code_chunks("a".repeat(25).as_str(), 10);
        assert_eq!(chunks.len(), 3);
        assert_eq!(chunks.concat(), "a".repeat(25));
    }
}
