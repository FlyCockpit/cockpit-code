//! `/heartbeats`: session heartbeats overlay listing active and ended check-ins
//! with asking node breadcrumb, interval, count/expiry, and user cancel action.
use crate::theme::theme;
use crate::ui::{Hits, Target};
use crate::wrap::truncate;
use code_engine::schema::{HeartbeatRecord, HeartbeatStatus};
use ratatui::Frame;
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Borders, Clear, Padding, Paragraph};

pub enum HeartbeatAction {
    None,
    Close,
    Cancel(String),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum HeartbeatTab {
    Active,
    All,
}

const ACT_TAB: u8 = 0;
const ACT_CLOSE: u8 = 1;
const ACT_CANCEL: u8 = 10;

fn one_line(s: &str) -> String {
    s.chars()
        .filter_map(|c| match c {
            '\n' | '\r' | '\t' => Some(' '),
            c if c.is_control() => None,
            c => Some(c),
        })
        .collect()
}

fn fmt_interval(secs: u64) -> String {
    if secs.is_multiple_of(3600) {
        format!("{}h", secs / 3600)
    } else if secs.is_multiple_of(60) {
        format!("{}m", secs / 60)
    } else {
        format!("{secs}s")
    }
}

pub struct HeartbeatView {
    items: Vec<HeartbeatRecord>,
    tab: HeartbeatTab,
    selected: Option<String>,
    top: usize,
    view: usize,
    detail_top: usize,
}

impl HeartbeatView {
    pub fn new(items: Vec<HeartbeatRecord>) -> Self {
        let mut v = Self {
            items: vec![],
            tab: HeartbeatTab::Active,
            selected: None,
            top: 0,
            view: 1,
            detail_top: 0,
        };
        v.set(items);
        v
    }

    pub fn set(&mut self, items: Vec<HeartbeatRecord>) {
        self.items = items;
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

    fn visible_items(&self) -> Vec<&HeartbeatRecord> {
        match self.tab {
            HeartbeatTab::Active => self.items.iter().filter(|h| h.status.is_active()).collect(),
            HeartbeatTab::All => self.items.iter().collect(),
        }
    }

    fn visible_ids(&self) -> Vec<String> {
        self.visible_items()
            .into_iter()
            .map(|h| h.id.clone())
            .collect()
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

    fn cycle_tab(&mut self) {
        self.tab = match self.tab {
            HeartbeatTab::Active => HeartbeatTab::All,
            HeartbeatTab::All => HeartbeatTab::Active,
        };
        self.selected = self.visible_ids().first().cloned();
        self.top = 0;
        self.detail_top = 0;
    }

    fn act(&mut self, act: u8) -> HeartbeatAction {
        if act == ACT_CLOSE {
            return HeartbeatAction::Close;
        }
        if act == ACT_TAB {
            self.cycle_tab();
            return HeartbeatAction::None;
        }
        if act == ACT_CANCEL
            && let Some(hb) = self
                .selected
                .as_ref()
                .and_then(|id| self.items.iter().find(|h| &h.id == id))
            && hb.status.is_active()
        {
            return HeartbeatAction::Cancel(hb.id.clone());
        }
        HeartbeatAction::None
    }

    pub fn click_act(&mut self, act: u8) -> HeartbeatAction {
        self.act(act)
    }

    pub fn handle_key(&mut self, key: KeyEvent) -> HeartbeatAction {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        match key.code {
            KeyCode::Esc | KeyCode::Char('q') => return HeartbeatAction::Close,
            KeyCode::Char('c') if ctrl => return HeartbeatAction::Close,
            KeyCode::Up | KeyCode::Char('k') => self.step(-1),
            KeyCode::Down | KeyCode::Char('j') => self.step(1),
            KeyCode::Tab => self.cycle_tab(),
            KeyCode::Char('x') | KeyCode::Char('d') | KeyCode::Delete => {
                return self.act(ACT_CANCEL);
            }
            KeyCode::PageUp => self.detail_top = self.detail_top.saturating_sub(5),
            KeyCode::PageDown => self.detail_top = self.detail_top.saturating_add(5),
            _ => {}
        }
        HeartbeatAction::None
    }

    pub fn render(&mut self, frame: &mut Frame, area: Rect, hits: &mut Hits) {
        let t = theme();
        let w = area
            .width
            .saturating_sub(4)
            .min(104)
            .max(50.min(area.width));
        let h = area
            .height
            .saturating_sub(4)
            .min(34)
            .max(12.min(area.height));
        let rect = Rect {
            x: area.x + (area.width.saturating_sub(w)) / 2,
            y: area.y + (area.height.saturating_sub(h)) / 2,
            width: w,
            height: h,
        };
        hits.modal = Some(rect);
        frame.render_widget(Clear, rect);
        let active_n = self.items.iter().filter(|h| h.status.is_active()).count();
        let tab_name = match self.tab {
            HeartbeatTab::Active => "active",
            HeartbeatTab::All => "all",
        };
        let title = format!(" Heartbeats · {active_n} active · [{tab_name}] ");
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

        let shown = self.visible_items();
        let mut list_lines: Vec<Line<'static>> = vec![];
        if shown.is_empty() {
            list_lines.push(Line::from(Span::styled(
                if self.tab == HeartbeatTab::Active {
                    "No active heartbeats. Press Tab to view all."
                } else {
                    "No heartbeats in this session."
                },
                t.faint(),
            )));
        } else {
            for (idx, hb) in shown.iter().enumerate().skip(self.top).take(self.view) {
                let sel = self.selected.as_deref() == Some(hb.id.as_str());
                let status = format!("{:?}", hb.status).to_lowercase();
                let count_str = match hb.max_count {
                    Some(max) => format!("{}/{max}", hb.fired_count),
                    None => format!("{}", hb.fired_count),
                };
                let label = hb
                    .label
                    .as_deref()
                    .map(one_line)
                    .unwrap_or_else(|| "(no label)".into());
                let text = format!(
                    "[{status}] every {} ({count_str}) · {} · {}",
                    fmt_interval(hb.interval_secs),
                    one_line(&hb.breadcrumb),
                    label,
                );
                let style = if sel {
                    Style::default()
                        .bg(t.accent)
                        .fg(t.surface)
                        .add_modifier(Modifier::BOLD)
                } else if hb.status == HeartbeatStatus::Active {
                    Style::default().fg(t.ink)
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
                list_lines.push(Line::from(Span::styled(
                    truncate(&text, inner.width as usize),
                    style,
                )));
            }
        }
        frame.render_widget(Paragraph::new(list_lines), list_area);

        // Render details for selected heartbeat
        let mut detail_lines: Vec<Line<'static>> = vec![];
        if let Some(hb) = self
            .selected
            .as_ref()
            .and_then(|id| self.items.iter().find(|h| &h.id == id))
        {
            detail_lines.push(Line::from(vec![
                Span::styled("ID: ", t.muted()),
                Span::styled(one_line(&hb.id), Style::default().fg(t.ink)),
                Span::styled("  Status: ", t.muted()),
                Span::styled(
                    format!("{:?}", hb.status).to_lowercase(),
                    if hb.status.is_active() {
                        Style::default().fg(t.green).add_modifier(Modifier::BOLD)
                    } else {
                        t.muted()
                    },
                ),
            ]));
            detail_lines.push(Line::from(vec![
                Span::styled("Agent: ", t.muted()),
                Span::styled(one_line(&hb.breadcrumb), Style::default().fg(t.ink)),
            ]));
            if let Some(label) = &hb.label {
                detail_lines.push(Line::from(vec![
                    Span::styled("Label: ", t.muted()),
                    Span::styled(one_line(label), Style::default().fg(t.ink)),
                ]));
            }
            let count_desc = match hb.max_count {
                Some(max) => format!("{} fired / {max} max", hb.fired_count),
                None => format!("{} fired (until max duration)", hb.fired_count),
            };
            detail_lines.push(Line::from(vec![
                Span::styled("Schedule: ", t.muted()),
                Span::styled(
                    format!(
                        "every {} ({}s), max duration {}s · {count_desc}",
                        fmt_interval(hb.interval_secs),
                        hb.interval_secs,
                        hb.max_duration_secs
                    ),
                    Style::default().fg(t.ink),
                ),
            ]));
            detail_lines.push(Line::from(vec![
                Span::styled("Next fire: ", t.muted()),
                Span::styled(one_line(&hb.next_fire_at), Style::default().fg(t.ink)),
            ]));
            detail_lines.push(Line::from(vec![
                Span::styled("Expires: ", t.muted()),
                Span::styled(one_line(&hb.expires_at), Style::default().fg(t.ink)),
            ]));
            if let Some(reason) = &hb.end_reason {
                detail_lines.push(Line::from(vec![
                    Span::styled("Ended: ", t.muted()),
                    Span::styled(one_line(reason), t.muted()),
                ]));
            }
        }
        let wrap_w = detail_area.width.max(1) as usize;
        let wrapped = crate::wrap::wrap_lines(detail_lines, wrap_w, &[], &[]);
        let max_scroll = wrapped.len().saturating_sub(detail_area.height as usize);
        self.detail_top = self.detail_top.min(max_scroll);
        frame.render_widget(
            Paragraph::new(wrapped).scroll((self.detail_top as u16, 0)),
            detail_area,
        );

        // Footer buttons
        let can_cancel = self
            .selected
            .as_ref()
            .and_then(|id| self.items.iter().find(|h| &h.id == id))
            .is_some_and(|h| h.status.is_active());
        let mut x = footer_area.x;
        let mut spans: Vec<Span<'static>> = vec![];
        let mut push_btn = |label: &str, act: u8, style: Style| {
            let bw = label.chars().count() as u16;
            if x + bw <= footer_area.right() {
                hits.add(
                    Rect {
                        x,
                        y: footer_area.y,
                        width: bw,
                        height: 1,
                    },
                    Target::Act(act),
                );
            }
            x = x.saturating_add(bw + 2);
            spans.push(Span::styled(label.to_owned(), style));
            spans.push(Span::raw("  "));
        };
        if can_cancel {
            push_btn(
                "[x] Cancel",
                ACT_CANCEL,
                Style::default().fg(t.red).add_modifier(Modifier::BOLD),
            );
        }
        push_btn("[Tab] Switch tab", ACT_TAB, t.muted());
        push_btn("[Esc] Close", ACT_CLOSE, t.muted());
        frame.render_widget(Paragraph::new(Line::from(spans)), footer_area);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;

    fn sample(id: &str, status: HeartbeatStatus) -> HeartbeatRecord {
        HeartbeatRecord {
            id: id.into(),
            agent_id: "root".into(),
            breadcrumb: "root".into(),
            label: Some("check build".into()),
            interval_secs: 300,
            max_duration_secs: 900,
            max_count: Some(1),
            fired_count: 0,
            status,
            created_at: "2026-12-06T00:00:00.000Z".into(),
            expires_at: "2026-12-06T00:15:00.000Z".into(),
            next_fire_at: "2026-12-06T00:05:00.000Z".into(),
            last_check_at: "2026-12-06T00:00:00.000Z".into(),
            updated_at: "2026-12-06T00:00:00.000Z".into(),
            end_reason: None,
        }
    }

    #[test]
    fn heartbeat_view_lists_cancels_active_and_renders() {
        let mut view = HeartbeatView::new(vec![
            sample("hb-1", HeartbeatStatus::Active),
            sample("hb-2", HeartbeatStatus::Completed),
        ]);
        let backend = TestBackend::new(100, 30);
        let mut terminal = Terminal::new(backend).unwrap();
        let mut hits = Hits::default();
        terminal
            .draw(|f| view.render(f, f.area(), &mut hits))
            .unwrap();
        let act = view.handle_key(KeyEvent::new(KeyCode::Char('x'), KeyModifiers::NONE));
        assert!(matches!(act, HeartbeatAction::Cancel(id) if id == "hb-1"));

        // Switch to All tab, step to completed hb-2, cancel is a no-op.
        view.handle_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE));
        view.handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
        let act2 = view.handle_key(KeyEvent::new(KeyCode::Char('x'), KeyModifiers::NONE));
        assert!(matches!(act2, HeartbeatAction::None));
        let close = view.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert!(matches!(close, HeartbeatAction::Close));
    }
}
