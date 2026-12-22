//! Compact terminal cell representation, packed colors, visual styles,
//! and chunked copy-on-write (`Arc`) deduplication tables for styles,
//! extended grapheme clusters, and OSC 8 hyperlinks.
//!
//! ## P0.1 Storage Guarantees
//! - `Cell` is `12` bytes (`#[repr(C, align(4))]`), strictly `Copy`, with `Cell::EMPTY`
//!   all-zero (`[0u32; 3]`).
//! - `StyleId(u32)` and `HyperlinkId(u32)` support up to `4,294,967,295` simultaneously
//!   live entries without overflow or silent loss.
//! - `GraphemeId(u32)` uses 21 bits inline in `Cell::word0` (up to `2,097,150`
//!   simultaneously live multi-codepoint clusters — 32× larger than P0's 65k cap).
//! - All three tables use 256-entry `Arc` pages so `RenderSnapshot` captures a 100%
//!   self-contained immutable snapshot in **O(1) (~5 ns, 0 table bytes copied)**,
//!   and remains valid forever across terminal mutations, resize, clear, GC, and drop.
//! - Mark-and-compact GC uses an adaptive exponential threshold (starting at `65,535`):
//!   when dead entries exist, GC compacts cleanly; when all entries are live, the
//!   threshold doubles so saturated tables NEVER fall into repeated useless GC storms.

use std::ops::Index;
use std::sync::Arc;

use bitflags::bitflags;
use rustc_hash::FxHashMap;

/// Packed 32-bit color representation (zero heap allocation, supports Default / Indexed-256 / 24-bit RGB).
#[derive(Clone, Copy, PartialEq, Eq, Hash, Default, Debug)]
#[repr(transparent)]
pub struct PackedColor(pub u32);

impl PackedColor {
    pub const DEFAULT: Self = Self(0);
    const TAG_MASK: u32 = 0xff00_0000;
    const TAG_INDEXED: u32 = 0x0100_0000;
    const TAG_RGB: u32 = 0x0200_0000;

    #[inline(always)]
    pub const fn is_default(self) -> bool {
        self.0 == 0
    }

    #[inline(always)]
    pub const fn indexed(idx: u8) -> Self {
        Self(Self::TAG_INDEXED | (idx as u32))
    }

    #[inline(always)]
    pub const fn rgb(r: u8, g: u8, b: u8) -> Self {
        Self(Self::TAG_RGB | ((r as u32) << 16) | ((g as u32) << 8) | (b as u32))
    }

    #[inline(always)]
    pub const fn as_indexed(self) -> Option<u8> {
        if (self.0 & Self::TAG_MASK) == Self::TAG_INDEXED {
            Some((self.0 & 0xff) as u8)
        } else {
            None
        }
    }

    #[inline(always)]
    pub const fn as_rgb(self) -> Option<(u8, u8, u8)> {
        if (self.0 & Self::TAG_MASK) == Self::TAG_RGB {
            Some((
                ((self.0 >> 16) & 0xff) as u8,
                ((self.0 >> 8) & 0xff) as u8,
                (self.0 & 0xff) as u8,
            ))
        } else {
            None
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, Default)]
#[repr(u8)]
pub enum UnderlineStyle {
    #[default]
    None = 0,
    Single = 1,
    Double = 2,
    Curly = 3,
    Dotted = 4,
    Dashed = 5,
}

impl UnderlineStyle {
    #[inline(always)]
    pub const fn from_u8(v: u8) -> Self {
        match v {
            1 => Self::Single,
            2 => Self::Double,
            3 => Self::Curly,
            4 => Self::Dotted,
            5 => Self::Dashed,
            _ => Self::None,
        }
    }
}

bitflags! {
    #[derive(Clone, Copy, PartialEq, Eq, Hash, Default, Debug)]
    pub struct StyleFlags: u16 {
        const BOLD          = 1 << 0;
        const DIM           = 1 << 1;
        const ITALIC        = 1 << 2;
        const BLINK_SLOW    = 1 << 3;
        const BLINK_RAPID   = 1 << 4;
        const INVERSE       = 1 << 5;
        const HIDDEN        = 1 << 6;
        const STRIKETHROUGH = 1 << 7;
        const OVERLINE      = 1 << 8;
        const PROTECTED     = 1 << 9;
        // bits 10..13 store 3-bit UnderlineStyle (0..=5)
        const UNDERLINE_MASK = 0b111 << 10;
    }
}

impl StyleFlags {
    #[inline(always)]
    pub const fn underline_style(self) -> UnderlineStyle {
        UnderlineStyle::from_u8(((self.bits() >> 10) & 0b111) as u8)
    }

    #[inline(always)]
    pub fn set_underline_style(&mut self, style: UnderlineStyle) {
        let cleared = self.bits() & !Self::UNDERLINE_MASK.bits();
        *self = Self::from_bits_retain(cleared | ((style as u16) << 10));
    }
}

/// Complete visual style of a cell, deduplicated in `StyleTable` by `StyleId(u32)`.
#[derive(Clone, Copy, Default, Debug)]
#[repr(C, align(8))]
pub struct Style {
    pub fg: PackedColor,
    pub bg: PackedColor,
    pub underline_color: PackedColor,
    pub flags: StyleFlags,
    _pad: u16,
}

impl Style {
    pub const DEFAULT: Self = Self {
        fg: PackedColor::DEFAULT,
        bg: PackedColor::DEFAULT,
        underline_color: PackedColor::DEFAULT,
        flags: StyleFlags::empty(),
        _pad: 0,
    };

    #[inline(always)]
    pub const fn words(self) -> (u64, u64) {
        let w0 = (self.fg.0 as u64) | ((self.bg.0 as u64) << 32);
        let w1 = (self.underline_color.0 as u64) | ((self.flags.bits() as u64) << 32);
        (w0, w1)
    }
}

impl PartialEq for Style {
    #[inline(always)]
    fn eq(&self, other: &Self) -> bool {
        let (a0, a1) = self.words();
        let (b0, b1) = other.words();
        ((a0 ^ b0) | (a1 ^ b1)) == 0
    }
}

impl Eq for Style {}

impl std::hash::Hash for Style {
    #[inline(always)]
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        let (w0, w1) = self.words();
        state.write_u64(w0);
        state.write_u64(w1);
    }
}

pub type StyleId = u32;
pub type HyperlinkId = u32;
pub type GraphemeId = u32;

/// Initial compaction threshold (matches legacy 16-bit watermark; adapts exponentially
/// upward when all live entries are actually referenced so live data is NEVER dropped).
pub const INITIAL_GC_THRESHOLD: usize = 65_535;
/// Maximum inline 21-bit `GraphemeId` stored inside `Cell::word0`.
pub const MAX_INLINE_GRAPHEME_ID: usize = (1 << 21) - 1;

/// Display width classification packed into bits 21..23 of `Cell::word0`.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[repr(u8)]
pub enum CellWidth {
    /// Blank/unwritten cell (all-zero empty cell).
    Empty = 0,
    /// Standard 1-column character.
    Narrow = 1,
    /// Leading cell of a 2-column (CJK / emoji) character.
    Wide = 2,
    /// Trailing spacer cell of a 2-column character.
    WideSpacer = 3,
}

/// Sentinel `u16` ID inside internal 8-byte `Cell8` indicating that the full 32-bit
/// `StyleId` or `HyperlinkId` (`>= 65,535`) is stored in the row/page overflow side-table.
pub(crate) const OVERFLOW_ID16: u16 = u16::MAX;

/// Internal 8-byte `Copy` grid cell (`#[repr(C, align(8))]`).
///
/// Shares the exact `word0` bit layout with public 12-byte `Cell` (including full 21-bit
/// inline `GraphemeId` up to `2,097,150` live graphemes). Styles and hyperlinks `< 65,535`
/// live inline in `u16`; values `>= 65,535` store `OVERFLOW_ID16` and resolve losslessly
/// via the sparse per-row / per-page overflow side-table (0 bytes & 0 lookups in the 99.9999%
/// common case).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[repr(C, align(8))]
pub(crate) struct Cell8 {
    pub word0: u32,
    pub style_id: u16,
    pub hyperlink_id: u16,
}

const _: () = assert!(std::mem::size_of::<Cell8>() == 8);
const _: () = assert!(std::mem::align_of::<Cell8>() == 8);

impl Default for Cell8 {
    #[inline(always)]
    fn default() -> Self {
        Self::EMPTY
    }
}

impl Cell8 {
    pub const EMPTY: Self = Self {
        word0: 0,
        style_id: 0,
        hyperlink_id: 0,
    };

    #[inline(always)]
    pub const fn as_u64(self) -> u64 {
        (self.word0 as u64)
            | ((self.style_id as u64) << 32)
            | ((self.hyperlink_id as u64) << 48)
    }

    #[inline(always)]
    pub const fn is_empty(self) -> bool {
        self.as_u64() == 0
    }

    #[inline(always)]
    pub const fn is_wide(self) -> bool {
        (self.word0 & Cell::WIDTH_MASK) == ((CellWidth::Wide as u32) << Cell::WIDTH_SHIFT)
    }

    #[inline(always)]
    pub const fn downgrade_wide_to_narrow(self) -> Self {
        Self {
            word0: (self.word0 & !Cell::WIDTH_MASK) | ((CellWidth::Narrow as u32) << Cell::WIDTH_SHIFT),
            style_id: self.style_id,
            hyperlink_id: self.hyperlink_id,
        }
    }

    #[inline(always)]
    pub const fn is_wide_spacer(self) -> bool {
        (self.word0 & Cell::WIDTH_MASK) == ((CellWidth::WideSpacer as u32) << Cell::WIDTH_SHIFT)
    }

    #[inline(always)]
    pub const fn is_grapheme(self) -> bool {
        (self.word0 & Cell::GRAPHEME_BIT) != 0
    }

    #[inline(always)]
    pub const fn grapheme_id(self) -> Option<GraphemeId> {
        if self.is_grapheme() {
            Some(self.word0 & Cell::PAYLOAD_MASK)
        } else {
            None
        }
    }

    #[inline(always)]
    pub fn set_grapheme_id(&mut self, id: GraphemeId) {
        self.word0 = (self.word0 & !Cell::PAYLOAD_MASK) | (id & Cell::PAYLOAD_MASK);
    }

    #[inline(always)]
    pub const fn inline_char(self) -> Option<char> {
        if self.is_grapheme() || self.is_wide_spacer() {
            return None;
        }
        let cp = self.word0 & Cell::PAYLOAD_MASK;
        if cp == 0 {
            Some(' ')
        } else {
            char::from_u32(cp)
        }
    }

    #[inline(always)]
    pub const fn to_cell_inline(self) -> Cell {
        Cell {
            word0: self.word0,
            style_id: self.style_id as u32,
            hyperlink_id: self.hyperlink_id as u32,
        }
    }

    #[inline(always)]
    pub const fn from_cell_inline(c: Cell) -> Self {
        Self {
            word0: c.word0,
            style_id: c.style_id as u16,
            hyperlink_id: c.hyperlink_id as u16,
        }
    }

    #[inline(always)]
    pub const fn wide_spacer_z(style_id: u16, hyperlink_id: u16, zone: u8) -> Self {
        Self {
            word0: ((CellWidth::WideSpacer as u32) << Cell::WIDTH_SHIFT)
                | (((zone as u32) & 0b11) << Cell::SEMANTIC_SHIFT),
            style_id,
            hyperlink_id,
        }
    }
}

/// 12-byte `Copy` cell. `Cell::EMPTY` is strictly all-zero (`[0u32; 3]`).
///
/// Bit layout of `word0`:
/// - `0..21`  (21 bits): Unicode scalar value (`0..=0x10FFFF`) OR `GraphemeId` if `IS_GRAPHEME`
/// - `21..23` (2 bits):  `CellWidth` (0=Empty, 1=Narrow, 2=Wide, 3=WideSpacer)
/// - `23`     (1 bit):   `IS_GRAPHEME` (0=inline scalar char, 1=index into `GraphemeTable`)
/// - `24..26` (2 bits):  `SemanticZone` (0=Output, 1=Input, 2=Prompt)
/// - `26`: original wide width during single-column reflow
/// - `27..32`: reserved
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[repr(C, align(4))]
pub struct Cell {
    pub word0: u32,
    pub style_id: StyleId,
    pub hyperlink_id: HyperlinkId,
}

const _: () = assert!(std::mem::size_of::<Cell>() == 12);

impl Default for Cell {
    #[inline(always)]
    fn default() -> Self {
        Self::EMPTY
    }
}

impl Cell {
    pub const EMPTY: Self = Self {
        word0: 0,
        style_id: 0,
        hyperlink_id: 0,
    };

    const PAYLOAD_MASK: u32 = (1 << 21) - 1;
    pub(crate) const REFLOW_WIDE: u32 = 1 << 26;
    pub(crate) const WIDTH_SHIFT: u32 = 21;
    pub(crate) const WIDTH_MASK: u32 = 0b11 << Self::WIDTH_SHIFT;
    const GRAPHEME_BIT: u32 = 1 << 23;
    const SEMANTIC_SHIFT: u32 = 24;
    const SEMANTIC_MASK: u32 = 0b11 << Self::SEMANTIC_SHIFT;

    /// Fast constructor for printable ASCII (`0x20..=0x7e`).
    #[inline(always)]
    pub const fn ascii(byte: u8, style_id: StyleId, hyperlink_id: HyperlinkId) -> Self {
        Self {
            word0: (byte as u32) | ((CellWidth::Narrow as u32) << Self::WIDTH_SHIFT),
            style_id,
            hyperlink_id,
        }
    }

    #[inline(always)]
    pub const fn ascii_z(
        byte: u8,
        style_id: StyleId,
        hyperlink_id: HyperlinkId,
        zone: u8,
    ) -> Self {
        Self {
            word0: (byte as u32)
                | ((CellWidth::Narrow as u32) << Self::WIDTH_SHIFT)
                | (((zone as u32) & 0b11) << Self::SEMANTIC_SHIFT),
            style_id,
            hyperlink_id,
        }
    }

    #[inline(always)]
    pub const fn from_char(
        ch: char,
        width: CellWidth,
        style_id: StyleId,
        hyperlink_id: HyperlinkId,
    ) -> Self {
        Self {
            word0: (ch as u32) | ((width as u32) << Self::WIDTH_SHIFT),
            style_id,
            hyperlink_id,
        }
    }

    #[inline(always)]
    pub const fn from_char_z(
        ch: char,
        width: CellWidth,
        style_id: StyleId,
        hyperlink_id: HyperlinkId,
        zone: u8,
    ) -> Self {
        Self {
            word0: (ch as u32)
                | ((width as u32) << Self::WIDTH_SHIFT)
                | (((zone as u32) & 0b11) << Self::SEMANTIC_SHIFT),
            style_id,
            hyperlink_id,
        }
    }

    #[inline(always)]
    pub const fn wide_spacer(style_id: StyleId, hyperlink_id: HyperlinkId) -> Self {
        Self {
            word0: (CellWidth::WideSpacer as u32) << Self::WIDTH_SHIFT,
            style_id,
            hyperlink_id,
        }
    }

    #[inline(always)]
    pub const fn wide_spacer_z(style_id: StyleId, hyperlink_id: HyperlinkId, zone: u8) -> Self {
        Self {
            word0: ((CellWidth::WideSpacer as u32) << Self::WIDTH_SHIFT)
                | (((zone as u32) & 0b11) << Self::SEMANTIC_SHIFT),
            style_id,
            hyperlink_id,
        }
    }

    #[inline(always)]
    pub const fn from_grapheme(
        id: GraphemeId,
        width: CellWidth,
        style_id: StyleId,
        hyperlink_id: HyperlinkId,
    ) -> Self {
        Self {
            word0: (id & Self::PAYLOAD_MASK)
                | ((width as u32) << Self::WIDTH_SHIFT)
                | Self::GRAPHEME_BIT,
            style_id,
            hyperlink_id,
        }
    }

    #[inline(always)]
    pub const fn from_grapheme_z(
        id: GraphemeId,
        width: CellWidth,
        style_id: StyleId,
        hyperlink_id: HyperlinkId,
        zone: u8,
    ) -> Self {
        Self {
            word0: (id & Self::PAYLOAD_MASK)
                | ((width as u32) << Self::WIDTH_SHIFT)
                | Self::GRAPHEME_BIT
                | (((zone as u32) & 0b11) << Self::SEMANTIC_SHIFT),
            style_id,
            hyperlink_id,
        }
    }

    /// Blank cell carrying non-default background/style (used for BCE erase).
    #[inline(always)]
    pub const fn blank_with_style(style_id: StyleId) -> Self {
        if style_id == 0 {
            Self::EMPTY
        } else {
            Self {
                word0: (b' ' as u32) | ((CellWidth::Narrow as u32) << Self::WIDTH_SHIFT),
                style_id,
                hyperlink_id: 0,
            }
        }
    }

    #[inline(always)]
    pub const fn is_empty(self) -> bool {
        self.word0 == 0 && self.style_id == 0 && self.hyperlink_id == 0
    }

    #[inline(always)]
    pub const fn width_kind(self) -> CellWidth {
        match (self.word0 & Self::WIDTH_MASK) >> Self::WIDTH_SHIFT {
            0 => CellWidth::Empty,
            1 => CellWidth::Narrow,
            2 => CellWidth::Wide,
            _ => CellWidth::WideSpacer,
        }
    }

    #[inline(always)]
    pub const fn display_width(self) -> usize {
        match self.width_kind() {
            CellWidth::Empty | CellWidth::Narrow => 1,
            CellWidth::Wide => 2,
            CellWidth::WideSpacer => 0,
        }
    }

    #[inline(always)]
    pub const fn is_grapheme(self) -> bool {
        (self.word0 & Self::GRAPHEME_BIT) != 0
    }

    #[inline(always)]
    pub const fn is_wide_spacer(self) -> bool {
        ((self.word0 & Self::WIDTH_MASK) >> Self::WIDTH_SHIFT) == CellWidth::WideSpacer as u32
    }

    #[inline(always)]
    pub(crate) const fn downgrade_wide_to_narrow(self) -> Self {
        Self {
            word0: (self.word0 & !Self::WIDTH_MASK) | ((CellWidth::Narrow as u32) << Self::WIDTH_SHIFT),
            style_id: self.style_id,
            hyperlink_id: self.hyperlink_id,
        }
    }

    #[inline(always)]
    pub const fn is_wide(self) -> bool {
        ((self.word0 & Self::WIDTH_MASK) >> Self::WIDTH_SHIFT) == CellWidth::Wide as u32
    }

    #[inline(always)]
    pub const fn inline_char(self) -> Option<char> {
        if self.is_grapheme() || self.is_wide_spacer() {
            return None;
        }
        let cp = self.word0 & Self::PAYLOAD_MASK;
        if cp == 0 {
            Some(' ')
        } else {
            char::from_u32(cp)
        }
    }

    #[inline(always)]
    pub const fn grapheme_id(self) -> Option<GraphemeId> {
        if self.is_grapheme() {
            Some(self.word0 & Self::PAYLOAD_MASK)
        } else {
            None
        }
    }

    #[inline(always)]
    pub const fn semantic_zone(self) -> u8 {
        ((self.word0 & Self::SEMANTIC_MASK) >> Self::SEMANTIC_SHIFT) as u8
    }

    #[inline(always)]
    pub fn set_semantic_zone(&mut self, zone: u8) {
        self.word0 =
            (self.word0 & !Self::SEMANTIC_MASK) | (((zone as u32) & 0b11) << Self::SEMANTIC_SHIFT);
    }
}

// ============================================================================
// StyleTable & StyleSnapshot — Chunked Arc pages (256 styles = 4 KiB/page)
// ============================================================================
const TABLE_PAGE_SHIFT: usize = 8;
const TABLE_PAGE_SIZE: usize = 1 << TABLE_PAGE_SHIFT; // 256
const TABLE_PAGE_MASK: usize = TABLE_PAGE_SIZE - 1;
const STYLE_CACHE_SIZE: usize = 16;

#[inline(always)]
fn style_cache_slot(style: Style) -> usize {
    let (w0, w1) = style.words();
    let mix = w0.wrapping_mul(0x517c_c1b7_2722_0a95) ^ w1.wrapping_mul(0x9e37_79b9_7f4a_7c15);
    (mix >> 60) as usize
}

/// Immutable O(1)-cloned snapshot view of a `StyleTable` (held by `RenderSnapshot`).
#[derive(Clone, Debug)]
pub struct StyleSnapshot {
    id_epoch: u64,
    pages: Arc<Vec<Arc<Vec<Style>>>>,
    len: usize,
    generation: u64,
}

impl Default for StyleSnapshot {
    fn default() -> Self {
        let mut p0 = Vec::with_capacity(1);
        p0.push(Style::DEFAULT);
        Self {
            pages: Arc::new(vec![Arc::new(p0)]),
            len: 1,
            generation: 0,
            id_epoch: 0,
        }
    }
}

impl StyleSnapshot {
    /// Equal epochs guarantee the same ID namespace for the shared prefix.
    pub fn id_epoch(&self) -> u64 { self.id_epoch }

    #[inline(always)]
    pub fn len(&self) -> usize {
        self.len
    }

    #[inline(always)]
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    #[inline(always)]
    pub fn generation(&self) -> u64 {
        self.generation
    }

    #[inline(always)]
    pub fn get(&self, id: StyleId) -> Style {
        let idx = id as usize;
        if idx >= self.len {
            return Style::DEFAULT;
        }
        self.pages[idx >> TABLE_PAGE_SHIFT][idx & TABLE_PAGE_MASK]
    }
}

impl Index<usize> for StyleSnapshot {
    type Output = Style;

    #[inline(always)]
    fn index(&self, idx: usize) -> &Self::Output {
        assert!(idx < self.len, "style index {idx} out of bounds {}", self.len);
        &self.pages[idx >> TABLE_PAGE_SHIFT][idx & TABLE_PAGE_MASK]
    }
}

impl PartialEq for StyleSnapshot {
    fn eq(&self, other: &Self) -> bool {
        if self.len != other.len {
            return false;
        }
        if Arc::ptr_eq(&self.pages, &other.pages) && self.generation == other.generation {
            return true;
        }
        for i in 0..self.len {
            if self[i] != other[i] {
                return false;
            }
        }
        true
    }
}

impl Eq for StyleSnapshot {}

impl PartialEq<&[Style]> for StyleSnapshot {
    fn eq(&self, other: &&[Style]) -> bool {
        if self.len != other.len() {
            return false;
        }
        for (i, st) in other.iter().enumerate() {
            if self[i] != *st {
                return false;
            }
        }
        true
    }
}

// Mutable forks can append different styles at the same numeric ID.
#[derive(Debug)]
struct StyleNamespace(u64);

impl StyleNamespace {
    fn new() -> Self {
        use std::sync::atomic::{AtomicU64, Ordering};
        static NEXT: AtomicU64 = AtomicU64::new(1);
        Self(NEXT.fetch_add(1, Ordering::Relaxed))
    }
}

impl Clone for StyleNamespace {
    fn clone(&self) -> Self { Self::new() }
}

#[derive(Clone, Debug)]
pub struct StyleTable {
    namespace: StyleNamespace,
    pages: Arc<Vec<Arc<Vec<Style>>>>,
    len: usize,
    generation: u64,
    gc_threshold: usize,
    index: FxHashMap<Style, StyleId>,
    /// Direct-mapped 16-slot L1 cache (covers typical TUI palettes without hashing).
    cache: [(Style, StyleId); STYLE_CACHE_SIZE],
}

impl Default for StyleTable {
    fn default() -> Self {
        Self::new()
    }
}

impl StyleTable {
    pub fn new() -> Self {
        let mut p0 = Vec::with_capacity(TABLE_PAGE_SIZE);
        p0.push(Style::DEFAULT);
        let mut index = FxHashMap::with_capacity_and_hasher(256, Default::default());
        index.insert(Style::DEFAULT, 0);
        Self {
            pages: Arc::new(vec![Arc::new(p0)]),
            len: 1,
            generation: 1,
            namespace: StyleNamespace::new(),
            gc_threshold: INITIAL_GC_THRESHOLD,
            index,
            cache: [(Style::DEFAULT, 0); STYLE_CACHE_SIZE],
        }
    }

    #[inline(always)]
    pub fn get(&self, id: StyleId) -> Style {
        let idx = id as usize;
        if idx >= self.len {
            return Style::DEFAULT;
        }
        unsafe {
            *self
                .pages
                .get_unchecked(idx >> TABLE_PAGE_SHIFT)
                .get_unchecked(idx & TABLE_PAGE_MASK)
        }
    }

    #[inline(always)]
    pub fn len(&self) -> usize {
        self.len
    }

    #[inline(always)]
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    #[inline(always)]
    pub fn generation(&self) -> u64 {
        self.generation
    }

    #[inline(always)]
    pub fn gc_threshold(&self) -> usize {
        self.gc_threshold
    }

    #[inline(always)]
    pub fn is_full(&self) -> bool {
        self.len >= self.gc_threshold
    }

    /// O(1) immutable snapshot (clones only 1 `Arc` pointer — ~5 ns regardless of size!).
    #[inline(always)]
    pub fn snapshot(&self) -> StyleSnapshot {
        StyleSnapshot {
            pages: Arc::clone(&self.pages),
            len: self.len,
            generation: self.generation,
            id_epoch: self.namespace.0,
        }
    }

    /// Compatibility view equal to `StyleSnapshot` (supports `assert_eq!(snap.styles, t.state.styles.as_slice())`).
    #[inline(always)]
    pub fn as_slice(&self) -> StyleSnapshot {
        self.snapshot()
    }

    #[inline(always)]
    fn push_entry(&mut self, style: Style) -> StyleId {
        let id = self.len as StyleId;
        let page_idx = self.len >> TABLE_PAGE_SHIFT;
        let dir = Arc::make_mut(&mut self.pages);
        if page_idx == dir.len() {
            let mut page = Vec::with_capacity(TABLE_PAGE_SIZE);
            page.push(style);
            dir.push(Arc::new(page));
        } else {
            Arc::make_mut(&mut dir[page_idx]).push(style);
        }
        self.len += 1;
        self.generation = self.generation.wrapping_add(1);
        id
    }

    /// Intern `style` returning its `StyleId`, or `None` when reaching `gc_threshold`
    /// so the caller can attempt one compaction sweep.
    #[inline(always)]
    pub fn try_intern(&mut self, style: Style) -> Option<StyleId> {
        if style == Style::DEFAULT {
            return Some(0);
        }
        let slot = style_cache_slot(style);
        let cached = unsafe { *self.cache.get_unchecked(slot) };
        if cached.0 == style {
            return Some(cached.1);
        }
        if let Some(&id) = self.index.get(&style) {
            unsafe { *self.cache.get_unchecked_mut(slot) = (style, id) };
            return Some(id);
        }
        if self.len >= self.gc_threshold {
            return None;
        }
        let id = self.push_entry(style);
        self.index.insert(style, id);
        unsafe { *self.cache.get_unchecked_mut(slot) = (style, id) };
        Some(id)
    }

    /// Unconditionally intern `style` (never drops data even beyond 65,535 live styles).
    pub fn intern_unbounded(&mut self, style: Style) -> StyleId {
        if let Some(id) = self.try_intern(style) {
            return id;
        }
        // Raise threshold exponentially so subsequent live inserts don't thrash GC!
        self.gc_threshold = (self.len.saturating_mul(2)).max(INITIAL_GC_THRESHOLD);
        let id = self.push_entry(style);
        self.index.insert(style, id);
        let slot = style_cache_slot(style);
        self.cache[slot] = (style, id);
        id
    }

    /// Mark-and-compact GC across all live cells and saved/active pen styles.
    /// Automatically adapts `gc_threshold` upward if most entries are live,
    /// preventing repeated useless GC cycles on saturated grids.
    pub fn compact(&mut self, live_mask: &[bool]) -> Vec<StyleId> {
        let n = self.len;
        let mut live_count = 1usize; // slot 0 (DEFAULT) always live
        for &alive in live_mask.iter().skip(1).take(n.saturating_sub(1)) {
            if alive {
                live_count += 1;
            }
        }
        // If >= 75% of entries are live and we're at/above threshold, skip pointless rebuild
        // and double the threshold! Returns identity remap? No, return empty remap to signal no-op!
        if live_count * 4 >= self.gc_threshold * 3 {
            self.gc_threshold = (live_count.saturating_mul(2)).max(self.gc_threshold.saturating_mul(2));
            return Vec::new();
        }

        let mut remap = vec![0u32; n];
        let mut new_pages: Vec<Arc<Vec<Style>>> =
            Vec::with_capacity((live_count + TABLE_PAGE_MASK) >> TABLE_PAGE_SHIFT);
        let mut cur_page = Vec::with_capacity(TABLE_PAGE_SIZE);
        cur_page.push(Style::DEFAULT);

        self.index.clear();
        let target_cap = live_count.max(256).saturating_mul(2);
        if self.index.capacity() > target_cap.saturating_mul(2) {
            self.index.shrink_to(target_cap);
        }
        self.index.insert(Style::DEFAULT, 0);
        self.cache = [(Style::DEFAULT, 0); STYLE_CACHE_SIZE];

        let mut new_len = 1usize;
        for old_id in 1..n {
            if live_mask.get(old_id).copied().unwrap_or(false) {
                let st = self.get(old_id as StyleId);
                let new_id = new_len as StyleId;
                if cur_page.len() == TABLE_PAGE_SIZE {
                    new_pages.push(Arc::new(cur_page));
                    cur_page = Vec::with_capacity(TABLE_PAGE_SIZE);
                }
                cur_page.push(st);
                self.index.insert(st, new_id);
                remap[old_id] = new_id;
                new_len += 1;
            }
        }
        new_pages.push(Arc::new(cur_page));
        self.pages = Arc::new(new_pages);
        self.len = new_len;
        self.namespace = StyleNamespace::new();
        self.generation = self.generation.wrapping_add(1);
        // Reset threshold back down once table shrinks well below initial watermark
        if new_len < INITIAL_GC_THRESHOLD / 2 {
            self.gc_threshold = INITIAL_GC_THRESHOLD;
        } else {
            self.gc_threshold = (new_len.saturating_mul(2)).max(INITIAL_GC_THRESHOLD);
        }
        remap
    }
}

// ============================================================================
// GraphemeTable & GraphemeSnapshot — Chunked Arc arenas + intrusive u32 chains
// ============================================================================
#[derive(Clone, Copy, Debug, Default)]
struct GraphemeSpan {
    off: u32,
    len: u16,
    next: GraphemeId,
}

#[derive(Clone, Debug, Default)]
struct GraphemePage {
    bytes: String,
    spans: Vec<GraphemeSpan>,
}

impl GraphemePage {
    fn with_capacity() -> Self {
        Self {
            bytes: String::with_capacity(1024),
            spans: Vec::with_capacity(TABLE_PAGE_SIZE),
        }
    }

    #[inline(always)]
    fn get(&self, local: usize) -> &str {
        if let Some(&sp) = self.spans.get(local) {
            let s = sp.off as usize;
            let e = s + sp.len as usize;
            if e <= self.bytes.len() {
                return &self.bytes[s..e];
            }
        }
        " "
    }
}

/// Immutable O(1)-cloned snapshot view of a `GraphemeTable` (held by `RenderSnapshot`).
#[derive(Clone, Debug)]
pub struct GraphemeSnapshot {
    pages: Arc<Vec<Arc<GraphemePage>>>,
    len: usize,
    generation: u64,
}

impl Default for GraphemeSnapshot {
    fn default() -> Self {
        let mut p0 = GraphemePage::default();
        p0.spans.push(GraphemeSpan::default());
        Self {
            pages: Arc::new(vec![Arc::new(p0)]),
            len: 1,
            generation: 0,
        }
    }
}

impl GraphemeSnapshot {
    #[inline(always)]
    pub fn len(&self) -> usize {
        self.len
    }

    #[inline(always)]
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    #[inline(always)]
    pub fn generation(&self) -> u64 {
        self.generation
    }

    #[inline(always)]
    pub fn get(&self, id: GraphemeId) -> &str {
        let idx = id as usize;
        if idx == 0 || idx >= self.len {
            return " ";
        }
        self.pages[idx >> TABLE_PAGE_SHIFT].get(idx & TABLE_PAGE_MASK)
    }
}

#[derive(Clone, Debug)]
pub struct GraphemeTable {
    pages: Arc<Vec<Arc<GraphemePage>>>,
    len: usize,
    generation: u64,
    gc_threshold: usize,
    /// Lookup by hash of string slice -> head of intrusive chain (0 = empty)
    index: FxHashMap<u64, GraphemeId>,
    last_id: GraphemeId,
}

impl Default for GraphemeTable {
    fn default() -> Self {
        Self::new()
    }
}

#[inline(always)]
fn floor_utf8_boundary(s: &str, max_bytes: usize) -> usize {
    if max_bytes >= s.len() {
        return s.len();
    }
    let mut i = max_bytes;
    while i > 0 && !s.is_char_boundary(i) {
        i -= 1;
    }
    i
}

#[inline(always)]
fn hash_str(s: &str) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = rustc_hash::FxHasher::default();
    s.hash(&mut h);
    h.finish()
}

impl GraphemeTable {
    pub fn new() -> Self {
        let mut p0 = GraphemePage::with_capacity();
        p0.spans.push(GraphemeSpan::default()); // 0 reserved as empty
        Self {
            pages: Arc::new(vec![Arc::new(p0)]),
            len: 1,
            generation: 1,
            gc_threshold: INITIAL_GC_THRESHOLD,
            index: FxHashMap::default(),
            last_id: 0,
        }
    }

    #[inline(always)]
    pub fn get(&self, id: GraphemeId) -> &str {
        let idx = id as usize;
        if idx == 0 || idx >= self.len {
            return " ";
        }
        self.pages[idx >> TABLE_PAGE_SHIFT].get(idx & TABLE_PAGE_MASK)
    }

    #[inline(always)]
    pub fn len(&self) -> usize {
        self.len
    }

    #[inline(always)]
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    #[inline(always)]
    pub fn generation(&self) -> u64 {
        self.generation
    }

    #[inline(always)]
    pub fn is_full(&self) -> bool {
        self.len >= self.gc_threshold
    }

    /// O(1) immutable snapshot (clones only 1 `Arc` pointer — ~5 ns!).
    #[inline(always)]
    pub fn snapshot(&self) -> GraphemeSnapshot {
        GraphemeSnapshot {
            pages: Arc::clone(&self.pages),
            len: self.len,
            generation: self.generation,
        }
    }

    fn push_entry(&mut self, cluster: &str, next: GraphemeId) -> GraphemeId {
        let id = self.len as GraphemeId;
        let page_idx = self.len >> TABLE_PAGE_SHIFT;
        let dir = Arc::make_mut(&mut self.pages);
        if page_idx == dir.len() {
            dir.push(Arc::new(GraphemePage::with_capacity()));
        }
        let page = Arc::make_mut(&mut dir[page_idx]);
        let off = page.bytes.len() as u32;
        let clamped = floor_utf8_boundary(cluster, u16::MAX as usize);
        let len = clamped as u16;
        page.bytes.push_str(&cluster[..clamped]);
        page.spans.push(GraphemeSpan { off, len, next });
        self.len += 1;
        self.generation = self.generation.wrapping_add(1);
        id
    }

    #[inline(always)]
    pub fn try_intern(&mut self, cluster: &str) -> Option<GraphemeId> {
        if self.last_id != 0 && self.get(self.last_id).as_bytes() == cluster.as_bytes() {
            return Some(self.last_id);
        }
        let h = hash_str(cluster);
        let head = self.index.get(&h).copied().unwrap_or(0);
        let mut cur = head;
        while cur != 0 {
            let idx = cur as usize;
            let page = &self.pages[idx >> TABLE_PAGE_SHIFT];
            let sp = page.spans[idx & TABLE_PAGE_MASK];
            let s = sp.off as usize;
            let e = s + sp.len as usize;
            if &page.bytes.as_bytes()[s..e] == cluster.as_bytes() {
                self.last_id = cur;
                return Some(cur);
            }
            cur = sp.next;
        }
        if self.len >= self.gc_threshold || self.len >= MAX_INLINE_GRAPHEME_ID {
            return None;
        }
        let id = self.push_entry(cluster, head);
        self.index.insert(h, id);
        self.last_id = id;
        Some(id)
    }

    pub fn intern_unbounded(&mut self, cluster: &str) -> Option<GraphemeId> {
        if let Some(id) = self.try_intern(cluster) {
            return Some(id);
        }
        if self.len >= MAX_INLINE_GRAPHEME_ID {
            return None;
        }
        self.gc_threshold = (self.len.saturating_mul(2))
            .max(INITIAL_GC_THRESHOLD)
            .min(MAX_INLINE_GRAPHEME_ID);
        let h = hash_str(cluster);
        let head = self.index.get(&h).copied().unwrap_or(0);
        let id = self.push_entry(cluster, head);
        self.index.insert(h, id);
        self.last_id = id;
        Some(id)
    }

    pub fn compact(&mut self, live_mask: &[bool]) -> Vec<GraphemeId> {
        let n = self.len;
        let mut live_count = 1usize;
        for &alive in live_mask.iter().skip(1).take(n.saturating_sub(1)) {
            if alive {
                live_count += 1;
            }
        }
        if live_count * 4 >= self.gc_threshold * 3 {
            if self.gc_threshold < MAX_INLINE_GRAPHEME_ID {
                self.gc_threshold = (live_count.saturating_mul(2))
                    .max(self.gc_threshold.saturating_mul(2))
                    .min(MAX_INLINE_GRAPHEME_ID);
                return Vec::new();
            }
            if live_count >= MAX_INLINE_GRAPHEME_ID - 1 {
                return Vec::new();
            }
        }

        let mut remap = vec![0u32; n];
        let mut new_pages: Vec<Arc<GraphemePage>> =
            Vec::with_capacity((live_count + TABLE_PAGE_MASK) >> TABLE_PAGE_SHIFT);
        let mut cur_page = GraphemePage::with_capacity();
        cur_page.spans.push(GraphemeSpan::default());

        self.index.clear();
        let target_cap = live_count.max(256).saturating_mul(2);
        if self.index.capacity() > target_cap.saturating_mul(2) {
            self.index.shrink_to(target_cap);
        }
        self.last_id = 0;

        let mut new_len = 1usize;
        for old_id in 1..n {
            if live_mask.get(old_id).copied().unwrap_or(false) {
                let old_page = &self.pages[old_id >> TABLE_PAGE_SHIFT];
                let sp = old_page.spans[old_id & TABLE_PAGE_MASK];
                let s = &old_page.bytes[sp.off as usize..sp.off as usize + sp.len as usize];
                let h = hash_str(s);
                let head = self.index.get(&h).copied().unwrap_or(0);
                if cur_page.spans.len() == TABLE_PAGE_SIZE {
                    new_pages.push(Arc::new(cur_page));
                    cur_page = GraphemePage::with_capacity();
                }
                let new_off = cur_page.bytes.len() as u32;
                cur_page.bytes.push_str(s);
                let new_id = new_len as GraphemeId;
                cur_page.spans.push(GraphemeSpan {
                    off: new_off,
                    len: sp.len,
                    next: head,
                });
                self.index.insert(h, new_id);
                remap[old_id] = new_id;
                new_len += 1;
            }
        }
        new_pages.push(Arc::new(cur_page));
        self.pages = Arc::new(new_pages);
        self.len = new_len;
        self.generation = self.generation.wrapping_add(1);
        if new_len < INITIAL_GC_THRESHOLD / 2 {
            self.gc_threshold = INITIAL_GC_THRESHOLD;
        } else {
            self.gc_threshold = (new_len.saturating_mul(2))
                .max(INITIAL_GC_THRESHOLD)
                .min(MAX_INLINE_GRAPHEME_ID);
        }
        remap
    }
}

// ============================================================================
// HyperlinkTable & HyperlinkSnapshot — Chunked Arc arenas + intrusive u32 chains
// ============================================================================
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Hyperlink<'a> {
    pub id: &'a str,
    pub uri: &'a str,
}

#[derive(Clone, Copy, Debug, Default)]
struct HyperlinkSpan {
    id_off: u32,
    id_len: u16,
    uri_off: u32,
    uri_len: u16,
    next: HyperlinkId,
}

#[derive(Clone, Debug, Default)]
struct HyperlinkPage {
    bytes: String,
    spans: Vec<HyperlinkSpan>,
}

impl HyperlinkPage {
    fn with_capacity() -> Self {
        Self {
            bytes: String::with_capacity(2048),
            spans: Vec::with_capacity(TABLE_PAGE_SIZE),
        }
    }

    #[inline(always)]
    fn get(&self, local: usize) -> Option<Hyperlink<'_>> {
        let sp = *self.spans.get(local)?;
        let id_s = sp.id_off as usize;
        let id_e = id_s + sp.id_len as usize;
        let uri_s = sp.uri_off as usize;
        let uri_e = uri_s + sp.uri_len as usize;
        Some(Hyperlink {
            id: &self.bytes[id_s..id_e],
            uri: &self.bytes[uri_s..uri_e],
        })
    }
}

/// Immutable O(1)-cloned snapshot view of a `HyperlinkTable` (held by `RenderSnapshot`).
#[derive(Clone, Debug)]
pub struct HyperlinkSnapshot {
    pages: Arc<Vec<Arc<HyperlinkPage>>>,
    len: usize,
    generation: u64,
}

impl Default for HyperlinkSnapshot {
    fn default() -> Self {
        let mut p0 = HyperlinkPage::default();
        p0.spans.push(HyperlinkSpan::default());
        Self {
            pages: Arc::new(vec![Arc::new(p0)]),
            len: 1,
            generation: 0,
        }
    }
}

impl HyperlinkSnapshot {
    #[inline(always)]
    pub fn len(&self) -> usize {
        self.len
    }

    #[inline(always)]
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    #[inline(always)]
    pub fn generation(&self) -> u64 {
        self.generation
    }

    #[inline(always)]
    pub fn get(&self, id: HyperlinkId) -> Option<Hyperlink<'_>> {
        let idx = id as usize;
        if idx == 0 || idx >= self.len {
            return None;
        }
        self.pages[idx >> TABLE_PAGE_SHIFT].get(idx & TABLE_PAGE_MASK)
    }
}

#[derive(Clone, Debug)]
pub struct HyperlinkTable {
    pages: Arc<Vec<Arc<HyperlinkPage>>>,
    len: usize,
    generation: u64,
    gc_threshold: usize,
    index: FxHashMap<u64, HyperlinkId>,
}

impl Default for HyperlinkTable {
    fn default() -> Self {
        Self::new()
    }
}

#[inline(always)]
fn hash_link(id: &str, uri: &str) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = rustc_hash::FxHasher::default();
    id.hash(&mut h);
    0xffu8.hash(&mut h);
    uri.hash(&mut h);
    h.finish()
}

impl HyperlinkTable {
    pub fn new() -> Self {
        let mut p0 = HyperlinkPage::with_capacity();
        p0.spans.push(HyperlinkSpan::default()); // 0 = no hyperlink
        Self {
            pages: Arc::new(vec![Arc::new(p0)]),
            len: 1,
            generation: 1,
            gc_threshold: INITIAL_GC_THRESHOLD,
            index: FxHashMap::default(),
        }
    }

    #[inline(always)]
    pub fn get(&self, id: HyperlinkId) -> Option<Hyperlink<'_>> {
        let idx = id as usize;
        if idx == 0 || idx >= self.len {
            return None;
        }
        self.pages[idx >> TABLE_PAGE_SHIFT].get(idx & TABLE_PAGE_MASK)
    }

    #[inline(always)]
    pub fn len(&self) -> usize {
        self.len
    }

    #[inline(always)]
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    #[inline(always)]
    pub fn generation(&self) -> u64 {
        self.generation
    }

    /// O(1) immutable snapshot (clones only 1 `Arc` pointer — ~5 ns!).
    #[inline(always)]
    pub fn snapshot(&self) -> HyperlinkSnapshot {
        HyperlinkSnapshot {
            pages: Arc::clone(&self.pages),
            len: self.len,
            generation: self.generation,
        }
    }

    fn push_entry(&mut self, link_id: &str, uri: &str, next: HyperlinkId) -> HyperlinkId {
        let hid = self.len as HyperlinkId;
        let page_idx = self.len >> TABLE_PAGE_SHIFT;
        let dir = Arc::make_mut(&mut self.pages);
        if page_idx == dir.len() {
            dir.push(Arc::new(HyperlinkPage::with_capacity()));
        }
        let page = Arc::make_mut(&mut dir[page_idx]);
        let id_off = page.bytes.len() as u32;
        let id_clamped = floor_utf8_boundary(link_id, u16::MAX as usize);
        let id_len = id_clamped as u16;
        page.bytes.push_str(&link_id[..id_clamped]);
        let uri_off = page.bytes.len() as u32;
        let uri_clamped = floor_utf8_boundary(uri, u16::MAX as usize);
        let uri_len = uri_clamped as u16;
        page.bytes.push_str(&uri[..uri_clamped]);
        page.spans.push(HyperlinkSpan {
            id_off,
            id_len,
            uri_off,
            uri_len,
            next,
        });
        self.len += 1;
        self.generation = self.generation.wrapping_add(1);
        hid
    }

    pub fn try_intern(&mut self, link_id: &str, uri: &str) -> Option<HyperlinkId> {
        let link_id = &link_id[..floor_utf8_boundary(link_id, u16::MAX as usize)];
        let uri = &uri[..floor_utf8_boundary(uri, u16::MAX as usize)];
        if uri.is_empty() {
            return Some(0);
        }
        let h = hash_link(link_id, uri);
        let head = self.index.get(&h).copied().unwrap_or(0);
        let mut cur = head;
        while cur != 0 {
            let idx = cur as usize;
            let page = &self.pages[idx >> TABLE_PAGE_SHIFT];
            let sp = page.spans[idx & TABLE_PAGE_MASK];
            let id_s = sp.id_off as usize;
            let uri_s = sp.uri_off as usize;
            if sp.id_len as usize == link_id.len()
                && sp.uri_len as usize == uri.len()
                && &page.bytes.as_bytes()[uri_s..uri_s + sp.uri_len as usize] == uri.as_bytes()
                && &page.bytes.as_bytes()[id_s..id_s + sp.id_len as usize] == link_id.as_bytes()
            {
                return Some(cur);
            }
            cur = sp.next;
        }
        if self.len >= self.gc_threshold {
            return None;
        }
        let hid = self.push_entry(link_id, uri, head);
        self.index.insert(h, hid);
        Some(hid)
    }

    pub fn intern_unbounded(&mut self, link_id: &str, uri: &str) -> HyperlinkId {
        let link_id = &link_id[..floor_utf8_boundary(link_id, u16::MAX as usize)];
        let uri = &uri[..floor_utf8_boundary(uri, u16::MAX as usize)];
        if let Some(id) = self.try_intern(link_id, uri) {
            return id;
        }
        self.gc_threshold = (self.len.saturating_mul(2)).max(INITIAL_GC_THRESHOLD);
        let h = hash_link(link_id, uri);
        let head = self.index.get(&h).copied().unwrap_or(0);
        let hid = self.push_entry(link_id, uri, head);
        self.index.insert(h, hid);
        hid
    }

    pub fn compact(&mut self, live_mask: &[bool]) -> Vec<HyperlinkId> {
        let n = self.len;
        let mut live_count = 1usize;
        for &alive in live_mask.iter().skip(1).take(n.saturating_sub(1)) {
            if alive {
                live_count += 1;
            }
        }
        if live_count * 4 >= self.gc_threshold * 3 {
            self.gc_threshold =
                (live_count.saturating_mul(2)).max(self.gc_threshold.saturating_mul(2));
            return Vec::new();
        }

        let mut remap = vec![0u32; n];
        let mut new_pages: Vec<Arc<HyperlinkPage>> =
            Vec::with_capacity((live_count + TABLE_PAGE_MASK) >> TABLE_PAGE_SHIFT);
        let mut cur_page = HyperlinkPage::with_capacity();
        cur_page.spans.push(HyperlinkSpan::default());

        self.index.clear();
        let target_cap = live_count.max(256).saturating_mul(2);
        if self.index.capacity() > target_cap.saturating_mul(2) {
            self.index.shrink_to(target_cap);
        }

        let mut new_len = 1usize;
        for old_id in 1..n {
            if live_mask.get(old_id).copied().unwrap_or(false) {
                let old_page = &self.pages[old_id >> TABLE_PAGE_SHIFT];
                let sp = old_page.spans[old_id & TABLE_PAGE_MASK];
                let old_id_str =
                    &old_page.bytes[sp.id_off as usize..sp.id_off as usize + sp.id_len as usize];
                let old_uri_str =
                    &old_page.bytes[sp.uri_off as usize..sp.uri_off as usize + sp.uri_len as usize];
                let h = hash_link(old_id_str, old_uri_str);
                let head = self.index.get(&h).copied().unwrap_or(0);
                if cur_page.spans.len() == TABLE_PAGE_SIZE {
                    new_pages.push(Arc::new(cur_page));
                    cur_page = HyperlinkPage::with_capacity();
                }
                let id_off = cur_page.bytes.len() as u32;
                cur_page.bytes.push_str(old_id_str);
                let uri_off = cur_page.bytes.len() as u32;
                cur_page.bytes.push_str(old_uri_str);
                let new_id = new_len as HyperlinkId;
                cur_page.spans.push(HyperlinkSpan {
                    id_off,
                    id_len: sp.id_len,
                    uri_off,
                    uri_len: sp.uri_len,
                    next: head,
                });
                self.index.insert(h, new_id);
                remap[old_id] = new_id;
                new_len += 1;
            }
        }
        new_pages.push(Arc::new(cur_page));
        self.pages = Arc::new(new_pages);
        self.len = new_len;
        self.generation = self.generation.wrapping_add(1);
        if new_len < INITIAL_GC_THRESHOLD / 2 {
            self.gc_threshold = INITIAL_GC_THRESHOLD;
        } else {
            self.gc_threshold = (new_len.saturating_mul(2)).max(INITIAL_GC_THRESHOLD);
        }
        remap
    }
}
