//! Background page reads and eviction of distant journal history.
use super::*;

/// One page being read: whose, and where its content arrives.
pub(super) type PageJob = (PageKey, std::sync::mpsc::Receiver<crate::engine::PageData>);

/// What a page read changed.
pub(super) struct PageRead {
    /// In the viewed transcript: the page's entry, and how many entries took its place.
    pub split: Option<(usize, usize)>,
}

impl App {
    /// Start one page read, shared by scrolling and find.
    pub(super) fn start_page(&mut self, at: usize) -> bool {
        if self.older_job.is_some() {
            return false;
        }
        let Some(key) = self.view_transcript().start_page(at) else {
            return false;
        };
        let rx = self.engine.load_page(&key.0, key.1, key.2);
        self.older_job = Some((key, rx));
        true
    }

    /// Take in the page that was being read.
    pub(super) fn take_page(&mut self) -> Option<PageRead> {
        if self.press.is_some() {
            // Rows do not move under a press.
            return None;
        }
        let (_, rx) = self.older_job.as_ref()?;
        let data = match rx.try_recv() {
            Ok(data) => Some(data),
            Err(std::sync::mpsc::TryRecvError::Empty) => return None,
            Err(_) => None,
        };
        let (key, _) = self.older_job.take()?;
        let agent = key.0.clone();
        let viewing = self.view.as_deref().unwrap_or("root") == agent;
        let Some(at) = self
            .transcript_of(&agent)
            .and_then(|tr| tr.loading_page(&key))
        else {
            return Some(PageRead { split: None });
        };
        let mut entries = 1;
        let read = data.map(|data| {
            if key.2.is_none() {
                entries = data.of;
            }
            let mut page = Transcript::default();
            fill(&mut page, data.items, &self.tree, &agent);
            (data.part, data.of, page)
        });
        if viewing {
            self.sel = None;
            if self.scroll.is_some() {
                self.anchor_req = self.layout.page_anchor(at, entries);
            }
        }
        let tr = self.transcript_of(&agent)?;
        tr.load_page(at, read);
        if !viewing {
            tr.unload_pages(|_| true);
        }
        Some(PageRead {
            split: viewing.then_some((at, entries)),
        })
    }

    /// Read the nearest on-disk page within one view above or below us.
    pub(super) fn read_near_page(&mut self) -> bool {
        // Geometry must first catch up with a split or eviction.
        if self.older_job.is_some() || self.anchor_req.is_some() || self.layout.view_h == 0 {
            return false;
        }
        let l = self.layout.clone();
        let tr = self.view_transcript();
        let near = (0..tr.len().min(l.starts.len()))
            .filter(|&i| {
                tr.page_on_disk(i)
                    && l.starts[i] + l.lens[i] >= l.top.saturating_sub(l.view_h)
                    && l.starts[i] <= l.top + l.view_h * 2
            })
            .min_by_key(|&i| l.starts[i].abs_diff(l.top));
        near.is_some_and(|i| self.start_page(i))
    }

    /// Discard pages more than eight views away, but not entry `keep`, without moving the
    /// visible rows.
    pub(super) fn unload_pages(&mut self, keep: Option<usize>) {
        if self.search.is_some()
            || self.sel.is_some()
            || self.press.is_some()
            || self.anchor_req.is_some()
        {
            return;
        }
        let l = self.layout.clone();
        let margin = l.view_h.max(10) * 8;
        let first = self.view_transcript().unload_pages(|i| {
            keep != Some(i)
                && l.starts.get(i).is_some_and(|start| {
                    start + l.lens[i] + margin < l.top || *start > l.top + l.view_h + margin
                })
        });
        if let Some(i) = first {
            if self.scroll.is_some() {
                self.anchor_req = l.page_anchor(i, 1);
            }
            self.dirty = true;
        }
    }
}
