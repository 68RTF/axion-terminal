//! # Axion Engine (Stage P0.3)
//!
//! Standalone, high-performance, correctness-hardened headless terminal emulation core in Rust.
//!
//! ## Architectural Highlights (`Hot8 + Compact Cold8 + Sparse u32 Side-Table`)
//! - **8-byte internal `Cell8`** + **12-byte public `Copy` `Cell`** (`[0u32; 3] == Cell::EMPTY`):
//!   inline 16-bit IDs with lossless sparse 32-bit overflow side-tables (`4.29B` live styles &
//!   hyperlinks) plus 21-bit inline `GraphemeId` (`2 097 150` live multi-codepoint clusters).
//! - **L1-resident Hot Viewport (`34.5 KiB` at `120×36`) + Compact 256-row Cold Scrollback Pages**
//!   with trailing-empty trimming, O(1) page recycling, adaptive capacity reclamation, and
//!   non-destructive reflow across temporary narrow -> wide window resizes.
//! - **Chunked `Arc` Side-Tables** (`StyleTable`, `GraphemeTable`, `HyperlinkTable`) with
//!   adaptive exponential-threshold GC, index shrinking, and **O(1) self-contained immutable `RenderSnapshot`**.
//! - **Direct Hybrid SIMD SSE2/AVX2 VT/UTF-8 Parser** with chunk-split invariance and full VT500 fallback.
//! - **Exact `DamageTracker`** covering wide-char hygiene, post-scroll shifts, and scrollback `viewport_offset`.

pub mod cell;
pub mod damage;
pub mod grid;
pub mod parser;
pub mod snapshot;
pub mod terminal;

pub use cell::{
    Cell, CellWidth, GraphemeId, GraphemeSnapshot, GraphemeTable, Hyperlink, HyperlinkId,
    HyperlinkSnapshot, HyperlinkTable, PackedColor, Style, StyleFlags, StyleId, StyleSnapshot,
    StyleTable, UnderlineStyle,
};
pub use damage::{DamageReport, DamageTracker, RowDamage};
pub use grid::{Grid, RowMeta, RowView};
pub use parser::{CsiParams, Parser, Perform};
pub use snapshot::{CursorShape, CursorSnapshot, RenderSnapshot};
pub use terminal::{Charset, SavedCursor, Terminal, TerminalConfig, TerminalModes, TerminalState};
