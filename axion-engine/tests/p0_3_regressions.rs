//! Stage P0.3 Permanent Regression Suite.
//! Covers every HIGH and MEDIUM defect identified in `INDEPENDENT_P0_2_AUDIT.md`,
//! plus SSE2 Cell8->Cell12 unpack verification and adaptive memory reclamation.

use axion_engine::{
    cell::MAX_INLINE_GRAPHEME_ID, Cell, CursorShape, GraphemeTable, HyperlinkTable, PackedColor,
    RenderSnapshot, Terminal, TerminalConfig,
};
use std::fmt::Write as _;

fn assert_wide_invariants(t: &Terminal, ctx: &str) {
    let g = t.state.active_grid();
    for hi in 0..g.total_rows() {
        let row = g.history_row(hi);
        for c in 0..row.len() {
            if row[c].is_wide() {
                assert!(
                    c + 1 < row.len() && row[c + 1].is_wide_spacer(),
                    "[{ctx}] dangling Wide at hist row {hi} col {c}"
                );
            } else if row[c].is_wide_spacer() {
                assert!(
                    c > 0 && row[c - 1].is_wide(),
                    "[{ctx}] orphan WideSpacer at hist row {hi} col {c}"
                );
            }
        }
    }
}

#[test]
fn reg_p03_wide_char_hygiene_clear_span_dch_ich_overflow_and_utf8_wrap() {
    // 1. ECH / clear_span right before a wide char (exclusive col_end must NOT touch col 2..3)
    let mut t = Terminal::new(TerminalConfig { cols: 10, rows: 3, scrollback: 0 });
    t.advance_bytes("AB中CD".as_bytes());
    t.advance_bytes(b"\x1b[1;1H\x1b[2X");
    let r0 = t.state.active_grid().visible_row(0);
    assert!(r0[0].is_empty() && r0[1].is_empty());
    assert!(r0[2].is_wide() && r0[3].is_wide_spacer());
    assert_wide_invariants(&t, "ech_before_wide");

    // 2. ECH / clear_span on col 0..1 of a wide char at (0, 1) must clear col 1 spacer too
    t.advance_bytes("\x1b[2;1H中CD\x1b[2;1H\x1b[1X".as_bytes());
    let r1 = t.state.active_grid().visible_row(1);
    assert!(r1[0].is_empty() && r1[1].is_empty());
    assert_wide_invariants(&t, "ech_col0_half_wide");

    // 3. DCH delete_cells right before wide char at (2, 3) must shift both lead and spacer cleanly
    t.advance_bytes("\x1b[3;1HAB中CD\x1b[3;1H\x1b[2P".as_bytes());
    let r2 = t.state.active_grid().visible_row(2);
    assert!(r2[0].is_wide() && r2[1].is_wide_spacer());
    assert_wide_invariants(&t, "dch_before_wide");

    // 4. ICH insert_cells landing on WideSpacer must clear BOTH halves before shifting
    let mut t_ich = Terminal::new(TerminalConfig { cols: 10, rows: 2, scrollback: 0 });
    t_ich.advance_bytes("中CD\x1b[1;2H\x1b[1@".as_bytes());
    let ri = t_ich.state.active_grid().visible_row(0);
    assert!(ri[0].is_empty() && ri[1].is_empty() && ri[2].is_empty());
    assert_eq!(ri[3].inline_char(), Some('C'));
    assert_wide_invariants(&t_ich, "ich_on_spacer");

    // 5. put_utf8_run starting on WideSpacer at last column (cols - 1) followed by wide char wrapping
    let mut t_utf = Terminal::new(TerminalConfig { cols: 6, rows: 3, scrollback: 0 });
    t_utf.advance_bytes("abcd日\x1b[1;6H漢".as_bytes());
    let ru0 = t_utf.state.active_grid().visible_row(0);
    let ru1 = t_utf.state.active_grid().visible_row(1);
    assert!(ru0[4].is_wide() && ru0[5].is_wide_spacer(), "row 0 wide char must remain intact when next wide wraps");
    assert!(ru1[0].is_wide() && ru1[1].is_wide_spacer());
    assert_wide_invariants(&t_utf, "utf8_run_wrap_on_last_col_spacer");

    // 6. write_ascii_span_overflow adjacent to & splitting wide chars
    let mut t_ov = Terminal::new(TerminalConfig { cols: 120, rows: 4, scrollback: 700 });
    let mut setup = String::with_capacity(65536);
    for i in 0..65_540usize {
        let _ = write!(&mut setup, "\x1b[38;2;{};{};{}m.", i & 255, (i >> 8) & 255, (i >> 16) & 255);
        if setup.len() >= 65536 {
            t_ov.advance_bytes(setup.as_bytes());
            setup.clear();
        }
    }
    if !setup.is_empty() {
        t_ov.advance_bytes(setup.as_bytes());
    }
    t_ov.advance_bytes("\x1b[1;1H\x1b[2K\x1b[0mAB中CD\x1b[1;1H\x1b[38;2;255;255;0mXY".as_bytes());
    t_ov.advance_bytes("\x1b[2;1H\x1b[2K\x1b[0m中CD\x1b[2;1H\x1b[38;2;255;255;0mZ".as_bytes());
    assert_wide_invariants(&t_ov, "write_ascii_span_overflow");
}

#[test]
fn reg_p03_long_unicode_grapheme_and_hyperlink_utf8_safe() {
    // 1. 66 KiB combining-mark flood on 2-byte UTF-8 base 'é' (byte 65535 is mid-char!) must NOT panic
    let mut t = Terminal::new(TerminalConfig { cols: 20, rows: 4, scrollback: 0 });
    let mut flood = String::from("é");
    for _ in 0..33_000 {
        flood.push('\u{0301}');
    }
    t.advance_bytes(flood.as_bytes());
    let c0 = t.state.active_grid().visible_row(0)[0];
    assert!(c0.is_grapheme());
    let g = t.state.graphemes.get(c0.grapheme_id().unwrap());
    assert!(g.starts_with('é') && g.len() <= 256);

    // 2. Direct GraphemeTable & HyperlinkTable insertion of >65535 B multi-byte UTF-8 must truncate cleanly on char boundary
    let mut gt = GraphemeTable::new();
    let gid = gt.try_intern(&flood).expect("intern long utf8 grapheme");
    assert!(gt.get(gid).len() <= u16::MAX as usize);
    assert!(gt.get(gid).starts_with('é'));

    let mut ht = HyperlinkTable::new();
    let hid = ht.try_intern(&flood, &flood).expect("intern long utf8 hyperlink");
    let link = ht.get(hid).unwrap();
    assert!(link.id.len() <= u16::MAX as usize && link.uri.len() <= u16::MAX as usize);
}

#[test]
fn reg_p03_cell_inline_char_wide_spacer_and_sse2_unpack_exact() {
    // WideSpacer must return None from inline_char() (consistent with internal Cell8)
    let spacer = Cell::wide_spacer(42, 7);
    assert_eq!(spacer.inline_char(), None);

    // Verify SSE2 unpack_slice_inline preserves every bit across all remainder lengths 1..=17 and 120 cols
    for cols in [1usize, 2, 3, 4, 5, 7, 8, 9, 15, 16, 17, 120] {
        let mut t = Terminal::new(TerminalConfig { cols, rows: 2, scrollback: 4 });
        let mut payload = String::new();
        for c in 0..cols {
            let fg = (c % 200) + 16;
            let _ = write!(
                &mut payload,
                "\x1b[38;5;{fg}m\x1b]8;id=L{c};https://x/{c}\x07{}",
                (b'A' + (c % 26) as u8) as char
            );
        }
        t.advance_bytes(payload.as_bytes());
        let mut snap = RenderSnapshot::default();
        t.snapshot_into(&mut snap, 0);
        let row = t.state.active_grid().visible_row(0);
        for c in 0..cols {
            let expected_ch = (b'A' + (c % 26) as u8) as char;
            assert_eq!(row[c].inline_char(), Some(expected_ch), "cols={cols} c={c}");
            assert_eq!(snap.cell(0, c), row[c], "snap vs visible_row mismatch cols={cols} c={c}");
            assert_eq!(
                snap.style(snap.cell(0, c)).fg,
                PackedColor::indexed(((c % 200) + 16) as u8)
            );
            assert_eq!(snap.hyperlink(snap.cell(0, c)).unwrap().id, format!("L{c}"));
        }
    }
}

#[test]
fn reg_p03_damage_report_on_viewport_offset_transitions() {
    let mut t = Terminal::new(TerminalConfig { cols: 16, rows: 4, scrollback: 20 });
    for i in 0..10 {
        t.advance_bytes(format!("row-{i:02}\r\n").as_bytes());
    }
    let mut snap = RenderSnapshot::default();
    t.snapshot_into(&mut snap, 0);
    assert!(snap.damage.full_dirty);

    // Clean at vp_off = 0
    t.snapshot_into(&mut snap, 0);
    assert!(!snap.damage.full_dirty && snap.damage.dirty_rows.is_empty());

    // Scroll into history (0 -> 3): MUST mark full_dirty!
    t.snapshot_into(&mut snap, 3);
    assert!(snap.damage.full_dirty, "changing viewport_offset 0->3 must mark full_dirty");
    assert_eq!(snap.viewport_offset, 3);

    // Stay at vp_off = 3 with no mutations: clean!
    t.snapshot_into(&mut snap, 3);
    assert!(!snap.damage.full_dirty && snap.damage.dirty_rows.is_empty());

    // Live mutation while viewing vp_off = 3: MUST mark full_dirty!
    t.advance_bytes(b"new-line\r\n");
    t.snapshot_into(&mut snap, 3);
    assert!(snap.damage.full_dirty, "mutation while viewport_offset>0 must mark full_dirty");

    // Return to live viewport (3 -> 0): MUST mark full_dirty!
    t.snapshot_into(&mut snap, 0);
    assert!(snap.damage.full_dirty, "changing viewport_offset 3->0 must mark full_dirty");
}

#[test]
fn reg_p03_parser_chunk_invariance_osc_can_sub_and_csi_intermediate() {
    let cases: &[(&str, &[u8])] = &[
        ("osc_can", b"\x1b]0;bad\x18VISIBLE\x07"),
        ("osc_sub", b"\x1b]0;bad\x1aVISIBLE\x07"),
        ("csi_digit_after_intermediate", b"\x1b[5 3qA"),
    ];
    for &(name, data) in cases {
        let mut bulk = Terminal::new(TerminalConfig { cols: 24, rows: 3, scrollback: 0 });
        bulk.advance_bytes(data);
        for blk in [1usize, 2, 3, 5, 7] {
            let mut t = Terminal::new(TerminalConfig { cols: 24, rows: 3, scrollback: 0 });
            for chunk in data.chunks(blk) {
                t.advance_bytes(chunk);
            }
            assert_eq!(t.state.title, bulk.state.title, "[{name}] title diff blk={blk}");
            assert_eq!(t.visible_row_text(0), bulk.visible_row_text(0), "[{name}] text diff blk={blk}");
            assert_eq!(t.state.cursor_shape, bulk.state.cursor_shape, "[{name}] shape diff blk={blk}");
        }
    }
    // Verify exact VT500 semantics too: CAN aborts OSC -> title stays empty, "VISIBLE" printed;
    // malformed CSI `\x1b[5 3q` is ignored -> cursor stays Block!
    let mut t1 = Terminal::new(TerminalConfig { cols: 24, rows: 3, scrollback: 0 });
    t1.advance_bytes(b"\x1b]0;bad\x18VISIBLE\x07");
    assert_eq!(t1.state.title, "");
    assert_eq!(t1.visible_row_text(0), "VISIBLE");

    let mut t2 = Terminal::new(TerminalConfig { cols: 24, rows: 3, scrollback: 0 });
    t2.advance_bytes(b"\x1b[5 3qA");
    assert_eq!(t2.state.cursor_shape, CursorShape::Block);
    assert_eq!(t2.visible_row_text(0), "A");
}

#[test]
fn reg_p03_resize_to_col_1_preserves_wide_invariants() {
    let mut t = Terminal::new(TerminalConfig { cols: 80, rows: 6, scrollback: 50 });
    t.advance_bytes("Hello 中文 🚀 World\r\nSecond 日本語 line\r\n".as_bytes());
    for (c, r) in [(1, 6), (257, 6), (2, 6), (1, 4), (80, 6)] {
        t.resize(c, r);
        assert_wide_invariants(&t, &format!("resize_{c}x{r}"));
    }
}

#[test]
fn reg_p03_grapheme_21bit_ceiling_no_gc_storm_and_preserves_base_cell() {
    // Saturate GraphemeTable to MAX_INLINE_GRAPHEME_ID directly, verify compact(&live_all) skips rebuild!
    let mut t = Terminal::new(TerminalConfig { cols: 16, rows: 2, scrollback: 0 });
    let mut s = String::with_capacity(16);
    for i in 1..MAX_INLINE_GRAPHEME_ID {
        s.clear();
        let _ = write!(&mut s, "g{i}");
        assert!(t.state.graphemes.intern_unbounded(&s).is_some());
    }
    assert_eq!(t.state.graphemes.len(), MAX_INLINE_GRAPHEME_ID);
    let live_all = vec![true; t.state.graphemes.len()];
    let remap = t.state.graphemes.compact(&live_all);
    assert!(remap.is_empty(), "compact() at 100% saturated 21-bit ceiling must skip rebuild");
}

#[test]
fn reg_p03_adaptive_gc_on_clear_scrollback_and_screen() {
    let mut t = Terminal::new(TerminalConfig { cols: 120, rows: 36, scrollback: 500 });
    let mut buf = String::with_capacity(65536);
    for i in 1..=20_000usize {
        let _ = write!(
            &mut buf,
            "\x1b[38;2;{};{};{}m\x1b]8;id=k{i};https://k/{i}\x07X",
            i & 255,
            (i >> 8) & 255,
            (i >> 16) & 255
        );
        if buf.len() >= 65536 {
            t.advance_bytes(buf.as_bytes());
            buf.clear();
        }
    }
    if !buf.is_empty() {
        t.advance_bytes(buf.as_bytes());
    }
    assert!(t.state.styles.len() >= 20_000);
    assert!(t.state.hyperlinks.len() >= 20_000);

    // Clear scrollback + viewport + reset pen -> tables must compact down immediately!
    t.advance_bytes(b"\x1b[0m\x1b]8;;\x07\x1b[3J\x1b[2J\x1b[H");
    assert!(
        t.state.styles.len() <= 2,
        "styles should compact after ESC[3J]+ESC[2J], got {}",
        t.state.styles.len()
    );
    assert!(
        t.state.hyperlinks.len() <= 2,
        "hyperlinks should compact after ESC[3J]+ESC[2J], got {}",
        t.state.hyperlinks.len()
    );
}
