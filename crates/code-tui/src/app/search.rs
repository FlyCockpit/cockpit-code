//! Ctrl+F (Cmd+F where the terminal reports Super) transcript search: a
//! find bar in place of the composer, matches highlighted in the visible
//! rows, Enter/↑ to the older match, Shift+Enter/↓ to the newer one.
//! ↑/↓ always step; once Enter committed the query, k/j step too. Tab
//! (or a click) keeps the position; Esc restores the view. Collapsed
//! earlier contexts and loaded pages are searched too. Stepping older
//! reads intervening pages from disk before moving to a more distant match.
use super::App;
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

#[derive(Default)]
pub struct Search {
    pub query: String,
    /// (entry, row within the entry), oldest first.
    pub matches: Vec<(usize, usize)>,
    pub cur: Option<usize>,
    /// Enter committed the query: j/k step instead of typing.
    pub committed: bool,
    /// The view to restore on Esc.
    saved_scroll: Option<usize>,
    /// Earlier sections this search expanded (collapsed again on Esc).
    opened: Vec<usize>,
    /// Waiting for an older context to load.
    pub loading: bool,
    /// The row to bring into view on the next frame.
    pub goto: Option<(usize, usize)>,
    width: usize,
}

impl App {
    pub(super) fn open_search(&mut self) {
        if self.search.is_none() {
            self.search = Some(Search {
                saved_scroll: self.scroll,
                width: self.layout.area.width as usize,
                ..Search::default()
            });
        }
    }

    /// Keys while the find bar is open (all of them).
    pub(super) fn search_key(&mut self, key: KeyEvent) {
        let shift = key.modifiers.contains(KeyModifiers::SHIFT);
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let Some(s) = &mut self.search else { return };
        match key.code {
            KeyCode::Esc => return self.close_search(false),
            KeyCode::Tab => return self.close_search(true),
            KeyCode::Char('c') if ctrl => return self.close_search(false),
            KeyCode::Char('f')
                if key
                    .modifiers
                    .intersects(KeyModifiers::CONTROL | KeyModifiers::SUPER) =>
            {
                return self.close_search(true);
            }
            KeyCode::Enter if shift => {
                s.committed = !s.query.is_empty();
                return self.search_step(false);
            }
            KeyCode::Enter => {
                s.committed = !s.query.is_empty();
                return self.search_step(true);
            }
            KeyCode::Up => return self.search_step(true),
            KeyCode::Down => return self.search_step(false),
            KeyCode::Char('k') if s.committed && !ctrl => return self.search_step(true),
            KeyCode::Char('j') if s.committed && !ctrl => return self.search_step(false),
            KeyCode::Backspace => {
                s.committed = false;
                s.query.pop();
            }
            KeyCode::Char('u') if ctrl => {
                s.committed = false;
                s.query.clear();
            }
            KeyCode::Char(c) if !ctrl => {
                // Any other key edits the query again.
                s.committed = false;
                s.query.push(c);
            }
            _ => return,
        }
        self.search_run(true);
    }

    /// Recompute matches; `jump` selects the newest one and shows it.
    pub(super) fn search_run(&mut self, jump: bool) {
        let Some(s) = &mut self.search else { return };
        if jump {
            s.loading = false;
        }
        let q = s.query.to_lowercase();
        let width = s.width.max(8);
        let tick = self.tick;
        let tr = match self.view.as_deref().and_then(|id| self.tree.index(id)) {
            Some(i) => &mut self.tree.agents[i].transcript,
            None => &mut self.transcript,
        };
        s.matches = if q.is_empty() {
            vec![]
        } else {
            tr.search(&q, width, tick)
        };
        s.cur = if s.matches.is_empty() {
            None
        } else if jump {
            Some(s.matches.len() - 1)
        } else {
            s.cur.map(|c| c.min(s.matches.len() - 1))
        };
        if jump {
            self.search_show();
        }
    }

    /// Bring the current match into view, opening its earlier section.
    fn search_show(&mut self) {
        let Some(s) = &self.search else { return };
        let Some(&(e, line)) = s.cur.and_then(|c| s.matches.get(c)) else {
            return;
        };
        let tr = self.view_transcript();
        let opened = tr.open_earlier(e).then_some(e);
        let s = self.search.as_mut().unwrap();
        if let Some(e) = opened {
            s.opened.push(e);
        }
        s.goto = Some((e, line));
    }

    /// Step through loaded matches, reading any intervening page first.
    fn search_step(&mut self, up: bool) {
        let Some(s) = &self.search else { return };
        if s.query.is_empty() {
            return;
        }
        let next = match s.cur {
            Some(c) if up => c.checked_sub(1),
            Some(c) if c + 1 < s.matches.len() => Some(c + 1),
            None if up => s.matches.len().checked_sub(1),
            _ => None,
        };
        if up {
            let before = s.cur.and_then(|c| s.matches.get(c)).map(|m| m.0);
            let after = next.and_then(|c| s.matches.get(c)).map(|m| m.0);
            let tr = self.view_transcript();
            let before = before.unwrap_or(tr.len());
            let page = (0..before)
                .rev()
                .find(|&i| after.is_none_or(|a| i > a) && tr.page_on_disk(i));
            if let Some(i) = page {
                if self.older_job.is_none() {
                    self.start_page(i);
                }
                self.search.as_mut().unwrap().loading = true;
                return;
            }
        }
        if let Some(c) = next {
            self.search.as_mut().unwrap().cur = Some(c);
            self.search_show();
        } else {
            self.hint(if !up {
                "newest match"
            } else if self.search.as_ref().unwrap().matches.is_empty() {
                "no matches"
            } else {
                "oldest match · nothing older on disk"
            });
        }
    }

    /// Recompute after a split, keeping indices and the current match aligned.
    pub(super) fn search_loaded(&mut self, split: Option<(usize, usize)>) {
        let Some(s) = &mut self.search else { return };
        let shift = |e: usize| match split {
            Some((at, replacements)) if e > at => e - 1 + replacements,
            _ => e,
        };
        let cur = s
            .cur
            .and_then(|c| s.matches.get(c))
            .map(|&(e, l)| (shift(e), l));
        s.opened.iter_mut().for_each(|e| *e = shift(*e));
        s.goto = s.goto.map(|(e, l)| (shift(e), l));
        let loading = s.loading;
        s.loading = false;
        self.search_run(false);
        let s = self.search.as_mut().unwrap();
        s.cur = cur.and_then(|m| s.matches.iter().position(|&found| found == m));
        if loading {
            self.search_step(true);
        }
    }

    /// Close the find bar: keep the position, or restore the view.
    pub(super) fn close_search(&mut self, keep: bool) {
        let Some(s) = self.search.take() else { return };
        if !keep {
            let tr = self.view_transcript();
            for e in s.opened {
                tr.collapse(e);
            }
            self.scroll = s.saved_scroll;
        }
    }
}
