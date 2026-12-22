use axion_engine::{
    Cell, CellWidth, CursorShape, PackedColor, RenderSnapshot, Style, StyleFlags, Terminal,
    TerminalConfig, UnderlineStyle,
};

fn make_term(cols: usize, rows: usize, scrollback: usize) -> Terminal {
    Terminal::new(TerminalConfig {
        cols,
        rows,
        scrollback,
    })
}

#[test]
fn cell_layout_invariants() {
    assert_eq!(std::mem::size_of::<Cell>(), 12);
    assert_eq!(std::mem::align_of::<Cell>(), 4);
    assert_eq!(Cell::EMPTY.word0, 0);
    assert_eq!(Cell::EMPTY.style_id, 0);
    assert_eq!(Cell::EMPTY.hyperlink_id, 0);
    assert!(Cell::EMPTY.is_empty());

    let c = Cell::ascii(b'A', 42, 0);
    assert_eq!(c.inline_char(), Some('A'));
    assert_eq!(c.style_id, 42);
    assert_eq!(c.width_kind(), CellWidth::Narrow);
    assert!(!c.is_grapheme());
    assert!(!c.is_empty());

    let w = Cell::from_char('中', CellWidth::Wide, 7, 0);
    assert_eq!(w.inline_char(), Some('中'));
    assert!(w.is_wide());
    assert_eq!(w.style_id, 7);

    let cont = Cell::wide_spacer(7, 0);
    assert!(cont.is_wide_spacer());
    assert_eq!(cont.style_id, 7);

    let g = Cell::from_grapheme(123, CellWidth::Wide, 9, 5);
    assert!(g.is_grapheme());
    assert_eq!(g.grapheme_id(), Some(123));
    assert_eq!(g.style_id, 9);
    assert_eq!(g.hyperlink_id, 5);
    assert!(g.is_wide());
}

#[test]
fn basic_ascii_wrap_and_scroll() {
    let mut t = make_term(10, 4, 100);
    t.advance_bytes(b"0123456789abcdefghij\r\nline3\r\nline4\r\nline5");
    assert_eq!(t.scrollback_len(), 1);
    assert_eq!(t.visible_row_text(0), "abcdefghij");
    assert_eq!(t.visible_row_text(1), "line3");
    assert_eq!(t.visible_row_text(2), "line4");
    assert_eq!(t.visible_row_text(3), "line5");
    assert_eq!(t.cursor_pos(), (5, 3));
}

#[test]
fn chunk_splitting_equivalence_1byte_vs_bulk() {
    let payload: &[u8] = concat!(
        "\x1b]0;Axion Title\x07",
        "\x1b[1;3;38;2;255;128;64;48;5;236mHello \u{041F}\u{0440}\u{0438}\u{0432}\u{0435}\u{0442} \u{4E2D}\u{6587}!\x1b[0m\r\n",
        "\x1b]8;id=doc1;https://example.com/a\x1b\\Link\x1b]8;;\x1b\\ ",
        "cafe\u{0301} \u{1F468}\u{200D}\u{1F469}\u{200D}\u{1F467}\u{200D}\u{1F466}\r\n",
        "\x1b[4:3;58:2::10:20:30mCurly\x1b[0m\x1b[5;10HPlaced",
    )
    .as_bytes();

    let mut bulk = make_term(40, 10, 100);
    bulk.advance_bytes(payload);

    let mut byte_by_byte = make_term(40, 10, 100);
    for &b in payload {
        byte_by_byte.advance_bytes(&[b]);
    }

    assert_eq!(bulk.cursor_pos(), byte_by_byte.cursor_pos());
    assert_eq!(bulk.state.title, byte_by_byte.state.title);
    assert_eq!(bulk.state.title, "Axion Title");

    for r in 0..10 {
        assert_eq!(
            bulk.visible_row_text(r),
            byte_by_byte.visible_row_text(r),
            "row {r} text mismatch"
        );
        for c in 0..40 {
            let ca = bulk.state.active_grid().visible_row(r)[c];
            let cb = byte_by_byte.state.active_grid().visible_row(r)[c];
            let sa = bulk.state.styles.get(ca.style_id);
            let sb = byte_by_byte.state.styles.get(cb.style_id);
            assert_eq!(sa, sb, "style mismatch at ({r},{c})");
            assert_eq!(ca.width_kind(), cb.width_kind(), "width mismatch at ({r},{c})");
            assert_eq!(ca.hyperlink_id, cb.hyperlink_id, "hyperlink mismatch at ({r},{c})");
        }
    }
}

#[test]
fn wide_char_boundary_and_overwrite_hygiene() {
    let mut t = make_term(5, 3, 20);
    // 4 ASCII + 1 wide char ('中' needs 2 cols -> wraps to row 1!)
    t.advance_bytes("abcd\u{4E2D}x".as_bytes());
    assert_eq!(t.visible_row_text(0), "abcd");
    assert_eq!(t.visible_row_text(1), "\u{4E2D}x");
    assert!(t.state.active_grid().visible_row(1)[0].is_wide());
    assert!(t.state.active_grid().visible_row(1)[1].is_wide_spacer());

    // Overwrite right half of wide char at (1, 1) with 'Z' -> left half must become space/empty!
    t.advance_bytes(b"\x1b[2;2HZ");
    assert_eq!(t.state.active_grid().visible_row(1)[0].inline_char(), Some(' '));
    assert!(!t.state.active_grid().visible_row(1)[0].is_wide());
    assert_eq!(t.state.active_grid().visible_row(1)[1].inline_char(), Some('Z'));

    // Place wide char at (2, 0..1), then overwrite left half at (2, 0) with 'Q' -> right half cleared!
    t.advance_bytes("\x1b[3;1H\u{65E5}\x1b[3;1HQ".as_bytes());
    assert_eq!(t.state.active_grid().visible_row(2)[0].inline_char(), Some('Q'));
    assert!(!t.state.active_grid().visible_row(2)[1].is_wide_spacer());
}

#[test]
fn sgr_truecolor_indexed_colon_and_bce() {
    let mut t = make_term(20, 5, 20);
    // Semicolon TrueColor + bold + italic
    t.advance_bytes(b"\x1b[1;3;38;2;12;34;56;48;2;78;90;123mA");
    // Colon ITU T.416 TrueColor + curly underline + underline color + overline
    t.advance_bytes(b"\x1b[0;4:3;53;38:2::200:100:50;58:2::1:2:3mB");
    // 256-color + BCE erase rest of line
    t.advance_bytes(b"\x1b[0;48;5;196m\x1b[K");

    let ca = t.state.active_grid().visible_row(0)[0];
    let sa = t.state.styles.get(ca.style_id);
    assert_eq!(sa.fg, PackedColor::rgb(12, 34, 56));
    assert_eq!(sa.bg, PackedColor::rgb(78, 90, 123));
    assert!(sa.flags.contains(StyleFlags::BOLD | StyleFlags::ITALIC));

    let cb = t.state.active_grid().visible_row(0)[1];
    let sb = t.state.styles.get(cb.style_id);
    assert_eq!(sb.fg, PackedColor::rgb(200, 100, 50));
    assert_eq!(sb.underline_color, PackedColor::rgb(1, 2, 3));
    assert_eq!(sb.flags.underline_style(), UnderlineStyle::Curly);
    assert!(sb.flags.contains(StyleFlags::OVERLINE));

    let cc = t.state.active_grid().visible_row(0)[5];
    let sc = t.state.styles.get(cc.style_id);
    assert_eq!(sc.bg, PackedColor::indexed(196));
}

#[test]
fn decstbm_scroll_region_and_insert_delete_lines() {
    let mut t = make_term(10, 6, 50);
    t.advance_bytes(b"r0\r\nr1\r\nr2\r\nr3\r\nr4\r\nr5");
    // Set scroll region rows 2..5 (1-based => 0-based rows 1..=4)
    t.advance_bytes(b"\x1b[2;5r\x1b[5;1H\r\nNEW");
    assert_eq!(t.visible_row_text(0), "r0");
    assert_eq!(t.visible_row_text(1), "r2");
    assert_eq!(t.visible_row_text(2), "r3");
    assert_eq!(t.visible_row_text(3), "r4");
    assert_eq!(t.visible_row_text(4), "NEW");
    assert_eq!(t.visible_row_text(5), "r5");

    // Reverse index at top of scroll region scrolls region down
    t.advance_bytes(b"\x1b[2;1H\x1bMTOP");
    assert_eq!(t.visible_row_text(0), "r0");
    assert_eq!(t.visible_row_text(1), "TOP");
    assert_eq!(t.visible_row_text(2), "r2");
    assert_eq!(t.visible_row_text(4), "r4");
    assert_eq!(t.visible_row_text(5), "r5");
}

#[test]
fn alt_screen_cursor_save_and_sync_output() {
    let mut t = make_term(20, 5, 50);
    t.advance_bytes(b"PRIMARY\x1b[3;5H");
    assert_eq!(t.cursor_pos(), (4, 2));

    // Enter alt screen (1049h) + Synchronized Output (2026h/l)
    t.advance_bytes(b"\x1b[?1049h\x1b[?2026hALT_FRAME\x1b[?2026l");
    assert!(t.state.is_alt());
    assert_eq!(t.visible_row_text(0), "ALT_FRAME");
    assert_eq!(t.state.sync_output_frames, 1);

    // Leave alt screen (1049l) -> primary content and cursor restored
    t.advance_bytes(b"\x1b[?1049l");
    assert!(!t.state.is_alt());
    assert_eq!(t.visible_row_text(0), "PRIMARY");
    assert_eq!(t.cursor_pos(), (4, 2));
}

#[test]
fn resize_reflow_narrower_and_wider_roundtrip() {
    let mut t = make_term(20, 6, 100);
    t.advance_bytes(b"0123456789abcdefghijKLMNO\r\nSECOND_LINE");
    assert_eq!(t.visible_row_text(0), "0123456789abcdefghij");
    assert_eq!(t.visible_row_text(1), "KLMNO");
    assert_eq!(t.visible_row_text(2), "SECOND_LINE");
    assert_eq!(t.cursor_pos(), (11, 2));

    // Narrow to 10 cols -> first logical line wraps across 3 rows, second across 2 rows
    t.resize(10, 6);
    assert_eq!(t.visible_row_text(0), "0123456789");
    assert_eq!(t.visible_row_text(1), "abcdefghij");
    assert_eq!(t.visible_row_text(2), "KLMNO");
    assert_eq!(t.visible_row_text(3), "SECOND_LIN");
    assert_eq!(t.visible_row_text(4), "E");
    assert_eq!(t.cursor_pos(), (1, 4));

    // Widen to 30 cols -> both logical lines unwrap completely!
    t.resize(30, 6);
    assert_eq!(t.visible_row_text(0), "0123456789abcdefghijKLMNO");
    assert_eq!(t.visible_row_text(1), "SECOND_LINE");
    assert_eq!(t.cursor_pos(), (11, 1));
}

#[test]
fn resize_reflow_exact_ring_capacity_no_clobber() {
    // Regression test: when produced == new_ring, row 0 must NOT be clobbered!
    let mut t = make_term(10, 4, 6); // ring_rows = 10
    for i in 0..10 {
        t.advance_bytes(format!("L{i:02}\r\n").as_bytes());
    }
    // Resize width 10 -> 12 (same 10 logical lines fit in ring_rows=10)
    t.resize(12, 4);
    assert_eq!(t.visible_row_text(3), "");
    assert_eq!(t.visible_row_text(2), "L09");
    assert_eq!(t.visible_row_text(1), "L08");
    assert_eq!(t.visible_row_text(0), "L07");
    // Oldest surviving row in history must still be intact (not zeroed!)
    let oldest_text = {
        let g = t.state.active_grid();
        let mut s = String::new();
        for c in g.history_row(0) {
            if let Some(ch) = c.inline_char() {
                s.push(ch);
            }
        }
        s.trim_end().to_string()
    };
    assert_eq!(oldest_text, "L01");
}

#[test]
fn damage_tracker_and_render_snapshot() {
    let mut t = make_term(20, 6, 50);
    let mut snap = RenderSnapshot::default();
    t.snapshot_into(&mut snap, 0);
    assert!(snap.damage.full_dirty);

    // Next snapshot with no changes -> clean!
    t.snapshot_into(&mut snap, 0);
    assert!(!snap.damage.full_dirty);
    assert!(snap.damage.dirty_rows.is_empty());

    // Mutate only row 2, cols 4..9
    t.advance_bytes(b"\x1b[3;5HHello\x1b[5 q");
    t.snapshot_into(&mut snap, 0);
    assert!(!snap.damage.full_dirty);
    assert_eq!(snap.damage.dirty_rows.len(), 1);
    assert_eq!(snap.damage.dirty_rows[0].row, 2);
    assert_eq!(snap.damage.dirty_rows[0].col_start, 4);
    assert_eq!(snap.damage.dirty_rows[0].col_end, 9);
    assert_eq!(snap.cursor.col, 9);
    assert_eq!(snap.cursor.row, 2);
    assert_eq!(snap.cursor.shape, CursorShape::Bar);
    assert_eq!(snap.cells[2 * 20 + 4].inline_char(), Some('H'));
}

#[test]
fn dsr_and_dec_line_drawing_and_osc8() {
    let mut t = make_term(20, 5, 20);
    t.advance_bytes(b"\x1b[3;7H\x1b[6n");
    assert_eq!(t.take_responses(), b"\x1b[3;7R");

    // DEC Special Graphics line drawing in G0
    t.advance_bytes(b"\x1b[1;1H\x1b(0lqqk\x1b(B");
    assert_eq!(t.visible_row_text(0), "\u{250C}\u{2500}\u{2500}\u{2510}");

    // OSC 8 hyperlink
    t.advance_bytes(b"\x1b[2;1H\x1b]8;id=abc;https://axion.dev\x07Click\x1b]8;;\x07");
    let c = t.state.active_grid().visible_row(1)[0];
    assert_ne!(c.hyperlink_id, 0);
    let hl = t.state.hyperlinks.get(c.hyperlink_id).unwrap();
    assert_eq!(hl.uri, "https://axion.dev");
    assert_eq!(hl.id, "abc");
}

#[test]
fn style_table_gc_stress_over_70k_unique_styles() {
    // 10x4 grid with 10 scrollback = 140 cells max live, while streaming 70,000 unique RGB styles!
    // Must trigger mark-and-compact GC cleanly without losing any live cell's exact RGB color.
    let mut t = make_term(10, 4, 10);
    for i in 0u32..70_000 {
        let r = (i & 0xFF) as u8;
        let g = ((i >> 8) & 0xFF) as u8;
        let b = ((i >> 16) & 0xFF) as u8;
        let seq = format!("\x1b[38;2;{r};{g};{b}mX");
        t.advance_bytes(seq.as_bytes());
    }
    // Verify the last 10 cells on the bottom row hold exact colors for 69_990..70_000
    assert!(t.state.styles.len() < 10_000, "GC should have compacted table");
    for col in 0..10u32 {
        let idx = 69_990 + col;
        let expected_fg = PackedColor::rgb(
            (idx & 0xFF) as u8,
            ((idx >> 8) & 0xFF) as u8,
            ((idx >> 16) & 0xFF) as u8,
        );
        let cell = t.state.active_grid().visible_row(3)[col as usize];
        let st: Style = t.state.styles.get(cell.style_id);
        assert_eq!(cell.inline_char(), Some('X'));
        assert_eq!(st.fg, expected_fg, "GC corrupted live style at col {col}");
    }
}

#[test]
fn combining_marks_and_zwj_emoji_grapheme_clusters() {
    let mut t = make_term(20, 4, 20);
    // Combining acute accent + multi-person ZWJ family emoji
    t.advance_bytes("cafe\u{0301} \u{1F468}\u{200D}\u{1F469}\u{200D}\u{1F467}\u{200D}\u{1F466}!".as_bytes());
    assert_eq!(t.visible_row_text(0), "cafe\u{0301} \u{1F468}\u{200D}\u{1F469}\u{200D}\u{1F467}\u{200D}\u{1F466}!");
    // 'c'(0) 'a'(1) 'f'(2) 'é'(3) ' '(4) '👨‍👩‍👧‍👦'(5..6) '!'(7)
    let e_acute = t.state.active_grid().visible_row(0)[3];
    assert!(e_acute.is_grapheme());
    assert_eq!(t.state.graphemes.get(e_acute.grapheme_id().unwrap()), "e\u{0301}");

    let family = t.state.active_grid().visible_row(0)[5];
    assert!(family.is_grapheme());
    assert!(family.is_wide());
    assert_eq!(
        t.state.graphemes.get(family.grapheme_id().unwrap()),
        "\u{1F468}\u{200D}\u{1F469}\u{200D}\u{1F467}\u{200D}\u{1F466}"
    );
    assert!(t.state.active_grid().visible_row(0)[6].is_wide_spacer());
    assert_eq!(t.state.active_grid().visible_row(0)[7].inline_char(), Some('!'));
}

#[test]
fn fast_char_width_matches_unicode_width_across_all_bmp() {
    use unicode_width::UnicodeWidthChar;
    for cp in 0u32..=0xFFFF {
        let Some(ch) = char::from_u32(cp) else { continue };
        let fast = axion_engine::terminal::fast_char_width(ch);
        let reference = match cp {
            0x0300..=0x036F
            | 0x1AB0..=0x1AFF
            | 0x1DC0..=0x1DFF
            | 0x200D
            | 0x20D0..=0x20FF
            | 0xFE00..=0xFE0F
            | 0xFE20..=0xFE2F => 0,
            _ => ch.width().unwrap_or(0).min(2),
        };
        assert_eq!(
            fast, reference,
            "fast_char_width mismatch for U+{cp:04X} ({ch:?})"
        );
    }
}
