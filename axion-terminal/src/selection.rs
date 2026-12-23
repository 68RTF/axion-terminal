use std::sync::Arc;

use axion_engine::{Cell, RenderSnapshot, RowMeta, Terminal};

use crate::wayland::MAX_TRANSFER_BYTES;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GridPoint {
    pub col: usize,
    pub row: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Selection {
    pub start: GridPoint,
    pub end: GridPoint,
    pub active: bool,
}

impl Selection {
    pub fn ordered(&self) -> (GridPoint, GridPoint) {
        if (self.start.row, self.start.col) <= (self.end.row, self.end.col) {
            (self.start, self.end)
        } else {
            (self.end, self.start)
        }
    }

    #[inline(always)]
    pub fn contains(&self, row: usize, col: usize) -> bool {
        let (a, b) = self.ordered();
        (a.row, a.col) <= (row, col) && (row, col) <= (b.row, b.col)
    }

    pub fn select_word(snap: &RenderSnapshot, row: usize, col: usize) -> Self {
        let mut s = Self { start: GridPoint { col, row }, end: GridPoint { col, row }, active: false };
        if row >= snap.rows || col >= snap.cols { return s; }
        let class = |mut c: usize| {
            if c > 0 && snap.cell(row, c).is_wide_spacer() { c -= 1; }
            match snap.cell(row, c).inline_char() {
                Some(ch) if ch.is_whitespace() => 0,
                Some(ch) if !ch.is_alphanumeric() && !matches!(ch, '_' | '-' | '.' | '/' | ':') => 1,
                _ => 2,
            }
        };
        let target = class(col);
        while s.start.col > 0 && class(s.start.col - 1) == target { s.start.col -= 1; }
        while s.end.col + 1 < snap.cols && class(s.end.col + 1) == target { s.end.col += 1; }
        s
    }

    pub fn select_line(snap: &RenderSnapshot, row: usize) -> Self {
        let row = row.min(snap.rows.saturating_sub(1));
        Self {
            start: GridPoint { col: 0, row },
            end: GridPoint { col: snap.cols.saturating_sub(1), row },
            active: false,
        }
    }

    /// Project absolute history coordinates onto a renderer's local grid.
    fn visible(self, snap: &RenderSnapshot) -> Option<Self> {
        let (mut a, mut b) = self.ordered();
        let top = snap.viewport_top();
        let bottom = top + snap.rows;
        if snap.cols == 0 || snap.rows == 0 || b.row < top || a.row >= bottom { return None; }
        if a.row < top { a = GridPoint { row: top, col: 0 }; }
        if b.row >= bottom { b = GridPoint { row: bottom - 1, col: snap.cols - 1 }; }
        a.row -= top;
        b.row -= top;
        Some(Self { start: a, end: b, active: self.active })
    }

    pub fn extract_text(&self, snap: &RenderSnapshot) -> String {
        self.snapshot_text(snap, usize::MAX).unwrap_or_default()
    }

    fn snapshot_text(&self, snap: &RenderSnapshot, limit: usize) -> Option<String> {
        let (a, mut b) = self.ordered();
        b.row = b.row.min(snap.rows.checked_sub(1)?);
        let mut out = String::new();
        for r in a.row..=b.row {
            let cells = &snap.cells[r * snap.cols..(r + 1) * snap.cols];
            let meta = snap.row_meta.get(r).copied().unwrap_or_default();
            append_row(&mut out, cells, meta, r, (a, b), limit, |id| snap.graphemes.get(id))?;
        }
        Some(out)
    }

    /// Do not pull snapshots while copying: that consumes renderer damage. Reuse
    /// one padded row for cold pages, including trimmed spaces inside soft wraps.
    fn history_text(self, term: &Terminal, limit: usize) -> Option<String> {
        let grid = term.state.active_grid();
        let (a, b) = self.ordered();
        if a.row < grid.first_row() || b.row - grid.first_row() >= grid.total_rows() { return None; }
        let mut cells = vec![Cell::EMPTY; grid.cols()];
        let mut out = String::new();
        for row in a.row..=b.row {
            let index = row - grid.first_row();
            grid.copy_history_row(index, &mut cells);
            append_row(&mut out, &cells, grid.history_meta(index), row, (a, b), limit,
                |id| term.state.graphemes.get(id))?;
        }
        Some(out)
    }
}

fn append_row<'a>(
    out: &mut String, cells: &[Cell], meta: RowMeta, row: usize, (a, b): (GridPoint, GridPoint),
    limit: usize, grapheme: impl Fn(u32) -> &'a str,
) -> Option<()> {
    let mut start = if row == a.row { a.col } else { 0 };
    if start > 0 && cells.get(start).is_some_and(|c| c.is_wide_spacer()) { start -= 1; }
    let mut end = if row == b.row { b.col.saturating_add(1).min(cells.len()) } else { cells.len() };
    if meta.is_wrapped() && !cells.is_empty() { end = end.min(meta.wrapped_len(cells.len())); }
    let join = row < b.row && meta.is_wrapped();
    // Trim only at a hard break, never between two halves of a wrapped command.
    if !join {
        while end > start && cells[end - 1].inline_char() == Some(' ') { end -= 1; }
    }
    for &cell in &cells[start.min(end)..end] {
        if let Some(id) = cell.grapheme_id() {
            let g = grapheme(id);
            if g.len() > limit - out.len() { return None; }
            out.push_str(g);
        } else if let Some(ch) = cell.inline_char() {
            if ch.len_utf8() > limit - out.len() { return None; }
            out.push(ch);
        }
    }
    if row < b.row && !join {
        if out.len() == limit { return None; }
        out.push('\n');
    }
    Some(())
}

/// Coordinates in `range` and `anchor` are absolute, never viewport-relative.
#[derive(Default)]
pub(crate) struct SelectionState {
    range: Option<Selection>,
    anchor: Option<Selection>,
    last_click: Option<(GridPoint, u32, u8)>,
    // Share the exact bytes offered to PRIMARY with subsequent explicit copies.
    frozen: Option<Arc<String>>,
    scroll: Option<EdgeScroll>,
}

struct EdgeScroll {
    speed: i32,
    // At a history limit keep the pointer intent, but don't wake the event loop.
    deadline: Option<u64>,
}

impl SelectionState {
    pub fn clear(&mut self) -> bool {
        let changed = self.range.is_some();
        *self = Self::default();
        changed
    }

    pub fn dragging(&self) -> bool { self.anchor.is_some() }

    pub fn selected(&self) -> bool {
        self.range.is_some_and(|s| !s.active || s.start != s.end || self.clicks() > 1)
    }

    fn clicks(&self) -> u8 { self.last_click.map_or(1, |(_, _, count)| count) }

    pub fn visible(&self, snap: &RenderSnapshot) -> Option<Selection> {
        self.range.and_then(|s| s.visible(snap))
    }

    pub fn reconcile(&mut self, snap: &RenderSnapshot, old_epoch: u64) -> bool {
        if snap.screen_epoch != old_epoch || self.range.is_some_and(|s| s.ordered().0.row < snap.first_row) {
            return self.clear();
        }
        false
    }

    pub fn select_all(&mut self, snap: &RenderSnapshot) {
        self.clear();
        self.range = Some(Selection {
            start: GridPoint { col: 0, row: snap.first_row },
            end: GridPoint { col: snap.cols - 1, row: snap.live_top() + snap.rows - 1 },
            active: false,
        });
    }

    fn unit(&self, snap: &RenderSnapshot, p: GridPoint) -> Selection {
        let mut s = Selection { start: p, end: p, active: true };
        if self.clicks() == 3 {
            s.start.col = 0;
            s.end.col = snap.cols - 1;
        } else if self.clicks() == 2 && (snap.viewport_top()..snap.viewport_top() + snap.rows).contains(&p.row) {
            let word = Selection::select_word(snap, p.row - snap.viewport_top(), p.col);
            s.start.col = word.start.col;
            s.end.col = word.end.col;
        }
        s
    }

    pub fn press(&mut self, snap: &RenderSnapshot, p: GridPoint, time: u32) {
        let count = match self.last_click {
            Some((prev, when, n)) if p == prev && time.wrapping_sub(when) < 350 && n < 3 => n + 1,
            _ => 1,
        };
        self.clear();
        self.last_click = Some((p, time, count));
        self.anchor = Some(self.unit(snap, p));
        self.range = self.anchor;
    }

    pub fn extend(&mut self, snap: &RenderSnapshot, p: GridPoint) -> bool {
        let Some(anchor) = self.anchor else { return false; };
        let unit = self.unit(snap, p);
        let next = if (p.row, p.col) < (anchor.start.row, anchor.start.col) {
            Selection { start: anchor.end, end: unit.start, active: true }
        } else {
            Selection { start: anchor.start, end: unit.end, active: true }
        };
        self.range.replace(next) != Some(next)
    }

    pub fn release(&mut self) {
        self.anchor = None;
        self.scroll = None;
        if !self.selected() { self.range = None; }
        if let Some(range) = &mut self.range { range.active = false; }
    }

    pub fn text(&mut self, snap: &RenderSnapshot, term: &parking_lot::Mutex<Terminal>) -> Option<Arc<String>> {
        if let Some(text) = &self.frozen { return Some(text.clone()); }
        let s = self.range?;
        let (a, b) = s.ordered();
        let text = if a.row >= snap.viewport_top() && b.row < snap.viewport_top() + snap.rows {
            s.visible(snap)?.snapshot_text(snap, MAX_TRANSFER_BYTES)
        } else {
            let t = term.lock();
            if t.state.screen_epoch != snap.screen_epoch { return None; }
            s.history_text(&t, MAX_TRANSFER_BYTES)
        };
        let Some(text) = text else {
            eprintln!("selection unavailable: history expired or clipboard size limit exceeded");
            return None;
        };
        if text.is_empty() { return None; }
        let text = Arc::new(text);
        if !s.active { self.frozen = Some(text.clone()); }
        Some(text)
    }

    /// y is measured in fractional grid rows, before clamping. The inner edge
    /// also works for a maximized terminal where the pointer cannot go outside.
    pub fn edge(&mut self, y: f64, rows: usize, now: u64) {
        let distance = if y < 0.35 { 0.35 - y } else if y > rows as f64 - 0.35 {
            rows as f64 - 0.35 - y
        } else { 0.0 };
        if !self.dragging() || distance == 0.0 {
            self.scroll = None;
            return;
        }
        let speed = distance.signum() as i32 * (1 + distance.abs().min(11.0) as i32);
        // Pointer motion in the same direction must not postpone the deadline.
        let deadline = self.scroll.as_ref().filter(|s| s.speed.signum() == speed.signum())
            .and_then(|s| s.deadline).unwrap_or(now + 100_000_000);
        self.scroll = Some(EdgeScroll { speed, deadline: Some(deadline) });
    }

    pub fn tick(&mut self, now: u64, offset: &mut usize, max: usize) -> bool {
        let Some(scroll) = &mut self.scroll else { return false; };
        let speed = scroll.speed as isize;
        let limit = if speed > 0 { max } else { 0 };
        if *offset == limit {
            scroll.deadline = None;
            return false;
        }
        // A wheel or page key can move away from the limit without pointer motion.
        let deadline = *scroll.deadline.get_or_insert(now + 100_000_000);
        if now < deadline { return false; }
        *offset = offset.saturating_add_signed(speed).min(max);
        scroll.deadline = (*offset != limit).then_some(now + 33_000_000);
        true
    }

    pub fn timeout_ms(&self, now: u64) -> Option<i32> {
        self.scroll.as_ref()?.deadline.map(|at| at.saturating_sub(now).div_ceil(1_000_000) as i32)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stationary_drag_resumes_after_wheeling_away_from_either_limit() {
        let snap = RenderSnapshot::default();
        for (y, limit, away) in [(-2.0, 100, 97), (26.0, 0, 3)] {
            let mut s = SelectionState::default();
            s.press(&snap, GridPoint { col: 4, row: 10 }, 0);
            s.edge(y, 24, 0);
            let mut offset = limit;
            assert!(!s.tick(0, &mut offset, 100));
            assert_eq!(s.timeout_ms(0), None);
            offset = away;
            assert!(!s.tick(1, &mut offset, 100));
            assert_eq!(s.timeout_ms(1), Some(100));
            assert!(s.tick(100_000_001, &mut offset, 100));
            assert_eq!(offset, limit);
            assert_eq!(s.timeout_ms(100_000_001), None);
            s.release();
            offset = away;
            assert!(!s.tick(300_000_000, &mut offset, 100));
            assert_eq!(s.timeout_ms(300_000_000), None);
        }
    }
}
