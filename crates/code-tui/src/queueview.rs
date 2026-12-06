//! `/queue`: lasting per-session queue of user-run actions (`terminal` and `user_script`)
//! plus fallback session inbox. Shows the asking node, safety review verdict/warning,
//! "changed by the agent" badge, and actions to open/run, edit (with fresh review),
//! downgrade sharing, or reject.
use crate::theme::theme;
use crate::ui::{Hits, Target};
use crate::wrap::{truncate, wrap_lines};
use code_engine::schema::{SessionInboxItem, UserActionKind, UserQueueItem, UserReviewStatus};
use code_engine::terminals::ShareMode;
use ratatui::Frame;
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Borders, Clear, Padding, Paragraph};

pub enum QueueAction {
    None,
    Close,
    Open(String),
    Edit(String),
    Reject(String),
    DowngradeShare(String),
    MarkInboxRead(String),
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum QueueTab {
    Waiting,
    All,
    Inbox,
}

const ACT_TAB: u8 = 0;
const ACT_CLOSE: u8 = 1;
const ACT_OPEN: u8 = 10;
const ACT_EDIT: u8 = 11;
const ACT_REJECT: u8 = 12;
const ACT_SHARE: u8 = 13;
const ACT_READ: u8 = 14;

fn one_line(s: &str) -> String {
    s.chars()
        .filter_map(|c| match c {
            '\n' | '\r' | '\t' => Some(' '),
            c if c.is_control() => None,
            c => Some(c),
        })
        .collect()
}

pub struct QueueView {
    items: Vec<UserQueueItem>,
    inbox: Vec<SessionInboxItem>,
    pub tab: QueueTab,
    selected: Option<String>,
    top: usize,
    view: usize,
    detail_top: usize,
}

impl QueueView {
    pub fn new(items: Vec<UserQueueItem>, inbox: Vec<SessionInboxItem>) -> Self {
        let mut v = Self {
            items: vec![],
            inbox: vec![],
            tab: QueueTab::Waiting,
            selected: None,
            top: 0,
            view: 1,
            detail_top: 0,
        };
        v.set(items, inbox);
        v
    }

    pub fn set(&mut self, items: Vec<UserQueueItem>, inbox: Vec<SessionInboxItem>) {
        self.items = items;
        self.inbox = inbox;
        let ids = self.visible_ids();
        if self
            .selected
            .as_ref()
            .is_none_or(|s| !ids.iter().any(|id| id == s))
        {
            self.selected = ids.first().cloned();
            self.top = 0;
            self.detail_top = 0;
        } else {
            self.top = self.top.min(ids.len().saturating_sub(1));
            if let Some(idx) = self.sel_index() {
                if idx < self.top {
                    self.top = idx;
                } else if idx >= self.top + self.view.max(1) {
                    self.top = idx + 1 - self.view.max(1);
                }
            }
        }
    }

    fn visible_items(&self) -> Vec<&UserQueueItem> {
        match self.tab {
            QueueTab::Waiting => self
                .items
                .iter()
                .filter(|item| item.status.is_waiting())
                .collect(),
            QueueTab::All => self.items.iter().collect(),
            QueueTab::Inbox => vec![],
        }
    }

    fn visible_ids(&self) -> Vec<String> {
        match self.tab {
            QueueTab::Inbox => self.inbox.iter().map(|i| i.id.clone()).collect(),
            _ => self
                .visible_items()
                .into_iter()
                .map(|i| i.id.clone())
                .collect(),
        }
    }

    fn sel_index(&self) -> Option<usize> {
        let s = self.selected.as_ref()?;
        self.visible_ids().iter().position(|id| id == s)
    }

    fn step(&mut self, d: isize) {
        let ids = self.visible_ids();
        if ids.is_empty() {
            return;
        }
        let i = self.sel_index().unwrap_or(0) as isize;
        let j = (i + d).clamp(0, ids.len() as isize - 1) as usize;
        self.selected = Some(ids[j].clone());
        self.detail_top = 0;
        if j < self.top {
            self.top = j;
        } else if j >= self.top + self.view.max(1) {
            self.top = j + 1 - self.view.max(1);
        }
    }

    pub fn click(&mut self, index: usize) {
        let ids = self.visible_ids();
        if let Some(id) = ids.get(index) {
            self.selected = Some(id.clone());
            self.detail_top = 0;
        }
    }

    pub fn wheel(&mut self, delta: isize) {
        self.detail_top = (self.detail_top as isize + delta).max(0) as usize;
    }

    pub fn cycle_tab(&mut self) {
        self.tab = match self.tab {
            QueueTab::Waiting => QueueTab::All,
            QueueTab::All => QueueTab::Inbox,
            QueueTab::Inbox => QueueTab::Waiting,
        };
        self.selected = self.visible_ids().first().cloned();
        self.top = 0;
        self.detail_top = 0;
    }

    fn act(&mut self, act: u8) -> QueueAction {
        if act == ACT_CLOSE {
            return QueueAction::Close;
        }
        if act == ACT_TAB {
            self.cycle_tab();
            return QueueAction::None;
        }
        if self.tab == QueueTab::Inbox {
            if act == ACT_READ
                && let Some(id) = self.selected.clone()
            {
                return QueueAction::MarkInboxRead(id);
            }
            return QueueAction::None;
        }
        let Some(item) = self
            .selected
            .as_ref()
            .and_then(|id| self.items.iter().find(|i| &i.id == id))
            .cloned()
        else {
            return QueueAction::None;
        };
        if item.status.is_final() {
            return QueueAction::None;
        }
        match act {
            ACT_OPEN => QueueAction::Open(item.id),
            ACT_EDIT => QueueAction::Edit(item.id),
            ACT_REJECT => QueueAction::Reject(item.id),
            ACT_SHARE if item.share == ShareMode::Output => QueueAction::DowngradeShare(item.id),
            _ => QueueAction::None,
        }
    }

    pub fn click_act(&mut self, act: u8) -> QueueAction {
        self.act(act)
    }

    pub fn handle_key(&mut self, key: KeyEvent) -> QueueAction {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        match key.code {
            KeyCode::Esc | KeyCode::Char('q') => return QueueAction::Close,
            KeyCode::Char('c') if ctrl => return QueueAction::Close,
            KeyCode::Up | KeyCode::Char('k') => self.step(-1),
            KeyCode::Down | KeyCode::Char('j') => self.step(1),
            KeyCode::Tab => self.cycle_tab(),
            KeyCode::Enter | KeyCode::Char('o') => return self.act(ACT_OPEN),
            KeyCode::Char('e') => return self.act(ACT_EDIT),
            KeyCode::Char('x') | KeyCode::Char('d') => return self.act(ACT_REJECT),
            KeyCode::Char('s') => return self.act(ACT_SHARE),
            KeyCode::Char('m') => return self.act(ACT_READ),
            KeyCode::PageUp => self.detail_top = self.detail_top.saturating_sub(5),
            KeyCode::PageDown => self.detail_top = self.detail_top.saturating_add(5),
            _ => {}
        }
        QueueAction::None
    }

    pub fn render(&mut self, frame: &mut Frame, area: Rect, hits: &mut Hits) {
        let t = theme();
        let w = area
            .width
            .saturating_sub(4)
            .min(110)
            .max(50.min(area.width));
        let h = area
            .height
            .saturating_sub(4)
            .min(38)
            .max(14.min(area.height));
        let rect = Rect {
            x: area.x + (area.width.saturating_sub(w)) / 2,
            y: area.y + (area.height.saturating_sub(h)) / 2,
            width: w,
            height: h,
        };
        hits.modal = Some(rect);
        frame.render_widget(Clear, rect);
        let waiting = self.items.iter().filter(|i| i.status.is_waiting()).count();
        let unread_inbox = self.inbox.iter().filter(|i| !i.read).count();
        let tab_name = match self.tab {
            QueueTab::Waiting => "waiting",
            QueueTab::All => "all",
            QueueTab::Inbox => "inbox",
        };
        let title =
            format!(" User Queue · {waiting} waiting · {unread_inbox} inbox · [{tab_name}] ");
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
        if inner.height < 5 || inner.width < 20 {
            return;
        }
        let footer_h = 1u16;
        let list_h = (inner.height.saturating_sub(footer_h + 2) / 3).clamp(3, 10);
        let list_area = Rect {
            x: inner.x,
            y: inner.y,
            width: inner.width,
            height: list_h,
        };
        let detail_area = Rect {
            x: inner.x,
            y: inner.y + list_h + 1,
            width: inner.width,
            height: inner.height.saturating_sub(list_h + footer_h + 1),
        };
        let footer_area = Rect {
            x: inner.x,
            y: inner.bottom().saturating_sub(1),
            width: inner.width,
            height: 1,
        };
        self.view = list_area.height as usize;

        // Render list
        let mut list_lines: Vec<Line<'static>> = vec![];
        if self.tab == QueueTab::Inbox {
            if self.inbox.is_empty() {
                list_lines.push(Line::from(Span::styled("No inbox items.", t.faint())));
            } else {
                for (idx, item) in self.inbox.iter().enumerate().skip(self.top).take(self.view) {
                    let sel = self.selected.as_deref() == Some(item.id.as_str());
                    let mark = if item.read { "·" } else { "●" };
                    let summary = one_line(&item.summary);
                    let text = format!(
                        "{mark} [{}] {}",
                        one_line(&item.breadcrumb),
                        truncate(&summary, inner.width.saturating_sub(24) as usize)
                    );
                    let style = if sel {
                        Style::default()
                            .bg(t.accent)
                            .fg(t.surface)
                            .add_modifier(Modifier::BOLD)
                    } else if !item.read {
                        Style::default().fg(t.ink).add_modifier(Modifier::BOLD)
                    } else {
                        t.muted()
                    };
                    let row_rect = Rect {
                        x: list_area.x,
                        y: list_area.y + (idx - self.top) as u16,
                        width: list_area.width,
                        height: 1,
                    };
                    hits.add(row_rect, Target::Row(idx));
                    list_lines.push(Line::from(Span::styled(text, style)));
                }
            }
        } else {
            let shown = self.visible_items();
            if shown.is_empty() {
                list_lines.push(Line::from(Span::styled(
                    if self.tab == QueueTab::Waiting {
                        "No waiting queued items. Press Tab to view all or inbox."
                    } else {
                        "No queued user actions in this session."
                    },
                    t.faint(),
                )));
            } else {
                for (idx, item) in shown.iter().enumerate().skip(self.top).take(self.view) {
                    let sel = self.selected.as_deref() == Some(item.id.as_str());
                    let kind = match item.kind {
                        UserActionKind::Terminal { .. } => "term",
                        UserActionKind::UserScript { .. } => "script",
                    };
                    let rev_badge = match item.review.status {
                        UserReviewStatus::Safe => "SAFE",
                        UserReviewStatus::Warn => "WARN",
                        UserReviewStatus::NotReviewed => "UNREV",
                    };
                    let changed = if item.changed_by_agent {
                        " [changed]"
                    } else {
                        ""
                    };
                    let status = format!("{:?}", item.status).to_lowercase();
                    let prompt_line = one_line(&item.prompt);
                    let text = format!(
                        "[{kind}] [{rev_badge}] ({status}) {} · {}{changed}",
                        one_line(&item.breadcrumb),
                        truncate(&prompt_line, inner.width.saturating_sub(42) as usize)
                    );
                    let style = if sel {
                        Style::default()
                            .bg(t.accent)
                            .fg(t.surface)
                            .add_modifier(Modifier::BOLD)
                    } else if item.review.status == UserReviewStatus::Warn {
                        Style::default().fg(t.yellow)
                    } else {
                        t.text()
                    };
                    let row_rect = Rect {
                        x: list_area.x,
                        y: list_area.y + (idx - self.top) as u16,
                        width: list_area.width,
                        height: 1,
                    };
                    hits.add(row_rect, Target::Row(idx));
                    list_lines.push(Line::from(Span::styled(text, style)));
                }
            }
        }
        frame.render_widget(Paragraph::new(list_lines), list_area);

        // Separator
        let sep_y = inner.y + list_h;
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(
                "─".repeat(inner.width as usize),
                t.faint(),
            ))),
            Rect {
                x: inner.x,
                y: sep_y,
                width: inner.width,
                height: 1,
            },
        );

        // Detail pane
        let mut detail_lines: Vec<Line<'static>> = vec![];
        if self.tab == QueueTab::Inbox {
            if let Some(item) = self
                .selected
                .as_ref()
                .and_then(|id| self.inbox.iter().find(|i| &i.id == id))
            {
                detail_lines.push(Line::from(vec![
                    Span::styled("Asking node: ", t.muted()),
                    Span::styled(
                        format!(
                            "{} ({})",
                            one_line(&item.breadcrumb),
                            one_line(&item.agent_id)
                        ),
                        t.text(),
                    ),
                ]));
                detail_lines.push(Line::from(vec![
                    Span::styled("Item: ", t.muted()),
                    Span::styled(one_line(&item.source_item_id), t.faint()),
                ]));
                detail_lines.push(Line::raw(""));
                for line in item.summary.lines() {
                    detail_lines.push(Line::from(Span::styled(one_line(line), t.text())));
                }
            }
        } else if let Some(item) = self
            .selected
            .as_ref()
            .and_then(|id| self.items.iter().find(|i| &i.id == id))
        {
            let mut header_spans = vec![
                Span::styled("Node: ", t.muted()),
                Span::styled(
                    format!(
                        "{} ({})",
                        one_line(&item.breadcrumb),
                        one_line(&item.agent_id)
                    ),
                    t.text(),
                ),
                Span::styled(
                    format!("  wait: {}  share: {:?}", one_line(&item.wait), item.share),
                    t.faint(),
                ),
            ];
            if item.changed_by_agent {
                header_spans.push(Span::styled(
                    "  [changed by the agent]",
                    Style::default().fg(t.yellow).add_modifier(Modifier::BOLD),
                ));
            }
            detail_lines.push(Line::from(header_spans));
            let (badge, color) = match item.review.status {
                UserReviewStatus::Safe => ("Safety review: SAFE", t.green),
                UserReviewStatus::Warn => ("Safety review: WARNING", t.red),
                UserReviewStatus::NotReviewed => ("Safety review: not reviewed", t.yellow),
            };
            detail_lines.push(Line::from(vec![
                Span::styled(
                    badge,
                    Style::default().fg(color).add_modifier(Modifier::BOLD),
                ),
                Span::styled(format!(" — {}", one_line(&item.review.reason)), t.text()),
            ]));
            if let Some(hint) = &item.review.hint {
                detail_lines.push(Line::from(vec![
                    Span::styled("Hint: ", t.muted()),
                    Span::styled(one_line(hint), Style::default().fg(t.yellow)),
                ]));
            }
            for (idx, line) in item.prompt.lines().enumerate() {
                if idx == 0 {
                    detail_lines.push(Line::from(vec![
                        Span::styled("Prompt: ", t.muted()),
                        Span::styled(one_line(line), t.text()),
                    ]));
                } else {
                    detail_lines.push(Line::from(Span::styled(
                        format!("  {}", one_line(line)),
                        t.text(),
                    )));
                }
            }
            match &item.kind {
                UserActionKind::Terminal {
                    command,
                    cwd,
                    run_once,
                } => {
                    detail_lines.push(Line::from(vec![
                        Span::styled("Cwd: ", t.muted()),
                        Span::styled(
                            format!(
                                "{}  mode: {}",
                                one_line(&cwd.display().to_string()),
                                if *run_once { "command" } else { "interactive" }
                            ),
                            t.faint(),
                        ),
                    ]));
                    if let Some(cmd) = command {
                        detail_lines.push(Line::from(vec![
                            Span::styled("Command: ", t.muted()),
                            Span::styled(one_line(cmd), Style::default().fg(t.code_fg)),
                        ]));
                    }
                }
                UserActionKind::UserScript { code, cwd, .. } => {
                    detail_lines.push(Line::from(vec![
                        Span::styled("Cwd: ", t.muted()),
                        Span::styled(one_line(&cwd.display().to_string()), t.faint()),
                    ]));
                    detail_lines.push(Line::from(Span::styled("Script:", t.muted())));
                    for line in crate::scriptview::split_python_lines(code) {
                        detail_lines.push(Line::from(Span::styled(
                            format!("  {}", crate::scriptview::display_code_line(line)),
                            Style::default().fg(t.code_fg),
                        )));
                    }
                }
            }
        }
        let wrapped = wrap_lines(
            detail_lines,
            usize::from(detail_area.width.saturating_sub(1)),
            &[],
            &[],
        );
        let max_scroll = wrapped.len().saturating_sub(detail_area.height as usize);
        self.detail_top = self.detail_top.min(max_scroll);
        let visible_detail: Vec<Line<'static>> = wrapped
            .into_iter()
            .skip(self.detail_top)
            .take(detail_area.height as usize)
            .collect();
        frame.render_widget(Paragraph::new(visible_detail), detail_area);

        // Footer with individual hit targets per control
        let controls: &[(&str, u8)] = if self.tab == QueueTab::Inbox {
            &[
                (" Tab view ", ACT_TAB),
                (" m mark read ", ACT_READ),
                (" Esc close ", ACT_CLOSE),
            ]
        } else {
            &[
                (" Enter/o open ", ACT_OPEN),
                (" e edit ", ACT_EDIT),
                (" x reject ", ACT_REJECT),
                (" s status-only ", ACT_SHARE),
                (" Tab view ", ACT_TAB),
                (" Esc close ", ACT_CLOSE),
            ]
        };
        let mut x = footer_area.x;
        let mut spans: Vec<Span<'static>> = vec![];
        for (i, (label, act)) in controls.iter().enumerate() {
            if i > 0 {
                spans.push(Span::styled("·", t.faint()));
                x = x.saturating_add(1);
            }
            let width = label.chars().count() as u16;
            if x < footer_area.right() {
                let clipped = width.min(footer_area.right().saturating_sub(x));
                hits.add(
                    Rect {
                        x,
                        y: footer_area.y,
                        width: clipped,
                        height: 1,
                    },
                    Target::Act(*act),
                );
            }
            spans.push(Span::styled((*label).to_owned(), t.faint()));
            x = x.saturating_add(width);
        }
        frame.render_widget(Paragraph::new(Line::from(spans)), footer_area);
    }
}
