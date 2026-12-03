//! Rules the user allowed or ruled out.
use crate::engine::LedgerRuleView;
use crate::theme::theme;
use crate::ui::Hits;
use ratatui::{
    Frame,
    crossterm::event::{KeyCode, KeyEvent},
    layout::Rect,
    style::{Modifier, Style},
    text::{Line, Span},
    widgets::{Block, Borders, Clear, Paragraph, Wrap},
};
use std::path::PathBuf;

pub enum LedgerAction {
    None,
    Close,
    Revoke(String),
}
pub struct LedgerView {
    rules: Vec<LedgerRuleView>,
    files: Result<(PathBuf, PathBuf), String>,
    error: Option<String>,
    labels: Vec<(String, String)>,
    show_ended: bool,
    selected: usize,
    top: usize,
    detail_top: u16,
}
impl LedgerView {
    pub fn new(
        rules: Vec<LedgerRuleView>,
        files: Result<(PathBuf, PathBuf), String>,
        error: Option<String>,
        labels: Vec<(String, String)>,
    ) -> Self {
        let mut v = Self {
            rules: vec![],
            files,
            error,
            labels,
            show_ended: false,
            selected: 0,
            top: 0,
            detail_top: 0,
        };
        v.set_rules(rules);
        v
    }
    fn set_rules(&mut self, mut rules: Vec<LedgerRuleView>) {
        rules.sort_by_key(|r| match r.level.as_str() {
            "session" => 0,
            "project" => 1,
            _ => 2,
        });
        self.rules = rules;
    }
    pub fn set(
        &mut self,
        rules: Vec<LedgerRuleView>,
        files: Result<(PathBuf, PathBuf), String>,
        error: Option<String>,
        labels: Vec<(String, String)>,
    ) {
        let id = self.shown().get(self.selected).map(|r| r.id.clone());
        self.set_rules(rules);
        self.files = files;
        self.error = error;
        self.labels = labels;
        self.selected = id
            .and_then(|id| self.shown().iter().position(|r| r.id == id))
            .unwrap_or(0);
    }
    fn shown(&self) -> Vec<&LedgerRuleView> {
        self.rules
            .iter()
            .filter(|r| self.show_ended || r.ended.is_none())
            .collect()
    }
    pub fn handle_key(&mut self, key: KeyEvent) -> LedgerAction {
        match key.code {
            KeyCode::Esc | KeyCode::Char('q') => return LedgerAction::Close,
            KeyCode::Up | KeyCode::Char('k') => {
                self.selected = self.selected.saturating_sub(1);
                self.detail_top = 0;
            }
            KeyCode::Down | KeyCode::Char('j') => {
                self.selected = (self.selected + 1).min(self.shown().len().saturating_sub(1));
                self.detail_top = 0;
            }
            KeyCode::PageUp => self.detail_top = self.detail_top.saturating_sub(5),
            KeyCode::PageDown => self.detail_top = self.detail_top.saturating_add(5),
            KeyCode::Char('e') => {
                self.show_ended = !self.show_ended;
                self.selected = 0;
                self.top = 0;
            }
            KeyCode::Char('r') => {
                if let Some(r) = self
                    .shown()
                    .get(self.selected)
                    .filter(|r| r.ended.is_none())
                {
                    return LedgerAction::Revoke(r.id.clone());
                }
            }
            _ => {}
        }
        LedgerAction::None
    }
    pub fn render(&mut self, frame: &mut Frame, screen: Rect, hits: &mut Hits) {
        let t = theme();
        let area = Rect {
            x: screen.x + 2.min(screen.width),
            y: screen.y + 1.min(screen.height),
            width: screen.width.saturating_sub(4),
            height: screen.height.saturating_sub(2),
        };
        frame.render_widget(Clear, area);
        hits.modal = Some(area);
        let block = Block::default()
            .title(" Approval ledger ")
            .borders(Borders::ALL)
            .border_style(Style::default().fg(t.accent))
            .style(Style::default().bg(t.surface));
        let inner = block.inner(area);
        frame.render_widget(block, area);
        if inner.height == 0 || inner.width == 0 {
            return;
        }
        let mut header = vec![];
        if let Some(e) = &self.error {
            header.push(Line::styled(
                format!("{e} · Fix or remove that file; until then safety reviews fail."),
                Style::default().fg(t.red),
            ));
        }
        match &self.files {
            Ok((p, g)) => {
                header.push(Line::styled(format!("Project: {}", p.display()), t.muted()));
                header.push(Line::styled(
                    format!("Everywhere: {}", g.display()),
                    t.muted(),
                ));
            }
            Err(why) => header.push(Line::styled(
                format!("Project and global rules are read, but none can be kept from this session: {why}"),
                Style::default().fg(t.yellow),
            )),
        }
        let header: Vec<_> = header
            .into_iter()
            .flat_map(|line| crate::wrap::wrap_lines(vec![line], inner.width as usize, &[], &[]))
            .collect();
        let hh = (header.len() as u16).min(inner.height.saturating_sub(1));
        frame.render_widget(
            Paragraph::new(header),
            Rect {
                height: hh,
                ..inner
            },
        );
        let footer = Rect {
            y: inner.bottom().saturating_sub(1),
            height: 1,
            ..inner
        };
        frame.render_widget(
            Paragraph::new(
                "↑↓ select · PgUp/PgDn detail · r revoke · e show/hide ended · esc close",
            )
            .style(t.faint()),
            footer,
        );
        let available = inner.height.saturating_sub(hh + 1);
        let y = inner.y + hh;
        let shown = self.shown();
        if shown.is_empty() {
            let msg = if self.rules.is_empty() {
                "Nothing here yet. When you tell the agent what it may or may not do, the rule shows up here. Say “always” or “in this repo” to keep a rule beyond this session; you'll be asked to confirm."
            } else {
                "No live rules. Press e to show ended rules."
            };
            frame.render_widget(
                Paragraph::new(msg)
                    .style(t.muted())
                    .wrap(Wrap { trim: false }),
                Rect {
                    y,
                    height: available,
                    ..inner
                },
            );
            return;
        }
        let detail_h = (available / 2).max(1);
        let list_h = available.saturating_sub(detail_h);
        // Include headings in the scrollable list and keep the selected row visible.
        let mut rows = vec![];
        let mut previous = "";
        let mut selected_line = 0;
        for (i, r) in shown.iter().enumerate() {
            if r.level != previous {
                previous = &r.level;
                rows.push(Line::styled(
                    match previous {
                        "session" => "This session",
                        "project" => "This project",
                        _ => "Everywhere",
                    },
                    t.bold(),
                ));
            }
            if i == self.selected {
                selected_line = rows.len();
            }
            let mut tags = vec![];
            if r.once {
                tags.push("one time".to_string());
            }
            if r.used.is_some() {
                tags.push("used".into());
            }
            if r.awaiting {
                tags.push("waits for your confirmation".into());
            }
            if !r.lifts.is_empty() {
                tags.push(format!("lifts {} restriction(s)", r.lifts.len()));
            }
            if r.whole {
                tags.push("your words, kept whole".into());
            }
            if r.level == "session" && r.agent != "root" {
                tags.push(
                    self.labels
                        .iter()
                        .find(|(id, _)| id == &r.agent)
                        .map_or_else(|| r.agent.clone(), |(_, l)| l.clone()),
                );
            }
            if let Some(e) = &r.ended {
                tags.push(format!("ended: {e}"));
            }
            let color = if r.ended.is_some() {
                t.dim
            } else if r.kind == "Permission" {
                t.green
            } else {
                t.red
            };
            let text = format!(
                "{} {} {}{}",
                if i == self.selected { "›" } else { " " },
                if r.kind == "Permission" { "+" } else { "−" },
                r.summary.replace('\n', " "),
                if tags.is_empty() {
                    String::new()
                } else {
                    format!(" · {}", tags.join(" · "))
                }
            );
            rows.push(Line::from(Span::styled(
                crate::wrap::truncate(&text, inner.width as usize),
                Style::default()
                    .fg(color)
                    .add_modifier(if i == self.selected {
                        Modifier::BOLD
                    } else {
                        Modifier::empty()
                    }),
            )));
        }
        let mut top = self.top;
        if selected_line < top {
            top = selected_line;
        } else if selected_line >= top + list_h as usize {
            top = selected_line.saturating_sub((list_h as usize).saturating_sub(1));
        }
        frame.render_widget(
            Paragraph::new(
                rows.into_iter()
                    .skip(top)
                    .take(list_h as usize)
                    .collect::<Vec<_>>(),
            ),
            Rect {
                y,
                height: list_h,
                ..inner
            },
        );
        let r = shown[self.selected.min(shown.len() - 1)];
        let lifts = r
            .lifts
            .iter()
            .map(|id| {
                format!(
                    "{id} → {}",
                    self.rules
                        .iter()
                        .find(|x| &x.id == id)
                        .map_or("not in this list", |x| x.summary.as_str())
                )
            })
            .collect::<Vec<_>>()
            .join("\n");
        let detail = format!(
            "{}\n{} · {} · origin: {}\nCreated: {} · source: {}{}{}",
            r.summary,
            r.kind,
            r.level,
            r.origin,
            r.created,
            r.source_time,
            r.typed
                .as_ref()
                .map_or(String::new(), |v| format!("\nYour words: {v}")),
            if lifts.is_empty() {
                String::new()
            } else {
                format!("\nLifts: {lifts}")
            }
        );
        frame.render_widget(
            Paragraph::new(detail)
                .style(t.text())
                .wrap(Wrap { trim: false })
                .scroll((self.detail_top, 0)),
            Rect {
                y: y + list_h,
                height: detail_h,
                ..inner
            },
        );
        self.top = top;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn rule(id: &str, level: &str) -> LedgerRuleView {
        LedgerRuleView {
            id: id.into(),
            level: level.into(),
            kind: "Restriction".into(),
            summary: format!("{id} rule"),
            once: false,
            agent: "root".into(),
            source_time: "today".into(),
            typed: None,
            created: "today".into(),
            ended: None,
            used: None,
            origin: "writer".into(),
            whole: false,
            lifts: vec![],
            awaiting: false,
        }
    }
    fn render(view: &mut LedgerView) -> String {
        let mut term = ratatui::Terminal::new(ratatui::backend::TestBackend::new(160, 28)).unwrap();
        term.draw(|f| {
            let area = f.area();
            view.render(f, area, &mut Hits::default());
        })
        .unwrap();
        term.backend()
            .buffer()
            .content()
            .chunks(160)
            .map(|r| {
                r.iter()
                    .map(|c| c.symbol())
                    .collect::<String>()
                    .trim_end()
                    .to_string()
            })
            .collect::<Vec<_>>()
            .join("\n")
    }
    #[test]
    fn ledger_view_levels_tags_and_empty() {
        let mut a = rule("session", "session");
        a.once = true;
        a.used = Some("tool".into());
        a.awaiting = true;
        a.lifts.push("global".into());
        a.whole = true;
        let mut v = LedgerView::new(
            vec![rule("global", "global"), rule("project", "project"), a],
            Err("the data directory is inside the project".into()),
            None,
            vec![],
        );
        let text = render(&mut v);
        for expected in [
            "This session",
            "This project",
            "Everywhere",
            "one time",
            "used",
            "waits for your confirmation",
            "lifts 1 restriction(s)",
            "your words, kept whole",
            "none can be kept from this session",
        ] {
            assert!(text.contains(expected), "{expected}: {text}");
        }
        let mut ended = rule("old", "project");
        ended.ended = Some("revoked".into());
        let mut history = LedgerView::new(vec![ended], Ok(Default::default()), None, vec![]);
        assert!(render(&mut history).contains("No live rules"));
        history.handle_key(KeyEvent::from(KeyCode::Char('e')));
        assert!(render(&mut history).contains("ended: revoked"));
        assert!(matches!(
            history.handle_key(KeyEvent::from(KeyCode::Char('r'))),
            LedgerAction::None
        ));
        let mut empty = LedgerView::new(vec![], Ok(Default::default()), None, vec![]);
        assert!(render(&mut empty).contains("Nothing here yet."));
        assert!(matches!(
            v.handle_key(KeyEvent::from(KeyCode::Char('r'))),
            LedgerAction::Revoke(_)
        ));
    }
}
