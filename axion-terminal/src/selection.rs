use axion_engine::RenderSnapshot;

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
        if row < a.row || row > b.row {
            return false;
        }
        if a.row == b.row {
            col >= a.col && col <= b.col
        } else if row == a.row {
            col >= a.col
        } else if row == b.row {
            col <= b.col
        } else {
            true
        }
    }

    pub fn select_word(snap: &RenderSnapshot, row: usize, col: usize) -> Self {
        if row >= snap.rows || col >= snap.cols {
            return Self {
                start: GridPoint { col, row },
                end: GridPoint { col, row },
                active: false,
            };
        }
        let is_word = |c: usize| -> bool {
            let cell = snap.cell(row, c);
            if cell.is_wide_spacer() {
                return true;
            }
            if let Some(ch) = cell.inline_char() {
                ch.is_alphanumeric() || matches!(ch, '_' | '-' | '.' | '/' | ':')
            } else {
                cell.grapheme_id().is_some()
            }
        };
        let mut s = col;
        while s > 0 && is_word(s - 1) {
            s -= 1;
        }
        let mut e = col;
        while e + 1 < snap.cols && is_word(e + 1) {
            e += 1;
        }
        Self {
            start: GridPoint { col: s, row },
            end: GridPoint { col: e, row },
            active: false,
        }
    }

    pub fn select_line(snap: &RenderSnapshot, row: usize) -> Self {
        let r = row.min(snap.rows.saturating_sub(1));
        Self {
            start: GridPoint { col: 0, row: r },
            end: GridPoint {
                col: snap.cols.saturating_sub(1),
                row: r,
            },
            active: false,
        }
    }

    pub fn extract_text(&self, snap: &RenderSnapshot) -> String {
        let (a, b) = self.ordered();
        let mut out = String::new();
        for r in a.row..=b.row.min(snap.rows.saturating_sub(1)) {
            let c0 = if r == a.row { a.col } else { 0 };
            let c0 = if c0 > 0 && c0 < snap.cols && snap.cell(r,c0).is_wide_spacer() {
                c0 - 1
            } else { c0 };
            let c1 = if r == b.row {
                b.col.min(snap.cols.saturating_sub(1))
            } else {
                snap.cols.saturating_sub(1)
            };
            let mut line = String::new();
            for c in c0..=c1 {
                let cell = snap.cell(r, c);
                if cell.is_wide_spacer() {
                    continue;
                }
                if let Some(g) = snap.grapheme(cell) {
                    line.push_str(g);
                } else if let Some(ch) = cell.inline_char() {
                    line.push(ch);
                }
            }
            let trimmed = line.trim_end_matches(' ');
            out.push_str(trimmed);
            if r < b.row {
                out.push('\n');
            }
        }
        out
    }
}
