//! Hybrid Hot-Viewport / Compact-Cold-History terminal grid with 8-byte internal `Cell8`
//! storage and lossless sparse 32-bit overflow side-tables (Stage P0.2).
//!
//! ## Architectural Design (Experimentally Proven in Stage P0.2)
//! 1. **L1-resident Hot Active Viewport (`rows × cols` `Cell8`, ~34.5 KiB at 120×36):**
//!    - All live writes (`write_ascii_span`, `put_utf8_run`, `put_char`, `clear_span`) hit a
//!      single contiguous circular viewport buffer that stays resident in the CPU's 48 KiB L1d
//!      cache — eliminating `VecDeque` indirection and DRAM write-allocate stalls on every write.
//!    - Baseline x86_64 SSE2 writes 8 ASCII cells (64 bytes) in 4 × 128-bit stores.
//! 2. **Compact Variable-Length Cold Scrollback (`VecDeque<ColdPage>`, 256 rows/page):**
//!    - When a row scrolls off the top of the viewport, only its non-empty prefix (`0..len`,
//!      trimmed of trailing `Cell8::EMPTY`) is copied as 8-byte `Cell8` into a compact cold page.
//!    - At `scrollback = 10,000`, typical 72-column ASCII/Codex/UTF-8 logs occupy only `5.5 MiB`
//!      (well inside a 12 MiB L3 cache), and full 120-column wrapped lines occupy `9.2 MiB`
//!      (< 12 MiB L3!). At `scrollback = 100,000` short lines, USS drops from `139 MiB` -> `~28 MiB`.
//!    - Empty startup (`scrollback = 100,000`) touches only the `34.5 KiB` viewport (~`0.4 MiB` USS).
//!    - Popped front `ColdPage`s are recycled in O(1) for zero steady-state heap allocations.
//! 3. **Lossless Unbounded IDs via Sparse Overflow Side-Tables:**
//!    - `GraphemeId` is 21-bit inline inside `Cell8::word0` (up to `2,097,150` live graphemes).
//!    - `StyleId < 65,535` and `HyperlinkId < 65,535` live inline in `Cell8` (`u16`).
//!    - Values `>= 65,535` store `OVERFLOW_ID16` (`u16::MAX`) in `Cell8` and keep their exact
//!      `u32` IDs in a sparse per-row (hot) / per-page (cold) `FxHashMap` side-table (`Option<Box<_>>`,
//!      allocating **0 bytes** and costing **0 lookups** in the 99.9999% normal case).
//! 4. **Zero-Allocation `RowView` & Exact Damage Hygiene:**
//!    - `visible_row(r)` and `history_row(i)` return a stack-backed `RowView` (`Inline` for
//!      `cols <= 256` -> 0 heap allocations) implementing `Deref<Target = [Cell]>`, `PartialEq<&[Cell]>`,
//!      and `IntoIterator<Item = Cell>`, maintaining 100% API compatibility with public 12-byte `Cell`.
//!    - Every wide-character half-overwrite marks the cleared partner column dirty in `DamageTracker`.
//!    - `resize_reflow` preserves logical lines across temporary narrow -> wide transitions up to
//!      a bounded reflow budget (`4×` configured rows, capped by `MAX_REFLOW_CELLS = 64_000_000`).

use std::collections::VecDeque;
use std::fmt;
use std::ops::Deref;

use rustc_hash::FxHashMap;

use crate::cell::{Cell, Cell8, CellWidth, GraphemeId, HyperlinkId, StyleId, OVERFLOW_ID16};
use crate::damage::DamageTracker;

const PAGE_SHIFT: usize = 8;
const PAGE_ROWS: usize = 1 << PAGE_SHIFT; // 256
const PAGE_MASK: usize = PAGE_ROWS - 1;

/// Safety cap on total cells retained during extreme narrow reflow.
const MAX_REFLOW_CELLS: usize = 64_000_000;

const ROW_WRAPPED: u8 = 1 << 0;
// A wide pair moved to the next row, leaving one non-text column at the edge.
const ROW_WIDE_PAD: u8 = 1 << 1;

// Cell8 and Cell share word0. Preserve the scalar/grapheme and semantic zone
// while undoing the temporary narrowing used for a one-column viewport.
fn restore_wide_word(word: &mut u32) {
    *word = (*word & !(Cell::WIDTH_MASK | Cell::REFLOW_WIDE))
        | ((CellWidth::Wide as u32) << Cell::WIDTH_SHIFT);
}

/// Stack-backed row slice view (zero heap allocation for `len <= 256`).
/// Implements `Deref<Target = [Cell]>`, `IntoIterator<Item = Cell>`, and `PartialEq<&[Cell]>`.
pub enum RowView {
    Inline { buf: [Cell; 256], len: u16 },
    Heap(Vec<Cell>),
}

impl RowView {
    #[inline(always)]
    pub fn as_slice(&self) -> &[Cell] {
        match self {
            Self::Inline { buf, len } => &buf[..(*len as usize).min(buf.len())],
            Self::Heap(v) => v.as_slice(),
        }
    }
}

impl Deref for RowView {
    type Target = [Cell];
    #[inline(always)]
    fn deref(&self) -> &[Cell] {
        self.as_slice()
    }
}

impl AsRef<[Cell]> for RowView {
    #[inline(always)]
    fn as_ref(&self) -> &[Cell] {
        self.as_slice()
    }
}

impl fmt::Debug for RowView {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.as_slice().fmt(f)
    }
}

impl PartialEq for RowView {
    #[inline(always)]
    fn eq(&self, other: &Self) -> bool {
        self.as_slice() == other.as_slice()
    }
}

impl Eq for RowView {}

impl PartialEq<[Cell]> for RowView {
    #[inline(always)]
    fn eq(&self, other: &[Cell]) -> bool {
        self.as_slice() == other
    }
}

impl PartialEq<&[Cell]> for RowView {
    #[inline(always)]
    fn eq(&self, other: &&[Cell]) -> bool {
        self.as_slice() == *other
    }
}

impl PartialEq<RowView> for &[Cell] {
    #[inline(always)]
    fn eq(&self, other: &RowView) -> bool {
        *self == other.as_slice()
    }
}

pub enum RowViewIter {
    Inline {
        buf: [Cell; 256],
        idx: u16,
        len: u16,
    },
    Heap(std::vec::IntoIter<Cell>),
}

impl Iterator for RowViewIter {
    type Item = Cell;
    #[inline(always)]
    fn next(&mut self) -> Option<Cell> {
        match self {
            Self::Inline { buf, idx, len } => {
                if *idx < *len {
                    let c = *buf.get(*idx as usize)?;
                    *idx += 1;
                    Some(c)
                } else {
                    None
                }
            }
            Self::Heap(it) => it.next(),
        }
    }
    #[inline(always)]
    fn size_hint(&self) -> (usize, Option<usize>) {
        let rem = match self {
            Self::Inline { buf, idx, len } => {
                (*len as usize).min(buf.len()).saturating_sub(*idx as usize)
            }
            Self::Heap(it) => it.len(),
        };
        (rem, Some(rem))
    }
}

impl ExactSizeIterator for RowViewIter {}

impl IntoIterator for RowView {
    type Item = Cell;
    type IntoIter = RowViewIter;
    #[inline(always)]
    fn into_iter(self) -> Self::IntoIter {
        match self {
            Self::Inline { buf, len } => RowViewIter::Inline { buf, idx: 0, len },
            Self::Heap(v) => RowViewIter::Heap(v.into_iter()),
        }
    }
}

#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
#[repr(C)]
pub struct RowMeta {
    pub len: u16,
    pub flags: u8,
    _pad: u8,
}

impl RowMeta {
    #[inline(always)]
    pub const fn is_wrapped(self) -> bool {
        (self.flags & ROW_WRAPPED) != 0
    }

    #[inline(always)]
    pub fn set_wrapped(&mut self, wrapped: bool) {
        self.flags &= !ROW_WIDE_PAD;
        if wrapped {
            self.flags |= ROW_WRAPPED;
        } else {
            self.flags &= !ROW_WRAPPED;
        }
    }

    #[inline]
    pub(crate) fn set_wrap_padding(&mut self, padded: bool) {
        self.set_wrapped(true);
        if padded {
            self.flags |= ROW_WIDE_PAD;
        }
    }

    // Cold storage can trim arbitrary empty cells. Only the marked column
    // is layout padding. A later write to that column supersedes the mark.
    #[inline]
    pub fn wrapped_len(self, cols: usize) -> usize {
        cols - usize::from(self.flags & ROW_WIDE_PAD != 0 && (self.len as usize) < cols)
    }

    fn reflowed(len: usize, cols: usize, wrapped: bool) -> Self {
        let mut meta = Self { len: len as u16, ..Self::default() };
        if wrapped {
            meta.set_wrap_padding(len < cols);
        }
        meta
    }
}

/// Sparse overflow table for a single row inside the hot viewport (keyed by column index `u16`).
#[derive(Clone, Default, Debug)]
struct RowOverflow {
    styles: FxHashMap<u16, StyleId>,
    links: FxHashMap<u16, HyperlinkId>,
}

impl RowOverflow {
    #[inline(always)]
    fn is_empty(&self) -> bool {
        self.styles.is_empty() && self.links.is_empty()
    }

    #[inline(always)]
    fn clear(&mut self) {
        self.styles.clear();
        self.links.clear();
    }
}

/// Sparse overflow container for the hot viewport (one optional map per physical row `0..rows`).
/// Tracks exact `active_rows` count so `Grid::hot_overflow` returns to `None` immediately once
/// all overflow cells leave the viewport, and recycles cleared `RowOverflow` boxes for zero
/// steady-state heap churn while overflow IDs are actively scrolling.
#[derive(Clone, Debug)]
struct HotOverflow {
    rows: Vec<Option<Box<RowOverflow>>>,
    active_rows: usize,
    spare: Vec<Box<RowOverflow>>,
}

impl HotOverflow {
    fn new(rows: usize) -> Self {
        Self {
            rows: vec![None; rows],
            active_rows: 0,
            spare: Vec::with_capacity(4),
        }
    }

    #[inline(always)]
    fn is_all_empty(&self) -> bool {
        self.active_rows == 0
    }

    #[inline(always)]
    fn row_mut_or_insert(&mut self, phys_row: usize) -> &mut RowOverflow {
        if self.rows[phys_row].is_none() {
            let mut b = self
                .spare
                .pop()
                .unwrap_or_else(|| Box::new(RowOverflow::default()));
            b.clear();
            self.rows[phys_row] = Some(b);
            self.active_rows += 1;
        }
        self.rows[phys_row].as_deref_mut().unwrap()
    }

    #[inline(always)]
    fn clear_row(&mut self, phys_row: usize) {
        if let Some(mut b) = self.rows[phys_row].take() {
            self.active_rows -= 1;
            if self.spare.len() < 4 && b.styles.capacity() <= 512 && b.links.capacity() <= 512 {
                b.clear();
                self.spare.push(b);
            }
        }
    }

    #[inline(always)]
    fn prune_row_if_empty(&mut self, phys_row: usize) {
        if self.rows[phys_row].as_deref().is_some_and(RowOverflow::is_empty) {
            self.clear_row(phys_row);
        }
    }

    fn copy_row(&mut self, src: usize, dst: usize) {
        if src == dst {
            return;
        }
        match self.rows[src].as_deref() {
            None => self.clear_row(dst),
            Some(srov) if srov.is_empty() => self.clear_row(dst),
            Some(srov) => {
                let styles = srov.styles.clone();
                let links = srov.links.clone();
                let drov = self.row_mut_or_insert(dst);
                drov.styles = styles;
                drov.links = links;
            }
        }
    }
}

/// Sparse overflow table for a `ColdPage` (keyed by cell offset `u32` inside `ColdPage::cells`).
#[derive(Clone, Default, Debug)]
struct ColdPageOverflow {
    styles: FxHashMap<u32, StyleId>,
    links: FxHashMap<u32, HyperlinkId>,
}

impl ColdPageOverflow {
    #[inline(always)]
    fn is_empty(&self) -> bool {
        self.styles.is_empty() && self.links.is_empty()
    }
}

/// Compact 256-row cold scrollback page storing variable-length trimmed rows of 8-byte `Cell8`.
#[derive(Clone, Debug)]
struct ColdPage {
    cells: Vec<Cell8>,
    offsets: [u32; PAGE_ROWS + 1],
    meta: [RowMeta; PAGE_ROWS],
    count: usize,
    overflow: Option<Box<ColdPageOverflow>>,
}

impl ColdPage {
    fn new(est_cols: usize) -> Self {
        let cap_cols = est_cols.clamp(32, 128);
        Self {
            cells: Vec::with_capacity(PAGE_ROWS * cap_cols),
            offsets: [0; PAGE_ROWS + 1],
            meta: [RowMeta::default(); PAGE_ROWS],
            count: 0,
            overflow: None,
        }
    }

    #[inline(always)]
    fn reset(&mut self) {
        self.cells.clear();
        self.offsets[0] = 0;
        self.count = 0;
        self.overflow = None;
    }

    /// Reset a recycled page and adaptively shrink oversized `cells` capacity (>256 KiB)
    /// when recent pages use less than 25% of that high-water capacity.
    /// Normal <=128-col terminals and steady wide-line streams pay ZERO reallocations.
    #[inline(always)]
    fn reset_adaptive(&mut self, recent_page_cells: usize) {
        self.reset();
        const NORMAL_PAGE_CAP: usize = PAGE_ROWS * 128; // 32,768 cells = 256 KiB
        let target = recent_page_cells.max(PAGE_ROWS * 64).saturating_mul(2);
        if self.cells.capacity() > NORMAL_PAGE_CAP
            && self.cells.capacity() > target.saturating_mul(2)
        {
            self.cells.shrink_to(target);
        }
    }

    #[inline(always)]
    fn push_row_8(&mut self, row: &[Cell8], meta: RowMeta, row_ov: Option<&RowOverflow>) {
        let len = self.cells.len();
        let n = row.len();
        if n > 0 {
            if self.cells.capacity() - len >= n {
                unsafe {
                    std::ptr::copy_nonoverlapping(row.as_ptr(), self.cells.as_mut_ptr().add(len), n);
                    self.cells.set_len(len + n);
                }
            } else {
                self.cells.extend_from_slice(row);
            }
        }
        if let Some(rov) = row_ov {
            self.copy_row_overflow(len as u32, row, rov);
        }
        let mut stored_meta = meta;
        stored_meta.len = n as u16;
        self.meta[self.count] = stored_meta;
        self.count += 1;
        self.offsets[self.count] = self.cells.len() as u32;
    }

    #[cold]
    #[inline(never)]
    fn copy_row_overflow(&mut self, base: u32, row: &[Cell8], rov: &RowOverflow) {
        if rov.is_empty() {
            return;
        }
        let ov = self
            .overflow
            .get_or_insert_with(|| Box::new(ColdPageOverflow::default()));
        for (c, cell) in row.iter().enumerate() {
            if cell.style_id == OVERFLOW_ID16 {
                if let Some(&sid) = rov.styles.get(&(c as u16)) {
                    ov.styles.insert(base + c as u32, sid);
                }
            }
            if cell.hyperlink_id == OVERFLOW_ID16 {
                if let Some(&hid) = rov.links.get(&(c as u16)) {
                    ov.links.insert(base + c as u32, hid);
                }
            }
        }
    }

    #[inline(always)]
    fn push_row_12(&mut self, row: &[Cell], meta: RowMeta) {
        let base = self.cells.len() as u32;
        self.cells.reserve(row.len());
        let mut any_ov = false;
        for &c in row {
            if c.style_id >= OVERFLOW_ID16 as u32 || c.hyperlink_id >= OVERFLOW_ID16 as u32 {
                any_ov = true;
                break;
            }
        }
        if !any_ov {
            unsafe {
                let dp = self.cells.as_mut_ptr().add(base as usize);
                for (i, &c) in row.iter().enumerate() {
                    *dp.add(i) = Cell8::from_cell_inline(c);
                }
                self.cells.set_len(base as usize + row.len());
            }
        } else {
            let ov = self
                .overflow
                .get_or_insert_with(|| Box::new(ColdPageOverflow::default()));
            for (i, &c) in row.iter().enumerate() {
                let sid = if c.style_id >= OVERFLOW_ID16 as u32 {
                    ov.styles.insert(base + i as u32, c.style_id);
                    OVERFLOW_ID16
                } else {
                    c.style_id as u16
                };
                let hid = if c.hyperlink_id >= OVERFLOW_ID16 as u32 {
                    ov.links.insert(base + i as u32, c.hyperlink_id);
                    OVERFLOW_ID16
                } else {
                    c.hyperlink_id as u16
                };
                self.cells.push(Cell8 {
                    word0: c.word0,
                    style_id: sid,
                    hyperlink_id: hid,
                });
            }
        }
        let mut stored_meta = meta;
        stored_meta.len = row.len() as u16;
        self.meta[self.count] = stored_meta;
        self.count += 1;
        self.offsets[self.count] = self.cells.len() as u32;
    }

    #[inline(always)]
    fn row_range(&self, ri: usize) -> (usize, usize) {
        (self.offsets[ri] as usize, self.offsets[ri + 1] as usize)
    }

    fn unpack_row_to_view(&self, ri: usize) -> RowView {
        let (s, e) = self.row_range(ri);
        let slice = &self.cells[s..e];
        let n = slice.len();
        if n <= 256 {
            let mut buf = [Cell::EMPTY; 256];
            unpack_slice_cold(slice, s as u32, self.overflow.as_deref(), &mut buf[..n]);
            RowView::Inline {
                buf,
                len: n as u16,
            }
        } else {
            let mut v = vec![Cell::EMPTY; n];
            unpack_slice_cold(slice, s as u32, self.overflow.as_deref(), &mut v);
            RowView::Heap(v)
        }
    }

    fn copy_row_padded(&self, ri: usize, cols: usize, dst: &mut [Cell]) {
        let (s, e) = self.row_range(ri);
        let slice = &self.cells[s..e];
        let take = slice.len().min(cols);
        unpack_slice_cold(&slice[..take], s as u32, self.overflow.as_deref(), &mut dst[..take]);
        if take < cols {
            dst[take..cols].fill(Cell::EMPTY);
        }
    }
}

/// Fast SSE2 unpack of 4 × 8-byte `Cell8` (`32 B`) -> 4 × 12-byte `Cell` (`48 B`, 3 × 128-bit stores).
#[inline(always)]
fn unpack_slice_inline(src: &[Cell8], dst: &mut [Cell]) {
    let n = src.len();
    let mut i = 0usize;
    #[cfg(target_arch = "x86_64")]
    unsafe {
        use std::arch::x86_64::*;
        let sp = src.as_ptr() as *const u8;
        let dp = dst.as_mut_ptr() as *mut u8;
        let mask16 = _mm_set1_epi32(0xffff);
        while i + 4 <= n {
            let a = _mm_loadu_si128(sp.add(i * 8) as *const __m128i);
            let b = _mm_loadu_si128(sp.add(i * 8 + 16) as *const __m128i);
            let w = _mm_castps_si128(_mm_shuffle_ps(
                _mm_castsi128_ps(a),
                _mm_castsi128_ps(b),
                0x88,
            ));
            let sh = _mm_castps_si128(_mm_shuffle_ps(
                _mm_castsi128_ps(a),
                _mm_castsi128_ps(b),
                0xDD,
            ));
            let s = _mm_and_si128(sh, mask16);
            let h = _mm_srli_epi32(sh, 16);
            let ws_lo = _mm_castsi128_ps(_mm_unpacklo_epi32(w, s));
            let hw_lo = _mm_castsi128_ps(_mm_unpacklo_epi32(h, w));
            let sh_lo = _mm_castsi128_ps(_mm_unpacklo_epi32(s, h));
            let ws_hi = _mm_castsi128_ps(_mm_unpackhi_epi32(w, s));
            let hw_hi = _mm_castsi128_ps(_mm_unpackhi_epi32(h, w));
            let sh_hi = _mm_castsi128_ps(_mm_unpackhi_epi32(s, h));
            let r0 = _mm_shuffle_ps(ws_lo, hw_lo, 0xC4);
            let r1 = _mm_shuffle_ps(sh_lo, ws_hi, 0x4E);
            let r2 = _mm_shuffle_ps(hw_hi, sh_hi, 0xEC);
            let out = dp.add(i * 12);
            _mm_storeu_ps(out as *mut f32, r0);
            _mm_storeu_ps(out.add(16) as *mut f32, r1);
            _mm_storeu_ps(out.add(32) as *mut f32, r2);
            i += 4;
        }
    }
    unsafe {
        let sp = src.as_ptr();
        let dp = dst.as_mut_ptr();
        while i < n {
            *dp.add(i) = (*sp.add(i)).to_cell_inline();
            i += 1;
        }
    }
}

#[inline(always)]
fn unpack_slice_cold(
    src: &[Cell8],
    base_off: u32,
    overflow: Option<&ColdPageOverflow>,
    dst: &mut [Cell],
) {
    match overflow {
        None => unpack_slice_inline(src, dst),
        Some(ov) => unpack_slice_cold_slow(src, base_off, ov, dst),
    }
}

#[cold]
#[inline(never)]
fn unpack_slice_cold_slow(
    src: &[Cell8],
    base_off: u32,
    ov: &ColdPageOverflow,
    dst: &mut [Cell],
) {
    for (i, &c) in src.iter().enumerate() {
        let pos = base_off + i as u32;
        let sid = if c.style_id == OVERFLOW_ID16 {
            ov.styles.get(&pos).copied().unwrap_or(0)
        } else {
            c.style_id as u32
        };
        let hid = if c.hyperlink_id == OVERFLOW_ID16 {
            ov.links.get(&pos).copied().unwrap_or(0)
        } else {
            c.hyperlink_id as u32
        };
        dst[i] = Cell {
            word0: c.word0,
            style_id: sid,
            hyperlink_id: hid,
        };
    }
}

#[inline(always)]
fn unpack_slice_hot(src: &[Cell8], row_ov: Option<&RowOverflow>, dst: &mut [Cell]) {
    match row_ov {
        None => unpack_slice_inline(src, dst),
        Some(rov) => unpack_slice_hot_slow(src, rov, dst),
    }
}

#[cold]
#[inline(never)]
fn unpack_slice_hot_slow(src: &[Cell8], rov: &RowOverflow, dst: &mut [Cell]) {
    for (c, &cell) in src.iter().enumerate() {
        let sid = if cell.style_id == OVERFLOW_ID16 {
            rov.styles.get(&(c as u16)).copied().unwrap_or(0)
        } else {
            cell.style_id as u32
        };
        let hid = if cell.hyperlink_id == OVERFLOW_ID16 {
            rov.links.get(&(c as u16)).copied().unwrap_or(0)
        } else {
            cell.hyperlink_id as u32
        };
        dst[c] = Cell {
            word0: cell.word0,
            style_id: sid,
            hyperlink_id: hid,
        };
    }
}

/// Inline SSE2 zero-fill for 8-byte `Cell8::EMPTY` slices (no PLT `memset` call, no XMM spills).
#[inline(always)]
fn zero_cells8_inline(ptr: *mut Cell8, count: usize) {
    let bytes = count * 8;
    let p = ptr as *mut u8;
    let mut b = 0usize;
    #[cfg(target_arch = "x86_64")]
    unsafe {
        use std::arch::x86_64::*;
        let zero = _mm_setzero_si128();
        while b + 64 <= bytes {
            _mm_storeu_si128(p.add(b) as *mut __m128i, zero);
            _mm_storeu_si128(p.add(b + 16) as *mut __m128i, zero);
            _mm_storeu_si128(p.add(b + 32) as *mut __m128i, zero);
            _mm_storeu_si128(p.add(b + 48) as *mut __m128i, zero);
            b += 64;
        }
        while b + 16 <= bytes {
            _mm_storeu_si128(p.add(b) as *mut __m128i, zero);
            b += 16;
        }
        if b < bytes {
            (p.add(b) as *mut u64).write_unaligned(0);
        }
    }
    #[cfg(not(target_arch = "x86_64"))]
    unsafe {
        std::ptr::write_bytes(ptr, 0, count);
    }
}

/// Fast SIMD fill for non-empty 8-byte `Cell8` slices (out-of-line so LLVM never hoists it).
#[cold]
#[inline(never)]
fn fill_cells8_non_empty(dst: &mut [Cell8], fill: Cell8) {
    let n = dst.len();
    if n == 0 {
        return;
    }
    #[cfg(target_arch = "x86_64")]
    {
        use std::arch::x86_64::*;
        let v64 = fill.as_u64() as i64;
        let mut i = 0usize;
        let ptr = dst.as_mut_ptr() as *mut __m128i;
        unsafe {
            let v = _mm_set1_epi64x(v64);
            while i + 8 <= n {
                _mm_storeu_si128(ptr.add(i / 2), v);
                _mm_storeu_si128(ptr.add(i / 2 + 1), v);
                _mm_storeu_si128(ptr.add(i / 2 + 2), v);
                _mm_storeu_si128(ptr.add(i / 2 + 3), v);
                i += 8;
            }
            while i + 2 <= n {
                _mm_storeu_si128(ptr.add(i / 2), v);
                i += 2;
            }
        }
        while i < n {
            unsafe { *dst.get_unchecked_mut(i) = fill };
            i += 1;
        }
    }
    #[cfg(not(target_arch = "x86_64"))]
    {
        dst.fill(fill);
    }
}

#[derive(Clone, Debug)]
pub struct Grid {
    cols: usize,
    rows: usize,
    scrollback_limit: usize,
    /// Effective max total rows currently allowed (normally `rows + scrollback_limit`,
    /// temporarily raised during narrow reflow so wrapped history is not silently lost).
    ring_limit: usize,

    /// L1-resident circular active viewport (`rows × cols` `Cell8`, ~34.5 KiB at 120×36).
    hot: Vec<Cell8>,
    hot_meta: Vec<RowMeta>,
    /// Physical row index (`0..rows`) corresponding to visible row `0`.
    hot_head: usize,
    /// Sparse per-row 32-bit overflow side-table for active viewport (`None` in 99.9999% of runs).
    hot_overflow: Option<Box<HotOverflow>>,

    /// Compact variable-length 256-row cold scrollback pages.
    cold: VecDeque<ColdPage>,
    /// Index inside `cold[0]` of oldest surviving scrollback row (`0..PAGE_ROWS`).
    cold_first_off: usize,
    /// Number of valid rows currently stored in `cold`.
    cold_rows: usize,
    /// Absolute index of history_row(0) within the current screen epoch.
    first_row: usize,
    /// Recycled cold pages (keeps capacity for zero steady-state allocs across resize/clear).
    spare_cold: Vec<ColdPage>,
}

impl Grid {
    pub fn new(cols: usize, rows: usize, scrollback_limit: usize) -> Self {
        let cols = cols.max(1);
        let rows = rows.max(1);
        // RowMeta, damage coordinates and sparse column keys are all u16.
        assert!(cols <= u16::MAX as usize && rows <= u16::MAX as usize);
        let ring_limit = rows.saturating_add(scrollback_limit);
        Self {
            cols,
            rows,
            scrollback_limit,
            ring_limit,
            hot: vec![Cell8::EMPTY; rows * cols],
            hot_meta: vec![RowMeta::default(); rows],
            hot_head: 0,
            hot_overflow: None,
            cold: VecDeque::new(),
            cold_first_off: 0,
            cold_rows: 0,
            first_row: 0,
            spare_cold: Vec::new(),
        }
    }

    #[inline(always)]
    pub fn cols(&self) -> usize {
        self.cols
    }

    #[inline(always)]
    pub fn rows(&self) -> usize {
        self.rows
    }

    #[inline(always)]
    pub fn scrollback_limit(&self) -> usize {
        self.scrollback_limit
    }

    #[inline(always)]
    pub fn scrollback_len(&self) -> usize {
        self.cold_rows
    }

    #[inline(always)]
    pub fn first_row(&self) -> usize {
        self.first_row
    }

    #[inline(always)]
    pub fn total_rows(&self) -> usize {
        self.cold_rows + self.rows
    }

    /// Physical row index inside `self.hot` (`0..self.rows`) for visible row `vis_row`.
    #[inline(always)]
    fn hot_phys(&self, vis_row: usize) -> usize {
        let p = self.hot_head + vis_row;
        if p >= self.rows {
            p - self.rows
        } else {
            p
        }
    }

    #[inline(always)]
    fn cold_loc(&self, cold_idx: usize) -> (usize, usize) {
        let abs = self.cold_first_off + cold_idx;
        (abs >> PAGE_SHIFT, abs & PAGE_MASK)
    }

    #[inline(always)]
    fn hot_row_ov(&self, phys_row: usize) -> Option<&RowOverflow> {
        self.hot_overflow
            .as_deref()
            .and_then(|ov| ov.rows[phys_row].as_deref())
    }

    /// Return a zero-heap-allocation (`cols <= 256`) view of visible row `vis_row` (length `cols`).
    pub fn visible_row(&self, vis_row: usize) -> RowView {
        let p = self.hot_phys(vis_row);
        let off = p * self.cols;
        let slice = &self.hot[off..off + self.cols];
        let rov = self.hot_row_ov(p);
        if self.cols <= 256 {
            let mut buf = [Cell::EMPTY; 256];
            unpack_slice_hot(slice, rov, &mut buf[..self.cols]);
            RowView::Inline {
                buf,
                len: self.cols as u16,
            }
        } else {
            let mut v = vec![Cell::EMPTY; self.cols];
            unpack_slice_hot(slice, rov, &mut v);
            RowView::Heap(v)
        }
    }

    /// Fast single-cell lookup in the visible viewport without unpacking the whole row.
    #[inline(always)]
    pub fn visible_cell(&self, vis_row: usize, col: usize) -> Cell {
        let p = self.hot_phys(vis_row);
        let c8 = self.hot[p * self.cols + col];
        if c8.style_id != OVERFLOW_ID16 && c8.hyperlink_id != OVERFLOW_ID16 {
            c8.to_cell_inline()
        } else {
            self.resolve_hot_cell_slow(p, col, c8)
        }
    }

    #[cold]
    fn resolve_hot_cell_slow(&self, phys_row: usize, col: usize, c8: Cell8) -> Cell {
        let rov = self.hot_row_ov(phys_row);
        let sid = if c8.style_id == OVERFLOW_ID16 {
            rov.and_then(|r| r.styles.get(&(col as u16)).copied())
                .unwrap_or(0)
        } else {
            c8.style_id as u32
        };
        let hid = if c8.hyperlink_id == OVERFLOW_ID16 {
            rov.and_then(|r| r.links.get(&(col as u16)).copied())
                .unwrap_or(0)
        } else {
            c8.hyperlink_id as u32
        };
        Cell {
            word0: c8.word0,
            style_id: sid,
            hyperlink_id: hid,
        }
    }

    /// Fast raw `Cell8` access for read-only text formatting (no `Cell` expansion needed).
    #[inline(always)]
    pub(crate) fn visible_row_raw(&self, vis_row: usize) -> &[Cell8] {
        let p = self.hot_phys(vis_row);
        let off = p * self.cols;
        &self.hot[off..off + self.cols]
    }

    /// Direct mutable L1-resident hot row access for `put_utf8_run` when no overflow side-table
    /// is active on this grid (`hot_overflow.is_none()`).
    #[inline(always)]
    pub(crate) fn hot_row_and_meta_mut_fast(
        &mut self,
        vis_row: usize,
    ) -> Option<(&mut [Cell8], &mut RowMeta)> {
        if self.hot_overflow.is_some() {
            return None;
        }
        let p = self.hot_phys(vis_row);
        let off = p * self.cols;
        Some((&mut self.hot[off..off + self.cols], &mut self.hot_meta[p]))
    }

    #[inline(always)]
    pub fn visible_meta(&self, vis_row: usize) -> RowMeta {
        let p = self.hot_phys(vis_row);
        self.hot_meta[p]
    }

    #[inline(always)]
    pub fn visible_meta_mut(&mut self, vis_row: usize) -> &mut RowMeta {
        let p = self.hot_phys(vis_row);
        &mut self.hot_meta[p]
    }

    /// Return a `RowView` of history row `hist_idx` (`0..self.total_rows()`).
    /// Cold scrollback rows are compactly trimmed of trailing `Cell::EMPTY` (semantically equivalent
    /// to blank spaces with default style); active viewport rows have full length `self.cols`.
    pub fn history_row(&self, hist_idx: usize) -> RowView {
        if hist_idx < self.cold_rows {
            let (pi, ri) = self.cold_loc(hist_idx);
            self.cold[pi].unpack_row_to_view(ri)
        } else {
            self.visible_row(hist_idx - self.cold_rows)
        }
    }

    #[inline(always)]
    pub fn history_meta(&self, hist_idx: usize) -> RowMeta {
        if hist_idx < self.cold_rows {
            let (pi, ri) = self.cold_loc(hist_idx);
            self.cold[pi].meta[ri]
        } else {
            self.visible_meta(hist_idx - self.cold_rows)
        }
    }

    /// Copy visible row `vis_row` directly into a `cols`-wide destination slice (used by `snapshot_into`).
    #[inline(always)]
    pub fn copy_visible_row(&self, vis_row: usize, dst: &mut [Cell]) {
        let p = self.hot_phys(vis_row);
        let off = p * self.cols;
        let src = &self.hot[off..off + self.cols];
        unpack_slice_hot(src, self.hot_row_ov(p), &mut dst[..self.cols]);
    }

    /// Copy history row `hist_idx` padded to `self.cols` directly into `dst` (used by `snapshot_into`).
    pub fn copy_history_row(&self, hist_idx: usize, dst: &mut [Cell]) {
        if hist_idx < self.cold_rows {
            let (pi, ri) = self.cold_loc(hist_idx);
            self.cold[pi].copy_row_padded(ri, self.cols, dst);
        } else {
            self.copy_visible_row(hist_idx - self.cold_rows, dst);
        }
    }

    /// Store one `Cell` into `(phys_row, col)` updating `hot_overflow` if needed.
    #[inline(always)]
    fn write_hot_cell(&mut self, phys_row: usize, col: usize, cell: Cell) {
        let off = phys_row * self.cols + col;
        if cell.style_id < OVERFLOW_ID16 as u32
            && cell.hyperlink_id < OVERFLOW_ID16 as u32
            && self.hot_overflow.is_none()
        {
            unsafe {
                *self.hot.get_unchecked_mut(off) = Cell8::from_cell_inline(cell);
            }
            return;
        }
        self.write_hot_cell_overflow(phys_row, col, cell);
    }

    #[cold]
    #[inline(never)]
    fn write_hot_cell_overflow(&mut self, phys_row: usize, col: usize, cell: Cell) {
        let off = phys_row * self.cols + col;
        let sid_ov = cell.style_id >= OVERFLOW_ID16 as u32;
        let hid_ov = cell.hyperlink_id >= OVERFLOW_ID16 as u32;

        if sid_ov || hid_ov {
            let hot_ov = self
                .hot_overflow
                .get_or_insert_with(|| Box::new(HotOverflow::new(self.rows)));
            let rov = hot_ov.row_mut_or_insert(phys_row);
            let sid16 = if sid_ov {
                rov.styles.insert(col as u16, cell.style_id);
                OVERFLOW_ID16
            } else {
                rov.styles.remove(&(col as u16));
                cell.style_id as u16
            };
            let hid16 = if hid_ov {
                rov.links.insert(col as u16, cell.hyperlink_id);
                OVERFLOW_ID16
            } else {
                rov.links.remove(&(col as u16));
                cell.hyperlink_id as u16
            };
            self.hot[off] = Cell8 {
                word0: cell.word0,
                style_id: sid16,
                hyperlink_id: hid16,
            };
        } else {
            self.hot[off] = Cell8::from_cell_inline(cell);
            let drop_container = if let Some(hot_ov) = &mut self.hot_overflow {
                if let Some(rov) = &mut hot_ov.rows[phys_row] {
                    rov.styles.remove(&(col as u16));
                    rov.links.remove(&(col as u16));
                    hot_ov.prune_row_if_empty(phys_row);
                }
                hot_ov.is_all_empty()
            } else {
                false
            };
            if drop_container {
                self.hot_overflow = None;
            }
        }
    }

    #[cold]
    fn clear_hot_overflow_span(&mut self, phys_row: usize, col_start: usize, col_end: usize) {
        let drop_container = if let Some(hot_ov) = &mut self.hot_overflow {
            if col_start == 0 && col_end >= self.cols {
                hot_ov.clear_row(phys_row);
            } else if let Some(rov) = &mut hot_ov.rows[phys_row] {
                for c in col_start..col_end {
                    rov.styles.remove(&(c as u16));
                    rov.links.remove(&(c as u16));
                }
                hot_ov.prune_row_if_empty(phys_row);
            }
            hot_ov.is_all_empty()
        } else {
            false
        };
        if drop_container {
            self.hot_overflow = None;
        }
    }

    /// Clean up wide characters strictly split by an exclusive overwrite/clear range `[col_start..col_end)`:
    /// - If `col_start` lands on a `WideSpacer` (`col_start > 0`), clear its orphaned `Wide` lead at `col_start - 1`.
    /// - If `col_end < cols` lands on a `WideSpacer`, its `Wide` lead at `col_end - 1` is being overwritten,
    ///   so clear the orphaned `WideSpacer` at `col_end`.
    /// Never touches an intact `Wide` lead starting at `col_end`!
    #[inline(always)]
    fn sanitize_span_boundaries(
        &mut self,
        vis_row: usize,
        col_start: usize,
        col_end: usize,
        damage: &mut DamageTracker,
    ) {
        let cols = self.cols;
        let p = self.hot_phys(vis_row);
        let off = p * cols;
        if col_start > 0 && unsafe { self.hot.get_unchecked(off + col_start).is_wide_spacer() } {
            unsafe { *self.hot.get_unchecked_mut(off + col_start - 1) = Cell8::EMPTY };
            if self.hot_overflow.is_some() {
                self.clear_hot_overflow_span(p, col_start - 1, col_start);
            }
            damage.mark_cell(vis_row, col_start - 1);
        }
        if col_end < cols && unsafe { self.hot.get_unchecked(off + col_end).is_wide_spacer() } {
            unsafe { *self.hot.get_unchecked_mut(off + col_end) = Cell8::EMPTY };
            if self.hot_overflow.is_some() {
                self.clear_hot_overflow_span(p, col_end, col_end + 1);
            }
            damage.mark_cell(vis_row, col_end);
        }
    }

    /// Clean up any half-overwritten 2-column wide character at `(vis_row, col)`,
    /// ALWAYS marking the cleared partner cell dirty in `damage`!
    #[inline(always)]
    fn sanitize_wide_at(&mut self, vis_row: usize, col: usize, damage: &mut DamageTracker) {
        let cols = self.cols;
        let p = self.hot_phys(vis_row);
        let off = p * cols;
        let cell = unsafe { *self.hot.get_unchecked(off + col) };
        if cell.is_wide() {
            if col + 1 < cols {
                let next = unsafe { self.hot.get_unchecked_mut(off + col + 1) };
                if next.is_wide_spacer() {
                    *next = Cell8::EMPTY;
                    if self.hot_overflow.is_some() {
                        self.clear_hot_overflow_span(p, col + 1, col + 2);
                    }
                    damage.mark_cell(vis_row, col + 1);
                }
            }
        } else if cell.is_wide_spacer() && col > 0 {
            let prev = unsafe { self.hot.get_unchecked_mut(off + col - 1) };
            if prev.is_wide() {
                *prev = Cell8::EMPTY;
                if self.hot_overflow.is_some() {
                    self.clear_hot_overflow_span(p, col - 1, col);
                }
                damage.mark_cell(vis_row, col - 1);
            }
        }
    }

    /// Hot path: write a contiguous slice of printable ASCII bytes directly into L1-resident `hot`
    /// starting at `(vis_row, col)`, clamping to `self.cols`. Returns number of bytes written.
    #[inline(always)]
    pub fn write_ascii_span(
        &mut self,
        vis_row: usize,
        col: usize,
        run: &[u8],
        style_id: StyleId,
        hyperlink_id: HyperlinkId,
        semantic_zone: u8,
        damage: &mut DamageTracker,
    ) -> usize {
        let take = self.cols.saturating_sub(col).min(run.len());
        if take == 0 || vis_row >= self.rows {
            return 0;
        }
        if style_id >= OVERFLOW_ID16 as u32
            || hyperlink_id >= OVERFLOW_ID16 as u32
            || self.hot_overflow.is_some()
        {
            return self.write_ascii_span_overflow(
                vis_row,
                col,
                &run[..take],
                style_id,
                hyperlink_id,
                semantic_zone,
                damage,
            );
        }

        let cols = self.cols;
        let p = self.hot_phys(vis_row);
        let off = p * cols;
        // RowMeta can be edited through the public visible_meta_mut API.
        let prev_len = (self.hot_meta[p].len as usize).min(cols);

        let mut dmg_start = col;
        let end = col + take;
        let mut dmg_end = end;

        // Wide-char boundary hygiene guarded by `< prev_len`
        if col > 0
            && col < prev_len
            && unsafe { self.hot.get_unchecked(off + col).is_wide_spacer() }
        {
            unsafe { *self.hot.get_unchecked_mut(off + col - 1) = Cell8::EMPTY };
            dmg_start = col - 1;
        }
        if end < prev_len && unsafe { self.hot.get_unchecked(off + end).is_wide_spacer() } {
            unsafe { *self.hot.get_unchecked_mut(off + end) = Cell8::EMPTY };
            dmg_end = end + 1;
        }

        let tag = ((CellWidth::Narrow as u32) << 21) | (((semantic_zone as u32) & 0b11) << 24);
        let sid16 = style_id as u16;
        let hid16 = hyperlink_id as u16;
        let dst_ptr = unsafe { self.hot.as_mut_ptr().add(off + col) };
        let src_ptr = run.as_ptr();
        let mut i = 0usize;

        // Baseline x86_64 SSE2 8-byte Cell8 writer: 8 ASCII bytes -> 64 bytes (4 x 128-bit stores)!
        #[cfg(target_arch = "x86_64")]
        if take >= 8 {
            use std::arch::x86_64::*;
            unsafe {
                let zero = _mm_setzero_si128();
                let vtag = _mm_set1_epi32(tag as i32);
                let meta32 = ((hid16 as u32) << 16) | (sid16 as u32);
                let vmeta = _mm_set1_epi32(meta32 as i32);
                let dst_v = dst_ptr as *mut __m128i;
                while i + 8 <= take {
                    let raw = (src_ptr.add(i) as *const u64).read_unaligned();
                    let b8 = _mm_cvtsi64_si128(raw as i64);
                    let u16_8 = _mm_unpacklo_epi8(b8, zero);
                    let lo4 = _mm_or_si128(_mm_unpacklo_epi16(u16_8, zero), vtag);
                    let hi4 = _mm_or_si128(_mm_unpackhi_epi16(u16_8, zero), vtag);
                    _mm_storeu_si128(dst_v.add(i / 2), _mm_unpacklo_epi32(lo4, vmeta));
                    _mm_storeu_si128(dst_v.add(i / 2 + 1), _mm_unpackhi_epi32(lo4, vmeta));
                    _mm_storeu_si128(dst_v.add(i / 2 + 2), _mm_unpacklo_epi32(hi4, vmeta));
                    _mm_storeu_si128(dst_v.add(i / 2 + 3), _mm_unpackhi_epi32(hi4, vmeta));
                    i += 8;
                }
            }
        }
        while i < take {
            unsafe {
                let b = *src_ptr.add(i) as u32;
                *dst_ptr.add(i) = Cell8 {
                    word0: b | tag,
                    style_id: sid16,
                    hyperlink_id: hid16,
                };
            }
            i += 1;
        }

        let meta = &mut self.hot_meta[p];
        if end as u16 > meta.len {
            meta.len = end as u16;
        }
        damage.mark_span(vis_row, dmg_start, dmg_end);
        take
    }

    #[cold]
    #[inline(never)]
    fn write_ascii_span_overflow(
        &mut self,
        vis_row: usize,
        col: usize,
        run: &[u8],
        style_id: StyleId,
        hyperlink_id: HyperlinkId,
        semantic_zone: u8,
        damage: &mut DamageTracker,
    ) -> usize {
        let take = run.len();
        let end = col + take;
        self.sanitize_span_boundaries(vis_row, col, end, damage);
        let p = self.hot_phys(vis_row);
        for (i, &b) in run.iter().enumerate() {
            let cell = Cell::ascii_z(b, style_id, hyperlink_id, semantic_zone);
            self.write_hot_cell_overflow(p, col + i, cell);
        }
        let meta = &mut self.hot_meta[p];
        if end as u16 > meta.len {
            meta.len = end as u16;
        }
        damage.mark_span(vis_row, col, end);
        take
    }

    /// Write a single narrow (1-col) cell at `(vis_row, col)`.
    #[inline(always)]
    pub fn set_narrow_cell(
        &mut self,
        vis_row: usize,
        col: usize,
        cell: Cell,
        damage: &mut DamageTracker,
    ) {
        if vis_row >= self.rows || col >= self.cols {
            return;
        }
        self.sanitize_wide_at(vis_row, col, damage);
        let p = self.hot_phys(vis_row);
        self.write_hot_cell(p, col, cell);
        let end = (col + 1) as u16;
        if end > self.hot_meta[p].len {
            self.hot_meta[p].len = end;
        }
        damage.mark_cell(vis_row, col);
    }

    /// Write a 2-column wide character `(lead, spacer)` at `(vis_row, col..col+2)`.
    #[inline(always)]
    pub fn set_wide_cell(
        &mut self,
        vis_row: usize,
        col: usize,
        lead: Cell,
        spacer: Cell,
        damage: &mut DamageTracker,
    ) {
        if vis_row >= self.rows || col >= self.cols - 1 {
            return;
        }
        self.sanitize_wide_at(vis_row, col, damage);
        self.sanitize_wide_at(vis_row, col + 1, damage);
        let p = self.hot_phys(vis_row);
        self.write_hot_cell(p, col, lead);
        self.write_hot_cell(p, col + 1, spacer);
        let end = (col + 2) as u16;
        if end > self.hot_meta[p].len {
            self.hot_meta[p].len = end;
        }
        damage.mark_span(vis_row, col, col + 2);
    }

    #[inline(always)]
    fn clear_hot_row_lazy(&mut self, phys_row: usize, fill: Cell) {
        let cols = self.cols;
        let prev_len = (self.hot_meta[phys_row].len as usize).min(cols);
        let is_empty = fill.is_empty();
        self.hot_meta[phys_row] = RowMeta {
            len: if is_empty { 0 } else { cols as u16 },
            flags: 0,
            _pad: 0,
        };
        if self.hot_overflow.is_some() {
            self.clear_hot_overflow_span(phys_row, 0, cols);
        }
        let off = phys_row * cols;
        if is_empty {
            if prev_len > 0 {
                zero_cells8_inline(unsafe { self.hot.as_mut_ptr().add(off) }, prev_len);
            }
        } else if fill.style_id < OVERFLOW_ID16 as u32 && fill.hyperlink_id < OVERFLOW_ID16 as u32 {
            fill_cells8_non_empty(
                &mut self.hot[off..off + cols],
                Cell8::from_cell_inline(fill),
            );
        } else {
            self.fill_hot_row_overflow(phys_row, fill);
        }
    }

    #[cold]
    #[inline(never)]
    fn fill_hot_row_overflow(&mut self, phys_row: usize, fill: Cell) {
        for c in 0..self.cols {
            self.write_hot_cell_overflow(phys_row, c, fill);
        }
    }

    #[cold]
    #[inline(never)]
    fn ensure_cold_tail_page(&mut self, est_cols: usize) {
        let recent_cells = self
            .cold
            .back()
            .filter(|p| p.count >= PAGE_ROWS)
            .map(|p| p.cells.len())
            .unwrap_or_else(|| PAGE_ROWS * est_cols.clamp(32, 128));
        let need_new = self.cold.back().map_or(true, |p| p.count >= PAGE_ROWS);
        if need_new {
            if self.cold_first_off >= PAGE_ROWS {
                let mut recycled = self.cold.pop_front().unwrap();
                self.cold_first_off -= PAGE_ROWS;
                recycled.reset_adaptive(recent_cells);
                self.cold.push_back(recycled);
            } else if let Some(mut spare) = self.spare_cold.pop() {
                spare.reset_adaptive(recent_cells);
                self.cold.push_back(spare);
            } else {
                self.cold.push_back(ColdPage::new(est_cols));
            }
        } else if self.cold_first_off >= PAGE_ROWS {
            let mut old = self.cold.pop_front().unwrap();
            self.cold_first_off -= PAGE_ROWS;
            if self.spare_cold.len() < 2 {
                old.reset_adaptive(recent_cells);
                self.spare_cold.push(old);
            }
        }
    }

    /// O(1) full-screen scroll up by `count` lines: evicts top hot viewport rows into compact
    /// cold `Cell8` pages and recycles the L1-resident viewport slot!
    #[inline(always)]
    pub fn scroll_up_full(&mut self, count: usize, fill: Cell, damage: &mut DamageTracker) {
        let count = count.min(self.rows);
        if count == 0 {
            return;
        }

        let cols = self.cols;
        let rows = self.rows;

        if self.scrollback_limit == 0 {
            self.first_row += count;
            for _ in 0..count {
                let p = self.hot_head;
                self.clear_hot_row_lazy(p, fill);
                self.hot_head += 1;
                if self.hot_head == rows {
                    self.hot_head = 0;
                }
            }
            damage.mark_scroll(count as i32);
            return;
        }

        let target_limit = self.rows.saturating_add(self.scrollback_limit);
        for _ in 0..count {
            let p = self.hot_head;
            let meta = self.hot_meta[p];
            let off = p * cols;
            // Trim trailing `Cell8::EMPTY` so cold history stores only actual content
            let mut evict_len = (meta.len as usize).min(cols);
            while evict_len > 0 && unsafe { self.hot.get_unchecked(off + evict_len - 1).is_empty() }
            {
                evict_len -= 1;
            }

            let cold_limit = self.ring_limit.saturating_sub(self.rows);
            if cold_limit > 0 {
                if self.cold_rows >= cold_limit {
                    self.first_row += 1;
                    self.cold_first_off += 1;
                    self.cold_rows -= 1;
                    if self.ring_limit > target_limit {
                        self.ring_limit -= 1;
                    }
                }
                let need_rotate = self.cold.back().map_or(true, |cp| cp.count >= PAGE_ROWS)
                    || self.cold_first_off >= PAGE_ROWS;
                if need_rotate {
                    self.ensure_cold_tail_page(evict_len);
                }
                let row_slice = &self.hot[off..off + evict_len];
                let row_ov = self
                    .hot_overflow
                    .as_deref()
                    .and_then(|ov| ov.rows[p].as_deref());
                self.cold
                    .back_mut()
                    .unwrap()
                    .push_row_8(row_slice, meta, row_ov);
                self.cold_rows += 1;
            }

            self.clear_hot_row_lazy(p, fill);
            self.hot_head += 1;
            if self.hot_head == rows {
                self.hot_head = 0;
            }
        }

        damage.mark_scroll(count as i32);
    }

    #[inline(always)]
    fn copy_vis_row(&mut self, src_vis: usize, dst_vis: usize) {
        if src_vis == dst_vis {
            return;
        }
        let cols = self.cols;
        let sp = self.hot_phys(src_vis);
        let dp = self.hot_phys(dst_vis);
        self.hot_meta[dp] = self.hot_meta[sp];
        let s_off = sp * cols;
        let d_off = dp * cols;
        self.hot.copy_within(s_off..s_off + cols, d_off);
        let drop_container = if let Some(hot_ov) = &mut self.hot_overflow {
            hot_ov.copy_row(sp, dp);
            hot_ov.is_all_empty()
        } else {
            false
        };
        if drop_container {
            self.hot_overflow = None;
        }
    }

    /// Scroll lines inside `[top, bottom]` inclusive up by `count`.
    #[inline(always)]
    pub fn scroll_up_region(
        &mut self,
        top: usize,
        bottom: usize,
        count: usize,
        fill: Cell,
        damage: &mut DamageTracker,
    ) {
        let bottom = bottom.min(self.rows - 1);
        if top > bottom || count == 0 {
            return;
        }
        if top == 0 && bottom == self.rows - 1 {
            self.scroll_up_full(count, fill, damage);
            return;
        }
        self.scroll_up_subregion(top, bottom, count, fill, damage);
    }

    #[cold]
    #[inline(never)]
    fn scroll_up_subregion(
        &mut self,
        top: usize,
        bottom: usize,
        count: usize,
        fill: Cell,
        damage: &mut DamageTracker,
    ) {
        let region_h = bottom - top + 1;
        let count = count.min(region_h);
        let clear_start = bottom + 1 - count;
        for dst_r in top..clear_start {
            self.copy_vis_row(dst_r + count, dst_r);
            damage.mark_row(dst_r);
        }
        for r in clear_start..=bottom {
            let p = self.hot_phys(r);
            self.clear_hot_row_lazy(p, fill);
            damage.mark_row(r);
        }
    }

    /// Scroll lines inside `[top, bottom]` inclusive down by `count`.
    pub fn scroll_down_region(
        &mut self,
        top: usize,
        bottom: usize,
        count: usize,
        fill: Cell,
        damage: &mut DamageTracker,
    ) {
        let bottom = bottom.min(self.rows - 1);
        if top > bottom || count == 0 {
            return;
        }
        let region_h = bottom - top + 1;
        let count = count.min(region_h);
        for dst_r in ((top + count)..=bottom).rev() {
            self.copy_vis_row(dst_r - count, dst_r);
            damage.mark_row(dst_r);
        }
        for r in top..(top + count) {
            let p = self.hot_phys(r);
            self.clear_hot_row_lazy(p, fill);
            damage.mark_row(r);
        }
    }

    /// Erase cells in `[col_start..col_end)` on `vis_row`.
    pub fn clear_span(
        &mut self,
        vis_row: usize,
        col_start: usize,
        col_end: usize,
        fill: Cell,
        damage: &mut DamageTracker,
    ) {
        let cols = self.cols;
        let col_end = col_end.min(cols);
        if vis_row >= self.rows || col_start >= col_end {
            return;
        }
        self.sanitize_span_boundaries(vis_row, col_start, col_end, damage);
        let p = self.hot_phys(vis_row);
        let off = p * cols;
        if self.hot_overflow.is_some() {
            self.clear_hot_overflow_span(p, col_start, col_end);
        }
        if fill.is_empty() {
            if col_end == cols {
                let prev_len = (self.hot_meta[p].len as usize).min(cols);
                if col_start < prev_len {
                    zero_cells8_inline(
                        unsafe { self.hot.as_mut_ptr().add(off + col_start) },
                        prev_len - col_start,
                    );
                }
                if col_start == 0 {
                    self.hot_meta[p] = RowMeta::default();
                } else if (col_start as u16) < self.hot_meta[p].len {
                    self.hot_meta[p].len = col_start as u16;
                    self.hot_meta[p].set_wrapped(false);
                }
            } else {
                zero_cells8_inline(
                    unsafe { self.hot.as_mut_ptr().add(off + col_start) },
                    col_end - col_start,
                );
            }
        } else {
            if fill.style_id < OVERFLOW_ID16 as u32 && fill.hyperlink_id < OVERFLOW_ID16 as u32 {
                fill_cells8_non_empty(
                    &mut self.hot[off + col_start..off + col_end],
                    Cell8::from_cell_inline(fill),
                );
            } else {
                for c in col_start..col_end {
                    self.write_hot_cell_overflow(p, c, fill);
                }
            }
            if (col_end as u16) > self.hot_meta[p].len {
                self.hot_meta[p].len = col_end as u16;
            }
        }
        damage.mark_span(vis_row, col_start, col_end);
    }

    /// Erase entire visible viewport.
    pub fn clear_viewport(&mut self, fill: Cell, damage: &mut DamageTracker) {
        for r in 0..self.rows {
            let p = self.hot_phys(r);
            self.clear_hot_row_lazy(p, fill);
        }
        damage.mark_all_dirty();
    }

    /// Erase scrollback history while preserving the visible viewport.
    pub fn clear_scrollback(&mut self) {
        self.first_row += self.cold_rows;
        let budget = PAGE_ROWS * self.cols.clamp(32, 128);
        while let Some(mut p) = self.cold.pop_front() {
            if self.spare_cold.len() < 2 {
                p.reset_adaptive(budget);
                self.spare_cold.push(p);
            }
        }
        if self.cold.capacity() > 64 {
            self.cold.shrink_to(32);
        }
        self.cold_first_off = 0;
        self.cold_rows = 0;
        self.ring_limit = self.rows + self.scrollback_limit;
    }

    /// Insert `count` blank cells at `(vis_row, col)`, shifting right.
    pub fn insert_cells(
        &mut self,
        vis_row: usize,
        col: usize,
        count: usize,
        fill: Cell,
        damage: &mut DamageTracker,
    ) {
        if vis_row >= self.rows || col >= self.cols || count == 0 {
            return;
        }
        let cols = self.cols;
        let count = count.min(cols - col);
        let p = self.hot_phys(vis_row);
        let off = p * cols;
        // If inserting right on a WideSpacer, clear BOTH its Wide lead (col - 1) and the spacer (col)
        // BEFORE shifting right, so the spacer cannot be carried into `col + count` as an orphan!
        if col > 0 && self.hot[off + col].is_wide_spacer() {
            self.hot[off + col - 1] = Cell8::EMPTY;
            self.hot[off + col] = Cell8::EMPTY;
            if self.hot_overflow.is_some() {
                self.clear_hot_overflow_span(p, col - 1, col + 1);
            }
            damage.mark_cell(vis_row, col - 1);
        }
        let keep = cols - col - count;
        if keep > 0 {
            self.hot.copy_within(off + col..off + col + keep, off + col + count);
            let drop_container = if let Some(hot_ov) = &mut self.hot_overflow {
                if let Some(rov) = &mut hot_ov.rows[p] {
                    let mut new_s = FxHashMap::default();
                    let mut new_l = FxHashMap::default();
                    for (&k, &v) in &rov.styles {
                        let ku = k as usize;
                        if ku < col {
                            new_s.insert(k, v);
                        } else if ku + count < cols {
                            new_s.insert((ku + count) as u16, v);
                        }
                    }
                    for (&k, &v) in &rov.links {
                        let ku = k as usize;
                        if ku < col {
                            new_l.insert(k, v);
                        } else if ku + count < cols {
                            new_l.insert((ku + count) as u16, v);
                        }
                    }
                    rov.styles = new_s;
                    rov.links = new_l;
                    hot_ov.prune_row_if_empty(p);
                }
                hot_ov.is_all_empty()
            } else {
                false
            };
            if drop_container {
                self.hot_overflow = None;
            }
        } else if self.hot_overflow.is_some() {
            self.clear_hot_overflow_span(p, col, cols);
        }
        if fill.is_empty() {
            zero_cells8_inline(unsafe { self.hot.as_mut_ptr().add(off + col) }, count);
        } else if fill.style_id < OVERFLOW_ID16 as u32 && fill.hyperlink_id < OVERFLOW_ID16 as u32 {
            fill_cells8_non_empty(
                &mut self.hot[off + col..off + col + count],
                Cell8::from_cell_inline(fill),
            );
        } else {
            for c in col..col + count {
                self.write_hot_cell_overflow(p, c, fill);
            }
        }
        // If shifting pushed a wide lead char to `cols - 1` without its spacer, sanitize it
        if self.hot[off + cols - 1].is_wide() {
            self.hot[off + cols - 1] = Cell8::EMPTY;
            if self.hot_overflow.is_some() {
                self.clear_hot_overflow_span(p, cols - 1, cols);
            }
        }
        let new_len = ((self.hot_meta[p].len as usize) + count).min(cols) as u16;
        self.hot_meta[p].len = new_len.max((col + count) as u16);
        damage.mark_span(vis_row, col, cols);
    }

    /// Delete `count` cells at `(vis_row, col)`, shifting left and filling right tail with `fill`.
    pub fn delete_cells(
        &mut self,
        vis_row: usize,
        col: usize,
        count: usize,
        fill: Cell,
        damage: &mut DamageTracker,
    ) {
        if vis_row >= self.rows || col >= self.cols || count == 0 {
            return;
        }
        let cols = self.cols;
        let count = count.min(cols - col);
        let p = self.hot_phys(vis_row);
        let off = p * cols;
        // Left boundary `col`: if deleting starts on a WideSpacer, clear its orphaned Wide lead at `col - 1`.
        // Right boundary `col + count`: if the first kept cell is a WideSpacer, its Wide lead at `col + count - 1`
        // is being deleted, so clear `col + count` before shifting left (never touch a Wide lead at `col + count`!).
        self.sanitize_span_boundaries(vis_row, col, col + count, damage);
        let keep = cols - col - count;
        if keep > 0 {
            self.hot.copy_within(off + col + count..off + cols, off + col);
        }
        let drop_container = if let Some(hot_ov) = &mut self.hot_overflow {
            if let Some(rov) = &mut hot_ov.rows[p] {
                let mut new_s = FxHashMap::default();
                let mut new_l = FxHashMap::default();
                for (&k, &v) in &rov.styles {
                    let ku = k as usize;
                    if ku < col {
                        new_s.insert(k, v);
                    } else if ku >= col + count {
                        new_s.insert((ku - count) as u16, v);
                    }
                }
                for (&k, &v) in &rov.links {
                    let ku = k as usize;
                    if ku < col {
                        new_l.insert(k, v);
                    } else if ku >= col + count {
                        new_l.insert((ku - count) as u16, v);
                    }
                }
                rov.styles = new_s;
                rov.links = new_l;
                hot_ov.prune_row_if_empty(p);
            }
            hot_ov.is_all_empty()
        } else {
            false
        };
        if drop_container {
            self.hot_overflow = None;
        }
        if fill.is_empty() {
            zero_cells8_inline(unsafe { self.hot.as_mut_ptr().add(off + cols - count) }, count);
        } else if fill.style_id < OVERFLOW_ID16 as u32 && fill.hyperlink_id < OVERFLOW_ID16 as u32 {
            fill_cells8_non_empty(
                &mut self.hot[off + cols - count..off + cols],
                Cell8::from_cell_inline(fill),
            );
        } else {
            for c in (cols - count)..cols {
                self.write_hot_cell_overflow(p, c, fill);
            }
        }
        if !fill.is_empty() {
            self.hot_meta[p].len = cols as u16;
        }
        damage.mark_span(vis_row, col, cols);
    }

    // -------------------------------------------------------------------------
    // Resize & Non-Destructive Bounded Reflow
    // -------------------------------------------------------------------------

    /// Resize with non-destructive logical-line reflow (primary screen).
    /// Returns the new `(cursor_col, cursor_row)`.
    pub fn resize_reflow(
        &mut self,
        new_cols: usize,
        new_rows: usize,
        cursor_col: usize,
        cursor_row: usize,
    ) -> (usize, usize) {
        let (col, row) = self.resize_reflow_at(
            new_cols,
            new_rows,
            cursor_col.min(self.cols - 1),
            cursor_row,
        );
        (col.min(self.cols - 1), row)
    }

    /// The insertion point may be one past the right edge (delayed autowrap).
    /// Keep it distinct from a cursor positioned on the final cell.
    pub(crate) fn resize_reflow_at(
        &mut self,
        new_cols: usize,
        new_rows: usize,
        cursor_col: usize,
        cursor_row: usize,
    ) -> (usize, usize) {
        let new_cols = new_cols.max(1);
        let new_rows = new_rows.max(1);
        assert!(new_cols <= u16::MAX as usize && new_rows <= u16::MAX as usize);

        if new_cols == self.cols && new_rows == self.rows {
            return (cursor_col.min(new_cols), cursor_row.min(new_rows - 1));
        }

        let old_cols = self.cols;
        let old_rows = self.rows;
        let old_total = self.total_rows();
        let vis_base = self.cold_rows;
        let cursor_hist_row = vis_base + cursor_row.min(old_rows - 1);
        let cursor_col_clamped = cursor_col.min(old_cols);

        let base_limit = new_rows.saturating_add(self.scrollback_limit);
        let max_reflow_rows = if self.scrollback_limit == 0 {
            new_rows
        } else {
            let mem_cap = (MAX_REFLOW_CELLS / new_cols.max(1)).max(base_limit);
            base_limit.saturating_mul(4).min(mem_cap)
        };

        // Fast streaming Cell8 path (99.9999% of resizes when no overflow side-table exists):
        // Reflows directly in 8-byte Cell8 into recycled ColdPages with ZERO 12-byte expansion
        // and ZERO giant intermediate `flat_cells` allocation!
        if self.hot_overflow.is_none() && self.cold.iter().all(|p| p.overflow.is_none()) {
            return self.resize_reflow_fast_8b(
                new_cols,
                new_rows,
                cursor_hist_row,
                cursor_col_clamped,
                base_limit,
                max_reflow_rows,
            );
        }

        // General lossless path (preserves arbitrary u32 overflow side-tables across reflow)
        let mut flat_cells: Vec<Cell> = Vec::with_capacity(old_total * old_cols.min(96));
        let mut out_rows: Vec<(usize, usize, bool)> = Vec::with_capacity(old_total + 16);
        let mut line_buf: Vec<Cell> = Vec::with_capacity(old_cols * 4);
        let mut row_tmp: Vec<Cell> = Vec::with_capacity(old_cols);

        let mut new_cursor_row_idx: usize = 0;
        let mut new_cursor_col: usize = 0;
        let mut cursor_placed = false;

        let mut i = 0usize;
        while i < old_total {
            line_buf.clear();
            let mut cursor_char_off: Option<usize> = None;

            loop {
                let meta = self.history_meta(i);
                let wrapped = meta.is_wrapped();

                row_tmp.clear();
                if i < self.cold_rows {
                    let (pi, ri) = self.cold_loc(i);
                    let cp = &self.cold[pi];
                    let (s, e) = cp.row_range(ri);
                    let slice = &cp.cells[s..e];
                    row_tmp.resize(slice.len(), Cell::EMPTY);
                    unpack_slice_cold(slice, s as u32, cp.overflow.as_deref(), &mut row_tmp);
                } else {
                    let vis_r = i - self.cold_rows;
                    let p = self.hot_phys(vis_r);
                    let off = p * old_cols;
                    let slice = &self.hot[off..off + old_cols];
                    row_tmp.resize(old_cols, Cell::EMPTY);
                    unpack_slice_hot(slice, self.hot_row_ov(p), &mut row_tmp);
                }

                let mut len = if wrapped {
                    meta.wrapped_len(old_cols)
                } else {
                    let mut l = (meta.len as usize).min(row_tmp.len());
                    while l > 0 && row_tmp[l - 1].is_empty() {
                        l -= 1;
                    }
                    l
                };

                if i == cursor_hist_row {
                    cursor_char_off = Some(line_buf.len() + cursor_col_clamped);
                    if !wrapped && cursor_col_clamped >= len {
                        len = cursor_col_clamped.min(old_cols);
                    }
                }

                if len > row_tmp.len() {
                    row_tmp.resize(len, Cell::EMPTY);
                }

                line_buf.extend_from_slice(&row_tmp[..len]);
                if old_cols == 1 && new_cols > 1 && len == 1 {
                    let lead = line_buf.last_mut().unwrap();
                    if lead.word0 & Cell::REFLOW_WIDE != 0 {
                        restore_wide_word(&mut lead.word0);
                        let spacer = Cell::wide_spacer_z(
                            lead.style_id, lead.hyperlink_id, lead.semantic_zone(),
                        );
                        line_buf.push(spacer);
                        if i == cursor_hist_row && cursor_col_clamped == 1 {
                            cursor_char_off = Some(line_buf.len());
                        }
                    }
                }
                i += 1;
                if !wrapped || i >= old_total {
                    break;
                }
            }

            // Trim trailing empty cells unless cursor sits beyond them
            let min_keep = cursor_char_off.map_or(0, |o| o);
            while line_buf.len() > min_keep && line_buf.last().is_some_and(|c| c.is_empty()) {
                line_buf.pop();
            }

            // Reflow `line_buf` into `new_cols`-wide chunks
            let total_c = line_buf.len();
            if total_c == 0 {
                if cursor_char_off.is_some() {
                    new_cursor_row_idx = out_rows.len();
                    new_cursor_col = 0;
                    cursor_placed = true;
                }
                let start = flat_cells.len();
                out_rows.push((start, start, false));
                continue;
            }

            let mut off = 0usize;
            while off < total_c {
                if new_cols == 1 {
                    if line_buf[off].is_wide_spacer() {
                        off += 1;
                        continue;
                    }
                    let advance = if line_buf[off].is_wide()
                        && off + 1 < total_c
                        && line_buf[off + 1].is_wide_spacer()
                    {
                        2
                    } else {
                        1
                    };
                    let is_wrapped = off + advance < total_c;
                    if let Some(coff) = cursor_char_off {
                        if !cursor_placed && coff >= off && (coff < off + advance || !is_wrapped) {
                            new_cursor_row_idx = out_rows.len();
                            new_cursor_col = usize::from(coff >= off + advance);
                            cursor_placed = true;
                        }
                    }
                    let cell = if line_buf[off].is_wide() {
                        let mut cell = line_buf[off].downgrade_wide_to_narrow();
                        cell.word0 |= Cell::REFLOW_WIDE;
                        cell
                    } else {
                        line_buf[off]
                    };
                    let fstart = flat_cells.len();
                    flat_cells.push(cell);
                    out_rows.push((fstart, fstart + 1, is_wrapped));
                    off += advance;
                    continue;
                }
                let mut take = (total_c - off).min(new_cols);
                // Do not split a 2-column wide character across rows
                if take == new_cols
                    && off + take < total_c
                    && line_buf[off + take].is_wide_spacer()
                    && take > 1
                {
                    take -= 1;
                }
                let is_wrapped = off + take < total_c;
                if let Some(coff) = cursor_char_off {
                    if !cursor_placed && coff >= off && (coff < off + take || !is_wrapped) {
                        new_cursor_row_idx = out_rows.len();
                        new_cursor_col = (coff - off).min(new_cols);
                        cursor_placed = true;
                    }
                }
                let fstart = flat_cells.len();
                flat_cells.extend_from_slice(&line_buf[off..off + take]);
                let fend = flat_cells.len();
                out_rows.push((fstart, fend, is_wrapped));
                off += take;
            }
        }

        // Trim empty bottom rows below cursor if we have more rows than `new_rows`
        let cursor_floor = if cursor_placed {
            new_cursor_row_idx + 1
        } else {
            0
        };
        while out_rows.len() > new_rows && out_rows.len() > cursor_floor {
            let (s, e, w) = *out_rows.last().unwrap();
            if s == e && !w {
                out_rows.pop();
            } else {
                break;
            }
        }
        while out_rows.len() < new_rows {
            let p = flat_cells.len();
            out_rows.push((p, p, false));
        }

        // Enforce bounded reflow limit
        let drop_head = out_rows.len().saturating_sub(max_reflow_rows);
        let kept_rows = &out_rows[drop_head..];
        let total_kept = kept_rows.len();
        let new_cold_rows = total_kept - new_rows;

        // Rebuild cold pages cleanly, recycling old pages where possible
        let mut old_cold = std::mem::take(&mut self.cold);
        let mut spare = std::mem::take(&mut self.spare_cold);
        while let Some(mut p) = old_cold.pop_front() {
            p.reset();
            spare.push(p);
        }

        let mut new_cold = VecDeque::with_capacity((new_cold_rows + PAGE_MASK) >> PAGE_SHIFT);
        for chunk in kept_rows[..new_cold_rows].chunks(PAGE_ROWS) {
            let mut page = if let Some(p) = spare.pop() {
                p
            } else {
                ColdPage::new(new_cols.min(96))
            };
            for &(s, e, wrapped) in chunk {
                let m = RowMeta::reflowed(e - s, new_cols, wrapped);
                page.push_row_12(&flat_cells[s..e], m);
            }
            new_cold.push_back(page);
        }
        spare.truncate(2);

        // Rebuild hot viewport
        self.cols = new_cols;
        self.rows = new_rows;
        self.ring_limit = if total_kept > base_limit {
            total_kept
        } else {
            base_limit
        };
        self.hot.clear();
        self.hot.resize(new_rows * new_cols, Cell8::EMPTY);
        self.hot_meta.clear();
        self.hot_meta.resize(new_rows, RowMeta::default());
        self.hot_head = 0;
        self.hot_overflow = None;
        self.cold = new_cold;
        self.cold_first_off = 0;
        self.cold_rows = new_cold_rows;
        self.spare_cold = spare;

        for (r, &(s, e, wrapped)) in kept_rows[new_cold_rows..].iter().enumerate() {
            let slice = &flat_cells[s..e];
            let take = slice.len().min(new_cols);
            for (c, &cell) in slice[..take].iter().enumerate() {
                self.write_hot_cell(r, c, cell);
            }
            let m = RowMeta::reflowed(take, new_cols, wrapped);
            self.hot_meta[r] = m;
        }

        let final_cur_hist = new_cursor_row_idx.saturating_sub(drop_head);
        let vis_row = final_cur_hist
            .saturating_sub(new_cold_rows)
            .min(new_rows - 1);
        (new_cursor_col, vis_row)
    }

    /// Fast streaming Cell8 reflow (0 overflow side-tables, 0 12B unpack/repack, 0 `flat_cells` buffer).
    fn resize_reflow_fast_8b(
        &mut self,
        new_cols: usize,
        new_rows: usize,
        cursor_hist_row: usize,
        cursor_col_clamped: usize,
        base_limit: usize,
        max_reflow_rows: usize,
    ) -> (usize, usize) {
        let old_cols = self.cols;
        let old_total = self.total_rows();

        // Recycle existing cold pages directly into our output stream!
        let old_cold = std::mem::take(&mut self.cold);
        let old_cold_first = self.cold_first_off;
        let old_cold_rows = self.cold_rows;
        let mut spare = std::mem::take(&mut self.spare_cold);

        let mut out_pages: VecDeque<ColdPage> =
            VecDeque::with_capacity((old_total + PAGE_MASK) >> PAGE_SHIFT);
        let mut out_total: usize = 0;

        #[inline(always)]
        fn push_out_row(
            out_pages: &mut VecDeque<ColdPage>,
            out_total: &mut usize,
            spare: &mut Vec<ColdPage>,
            new_cols: usize,
            slice: &[Cell8],
            wrapped: bool,
        ) {
            if out_pages.back().map_or(true, |p| p.count >= PAGE_ROWS) {
                let page = if let Some(mut p) = spare.pop() {
                    p.reset();
                    p
                } else {
                    ColdPage::new(new_cols.min(96))
                };
                out_pages.push_back(page);
            }
            let m = RowMeta::reflowed(slice.len(), new_cols, wrapped);
            out_pages.back_mut().unwrap().push_row_8(slice, m, None);
            *out_total += 1;
        }

        let mut line_buf: Vec<Cell8> = Vec::with_capacity(old_cols * 4);
        let mut new_cursor_row_idx: usize = 0;
        let mut new_cursor_col: usize = 0;
        let mut cursor_placed = false;

        let mut i = 0usize;
        while i < old_total {
            line_buf.clear();
            let mut cursor_char_off: Option<usize> = None;

            loop {
                let (meta, slice): (RowMeta, &[Cell8]) = if i < old_cold_rows {
                    let abs = old_cold_first + i;
                    let cp = &old_cold[abs >> PAGE_SHIFT];
                    let ri = abs & PAGE_MASK;
                    let (s, e) = cp.row_range(ri);
                    (cp.meta[ri], &cp.cells[s..e])
                } else {
                    let vis_r = i - old_cold_rows;
                    let p = self.hot_phys(vis_r);
                    let off = p * old_cols;
                    (self.hot_meta[p], &self.hot[off..off + old_cols])
                };

                let wrapped = meta.is_wrapped();
                let mut len = if wrapped {
                    meta.wrapped_len(old_cols)
                } else {
                    let mut l = (meta.len as usize).min(slice.len());
                    while l > 0 && slice[l - 1].is_empty() {
                        l -= 1;
                    }
                    l
                };

                if i == cursor_hist_row {
                    cursor_char_off = Some(line_buf.len() + cursor_col_clamped);
                    if !wrapped && cursor_col_clamped >= len {
                        len = cursor_col_clamped.min(old_cols);
                    }
                }

                let take = len.min(slice.len());
                line_buf.extend_from_slice(&slice[..take]);
                if len > take {
                    line_buf.resize(line_buf.len() + (len - take), Cell8::EMPTY);
                }
                if old_cols == 1 && new_cols > 1 && len == 1 {
                    let lead = line_buf.last_mut().unwrap();
                    if lead.word0 & Cell::REFLOW_WIDE != 0 {
                        restore_wide_word(&mut lead.word0);
                        let spacer = Cell8::wide_spacer_z(
                            lead.style_id, lead.hyperlink_id, lead.to_cell_inline().semantic_zone(),
                        );
                        line_buf.push(spacer);
                        if i == cursor_hist_row && cursor_col_clamped == 1 {
                            cursor_char_off = Some(line_buf.len());
                        }
                    }
                }

                i += 1;
                if !wrapped || i >= old_total {
                    break;
                }
            }

            let min_keep = cursor_char_off.map_or(0, |o| o);
            while line_buf.len() > min_keep && line_buf.last().is_some_and(|c| c.is_empty()) {
                line_buf.pop();
            }

            let total_c = line_buf.len();
            if total_c == 0 {
                if cursor_char_off.is_some() {
                    new_cursor_row_idx = out_total;
                    new_cursor_col = 0;
                    cursor_placed = true;
                }
                push_out_row(&mut out_pages, &mut out_total, &mut spare, new_cols, &[], false);
                continue;
            }

            let mut off = 0usize;
            while off < total_c {
                if new_cols == 1 {
                    if line_buf[off].is_wide_spacer() {
                        off += 1;
                        continue;
                    }
                    let advance = if line_buf[off].is_wide()
                        && off + 1 < total_c
                        && line_buf[off + 1].is_wide_spacer()
                    {
                        2
                    } else {
                        1
                    };
                    let is_wrapped = off + advance < total_c;
                    if let Some(coff) = cursor_char_off {
                        if !cursor_placed && coff >= off && (coff < off + advance || !is_wrapped) {
                            new_cursor_row_idx = out_total;
                            new_cursor_col = usize::from(coff >= off + advance);
                            cursor_placed = true;
                        }
                    }
                    let cell = if line_buf[off].is_wide() {
                        let mut cell = line_buf[off].downgrade_wide_to_narrow();
                        cell.word0 |= Cell::REFLOW_WIDE;
                        cell
                    } else {
                        line_buf[off]
                    };
                    push_out_row(
                        &mut out_pages,
                        &mut out_total,
                        &mut spare,
                        new_cols,
                        &[cell],
                        is_wrapped,
                    );
                    off += advance;
                    continue;
                }
                let mut take = (total_c - off).min(new_cols);
                if take == new_cols
                    && off + take < total_c
                    && line_buf[off + take].is_wide_spacer()
                    && take > 1
                {
                    take -= 1;
                }
                let is_wrapped = off + take < total_c;
                if let Some(coff) = cursor_char_off {
                    if !cursor_placed && coff >= off && (coff < off + take || !is_wrapped) {
                        new_cursor_row_idx = out_total;
                        new_cursor_col = (coff - off).min(new_cols);
                        cursor_placed = true;
                    }
                }
                push_out_row(
                    &mut out_pages,
                    &mut out_total,
                    &mut spare,
                    new_cols,
                    &line_buf[off..off + take],
                    is_wrapped,
                );
                off += take;
            }
        }

        // Free old cold pages (keep up to 2 as spare)
        for mut p in old_cold {
            if spare.len() < 2 {
                p.reset();
                spare.push(p);
            }
        }

        // Trim empty bottom rows below cursor if we have more rows than `new_rows`
        let cursor_floor = if cursor_placed {
            new_cursor_row_idx + 1
        } else {
            0
        };
        while out_total > new_rows && out_total > cursor_floor {
            let last_page = out_pages.back_mut().unwrap();
            let ri = last_page.count - 1;
            let (s, e) = last_page.row_range(ri);
            if s == e && !last_page.meta[ri].is_wrapped() {
                last_page.count -= 1;
                out_total -= 1;
                if last_page.count == 0 {
                    let mut empty_p = out_pages.pop_back().unwrap();
                    if spare.len() < 2 {
                        empty_p.reset();
                        spare.push(empty_p);
                    }
                }
            } else {
                break;
            }
        }
        while out_total < new_rows {
            push_out_row(&mut out_pages, &mut out_total, &mut spare, new_cols, &[], false);
        }

        // Drop oldest rows beyond `max_reflow_rows`
        let drop_head = out_total.saturating_sub(max_reflow_rows);
        let mut first_off = drop_head;
        while first_off >= PAGE_ROWS {
            let mut old = out_pages.pop_front().unwrap();
            first_off -= PAGE_ROWS;
            if spare.len() < 2 {
                old.reset();
                spare.push(old);
            }
        }
        let total_kept = out_total - drop_head;
        let new_cold_rows = total_kept - new_rows;

        // Move the bottom `new_rows` from `out_pages` into `self.hot`!
        self.cols = new_cols;
        self.rows = new_rows;
        self.ring_limit = if total_kept > base_limit {
            total_kept
        } else {
            base_limit
        };
        self.hot.clear();
        self.hot.resize(new_rows * new_cols, Cell8::EMPTY);
        self.hot_meta.clear();
        self.hot_meta.resize(new_rows, RowMeta::default());
        self.hot_head = 0;
        self.hot_overflow = None;

        for r in 0..new_rows {
            let abs = first_off + new_cold_rows + r;
            let cp = &out_pages[abs >> PAGE_SHIFT];
            let ri = abs & PAGE_MASK;
            let (s, e) = cp.row_range(ri);
            let slice = &cp.cells[s..e];
            let take = slice.len().min(new_cols);
            let dst_off = r * new_cols;
            self.hot[dst_off..dst_off + take].copy_from_slice(&slice[..take]);
            let mut m = cp.meta[ri];
            m.len = take as u16;
            self.hot_meta[r] = m;
        }

        // Truncate `out_pages` to hold strictly the `new_cold_rows` scrollback rows!
        if new_cold_rows == 0 {
            for mut p in out_pages {
                if spare.len() < 2 {
                    p.reset();
                    spare.push(p);
                }
            }
            self.cold = VecDeque::new();
            self.cold_first_off = 0;
            self.cold_rows = 0;
        } else {
            let last_cold_abs = first_off + new_cold_rows - 1;
            let keep_pages = (last_cold_abs >> PAGE_SHIFT) + 1;
            while out_pages.len() > keep_pages {
                let mut p = out_pages.pop_back().unwrap();
                if spare.len() < 2 {
                    p.reset();
                    spare.push(p);
                }
            }
            let last_count = (last_cold_abs & PAGE_MASK) + 1;
            let lp = out_pages.back_mut().unwrap();
            lp.count = last_count;
            lp.cells.truncate(lp.offsets[last_count] as usize);
            self.cold = out_pages;
            self.cold_first_off = first_off;
            self.cold_rows = new_cold_rows;
        }
        spare.truncate(2);
        self.spare_cold = spare;

        let final_cur_hist = new_cursor_row_idx.saturating_sub(drop_head);
        let vis_row = final_cur_hist
            .saturating_sub(new_cold_rows)
            .min(new_rows - 1);
        (new_cursor_col, vis_row)
    }

    /// Resize without reflow (alternate screen: crop/pad visible viewport).
    pub fn resize_no_reflow(
        &mut self,
        new_cols: usize,
        new_rows: usize,
        cursor_col: usize,
        cursor_row: usize,
    ) -> (usize, usize) {
        let new_cols = new_cols.max(1);
        let new_rows = new_rows.max(1);
        assert!(new_cols <= u16::MAX as usize && new_rows <= u16::MAX as usize);
        let old_cols = self.cols;
        let old_rows = self.rows;

        let copy_rows = old_rows.min(new_rows);
        let copy_cols = old_cols.min(new_cols);
        let mut saved: Vec<(Vec<Cell>, RowMeta)> = Vec::with_capacity(copy_rows);
        for r in 0..copy_rows {
            let p = self.hot_phys(r);
            let off = p * old_cols;
            let mut row_c = vec![Cell::EMPTY; copy_cols];
            unpack_slice_hot(
                &self.hot[off..off + copy_cols],
                self.hot_row_ov(p),
                &mut row_c,
            );
            if copy_cols > 0 && row_c[copy_cols - 1].is_wide() {
                row_c[copy_cols - 1] = Cell::EMPTY;
            }
            let mut m = self.hot_meta[p];
            m.len = m.len.min(copy_cols as u16);
            saved.push((row_c, m));
        }

        self.cols = new_cols;
        self.rows = new_rows;
        self.ring_limit = new_rows;
        self.hot.clear();
        self.hot.resize(new_rows * new_cols, Cell8::EMPTY);
        self.hot_meta.clear();
        self.hot_meta.resize(new_rows, RowMeta::default());
        self.hot_head = 0;
        self.hot_overflow = None;
        self.cold.clear();
        self.cold_first_off = 0;
        self.cold_rows = 0;

        for (r, (row_c, m)) in saved.into_iter().enumerate() {
            for (c, cell) in row_c.into_iter().enumerate() {
                self.write_hot_cell(r, c, cell);
            }
            self.hot_meta[r] = m;
        }
        (cursor_col.min(new_cols - 1), cursor_row.min(new_rows - 1))
    }

    // -------------------------------------------------------------------------
    // GC helpers: mark & remap styles / graphemes / hyperlinks across hot + cold
    // -------------------------------------------------------------------------

    pub fn mark_live_styles(&self, live: &mut [bool]) {
        // 1. Hot viewport
        for p in 0..self.rows {
            let off = p * self.cols;
            let rov = self.hot_row_ov(p);
            for c in 0..self.cols {
                let sid = self.hot[off + c].style_id;
                let real = if sid == OVERFLOW_ID16 {
                    rov.and_then(|r| r.styles.get(&(c as u16)).copied())
                        .unwrap_or(0) as usize
                } else {
                    sid as usize
                };
                if real < live.len() {
                    live[real] = true;
                }
            }
        }
        // 2. Cold pages (respecting `cold_first_off` on page 0)
        for (pi, page) in self.cold.iter().enumerate() {
            let r_start = if pi == 0 { self.cold_first_off } else { 0 };
            if r_start >= page.count {
                continue;
            }
            let c_start = page.offsets[r_start] as usize;
            let c_end = page.offsets[page.count] as usize;
            let ov = page.overflow.as_deref();
            for pos in c_start..c_end {
                let sid = page.cells[pos].style_id;
                let real = if sid == OVERFLOW_ID16 {
                    ov.and_then(|o| o.styles.get(&(pos as u32)).copied())
                        .unwrap_or(0) as usize
                } else {
                    sid as usize
                };
                if real < live.len() {
                    live[real] = true;
                }
            }
        }
    }

    pub fn remap_styles(&mut self, remap: &[StyleId]) {
        // 1. Hot viewport
        for p in 0..self.rows {
            let off = p * self.cols;
            for c in 0..self.cols {
                let sid16 = self.hot[off + c].style_id;
                let old_id = if sid16 == OVERFLOW_ID16 {
                    self.hot_overflow
                        .as_deref()
                        .and_then(|ov| ov.rows[p].as_deref())
                        .and_then(|r| r.styles.get(&(c as u16)).copied())
                        .unwrap_or(0)
                } else {
                    sid16 as u32
                };
                let new_id = remap[old_id as usize];
                if new_id < OVERFLOW_ID16 as u32 {
                    self.hot[off + c].style_id = new_id as u16;
                    if sid16 == OVERFLOW_ID16 {
                        if let Some(hot_ov) = &mut self.hot_overflow {
                            if let Some(rov) = &mut hot_ov.rows[p] {
                                rov.styles.remove(&(c as u16));
                                hot_ov.prune_row_if_empty(p);
                            }
                        }
                    }
                } else {
                    self.hot[off + c].style_id = OVERFLOW_ID16;
                    let hot_ov = self
                        .hot_overflow
                        .get_or_insert_with(|| Box::new(HotOverflow::new(self.rows)));
                    let rov = hot_ov.row_mut_or_insert(p);
                    rov.styles.insert(c as u16, new_id);
                }
            }
        }
        if self.hot_overflow.as_deref().is_some_and(|ov| ov.is_all_empty()) {
            self.hot_overflow = None;
        }

        // 2. Cold pages
        for (pi, page) in self.cold.iter_mut().enumerate() {
            let r_start = if pi == 0 { self.cold_first_off } else { 0 };
            if r_start >= page.count {
                continue;
            }
            let c_start = page.offsets[r_start] as usize;
            let c_end = page.offsets[page.count] as usize;
            for pos in c_start..c_end {
                let sid16 = page.cells[pos].style_id;
                let old_id = if sid16 == OVERFLOW_ID16 {
                    page.overflow
                        .as_deref()
                        .and_then(|o| o.styles.get(&(pos as u32)).copied())
                        .unwrap_or(0)
                } else {
                    sid16 as u32
                };
                let new_id = remap[old_id as usize];
                if new_id < OVERFLOW_ID16 as u32 {
                    page.cells[pos].style_id = new_id as u16;
                    if sid16 == OVERFLOW_ID16 {
                        if let Some(ov) = &mut page.overflow {
                            ov.styles.remove(&(pos as u32));
                        }
                    }
                } else {
                    page.cells[pos].style_id = OVERFLOW_ID16;
                    let ov = page
                        .overflow
                        .get_or_insert_with(|| Box::new(ColdPageOverflow::default()));
                    ov.styles.insert(pos as u32, new_id);
                }
            }
            if page.overflow.as_deref().is_some_and(|o| o.is_empty()) {
                page.overflow = None;
            }
        }
    }

    pub fn mark_live_graphemes(&self, live: &mut [bool]) {
        for c in &self.hot {
            if let Some(gid) = c.grapheme_id() {
                if (gid as usize) < live.len() {
                    live[gid as usize] = true;
                }
            }
        }
        for (pi, page) in self.cold.iter().enumerate() {
            let r_start = if pi == 0 { self.cold_first_off } else { 0 };
            if r_start >= page.count {
                continue;
            }
            let c_start = page.offsets[r_start] as usize;
            let c_end = page.offsets[page.count] as usize;
            for c in &page.cells[c_start..c_end] {
                if let Some(gid) = c.grapheme_id() {
                    if (gid as usize) < live.len() {
                        live[gid as usize] = true;
                    }
                }
            }
        }
    }

    pub fn remap_graphemes(&mut self, remap: &[GraphemeId]) {
        for c in &mut self.hot {
            if let Some(gid) = c.grapheme_id() {
                c.set_grapheme_id(remap[gid as usize]);
            }
        }
        for (pi, page) in self.cold.iter_mut().enumerate() {
            let r_start = if pi == 0 { self.cold_first_off } else { 0 };
            if r_start >= page.count {
                continue;
            }
            let c_start = page.offsets[r_start] as usize;
            let c_end = page.offsets[page.count] as usize;
            for c in &mut page.cells[c_start..c_end] {
                if let Some(gid) = c.grapheme_id() {
                    c.set_grapheme_id(remap[gid as usize]);
                }
            }
        }
    }

    pub fn mark_live_hyperlinks(&self, live: &mut [bool]) {
        for p in 0..self.rows {
            let off = p * self.cols;
            let rov = self.hot_row_ov(p);
            for c in 0..self.cols {
                let hid = self.hot[off + c].hyperlink_id;
                let real = if hid == OVERFLOW_ID16 {
                    rov.and_then(|r| r.links.get(&(c as u16)).copied())
                        .unwrap_or(0) as usize
                } else {
                    hid as usize
                };
                if real < live.len() {
                    live[real] = true;
                }
            }
        }
        for (pi, page) in self.cold.iter().enumerate() {
            let r_start = if pi == 0 { self.cold_first_off } else { 0 };
            if r_start >= page.count {
                continue;
            }
            let c_start = page.offsets[r_start] as usize;
            let c_end = page.offsets[page.count] as usize;
            let ov = page.overflow.as_deref();
            for pos in c_start..c_end {
                let hid = page.cells[pos].hyperlink_id;
                let real = if hid == OVERFLOW_ID16 {
                    ov.and_then(|o| o.links.get(&(pos as u32)).copied())
                        .unwrap_or(0) as usize
                } else {
                    hid as usize
                };
                if real < live.len() {
                    live[real] = true;
                }
            }
        }
    }

    pub fn remap_hyperlinks(&mut self, remap: &[HyperlinkId]) {
        for p in 0..self.rows {
            let off = p * self.cols;
            for c in 0..self.cols {
                let hid16 = self.hot[off + c].hyperlink_id;
                let old_id = if hid16 == OVERFLOW_ID16 {
                    self.hot_overflow
                        .as_deref()
                        .and_then(|ov| ov.rows[p].as_deref())
                        .and_then(|r| r.links.get(&(c as u16)).copied())
                        .unwrap_or(0)
                } else {
                    hid16 as u32
                };
                let new_id = remap[old_id as usize];
                if new_id < OVERFLOW_ID16 as u32 {
                    self.hot[off + c].hyperlink_id = new_id as u16;
                    if hid16 == OVERFLOW_ID16 {
                        if let Some(hot_ov) = &mut self.hot_overflow {
                            if let Some(rov) = &mut hot_ov.rows[p] {
                                rov.links.remove(&(c as u16));
                                hot_ov.prune_row_if_empty(p);
                            }
                        }
                    }
                } else {
                    self.hot[off + c].hyperlink_id = OVERFLOW_ID16;
                    let hot_ov = self
                        .hot_overflow
                        .get_or_insert_with(|| Box::new(HotOverflow::new(self.rows)));
                    let rov = hot_ov.row_mut_or_insert(p);
                    rov.links.insert(c as u16, new_id);
                }
            }
        }
        if self.hot_overflow.as_deref().is_some_and(|ov| ov.is_all_empty()) {
            self.hot_overflow = None;
        }

        for (pi, page) in self.cold.iter_mut().enumerate() {
            let r_start = if pi == 0 { self.cold_first_off } else { 0 };
            if r_start >= page.count {
                continue;
            }
            let c_start = page.offsets[r_start] as usize;
            let c_end = page.offsets[page.count] as usize;
            for pos in c_start..c_end {
                let hid16 = page.cells[pos].hyperlink_id;
                let old_id = if hid16 == OVERFLOW_ID16 {
                    page.overflow
                        .as_deref()
                        .and_then(|o| o.links.get(&(pos as u32)).copied())
                        .unwrap_or(0)
                } else {
                    hid16 as u32
                };
                let new_id = remap[old_id as usize];
                if new_id < OVERFLOW_ID16 as u32 {
                    page.cells[pos].hyperlink_id = new_id as u16;
                    if hid16 == OVERFLOW_ID16 {
                        if let Some(ov) = &mut page.overflow {
                            ov.links.remove(&(pos as u32));
                        }
                    }
                } else {
                    page.cells[pos].hyperlink_id = OVERFLOW_ID16;
                    let ov = page
                        .overflow
                        .get_or_insert_with(|| Box::new(ColdPageOverflow::default()));
                    ov.links.insert(pos as u32, new_id);
                }
            }
            if page.overflow.as_deref().is_some_and(|o| o.is_empty()) {
                page.overflow = None;
            }
        }
    }
}
