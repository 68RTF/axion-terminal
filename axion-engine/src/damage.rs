//! Fine-grained screen damage tracker for incremental GPU and Wayland `damage_buffer` updates.
//!
//! Tracks:
//! - Full-viewport invalidation (e.g., resize, alt-screen switch, clear screen, opposing scroll)
//! - Net vertical scroll delta (shifting existing per-row dirty spans in viewport coordinates!)
//! - Per-visible-row dirty column range `[col_start, col_end)` with O(1) bitset lookup
//! - Zero heap allocations during steady-state mutations.

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RowDamage {
    pub row: u16,
    pub col_start: u16,
    pub col_end: u16,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DamageReport {
    pub generation: u64,
    pub full_dirty: bool,
    pub scroll_delta: i32,
    pub dirty_rows: Vec<RowDamage>,
}

#[derive(Clone, Debug)]
pub struct DamageTracker {
    rows: usize,
    cols: usize,
    generation: u64,
    full_dirty: bool,
    scroll_delta: i32,
    /// Per-row dirty column span: `min[r]..max[r]`. `min[r] >= max[r]` means clean.
    row_min: Vec<u16>,
    row_max: Vec<u16>,
    /// Bitset of dirty visible rows (1 u64 per 64 rows -> 1 word for typical 36-row screen).
    dirty_bits: Vec<u64>,
}

impl DamageTracker {
    pub fn new(cols: usize, rows: usize) -> Self {
        let words = ((rows + 63) / 64).max(1);
        Self {
            rows,
            cols,
            generation: 1,
            full_dirty: true,
            scroll_delta: 0,
            row_min: vec![u16::MAX; rows],
            row_max: vec![0; rows],
            dirty_bits: vec![0; words],
        }
    }

    pub fn resize(&mut self, cols: usize, rows: usize) {
        self.cols = cols;
        self.rows = rows;
        let words = ((rows + 63) / 64).max(1);
        self.row_min.resize(rows, u16::MAX);
        self.row_max.resize(rows, 0);
        self.dirty_bits.resize(words, 0);
        self.mark_all_dirty();
    }

    #[inline(always)]
    pub fn generation(&self) -> u64 {
        self.generation
    }

    #[inline(always)]
    pub fn is_dirty(&self) -> bool {
        self.full_dirty || self.scroll_delta != 0 || self.dirty_bits.iter().any(|&w| w != 0)
    }

    #[inline(always)]
    pub fn mark_all_dirty(&mut self) {
        self.full_dirty = true;
        self.scroll_delta = 0;
        self.generation = self.generation.wrapping_add(1);
    }

    /// Record a full-viewport scroll by `delta` rows (`> 0` = scroll up, `< 0` = scroll down).
    /// Shifts any already-accumulated per-row dirty spans so they remain accurate in the
    /// post-scroll viewport coordinate system, and marks newly exposed rows dirty.
    #[inline]
    pub fn mark_scroll(&mut self, delta: i32) {
        if delta == 0 {
            return;
        }
        self.generation = self.generation.wrapping_add(1);
        if self.full_dirty {
            return;
        }
        // Opposing scroll directions within one unconsumed frame -> fall back to full_dirty
        if self.scroll_delta != 0 && self.scroll_delta.signum() != delta.signum() {
            self.full_dirty = true;
            self.scroll_delta = 0;
            return;
        }
        let abs_d = delta.unsigned_abs() as usize;
        self.scroll_delta = self.scroll_delta.saturating_add(delta);
        if abs_d >= self.rows || self.scroll_delta.unsigned_abs() as usize >= self.rows {
            self.full_dirty = true;
            self.scroll_delta = 0;
            return;
        }

        // Shift existing per-row spans to match the new viewport coordinates!
        if delta > 0 {
            // Scrolled up by `abs_d`: row `r + abs_d` moved to `r`
            let keep = self.rows - abs_d;
            for r in 0..keep {
                self.row_min[r] = self.row_min[r + abs_d];
                self.row_max[r] = self.row_max[r + abs_d];
            }
            for r in keep..self.rows {
                self.row_min[r] = 0;
                self.row_max[r] = self.cols as u16;
            }
        } else {
            // Scrolled down by `abs_d`: row `r - abs_d` moved to `r`
            for r in (abs_d..self.rows).rev() {
                self.row_min[r] = self.row_min[r - abs_d];
                self.row_max[r] = self.row_max[r - abs_d];
            }
            for r in 0..abs_d {
                self.row_min[r] = 0;
                self.row_max[r] = self.cols as u16;
            }
        }
        self.rebuild_dirty_bits();
    }

    #[inline(always)]
    fn rebuild_dirty_bits(&mut self) {
        self.dirty_bits.fill(0);
        for r in 0..self.rows {
            if self.row_min[r] < self.row_max[r] {
                self.dirty_bits[r >> 6] |= 1u64 << (r & 63);
            }
        }
    }

    #[inline(always)]
    pub fn mark_span(&mut self, row: usize, col_start: usize, col_end: usize) {
        if self.full_dirty || row >= self.rows || col_start >= col_end {
            return;
        }
        let s = col_start as u16;
        let e = (col_end.min(self.cols)) as u16;
        if s >= e {
            return;
        }
        unsafe {
            let rmin = self.row_min.get_unchecked_mut(row);
            let rmax = self.row_max.get_unchecked_mut(row);
            if s < *rmin {
                *rmin = s;
            }
            if e > *rmax {
                *rmax = e;
            }
            *self.dirty_bits.get_unchecked_mut(row >> 6) |= 1u64 << (row & 63);
        }
        self.generation = self.generation.wrapping_add(1);
    }

    #[inline(always)]
    pub fn mark_row(&mut self, row: usize) {
        self.mark_span(row, 0, self.cols);
    }

    #[inline(always)]
    pub fn mark_cell(&mut self, row: usize, col: usize) {
        self.mark_span(row, col, col + 1);
    }

    /// Consume accumulated damage into `out` (reusing caller's `Vec` for zero allocations!)
    /// and reset tracker to clean state.
    pub fn take_into(&mut self, out: &mut DamageReport) {
        out.generation = self.generation;
        out.full_dirty = self.full_dirty;
        out.scroll_delta = self.scroll_delta;
        out.dirty_rows.clear();

        if !self.full_dirty {
            for (word_idx, bits_slot) in self.dirty_bits.iter_mut().enumerate() {
                let mut bits = *bits_slot;
                *bits_slot = 0;
                while bits != 0 {
                    let tz = bits.trailing_zeros() as usize;
                    let row = (word_idx << 6) + tz;
                    if row < self.rows {
                        let s = self.row_min[row];
                        let e = self.row_max[row];
                        self.row_min[row] = u16::MAX;
                        self.row_max[row] = 0;
                        if s < e {
                            out.dirty_rows.push(RowDamage {
                                row: row as u16,
                                col_start: s,
                                col_end: e,
                            });
                        }
                    }
                    bits &= bits - 1;
                }
            }
        } else {
            self.clear_bits();
        }

        self.full_dirty = false;
        self.scroll_delta = 0;
    }

    pub fn take(&mut self) -> DamageReport {
        let mut report = DamageReport {
            generation: 0,
            full_dirty: false,
            scroll_delta: 0,
            dirty_rows: Vec::with_capacity(8),
        };
        self.take_into(&mut report);
        report
    }

    fn clear_bits(&mut self) {
        for word_idx in 0..self.dirty_bits.len() {
            let mut bits = self.dirty_bits[word_idx];
            self.dirty_bits[word_idx] = 0;
            while bits != 0 {
                let tz = bits.trailing_zeros() as usize;
                let row = (word_idx << 6) + tz;
                if row < self.rows {
                    self.row_min[row] = u16::MAX;
                    self.row_max[row] = 0;
                }
                bits &= bits - 1;
            }
        }
    }
}
