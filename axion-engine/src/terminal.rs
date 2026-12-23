//! Headless `Terminal` state machine combining primary/alt `Grid`, `StyleTable`,
//! `GraphemeTable`, `HyperlinkTable`, `DamageTracker`, `Parser`, and `RenderSnapshot`.

use std::sync::OnceLock;
use bitflags::bitflags;
use unicode_width::UnicodeWidthChar;

use crate::cell::{
    Cell, Cell8, CellWidth, GraphemeId, GraphemeTable, Hyperlink, HyperlinkId, HyperlinkTable,
    PackedColor, Style, StyleFlags, StyleId, StyleTable, UnderlineStyle, OVERFLOW_ID16,
};
use crate::damage::{DamageReport, DamageTracker};
use crate::grid::Grid;
use crate::parser::{decode_utf8_inline, CsiParams, Parser, Perform};
use crate::snapshot::{CursorShape, CursorSnapshot, RenderSnapshot};

const MAX_RESPONSE_BYTES: usize = 65_536;
const MAX_TITLE_BYTES: usize = 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum Charset {
    #[default]
    Ascii,
    DecLineDrawing,
}

bitflags! {
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub struct TerminalModes: u32 {
        const AUTO_WRAP         = 1 << 0; // DECAWM (?7)
        const ORIGIN            = 1 << 1; // DECOM (?6)
        const CURSOR_VISIBLE    = 1 << 2; // DECTCEM (?25)
        const ALT_SCREEN        = 1 << 3; // ?1049 / ?47 / ?1047
        const INSERT            = 1 << 4; // IRM (4)
        const LINEFEED_NEWLINE  = 1 << 5; // LNM (20)
        const BRACKETED_PASTE   = 1 << 6; // ?2004
        const SYNC_OUTPUT       = 1 << 7; // ?2026 (BSU/ESU)
        const REVERSE_VIDEO     = 1 << 8; // DECSCNM (?5)
        const FOCUS_EVENTS      = 1 << 9; // ?1004
        const APP_CURSOR_KEYS   = 1 << 10; // DECCKM (?1)
        const SGR_MOUSE         = 1 << 11; // ?1006
        const MOUSE_DRAG        = 1 << 13;
        const MOUSE_MOTION      = 1 << 14;
        const MOUSE_REPORT      = 1 << 12; // ?1000/?1002/?1003
    }
}

impl Default for TerminalModes {
    fn default() -> Self {
        Self::AUTO_WRAP | Self::CURSOR_VISIBLE
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub struct SavedCursor {
    pub col: usize,
    pub row: usize,
    pub pen: Style,
    pub pen_id: StyleId,
    pub hyperlink_id: HyperlinkId,
    pub origin_mode: bool,
    pub auto_wrap: bool,
    pub g0: Charset,
    pub g1: Charset,
    pub shift_out: bool,
}

#[derive(Clone, Debug)]
pub struct TerminalConfig {
    pub cols: usize,
    pub rows: usize,
    pub scrollback: usize,
}

impl Default for TerminalConfig {
    fn default() -> Self {
        Self {
            cols: 120,
            rows: 36,
            scrollback: 10_000,
        }
    }
}

/// Core mutable terminal state (split from `Parser` so `Parser::advance` borrows `&mut TerminalState`).
pub struct TerminalState {
    pub primary: Grid,
    pub alt: Grid,
    pub styles: StyleTable,
    pub graphemes: GraphemeTable,
    pub hyperlinks: HyperlinkTable,
    pub damage: DamageTracker,

    pub modes: TerminalModes,
    pub cursor_col: usize,
    pub cursor_row: usize,
    pub cursor_shape: CursorShape,
    pub wrap_next: bool,

    pub pen: Style,
    pub pen_id: StyleId,
    /// Lazily cached background-only BCE style ID for `erase_bg` (0 = default bg).
    erase_bg: PackedColor,
    erase_style_id: StyleId,
    pub active_hyperlink: HyperlinkId,
    pub semantic_zone: u8,

    /// Inclusive scroll region `[scroll_top..=scroll_bottom]`.
    pub scroll_top: usize,
    pub scroll_bottom: usize,

    pub saved_primary: SavedCursor,
    // While on the alternate screen the saved insertion can be just past the margin.
    saved_primary_after_edge: bool,
    pub saved_alt: SavedCursor,

    pub g0: Charset,
    pub g1: Charset,
    pub shift_out: bool,

    /// Last printed character (for CSI `b` REP and combining mark attachment).
    last_char: Option<char>,
    last_cell_pos: Option<(usize, usize)>,
    /// True if the previous cell holds an unpaired Regional Indicator (first half of flag pair).
    last_was_ri_odd: bool,
    /// Reusable scratch buffer for composing multi-codepoint grapheme clusters without mallocs!
    grapheme_scratch: String,
    /// Last `viewport_offset` passed to `snapshot_into` so scroll-position transitions always mark full_dirty.
    last_snapshot_vp_off: usize,
    /// Invalidates external row anchors across screen switches, resets and reflow.
    pub screen_epoch: u64,

    tab_stops: Vec<bool>,
    pub title: String,
    pub response_buf: Vec<u8>,
    pub bell_count: u64,
    pub sync_output_frames: u64,
}

impl TerminalState {
    pub fn new(cfg: &TerminalConfig) -> Self {
        let cols = cfg.cols.max(1);
        let rows = cfg.rows.max(1);
        let mut tab_stops = vec![false; cols];
        for c in (8..cols).step_by(8) {
            tab_stops[c] = true;
        }
        Self {
            primary: Grid::new(cols, rows, cfg.scrollback),
            alt: Grid::new(cols, rows, 0),
            styles: StyleTable::new(),
            graphemes: GraphemeTable::new(),
            hyperlinks: HyperlinkTable::new(),
            damage: DamageTracker::new(cols, rows),
            modes: TerminalModes::default(),
            cursor_col: 0,
            cursor_row: 0,
            cursor_shape: CursorShape::Block,
            wrap_next: false,
            pen: Style::DEFAULT,
            pen_id: 0,
            erase_bg: PackedColor::DEFAULT,
            erase_style_id: 0,
            active_hyperlink: 0,
            semantic_zone: 0,
            scroll_top: 0,
            scroll_bottom: rows - 1,
            saved_primary: SavedCursor::default(),
            saved_primary_after_edge: false,
            saved_alt: SavedCursor::default(),
            g0: Charset::Ascii,
            g1: Charset::Ascii,
            shift_out: false,
            last_char: None,
            last_cell_pos: None,
            last_was_ri_odd: false,
            grapheme_scratch: String::with_capacity(64),
            last_snapshot_vp_off: 0,
            screen_epoch: 0,
            tab_stops,
            title: String::new(),
            response_buf: Vec::with_capacity(256),
            bell_count: 0,
            sync_output_frames: 0,
        }
    }

    #[inline(always)]
    pub fn is_alt(&self) -> bool {
        self.modes.contains(TerminalModes::ALT_SCREEN)
    }

    #[inline(always)]
    pub fn active_grid(&self) -> &Grid {
        if self.is_alt() {
            &self.alt
        } else {
            &self.primary
        }
    }

    #[inline(always)]
    pub fn active_grid_mut(&mut self) -> &mut Grid {
        if self.is_alt() {
            &mut self.alt
        } else {
            &mut self.primary
        }
    }

    #[inline(always)]
    pub fn cols(&self) -> usize {
        self.primary.cols()
    }

    #[inline(always)]
    pub fn rows(&self) -> usize {
        self.primary.rows()
    }

    #[inline(always)]
    fn active_charset(&self) -> Charset {
        if self.shift_out { self.g1 } else { self.g0 }
    }

    /// Standards-compliant Background Color Erase (ECMA-48 / VT520 / xterm / Ghostty / Foot / Alacritty):
    /// erased cells carry ONLY the active background color (never foreground, bold, underline, etc.).
    /// Computed lazily on demand so SGR-heavy streams without colored erases pay ZERO extra hash lookups.
    #[inline(always)]
    fn erase_cell(&mut self) -> Cell {
        let bg = self.pen.bg;
        if bg.is_default() {
            return Cell::EMPTY;
        }
        if bg != self.erase_bg {
            let mut bg_only = Style::DEFAULT;
            bg_only.bg = bg;
            self.erase_style_id = self.intern_style(bg_only);
            self.erase_bg = bg;
        }
        Cell::blank_with_style(self.erase_style_id)
    }

    #[inline(always)]
    fn intern_style(&mut self, style: Style) -> StyleId {
        if let Some(id) = self.styles.try_intern(style) {
            return id;
        }
        self.gc_styles();
        self.styles.intern_unbounded(style)
    }

    #[cold]
    fn gc_styles(&mut self) {
        let mut live = vec![false; self.styles.len()];
        self.primary.mark_live_styles(&mut live);
        self.alt.mark_live_styles(&mut live);
        for sid in [
            self.pen_id,
            self.erase_style_id,
            self.saved_primary.pen_id,
            self.saved_alt.pen_id,
        ] {
            if (sid as usize) < live.len() {
                live[sid as usize] = true;
            }
        }
        let remap = self.styles.compact(&live);
        if remap.is_empty() {
            return;
        }
        self.primary.remap_styles(&remap);
        self.alt.remap_styles(&remap);
        self.pen_id = remap[self.pen_id as usize];
        self.erase_style_id = remap[self.erase_style_id as usize];
        self.saved_primary.pen_id = remap[self.saved_primary.pen_id as usize];
        self.saved_alt.pen_id = remap[self.saved_alt.pen_id as usize];
    }

    fn intern_grapheme(&mut self, s: &str) -> Option<GraphemeId> {
        if let Some(id) = self.graphemes.try_intern(s) {
            return Some(id);
        }
        self.gc_graphemes();
        self.graphemes.intern_unbounded(s)
    }

    #[cold]
    fn gc_graphemes(&mut self) {
        let mut live = vec![false; self.graphemes.len()];
        self.primary.mark_live_graphemes(&mut live);
        self.alt.mark_live_graphemes(&mut live);
        let remap = self.graphemes.compact(&live);
        if remap.is_empty() {
            return;
        }
        self.primary.remap_graphemes(&remap);
        self.alt.remap_graphemes(&remap);
    }

    fn intern_hyperlink(&mut self, id: &str, uri: &str) -> HyperlinkId {
        if let Some(hid) = self.hyperlinks.try_intern(id, uri) {
            return hid;
        }
        self.gc_hyperlinks();
        self.hyperlinks.intern_unbounded(id, uri)
    }

    #[cold]
    fn gc_hyperlinks(&mut self) {
        let mut live = vec![false; self.hyperlinks.len()];
        self.primary.mark_live_hyperlinks(&mut live);
        self.alt.mark_live_hyperlinks(&mut live);
        for hid in [
            self.active_hyperlink,
            self.saved_primary.hyperlink_id,
            self.saved_alt.hyperlink_id,
        ] {
            if (hid as usize) < live.len() {
                live[hid as usize] = true;
            }
        }
        let remap = self.hyperlinks.compact(&live);
        if remap.is_empty() {
            return;
        }
        self.primary.remap_hyperlinks(&remap);
        self.alt.remap_hyperlinks(&remap);
        self.active_hyperlink = remap[self.active_hyperlink as usize];
        self.saved_primary.hyperlink_id = remap[self.saved_primary.hyperlink_id as usize];
        self.saved_alt.hyperlink_id = remap[self.saved_alt.hyperlink_id as usize];
    }

    #[inline(always)]
    fn sync_pen_id(&mut self) {
        self.pen_id = self.intern_style(self.pen);
    }

    #[inline(always)]
    fn linefeed(&mut self, is_wrap: bool) {
        let is_alt = self.is_alt();
        if is_wrap {
            let row = self.cursor_row;
            // Only a wide glyph can wrap before the last cell is filled.
            let cols = self.cols();
            let grid = if is_alt { &mut self.alt } else { &mut self.primary };
            let padded = !self.wrap_next && grid.visible_cell(row, cols - 1).is_empty();
            let meta = grid.visible_meta_mut(row);
            if padded {
                // Editing (e.g. DCH) can leave len at the old high-water mark.
                meta.len = meta.len.min((cols - 1) as u16);
            }
            meta.set_wrap_padding(padded);
        }
        self.wrap_next = false;
        self.last_cell_pos = None;
        self.last_was_ri_odd = false;
        if self.cursor_row == self.scroll_bottom {
            let fill = self.erase_cell();
            let top = self.scroll_top;
            let bot = self.scroll_bottom;
            if is_alt {
                self.alt.scroll_up_region(top, bot, 1, fill, &mut self.damage);
            } else {
                self.primary
                    .scroll_up_region(top, bot, 1, fill, &mut self.damage);
            }
        } else if self.cursor_row + 1 < self.rows() {
            self.cursor_row += 1;
        }
    }

    #[inline(always)]
    fn reverse_index(&mut self) {
        self.wrap_next = false;
        self.last_cell_pos = None;
        self.last_was_ri_odd = false;
        if self.cursor_row == self.scroll_top {
            let fill = self.erase_cell();
            let top = self.scroll_top;
            let bot = self.scroll_bottom;
            if self.is_alt() {
                self.alt
                    .scroll_down_region(top, bot, 1, fill, &mut self.damage);
            } else {
                self.primary
                    .scroll_down_region(top, bot, 1, fill, &mut self.damage);
            }
        } else if self.cursor_row > 0 {
            self.cursor_row -= 1;
        }
    }

    fn save_cursor(&mut self) {
        let snap = SavedCursor {
            col: self.cursor_col,
            row: self.cursor_row,
            pen: self.pen,
            pen_id: self.pen_id,
            hyperlink_id: self.active_hyperlink,
            origin_mode: self.modes.contains(TerminalModes::ORIGIN),
            auto_wrap: self.modes.contains(TerminalModes::AUTO_WRAP),
            g0: self.g0,
            g1: self.g1,
            shift_out: self.shift_out,
        };
        if self.is_alt() {
            self.saved_alt = snap;
        } else {
            self.saved_primary = snap;
        }
    }

    fn restore_cursor(&mut self) {
        let snap = if self.is_alt() {
            self.saved_alt
        } else {
            self.saved_primary
        };
        self.cursor_col = snap.col.min(self.cols() - 1);
        self.cursor_row = snap.row.min(self.rows() - 1);
        self.pen = snap.pen;
        self.pen_id = snap.pen_id;
        self.active_hyperlink = snap.hyperlink_id;
        self.modes.set(TerminalModes::ORIGIN, snap.origin_mode);
        self.modes.set(TerminalModes::AUTO_WRAP, snap.auto_wrap);
        self.g0 = snap.g0;
        self.g1 = snap.g1;
        self.shift_out = snap.shift_out;
        self.wrap_next = false;
        self.last_cell_pos = None;
        self.last_was_ri_odd = false;
    }

    fn enter_alt_screen(&mut self, save_cur: bool, clear: bool) {
        if save_cur {
            self.save_cursor();
        }
        if !self.is_alt() {
            self.screen_epoch += 1;
            self.saved_primary_after_edge = save_cur && self.wrap_next;
            self.modes.insert(TerminalModes::ALT_SCREEN);
            self.scroll_top = 0;
            self.scroll_bottom = self.rows() - 1;
            self.wrap_next = false;
            self.last_cell_pos = None;
            self.last_was_ri_odd = false;
            if clear {
                self.alt.clear_viewport(Cell::EMPTY, &mut self.damage);
                self.cursor_col = 0;
                self.cursor_row = 0;
            }
            self.damage.mark_all_dirty();
        }
    }

    fn leave_alt_screen(&mut self, restore_cur: bool) {
        if self.is_alt() {
            self.screen_epoch += 1;
            self.modes.remove(TerminalModes::ALT_SCREEN);
            self.scroll_top = 0;
            self.scroll_bottom = self.rows() - 1;
            self.wrap_next = false;
            self.last_cell_pos = None;
            self.last_was_ri_odd = false;
            if restore_cur {
                self.restore_cursor();
                self.wrap_next = self.saved_primary_after_edge && self.saved_primary.auto_wrap;
            }
            self.damage.mark_all_dirty();
        }
    }

    /// Attach a zero-width combining mark, VS16, ZWJ, skin-tone modifier, or second Regional Indicator
    /// to the previous cell, preserving style, hyperlink, and semantic zone.
    fn append_to_previous_cell(&mut self, ch: char, force_wide: bool) -> bool {
        let Some((row, col)) = self.last_cell_pos else {
            return false;
        };
        if row >= self.rows() || col >= self.cols() {
            return false;
        }
        let cell = self.active_grid().visible_cell(row, col);
        if cell.is_empty() || cell.is_wide_spacer() {
            return false;
        }

        // Compose extended grapheme string inside reusable `grapheme_scratch` (0 allocs!)
        self.grapheme_scratch.clear();
        let first_ch: Option<char>;
        if let Some(gid) = cell.grapheme_id() {
            let existing = self.graphemes.get(gid);
            first_ch = existing.chars().next();
            self.grapheme_scratch.push_str(existing);
        } else if let Some(base) = cell.inline_char() {
            first_ch = Some(base);
            self.grapheme_scratch.push(base);
        } else {
            first_ch = None;
        }
        // Guard against unbounded combining-mark floods (DoS / u16 span cap): cap per-cell cluster to 256 bytes.
        const MAX_GRAPHEME_BYTES: usize = 256;
        if self.grapheme_scratch.len() + ch.len_utf8() > MAX_GRAPHEME_BYTES {
            return false;
        }
        self.grapheme_scratch.push(ch);

        // Determine if this attachment upgrades display width from 1 -> 2:
        // - `force_wide` (e.g. second Regional Indicator completing a flag pair like `🇯🇵`)
        // - VS16 (`\u{FE0F}`) ONLY on valid Emoji Variation Selector bases (never plain ASCII!)
        let mut width_kind = cell.width_kind();
        let should_widen = force_wide
            || (ch == '\u{FE0F}' && first_ch.is_some_and(is_emoji_vs16_base));
        if should_widen && width_kind == CellWidth::Narrow && col + 1 < self.cols() {
            width_kind = CellWidth::Wide;
        }

        let scratch = std::mem::take(&mut self.grapheme_scratch);
        let gid = self.intern_grapheme(&scratch);
        self.grapheme_scratch = scratch;
        let Some(gid) = gid else {
            // Hard 21-bit GraphemeTable ceiling saturated: preserve existing base cell intact!
            return false;
        };
        let zone = cell.semantic_zone();
        let mut new_cell =
            Cell::from_grapheme_z(gid, width_kind, cell.style_id, cell.hyperlink_id, zone);
        new_cell.word0 |= cell.word0 & Cell::REFLOW_WIDE;

        if width_kind == CellWidth::Wide {
            let spacer = Cell::wide_spacer_z(cell.style_id, cell.hyperlink_id, zone);
            if self.is_alt() {
                self.alt
                    .set_wide_cell(row, col, new_cell, spacer, &mut self.damage);
            } else {
                self.primary
                    .set_wide_cell(row, col, new_cell, spacer, &mut self.damage);
            }
            if cell.width_kind() != CellWidth::Wide && self.cursor_col == col + 1 {
                if col + 2 < self.cols() {
                    self.cursor_col = col + 2;
                } else {
                    self.cursor_col = self.cols() - 1;
                    self.wrap_next = self.modes.contains(TerminalModes::AUTO_WRAP);
                }
            }
        } else if self.is_alt() {
            self.alt.set_narrow_cell(row, col, new_cell, &mut self.damage);
        } else {
            self.primary
                .set_narrow_cell(row, col, new_cell, &mut self.damage);
        }
        true
    }

    pub fn resize(&mut self, new_cols: usize, new_rows: usize) {
        let new_cols = new_cols.max(1);
        let new_rows = new_rows.max(1);
        if new_cols == self.cols() && new_rows == self.rows() {
            return;
        }

        self.screen_epoch += 1;
        if self.is_alt() {
            // The hidden primary screen has the same insertion-point
            // semantics as the active one, including delayed autowrap.
            let saved = &mut self.saved_primary;
            let insertion_col = saved.col.saturating_add(usize::from(self.saved_primary_after_edge));
            let (pcx, pcy) = self.primary.resize_reflow_at(
                new_cols, new_rows, insertion_col, saved.row,
            );
            self.saved_primary_after_edge = pcx == new_cols;
            saved.col = pcx.min(new_cols - 1);
            saved.row = pcy;
            // The alternate viewport still crops. Preserve an insertion exactly
            // at its new edge, but never wrap on behalf of discarded content.
            let insertion_col = self.cursor_col.saturating_add(usize::from(self.wrap_next));
            let (acx, acy) = self.alt.resize_no_reflow(
                new_cols, new_rows, insertion_col, self.cursor_row,
            );
            self.cursor_col = acx;
            self.cursor_row = acy;
            self.wrap_next = insertion_col == new_cols && self.modes.contains(TerminalModes::AUTO_WRAP);
        } else {
            let insertion_col = self.cursor_col.saturating_add(usize::from(self.wrap_next));
            let (pcx, pcy) = self.primary.resize_reflow_at(
                new_cols, new_rows, insertion_col, self.cursor_row,
            );
            self.wrap_next = pcx == new_cols && self.modes.contains(TerminalModes::AUTO_WRAP);
            self.cursor_col = pcx.min(new_cols - 1);
            self.cursor_row = pcy;
            let (acx, acy) = self.alt.resize_no_reflow(
                new_cols,
                new_rows,
                self.saved_alt.col,
                self.saved_alt.row,
            );
            self.saved_alt.col = acx;
            self.saved_alt.row = acy;
        }

        self.scroll_top = 0;
        self.scroll_bottom = new_rows - 1;
        self.last_cell_pos = None;
        self.last_was_ri_odd = false;
        self.tab_stops.clear();
        self.tab_stops.resize(new_cols, false);
        for c in (8..new_cols).step_by(8) {
            self.tab_stops[c] = true;
        }
        self.damage.resize(new_cols, new_rows);
    }

    #[inline(always)]
    fn handle_sgr(&mut self, params: &CsiParams) {
        self.handle_sgr_slice(&params.values[..params.len], params.is_sub_mask);
    }

    #[inline(always)]
    fn handle_sgr_slice(&mut self, values: &[u16], is_sub_mask: u32) {
        let len = values.len();
        if len == 0 || (len == 1 && values[0] == 0) {
            self.pen = Style::DEFAULT;
            self.pen_id = 0;
            return;
        }
        let prev_pen = self.pen;
        let mut i = 0;
        while i < len {
            let code = unsafe { *values.get_unchecked(i) };
            match code {
                0 => self.pen = Style::DEFAULT,
                1 => self.pen.flags.insert(StyleFlags::BOLD),
                2 => self.pen.flags.insert(StyleFlags::DIM),
                3 => self.pen.flags.insert(StyleFlags::ITALIC),
                4 => {
                    // Support CSI 4:N underline styles (single/double/curly/dotted/dashed)
                    if i + 1 < len && ((is_sub_mask >> (i + 1)) & 1) != 0 {
                        self.pen
                            .flags
                            .set_underline_style(UnderlineStyle::from_u8(values[i + 1] as u8));
                        i += 2;
                        continue;
                    } else {
                        self.pen.flags.set_underline_style(UnderlineStyle::Single);
                    }
                }
                5 => self.pen.flags.insert(StyleFlags::BLINK_SLOW),
                6 => self.pen.flags.insert(StyleFlags::BLINK_RAPID),
                7 => self.pen.flags.insert(StyleFlags::INVERSE),
                8 => self.pen.flags.insert(StyleFlags::HIDDEN),
                9 => self.pen.flags.insert(StyleFlags::STRIKETHROUGH),
                21 => self.pen.flags.set_underline_style(UnderlineStyle::Double),
                22 => self.pen.flags.remove(StyleFlags::BOLD | StyleFlags::DIM),
                23 => self.pen.flags.remove(StyleFlags::ITALIC),
                24 => self.pen.flags.set_underline_style(UnderlineStyle::None),
                25 => self
                    .pen
                    .flags
                    .remove(StyleFlags::BLINK_SLOW | StyleFlags::BLINK_RAPID),
                27 => self.pen.flags.remove(StyleFlags::INVERSE),
                28 => self.pen.flags.remove(StyleFlags::HIDDEN),
                29 => self.pen.flags.remove(StyleFlags::STRIKETHROUGH),
                30..=37 => self.pen.fg = PackedColor::indexed((code - 30) as u8),
                38 => {
                    if let Some((col, consumed)) = parse_extended_color_slice(values, is_sub_mask, i) {
                        self.pen.fg = col;
                        i += consumed;
                        continue;
                    }
                }
                39 => self.pen.fg = PackedColor::DEFAULT,
                40..=47 => self.pen.bg = PackedColor::indexed((code - 40) as u8),
                48 => {
                    if let Some((col, consumed)) = parse_extended_color_slice(values, is_sub_mask, i) {
                        self.pen.bg = col;
                        i += consumed;
                        continue;
                    }
                }
                49 => self.pen.bg = PackedColor::DEFAULT,
                53 => self.pen.flags.insert(StyleFlags::OVERLINE),
                55 => self.pen.flags.remove(StyleFlags::OVERLINE),
                58 => {
                    if let Some((col, consumed)) = parse_extended_color_slice(values, is_sub_mask, i) {
                        self.pen.underline_color = col;
                        i += consumed;
                        continue;
                    }
                }
                59 => self.pen.underline_color = PackedColor::DEFAULT,
                90..=97 => self.pen.fg = PackedColor::indexed((code - 90 + 8) as u8),
                100..=107 => self.pen.bg = PackedColor::indexed((code - 100 + 8) as u8),
                _ => {}
            }
            i += 1;
        }
        if self.pen != prev_pen {
            self.sync_pen_id();
        }
    }

    fn handle_dec_private_mode(&mut self, params: &CsiParams, enable: bool) {
        for i in 0..params.len {
            match params.values[i] {
                1 => self.modes.set(TerminalModes::APP_CURSOR_KEYS, enable),
                5 => {
                    if self.modes.contains(TerminalModes::REVERSE_VIDEO) != enable {
                        self.modes.set(TerminalModes::REVERSE_VIDEO, enable);
                        self.damage.mark_all_dirty();
                    }
                }
                6 => {
                    self.modes.set(TerminalModes::ORIGIN, enable);
                    self.cursor_col = 0;
                    self.cursor_row = if enable { self.scroll_top } else { 0 };
                    self.wrap_next = false;
                }
                7 => self.modes.set(TerminalModes::AUTO_WRAP, enable),
                25 => self.modes.set(TerminalModes::CURSOR_VISIBLE, enable),
                47 => {
                    if enable {
                        self.enter_alt_screen(false, false);
                    } else {
                        self.leave_alt_screen(false);
                    }
                }
                1000 | 1002 | 1003 => {
                    self.modes.set(TerminalModes::MOUSE_REPORT, enable);
                    self.modes.set(TerminalModes::MOUSE_DRAG, enable && params.values[i] == 1002);
                    self.modes.set(TerminalModes::MOUSE_MOTION, enable && params.values[i] == 1003);
                }
                1004 => self.modes.set(TerminalModes::FOCUS_EVENTS, enable),
                1006 => self.modes.set(TerminalModes::SGR_MOUSE, enable),
                1047 => {
                    if enable {
                        self.enter_alt_screen(false, true);
                    } else {
                        self.leave_alt_screen(false);
                    }
                }
                1048 => {
                    if enable {
                        self.save_cursor();
                    } else {
                        self.restore_cursor();
                    }
                }
                1049 => {
                    if enable {
                        self.enter_alt_screen(true, true);
                    } else {
                        self.leave_alt_screen(true);
                    }
                }
                2004 => self.modes.set(TerminalModes::BRACKETED_PASTE, enable),
                2026 => {
                    self.modes.set(TerminalModes::SYNC_OUTPUT, enable);
                    if !enable {
                        self.sync_output_frames += 1;
                    }
                }
                _ => {}
            }
        }
    }

    #[inline(always)]
    fn push_response(&mut self, bytes: &[u8]) {
        if self.response_buf.len().saturating_add(bytes.len()) <= MAX_RESPONSE_BYTES {
            self.response_buf.extend_from_slice(bytes);
        }
    }

    fn full_reset(&mut self) {
        self.screen_epoch += 1;
        let cols = self.cols();
        let rows = self.rows();
        self.modes = TerminalModes::default();
        self.pen = Style::DEFAULT;
        self.pen_id = 0;
        self.erase_bg = PackedColor::DEFAULT;
        self.erase_style_id = 0;
        self.active_hyperlink = 0;
        self.semantic_zone = 0;
        self.cursor_col = 0;
        self.cursor_row = 0;
        self.cursor_shape = CursorShape::Block;
        self.wrap_next = false;
        self.scroll_top = 0;
        self.scroll_bottom = rows - 1;
        self.saved_primary = SavedCursor::default();
        self.saved_primary_after_edge = false;
        self.saved_alt = SavedCursor::default();
        self.g0 = Charset::Ascii;
        self.g1 = Charset::Ascii;
        self.shift_out = false;
        self.last_char = None;
        self.last_cell_pos = None;
        self.last_was_ri_odd = false;
        self.title.clear();
        self.primary.clear_viewport(Cell::EMPTY, &mut self.damage);
        self.alt.clear_viewport(Cell::EMPTY, &mut self.damage);
        self.tab_stops.clear();
        self.tab_stops.resize(cols, false);
        for c in (8..cols).step_by(8) {
            self.tab_stops[c] = true;
        }
        self.gc_styles();
        self.gc_graphemes();
        self.gc_hyperlinks();
        self.damage.mark_all_dirty();
    }

    /// Format a visible row as UTF-8 text with trailing spaces trimmed.
    pub fn visible_row_text(&self, vis_row: usize) -> String {
        let mut out = self.visible_row_text_raw(vis_row);
        let trimmed = out.trim_end_matches(' ').len();
        out.truncate(trimmed);
        out
    }

    /// Format a visible row as exact fixed-width UTF-8 text (including trailing spaces).
    pub fn visible_row_text_raw(&self, vis_row: usize) -> String {
        let row = self.active_grid().visible_row_raw(vis_row);
        let mut out = String::with_capacity(row.len());
        for cell in row {
            if cell.is_wide_spacer() {
                continue;
            }
            if let Some(gid) = cell.grapheme_id() {
                out.push_str(self.graphemes.get(gid));
            } else if let Some(ch) = cell.inline_char() {
                out.push(ch);
            }
        }
        out
    }

    pub fn cell_style(&self, cell: Cell) -> Style {
        self.styles.get(cell.style_id)
    }

    pub fn cell_hyperlink(&self, cell: Cell) -> Option<Hyperlink<'_>> {
        self.hyperlinks.get(cell.hyperlink_id)
    }

    /// Extract a lock-minimal read-only `RenderSnapshot` (copies only the visible viewport).
    pub fn snapshot_into(&mut self, snap: &mut RenderSnapshot, viewport_offset: usize) {
        let cols = self.cols();
        let rows = self.rows();
        let is_alt = self.is_alt();
        let sb_len = if is_alt { 0 } else { self.primary.scrollback_len() };
        let vp_off = viewport_offset.min(sb_len);
        let prev_snap_vp_off = snap.viewport_offset;
        let had_prior_snap = snap.cols != 0 && snap.rows != 0;

        snap.cols = cols;
        snap.rows = rows;
        snap.viewport_offset = vp_off;
        snap.total_scrollback = sb_len;
        snap.first_row = self.active_grid().first_row();
        snap.screen_epoch = self.screen_epoch;
        snap.row_meta.clear();
        snap.cursor = CursorSnapshot {
            col: self.cursor_col,
            row: self.cursor_row,
            visible: self.modes.contains(TerminalModes::CURSOR_VISIBLE) && vp_off == 0,
            shape: self.cursor_shape,
        };
        snap.reverse_video = self.modes.contains(TerminalModes::REVERSE_VIDEO);

        snap.cells.resize(rows * cols, Cell::EMPTY);
        if is_alt || vp_off == 0 {
            let grid = self.active_grid();
            for r in 0..rows {
                let dst = r * cols;
                snap.row_meta.push(grid.visible_meta(r));
                grid.copy_visible_row(r, &mut snap.cells[dst..dst + cols]);
            }
        } else {
            let start_hist = sb_len - vp_off;
            for r in 0..rows {
                let dst = r * cols;
                snap.row_meta.push(self.primary.history_meta(start_hist + r));
                self.primary
                    .copy_history_row(start_hist + r, &mut snap.cells[dst..dst + cols]);
            }
        }

        snap.styles = self.styles.snapshot();
        snap.graphemes = self.graphemes.snapshot();
        snap.hyperlinks = self.hyperlinks.snapshot();
        self.damage.take_into(&mut snap.damage);

        // If the scrollback viewport offset changed (or live mutations occurred while viewing scrollback),
        // live-viewport coordinates no longer match the displayed slice -> emit full_dirty!
        let vp_changed =
            vp_off != self.last_snapshot_vp_off || (had_prior_snap && vp_off != prev_snap_vp_off);
        let hist_dirty = vp_off > 0
            && (snap.damage.full_dirty
                || snap.damage.scroll_delta != 0
                || !snap.damage.dirty_rows.is_empty());
        if vp_changed || hist_dirty {
            snap.damage.full_dirty = true;
            snap.damage.scroll_delta = 0;
            snap.damage.dirty_rows.clear();
        }
        self.last_snapshot_vp_off = vp_off;
    }

    #[cold]
    #[inline(never)]
    fn wrap_before_utf8_run(&mut self, bytes: &[u8]) -> bool {
        let bmp = bmp_width_table();
        let cols = self.cols();
        let first_b0 = bytes[0];
        if first_b0 >= 0xc2 {
            let Some((ch0, _)) = decode_utf8_inline(bytes) else {
                return false;
            };
            let w0 = fast_char_width_with_table(ch0, bmp);
            if w0 == 0 || is_regional_indicator(ch0) || (w0 == 2 && cols < 2) {
                return false;
            }
        } else if !(0x20..=0x7e).contains(&first_b0) {
            return false;
        }
        self.cursor_col = 0;
        self.linefeed(true);
        true
    }
}

impl Perform for TerminalState {
    #[inline(always)]
    fn ascii_fast_path_enabled(&self) -> bool {
        self.active_charset() == Charset::Ascii
            && !self.modes.contains(TerminalModes::INSERT)
            && self.last_char != Some('\u{200D}')
    }

    #[inline(always)]
    fn put_ascii_run(&mut self, run: &[u8]) {
        let mut idx = 0;
        let len = run.len();
        let cols = self.cols();
        let auto_wrap = self.modes.contains(TerminalModes::AUTO_WRAP);
        let hid = self.active_hyperlink;
        let zone = self.semantic_zone;
        let is_alt = self.is_alt();
        self.last_was_ri_odd = false;

        while idx < len {
            if self.wrap_next {
                self.cursor_col = 0;
                self.linefeed(true);
            }
            // BCE may intern a new erase style and renumber the pen during linefeed.
            let sid = self.pen_id;
            let row = self.cursor_row;
            let col = self.cursor_col;
            let written = if is_alt {
                self.alt.write_ascii_span(
                    row,
                    col,
                    &run[idx..],
                    sid,
                    hid,
                    zone,
                    &mut self.damage,
                )
            } else {
                self.primary.write_ascii_span(
                    row,
                    col,
                    &run[idx..],
                    sid,
                    hid,
                    zone,
                    &mut self.damage,
                )
            };
            if written == 0 {
                break;
            }
            idx += written;
            let end_col = col + written;
            self.last_cell_pos = Some((row, end_col - 1));
            self.last_char = Some(run[idx - 1] as char);
            if end_col >= cols {
                self.cursor_col = cols - 1;
                self.wrap_next = auto_wrap;
            } else {
                self.cursor_col = end_col;
                self.wrap_next = false;
            }
        }
    }

    #[inline(never)]
    fn put_utf8_run(&mut self, bytes: &[u8]) -> usize {
        if self.last_char == Some('\u{200D}')
            || self.last_was_ri_odd
            || self.pen_id >= OVERFLOW_ID16 as u32
            || self.active_hyperlink >= OVERFLOW_ID16 as u32
        {
            return 0;
        }
        let n = bytes.len();
        if n == 0 {
            return 0;
        }

        if self.wrap_next && !self.wrap_before_utf8_run(bytes) {
            return 0;
        }

        let bmp = bmp_width_table();
        let cols = self.cols();
        let auto_wrap = self.modes.contains(TerminalModes::AUTO_WRAP);
        let row = self.cursor_row;
        let start_col = self.cursor_col;
        let mut col = start_col;
        let sid16 = self.pen_id as u16;
        let hid16 = self.active_hyperlink as u16;
        let zone_bits = ((self.semantic_zone as u32) & 0b11) << 24;
        let narrow_tag = ((CellWidth::Narrow as u32) << 21) | zone_bits;
        let wide_tag = ((CellWidth::Wide as u32) << 21) | zone_bits;
        let spacer_cell = Cell8::wide_spacer_z(sid16, hid16, self.semantic_zone);
        let mut i = 0usize;
        let mut last_ch = '\0';
        let mut last_col = start_col;

        let grid = if self.is_alt() {
            &mut self.alt
        } else {
            &mut self.primary
        };
        let Some((row_slice, row_meta)) = grid.hot_row_and_meta_mut_fast(row) else {
            return 0;
        };
        let prev_len = (row_meta.len as usize).min(cols);

        let split_left_wide =
            start_col > 0 && start_col < prev_len && row_slice[start_col].is_wide_spacer();

        let row_ptr = row_slice.as_mut_ptr();
        while i < n && col < cols {
            let b0 = unsafe { *bytes.get_unchecked(i) };
            if b0 >= 0x20 && b0 <= 0x7e {
                unsafe {
                    *row_ptr.add(col) = Cell8 {
                        word0: (b0 as u32) | narrow_tag,
                        style_id: sid16,
                        hyperlink_id: hid16,
                    };
                }
                last_col = col;
                last_ch = b0 as char;
                col += 1;
                i += 1;
                continue;
            }
            if b0 < 0xc2 {
                break;
            }
            let Some((ch, blen)) = decode_utf8_inline(&bytes[i..]) else {
                break;
            };
            let cp = ch as u32;
            let w = if cp < 16384 {
                let byte = unsafe { *bmp.get_unchecked((cp >> 2) as usize) };
                ((byte >> ((cp & 3) * 2)) & 0b11) as usize
            } else if (0x4E00..=0x9FFF).contains(&cp) {
                2
            } else if is_regional_indicator(ch) || is_combining_or_joiner(ch) {
                0
            } else {
                ch.width().unwrap_or(0).min(2)
            };
            if w == 1 {
                unsafe {
                    *row_ptr.add(col) = Cell8 {
                        word0: cp | narrow_tag,
                        style_id: sid16,
                        hyperlink_id: hid16,
                    };
                }
                last_col = col;
                last_ch = ch;
                col += 1;
                i += blen;
            } else if w == 2 {
                if col + 2 > cols {
                    break;
                }
                unsafe {
                    *row_ptr.add(col) = Cell8 {
                        word0: cp | wide_tag,
                        style_id: sid16,
                        hyperlink_id: hid16,
                    };
                    *row_ptr.add(col + 1) = spacer_cell;
                }
                last_col = col;
                last_ch = ch;
                col += 2;
                i += blen;
            } else {
                // w == 0 (combining mark, ZWJ, VS16, Regional Indicator, control): hand off to `put_char`
                break;
            }
        }

        if i == 0 {
            return 0;
        }

        let mut dmg_start = start_col;
        if split_left_wide {
            row_slice[start_col - 1] = Cell8::EMPTY;
            dmg_start = start_col - 1;
        }

        let mut dmg_end = col;
        // Sanitize right boundary once after writing span (guarded by `< prev_len`)
        if col < prev_len && row_slice[col].is_wide_spacer() {
            row_slice[col] = Cell8::EMPTY;
            dmg_end = col + 1;
        }
        if col as u16 > row_meta.len {
            row_meta.len = col as u16;
        }
        self.damage.mark_span(row, dmg_start, dmg_end);
        self.last_cell_pos = Some((row, last_col));
        self.last_char = Some(last_ch);
        self.last_was_ri_odd = false;

        if col >= cols {
            self.cursor_col = cols - 1;
            self.wrap_next = auto_wrap;
        } else {
            self.cursor_col = col;
            self.wrap_next = false;
        }
        i
    }

    fn put_char(&mut self, mut ch: char) {
        if self.active_charset() == Charset::DecLineDrawing {
            ch = map_dec_line_drawing(ch);
        }

        let w = if ch.is_ascii() {
            1
        } else {
            fast_char_width(ch)
        };

        if w == 0 {
            // Combining mark, ZWJ, VS16, skin-tone modifier, or zero-width diacritic -> attach to previous cell!
            if is_attachable_zero_width(ch)
                && self.append_to_previous_cell(ch, false)
                && ch == '\u{200D}'
            {
                self.last_char = Some(ch);
            }
            return;
        }

        // A ZWJ alone or across a control boundary cannot consume the next
        // printable character. ASCII is never the joined pictograph in GB11.
        if self.last_char == Some('\u{200D}') && !ch.is_ascii()
            && self.append_to_previous_cell(ch, false)
        {
            self.last_char = Some(ch);
            self.last_was_ri_odd = false;
            return;
        }

        // Regional Indicator flag pair (`🇯🇵` = two consecutive U+1F1E6..=U+1F1FF):
        // Attach the second RI to the first RI and promote the pair to a 2-column Wide cell!
        if is_regional_indicator(ch) && self.last_was_ri_odd
            && self.append_to_previous_cell(ch, true)
        {
            self.last_char = Some(ch);
            self.last_was_ri_odd = false;
            return;
        }

        let cols = self.cols();
        let auto_wrap = self.modes.contains(TerminalModes::AUTO_WRAP);

        if self.wrap_next {
            self.cursor_col = 0;
            self.linefeed(true);
        }

        if w == 2 && self.cursor_col + 1 >= cols {
            if auto_wrap && cols >= 2 {
                self.cursor_col = 0;
                self.linefeed(true);
            } else {
                return;
            }
        }

        if self.modes.contains(TerminalModes::INSERT) {
            let fill = self.erase_cell();
            let row = self.cursor_row;
            let col = self.cursor_col;
            if self.is_alt() {
                self.alt.insert_cells(row, col, w, fill, &mut self.damage);
            } else {
                self.primary
                    .insert_cells(row, col, w, fill, &mut self.damage);
            }
        }

        let row = self.cursor_row;
        let col = self.cursor_col;
        let sid = self.pen_id;
        let hid = self.active_hyperlink;
        let zone = self.semantic_zone;

        if w == 2 {
            let lead = Cell::from_char_z(ch, CellWidth::Wide, sid, hid, zone);
            let spacer = Cell::wide_spacer_z(sid, hid, zone);
            if self.is_alt() {
                self.alt
                    .set_wide_cell(row, col, lead, spacer, &mut self.damage);
            } else {
                self.primary
                    .set_wide_cell(row, col, lead, spacer, &mut self.damage);
            }
        } else {
            let cell = Cell::from_char_z(ch, CellWidth::Narrow, sid, hid, zone);
            if self.is_alt() {
                self.alt.set_narrow_cell(row, col, cell, &mut self.damage);
            } else {
                self.primary
                    .set_narrow_cell(row, col, cell, &mut self.damage);
            }
        }

        self.last_cell_pos = Some((row, col));
        self.last_char = Some(ch);
        self.last_was_ri_odd = is_regional_indicator(ch);

        if col + w >= cols {
            self.cursor_col = cols - 1;
            self.wrap_next = auto_wrap;
        } else {
            self.cursor_col = col + w;
            self.wrap_next = false;
        }
    }

    #[inline(always)]
    fn execute(&mut self, byte: u8) {
        match byte {
            0x07 => self.bell_count += 1,
            0x08 => {
                // BS
                self.wrap_next = false;
                self.last_cell_pos = None;
                self.last_was_ri_odd = false;
                if self.cursor_col > 0 {
                    self.cursor_col -= 1;
                }
            }
            0x09 => {
                // HT (Tab)
                self.wrap_next = false;
                self.last_cell_pos = None;
                self.last_was_ri_odd = false;
                let cols = self.cols();
                let mut next = self.cursor_col + 1;
                while next < cols && !self.tab_stops[next] {
                    next += 1;
                }
                self.cursor_col = next.min(cols - 1);
            }
            0x0a | 0x0b | 0x0c => {
                // LF / VT / FF
                self.linefeed(false);
                if self.modes.contains(TerminalModes::LINEFEED_NEWLINE) {
                    self.cursor_col = 0;
                }
            }
            0x0d => {
                // CR
                self.cursor_col = 0;
                self.wrap_next = false;
                self.last_cell_pos = None;
                self.last_was_ri_odd = false;
            }
            0x0e => self.shift_out = true,
            0x0f => self.shift_out = false,
            _ => {}
        }
    }

    #[inline(always)]
    fn sgr_reset(&mut self) {
        self.pen = Style::DEFAULT;
        self.pen_id = 0;
    }

    #[inline(always)]
    fn sgr_dispatch(&mut self, values: &[u16], is_sub_mask: u32) {
        self.handle_sgr_slice(values, is_sub_mask);
    }

    #[inline(always)]
    fn erase_to_eol(&mut self) {
        // Unified with `csi_dispatch('K')` mode 0 (VT520 / xterm / Ghostty / Foot / Alacritty):
        // erases `cursor_col..cols` and clears pending `wrap_next`, completely independent of chunk size!
        let cols = self.cols();
        let row = self.cursor_row;
        let start = self.cursor_col;
        let fill = self.erase_cell();
        if self.is_alt() {
            self.alt.clear_span(row, start, cols, fill, &mut self.damage);
        } else {
            self.primary.clear_span(row, start, cols, fill, &mut self.damage);
        }
        self.wrap_next = false;
        self.last_cell_pos = None;
        self.last_was_ri_odd = false;
    }

    #[inline(always)]
    fn cursor_pos_1based(&mut self, row: u16, col: u16) {
        let rows = self.rows();
        let cols = self.cols();
        let r = (row.max(1) as usize) - 1;
        let c = (col.max(1) as usize) - 1;
        if self.modes.contains(TerminalModes::ORIGIN) {
            self.cursor_row = (self.scroll_top + r).min(self.scroll_bottom);
        } else {
            self.cursor_row = r.min(rows - 1);
        }
        self.cursor_col = c.min(cols - 1);
        self.wrap_next = false;
        self.last_cell_pos = None;
        self.last_was_ri_odd = false;
    }

    fn csi_dispatch(&mut self, params: &CsiParams, action: u8) {
        match (params.private_marker, params.num_intermediates, action) {
            (0, 0, b'm') => self.handle_sgr(params),
            (b'?', 0, b'h') => self.handle_dec_private_mode(params, true),
            (b'?', 0, b'l') => self.handle_dec_private_mode(params, false),
            (0, 0, b'h') => {
                for i in 0..params.len {
                    match params.values[i] {
                        4 => self.modes.insert(TerminalModes::INSERT),
                        20 => self.modes.insert(TerminalModes::LINEFEED_NEWLINE),
                        _ => {}
                    }
                }
            }
            (0, 0, b'l') => {
                for i in 0..params.len {
                    match params.values[i] {
                        4 => self.modes.remove(TerminalModes::INSERT),
                        20 => self.modes.remove(TerminalModes::LINEFEED_NEWLINE),
                        _ => {}
                    }
                }
            }
            (0, 0, b'H' | b'f') => {
                // CUP / HVP
                let r1 = params.param_nonzero(0, 1) as usize;
                let c1 = params.param_nonzero(1, 1) as usize;
                let (min_r, max_r) = if self.modes.contains(TerminalModes::ORIGIN) {
                    (self.scroll_top, self.scroll_bottom)
                } else {
                    (0, self.rows() - 1)
                };
                self.cursor_row = (min_r + r1 - 1).min(max_r);
                self.cursor_col = (c1 - 1).min(self.cols() - 1);
                self.wrap_next = false;
                self.last_cell_pos = None;
                self.last_was_ri_odd = false;
            }
            (0, 0, b'A') => {
                // CUU
                let n = params.param_nonzero(0, 1) as usize;
                let top = if self.cursor_row >= self.scroll_top {
                    self.scroll_top
                } else {
                    0
                };
                self.cursor_row = self.cursor_row.saturating_sub(n).max(top);
                self.wrap_next = false;
                self.last_cell_pos = None;
                self.last_was_ri_odd = false;
            }
            (0, 0, b'B' | b'e') => {
                // CUD / VPR
                let n = params.param_nonzero(0, 1) as usize;
                let bot = if self.cursor_row <= self.scroll_bottom {
                    self.scroll_bottom
                } else {
                    self.rows() - 1
                };
                self.cursor_row = (self.cursor_row + n).min(bot);
                self.wrap_next = false;
                self.last_cell_pos = None;
                self.last_was_ri_odd = false;
            }
            (0, 0, b'C' | b'a') => {
                // CUF / HPR
                let n = params.param_nonzero(0, 1) as usize;
                self.cursor_col = (self.cursor_col + n).min(self.cols() - 1);
                self.wrap_next = false;
                self.last_cell_pos = None;
                self.last_was_ri_odd = false;
            }
            (0, 0, b'D') => {
                // CUB
                let n = params.param_nonzero(0, 1) as usize;
                self.cursor_col = self.cursor_col.saturating_sub(n);
                self.wrap_next = false;
                self.last_cell_pos = None;
                self.last_was_ri_odd = false;
            }
            (0, 0, b'E') => {
                // CNL
                let n = params.param_nonzero(0, 1) as usize;
                self.cursor_row = (self.cursor_row + n).min(self.rows() - 1);
                self.cursor_col = 0;
                self.wrap_next = false;
                self.last_cell_pos = None;
                self.last_was_ri_odd = false;
            }
            (0, 0, b'F') => {
                // CPL
                let n = params.param_nonzero(0, 1) as usize;
                self.cursor_row = self.cursor_row.saturating_sub(n);
                self.cursor_col = 0;
                self.wrap_next = false;
                self.last_cell_pos = None;
                self.last_was_ri_odd = false;
            }
            (0, 0, b'G' | b'`') => {
                // CHA / HPA
                let c1 = params.param_nonzero(0, 1) as usize;
                self.cursor_col = (c1 - 1).min(self.cols() - 1);
                self.wrap_next = false;
                self.last_cell_pos = None;
                self.last_was_ri_odd = false;
            }
            (0, 0, b'd') => {
                // VPA
                let r1 = params.param_nonzero(0, 1) as usize;
                self.cursor_row = (r1 - 1).min(self.rows() - 1);
                self.wrap_next = false;
                self.last_cell_pos = None;
                self.last_was_ri_odd = false;
            }
            (0, 0, b'J') => {
                // ED (Erase in Display)
                let mode = params.param(0, 0);
                let fill = self.erase_cell();
                let cols = self.cols();
                let rows = self.rows();
                let cr = self.cursor_row;
                let cc = self.cursor_col;
                match mode {
                    0 => {
                        if self.is_alt() {
                            self.alt.clear_span(cr, cc, cols, fill, &mut self.damage);
                            for r in (cr + 1)..rows {
                                self.alt.clear_span(r, 0, cols, fill, &mut self.damage);
                            }
                        } else {
                            self.primary
                                .clear_span(cr, cc, cols, fill, &mut self.damage);
                            for r in (cr + 1)..rows {
                                self.primary.clear_span(r, 0, cols, fill, &mut self.damage);
                            }
                        }
                    }
                    1 => {
                        if self.is_alt() {
                            for r in 0..cr {
                                self.alt.clear_span(r, 0, cols, fill, &mut self.damage);
                            }
                            self.alt
                                .clear_span(cr, 0, (cc + 1).min(cols), fill, &mut self.damage);
                        } else {
                            for r in 0..cr {
                                self.primary.clear_span(r, 0, cols, fill, &mut self.damage);
                            }
                            self.primary
                                .clear_span(cr, 0, (cc + 1).min(cols), fill, &mut self.damage);
                        }
                    }
                    2 => {
                        if self.is_alt() {
                            self.alt.clear_viewport(fill, &mut self.damage);
                        } else {
                            self.primary.clear_viewport(fill, &mut self.damage);
                            if self.primary.scrollback_len() == 0 {
                                if self.styles.len() > 4096 {
                                    self.gc_styles();
                                }
                                if self.hyperlinks.len() > 4096 {
                                    self.gc_hyperlinks();
                                }
                                if self.graphemes.len() > 4096 {
                                    self.gc_graphemes();
                                }
                            }
                        }
                    }
                    3 => {
                        if !self.is_alt() {
                            self.screen_epoch += 1;
                            self.primary.clear_scrollback();
                            // Reclaim large side-tables after explicit scrollback clear without costing
                            // anything on normal small tables.
                            if self.styles.len() > 4096 {
                                self.gc_styles();
                            }
                            if self.hyperlinks.len() > 4096 {
                                self.gc_hyperlinks();
                            }
                            if self.graphemes.len() > 4096 {
                                self.gc_graphemes();
                            }
                        }
                    }
                    _ => {}
                }
            }
            (0, 0, b'K') => {
                // EL (Erase in Line)
                let mode = params.param(0, 0);
                let fill = self.erase_cell();
                let cols = self.cols();
                let cr = self.cursor_row;
                let cc = self.cursor_col;
                let (s, e) = match mode {
                    0 => (cc, cols),
                    1 => (0, (cc + 1).min(cols)),
                    2 => (0, cols),
                    _ => return,
                };
                if self.is_alt() {
                    self.alt.clear_span(cr, s, e, fill, &mut self.damage);
                } else {
                    self.primary.clear_span(cr, s, e, fill, &mut self.damage);
                }
                self.wrap_next = false;
                self.last_cell_pos = None;
                self.last_was_ri_odd = false;
            }
            (0, 0, b'X') => {
                // ECH (Erase Characters)
                let n = params.param_nonzero(0, 1) as usize;
                let fill = self.erase_cell();
                let cr = self.cursor_row;
                let cc = self.cursor_col;
                let end = (cc + n).min(self.cols());
                if self.is_alt() {
                    self.alt.clear_span(cr, cc, end, fill, &mut self.damage);
                } else {
                    self.primary.clear_span(cr, cc, end, fill, &mut self.damage);
                }
            }
            (0, 0, b'L') => {
                // IL (Insert Lines)
                if self.cursor_row >= self.scroll_top && self.cursor_row <= self.scroll_bottom {
                    let n = params.param_nonzero(0, 1) as usize;
                    let fill = self.erase_cell();
                    let top = self.cursor_row;
                    let bot = self.scroll_bottom;
                    if self.is_alt() {
                        self.alt
                            .scroll_down_region(top, bot, n, fill, &mut self.damage);
                    } else {
                        self.primary
                            .scroll_down_region(top, bot, n, fill, &mut self.damage);
                    }
                    self.cursor_col = 0;
                    self.wrap_next = false;
                }
            }
            (0, 0, b'M') => {
                // DL (Delete Lines)
                if self.cursor_row >= self.scroll_top && self.cursor_row <= self.scroll_bottom {
                    let n = params.param_nonzero(0, 1) as usize;
                    let fill = self.erase_cell();
                    let top = self.cursor_row;
                    let bot = self.scroll_bottom;
                    if self.is_alt() {
                        self.alt
                            .scroll_up_region(top, bot, n, fill, &mut self.damage);
                    } else {
                        self.primary
                            .scroll_up_region(top, bot, n, fill, &mut self.damage);
                    }
                    self.cursor_col = 0;
                    self.wrap_next = false;
                }
            }
            (0, 0, b'@') => {
                // ICH (Insert Characters)
                let n = params.param_nonzero(0, 1) as usize;
                let fill = self.erase_cell();
                let cr = self.cursor_row;
                let cc = self.cursor_col;
                if self.is_alt() {
                    self.alt.insert_cells(cr, cc, n, fill, &mut self.damage);
                } else {
                    self.primary.insert_cells(cr, cc, n, fill, &mut self.damage);
                }
            }
            (0, 0, b'P') => {
                // DCH (Delete Characters)
                let n = params.param_nonzero(0, 1) as usize;
                let fill = self.erase_cell();
                let cr = self.cursor_row;
                let cc = self.cursor_col;
                if self.is_alt() {
                    self.alt.delete_cells(cr, cc, n, fill, &mut self.damage);
                } else {
                    self.primary.delete_cells(cr, cc, n, fill, &mut self.damage);
                }
            }
            (0, 0, b'S') => {
                // SU (Scroll Up)
                let n = params.param_nonzero(0, 1) as usize;
                let fill = self.erase_cell();
                let top = self.scroll_top;
                let bot = self.scroll_bottom;
                if self.is_alt() {
                    self.alt
                        .scroll_up_region(top, bot, n, fill, &mut self.damage);
                } else {
                    self.primary
                        .scroll_up_region(top, bot, n, fill, &mut self.damage);
                }
            }
            (0, 0, b'T') => {
                // SD (Scroll Down)
                let n = params.param_nonzero(0, 1) as usize;
                let fill = self.erase_cell();
                let top = self.scroll_top;
                let bot = self.scroll_bottom;
                if self.is_alt() {
                    self.alt
                        .scroll_down_region(top, bot, n, fill, &mut self.damage);
                } else {
                    self.primary
                        .scroll_down_region(top, bot, n, fill, &mut self.damage);
                }
            }
            (0, 0, b'r') => {
                // DECSTBM (Set Top and Bottom Margins)
                let top1 = params.param_nonzero(0, 1) as usize;
                let bot1 = params.param_nonzero(1, self.rows() as u16) as usize;
                let top = (top1 - 1).min(self.rows() - 1);
                let bot = (bot1 - 1).min(self.rows() - 1);
                if top < bot {
                    self.scroll_top = top;
                    self.scroll_bottom = bot;
                } else {
                    self.scroll_top = 0;
                    self.scroll_bottom = self.rows() - 1;
                }
                self.cursor_col = 0;
                self.cursor_row = if self.modes.contains(TerminalModes::ORIGIN) {
                    self.scroll_top
                } else {
                    0
                };
                self.wrap_next = false;
                self.last_cell_pos = None;
                self.last_was_ri_odd = false;
            }
            (0, 0, b's') => self.save_cursor(),
            (0, 0, b'u') => self.restore_cursor(),
            (0, 0, b'b') => {
                // REP: repeat last printed character
                if let Some(ch) = self.last_char {
                    let n = (params.param_nonzero(0, 1) as usize).min(self.cols() * self.rows());
                    for _ in 0..n {
                        self.put_char(ch);
                    }
                }
            }
            (0, 0, b'n') => {
                // DSR (Device Status Report)
                match params.param(0, 0) {
                    5 => self.push_response(b"\x1b[0n"),
                    6 => {
                        use std::io::Write;
                        let r = if self.modes.contains(TerminalModes::ORIGIN) {
                            self.cursor_row.saturating_sub(self.scroll_top) + 1
                        } else {
                            self.cursor_row + 1
                        };
                        let c = self.cursor_col + 1;
                        let mut tmp = [0u8; 32];
                        let total = tmp.len();
                        let mut cur = &mut tmp[..];
                        if write!(&mut cur, "\x1b[{};{}R", r, c).is_ok() {
                            let used = total - cur.len();
                            self.push_response(&tmp[..used]);
                        }
                    }
                    _ => {}
                }
            }
            (0, 0, b'c') => {
                // DA1
                if params.param(0, 0) == 0 {
                    self.push_response(b"\x1b[?62;22c");
                }
            }
            (b'>', 0, b'c') => {
                // DA2
                self.push_response(b"\x1b[>1;10;0c");
            }
            (0, 1, b'q') if params.intermediates[0] == b' ' => {
                // DECSCUSR
                self.cursor_shape = match params.param(0, 0) {
                    0 | 1 | 2 => CursorShape::Block,
                    3 | 4 => CursorShape::Underline,
                    5 | 6 => CursorShape::Bar,
                    _ => CursorShape::Block,
                };
            }
            (0, 1, b'p') if params.intermediates[0] == b'!' => {
                // DECSTR (Soft Reset)
                self.modes = TerminalModes::default();
                self.pen = Style::DEFAULT;
                self.pen_id = 0;
                self.erase_bg = PackedColor::DEFAULT;
                self.erase_style_id = 0;
                self.active_hyperlink = 0;
                self.scroll_top = 0;
                self.scroll_bottom = self.rows() - 1;
                self.wrap_next = false;
                self.last_cell_pos = None;
                self.last_was_ri_odd = false;
            }
            (0, 0, b'g') => {
                // TBC (Tab Clear)
                match params.param(0, 0) {
                    0 => {
                        if self.cursor_col < self.tab_stops.len() {
                            self.tab_stops[self.cursor_col] = false;
                        }
                    }
                    3 => self.tab_stops.fill(false),
                    _ => {}
                }
            }
            _ => {}
        }
    }

    fn esc_dispatch(&mut self, intermediates: &[u8], action: u8) {
        match (intermediates, action) {
            (&[], b'7') => self.save_cursor(),
            (&[], b'8') => self.restore_cursor(),
            (&[], b'D') => self.linefeed(false),
            (&[], b'E') => {
                self.cursor_col = 0;
                self.linefeed(false);
            }
            (&[], b'M') => self.reverse_index(),
            (&[], b'H') => {
                if self.cursor_col < self.tab_stops.len() {
                    self.tab_stops[self.cursor_col] = true;
                }
            }
            (&[], b'c') => self.full_reset(),
            (&[b'('], b'0') => self.g0 = Charset::DecLineDrawing,
            (&[b'('], b'B') => self.g0 = Charset::Ascii,
            (&[b')'], b'0') => self.g1 = Charset::DecLineDrawing,
            (&[b')'], b'B') => self.g1 = Charset::Ascii,
            _ => {}
        }
    }

    fn osc_dispatch(&mut self, data: &[u8]) {
        // Parse numeric command before first `;`
        let Some(sep) = memchr::memchr(b';', data) else {
            return;
        };
        let cmd = &data[..sep];
        let payload = &data[sep + 1..];
        match cmd {
            b"0" | b"2" => {
                if let Ok(s) = std::str::from_utf8(payload) {
                    self.title.clear();
                    for ch in s.chars() {
                        if ch.is_control() {
                            continue;
                        }
                        if self.title.len() + ch.len_utf8() > MAX_TITLE_BYTES {
                            break;
                        }
                        self.title.push(ch);
                    }
                }
            }
            b"8" => {
                // OSC 8 ; params ; URI
                if let Some(sep2) = memchr::memchr(b';', payload) {
                    let params_bytes = &payload[..sep2];
                    let uri_bytes = &payload[sep2 + 1..];
                    if uri_bytes.is_empty() {
                        self.active_hyperlink = 0;
                    } else if let Ok(uri) = std::str::from_utf8(uri_bytes) {
                        let mut id_str = "";
                        if let Ok(p) = std::str::from_utf8(params_bytes) {
                            for kv in p.split(':') {
                                if let Some(val) = kv.strip_prefix("id=") {
                                    id_str = val;
                                }
                            }
                        }
                        self.active_hyperlink = self.intern_hyperlink(id_str, uri);
                    }
                }
            }
            b"133" => {
                // Semantic prompt zones (FinalTerm / Shell Integration)
                match payload.first().copied() {
                    Some(b'A') => self.semantic_zone = 2, // Prompt
                    Some(b'B') => self.semantic_zone = 1, // Input
                    Some(b'C') | Some(b'D') => self.semantic_zone = 0, // Output
                    _ => {}
                }
            }
            _ => {}
        }
    }
}

/// Top-level public `Terminal` combining `TerminalState` and `Parser`.
pub struct Terminal {
    pub state: TerminalState,
    parser: Parser,
}

impl Terminal {
    pub fn new(config: TerminalConfig) -> Self {
        Self {
            state: TerminalState::new(&config),
            parser: Parser::new(),
        }
    }

    #[inline]
    pub fn advance_bytes(&mut self, bytes: &[u8]) {
        self.parser.advance(bytes, &mut self.state);
    }

    #[inline]
    pub fn resize(&mut self, cols: usize, rows: usize) {
        self.state.resize(cols, rows);
    }

    #[inline]
    pub fn take_damage(&mut self) -> DamageReport {
        self.state.damage.take()
    }

    #[inline]
    pub fn take_damage_into(&mut self, out: &mut DamageReport) {
        self.state.damage.take_into(out);
    }

    #[inline]
    pub fn snapshot_into(&mut self, snap: &mut RenderSnapshot, viewport_offset: usize) {
        self.state.snapshot_into(snap, viewport_offset);
    }

    #[inline]
    pub fn take_responses(&mut self) -> Vec<u8> {
        std::mem::take(&mut self.state.response_buf)
    }

    #[inline]
    pub fn cols(&self) -> usize {
        self.state.cols()
    }

    #[inline]
    pub fn rows(&self) -> usize {
        self.state.rows()
    }

    #[inline]
    pub fn cursor_pos(&self) -> (usize, usize) {
        (self.state.cursor_col, self.state.cursor_row)
    }

    #[inline]
    pub fn scrollback_len(&self) -> usize {
        self.state.primary.scrollback_len()
    }

    #[inline]
    pub fn total_rows(&self) -> usize {
        self.state.active_grid().total_rows()
    }

    #[inline]
    pub fn visible_row_text(&self, row: usize) -> String {
        self.state.visible_row_text(row)
    }
}

/// Parse SGR 38 / 48 / 58 extended color (both semicolon `38;2;R;G;B` and colon `38:2::R:G:B` forms).
#[inline(always)]
fn parse_extended_color_slice(
    values: &[u16],
    is_sub_mask: u32,
    idx: usize,
) -> Option<(PackedColor, usize)> {
    let len = values.len();
    if idx + 1 >= len {
        return None;
    }
    let mode = unsafe { *values.get_unchecked(idx + 1) };
    match mode {
        5 => {
            if idx + 2 < len {
                Some((
                    PackedColor::indexed(unsafe { *values.get_unchecked(idx + 2) } as u8),
                    3,
                ))
            } else {
                None
            }
        }
        2 => {
            // Colon ITU T.416 form `38:2:<colorspace>:R:G:B` has 6 slots
            if idx + 5 < len
                && ((is_sub_mask >> (idx + 2)) & 1) != 0
                && ((is_sub_mask >> (idx + 5)) & 1) != 0
            {
                let r = unsafe { *values.get_unchecked(idx + 3) }.min(255) as u8;
                let g = unsafe { *values.get_unchecked(idx + 4) }.min(255) as u8;
                let b = unsafe { *values.get_unchecked(idx + 5) }.min(255) as u8;
                Some((PackedColor::rgb(r, g, b), 6))
            } else if idx + 4 < len {
                let r = unsafe { *values.get_unchecked(idx + 2) }.min(255) as u8;
                let g = unsafe { *values.get_unchecked(idx + 3) }.min(255) as u8;
                let b = unsafe { *values.get_unchecked(idx + 4) }.min(255) as u8;
                Some((PackedColor::rgb(r, g, b), 5))
            } else {
                None
            }
        }
        _ => None,
    }
}

/// Exact 4 KiB L1-resident 2-bit width table for `U+0000..=U+3FFF`, initialized once from `unicode-width`.
static BMP_LOW_WIDTH: OnceLock<[u8; 4096]> = OnceLock::new();

#[inline(always)]
fn bmp_width_table() -> &'static [u8; 4096] {
    BMP_LOW_WIDTH.get_or_init(|| {
        let mut tbl = [0u8; 4096];
        for cp in 0u32..16384 {
            let w = if let Some(ch) = char::from_u32(cp) {
                if is_combining_or_joiner(ch) {
                    0u8
                } else {
                    ch.width().unwrap_or(0).min(2) as u8
                }
            } else {
                0u8
            };
            tbl[(cp >> 2) as usize] |= w << ((cp & 3) * 2);
        }
        tbl
    })
}

#[inline(always)]
fn fast_char_width_with_table(ch: char, tbl: &[u8; 4096]) -> usize {
    let cp = ch as u32;
    if cp < 16384 {
        let byte = unsafe { *tbl.get_unchecked((cp >> 2) as usize) };
        ((byte >> ((cp & 3) * 2)) & 0b11) as usize
    } else if (0x4E00..=0x9FFF).contains(&cp) {
        2
    } else if is_combining_or_joiner(ch) {
        0
    } else {
        ch.width().unwrap_or(0).min(2)
    }
}

/// Fast, 100% `unicode-width`-exact character display width lookup.
#[inline(always)]
pub fn fast_char_width(ch: char) -> usize {
    fast_char_width_with_table(ch, bmp_width_table())
}

/// Fast inline classifier for combining marks, variation selectors, ZWJ, and skin-tone modifiers.
#[inline(always)]
fn is_combining_or_joiner(ch: char) -> bool {
    let cp = ch as u32;
    matches!(
        cp,
        0x0300..=0x036F      // Combining Diacritical Marks
        | 0x1AB0..=0x1AFF    // Combining Diacritical Marks Extended
        | 0x1DC0..=0x1DFF    // Combining Diacritical Marks Supplement
        | 0x200D             // Zero Width Joiner (ZWJ)
        | 0x20D0..=0x20FF    // Combining Diacritical Marks for Symbols
        | 0xFE00..=0xFE0F    // Variation Selectors (VS1..VS16)
        | 0xFE20..=0xFE2F    // Combining Half Marks
        | 0x1F3FB..=0x1F3FF  // Emoji Fitzpatrick skin tone modifiers
        | 0xE0100..=0xE01EF  // Variation Selectors Supplement
    )
}

/// Returns true if a zero-width scalar (`unicode-width == 0`) should attach to the previous cell
/// as part of its grapheme cluster (combining marks across all scripts, ZWJ, VS15/16, skin tones),
/// while excluding C0/C1 controls and standalone invisible formatting/bidi characters.
#[inline(always)]
fn is_attachable_zero_width(ch: char) -> bool {
    if is_combining_or_joiner(ch) {
        return true;
    }
    if ch.is_control() {
        return false;
    }
    let cp = ch as u32;
    !matches!(
        cp,
        0x00AD               // Soft hyphen
        | 0x200B..=0x200C    // ZWSP / ZWNJ
        | 0x200E..=0x200F    // LRM / RLM
        | 0x202A..=0x202E    // Bidi embedding/override controls
        | 0x2060..=0x206F    // Word joiner / invisible operators / bidi isolates
        | 0xFEFF             // BOM / ZWNBSP
    )
}

/// Regional Indicator Symbol (`U+1F1E6..=U+1F1FF`), paired to form flag emoji (`🇯🇵`).
#[inline(always)]
fn is_regional_indicator(ch: char) -> bool {
    matches!(ch as u32, 0x1F1E6..=0x1F1FF)
}

/// Returns true iff `base` is an Emoji Presentation Variation Selector base that widens to 2 columns
/// when followed by VS16 (`U+FE0F`) per Unicode `emoji-variation-sequences.txt`.
/// Plain ASCII letters/digits/punctuation NEVER widen on bare VS16.
#[inline(always)]
fn is_emoji_vs16_base(base: char) -> bool {
    let cp = base as u32;
    matches!(
        cp,
        0x00A9 | 0x00AE
        | 0x203C | 0x2049
        | 0x2122 | 0x2139
        | 0x2194..=0x2199
        | 0x21A9..=0x21AA
        | 0x231A..=0x231B
        | 0x2328 | 0x23CF
        | 0x23E9..=0x23F3
        | 0x23F8..=0x23FA
        | 0x24C2
        | 0x25AA..=0x25AB
        | 0x25B6 | 0x25C0
        | 0x25FB..=0x25FE
        | 0x2600..=0x27BF
        | 0x2934..=0x2935
        | 0x2B05..=0x2B07
        | 0x2B1B..=0x2B1C
        | 0x2B50 | 0x2B55
        | 0x3030 | 0x303D
        | 0x3297 | 0x3299
        | 0x1F000..=0x1FAFF
    )
}

#[inline(always)]
fn map_dec_line_drawing(ch: char) -> char {
    match ch {
        '`' => '◆',
        'a' => '▒',
        'b' => '␉',
        'c' => '␌',
        'd' => '␍',
        'e' => '␊',
        'f' => '°',
        'g' => '±',
        'h' => '␤',
        'i' => '␋',
        'j' => '┘',
        'k' => '┐',
        'l' => '┌',
        'm' => '└',
        'n' => '┼',
        'o' => '⎺',
        'p' => '⎻',
        'q' => '─',
        'r' => '⎼',
        's' => '⎽',
        't' => '├',
        'u' => '┤',
        'v' => '┴',
        'w' => '┬',
        'x' => '│',
        'y' => '≤',
        'z' => '≥',
        '{' => 'π',
        '|' => '≠',
        '}' => '£',
        '~' => '·',
        _ => ch,
    }
}
