use axion_engine::{Cell, CellWidth, DamageTracker, Grid, Terminal, TerminalConfig};

fn term(cols: usize, rows: usize) -> Terminal {
    Terminal::new(TerminalConfig {
        cols,
        rows,
        scrollback: 32,
    })
}

#[test]
fn saved_insertion_at_margin_survives_alt_resize() {
    let mut t = term(8, 4);
    t.advance_bytes(b"ABCDEFG\x1b[?1049h");
    t.resize(7, 4);
    t.resize(8, 4);
    t.advance_bytes(b"\x1b[?1049l!");
    assert_eq!(t.visible_row_text(0), "ABCDEFG!");
}

#[test]
fn wide_wrap_has_no_logical_padding() {
    let mut t = term(8, 4);
    t.advance_bytes("A中B".as_bytes());
    t.resize(2, 4);
    assert_eq!(t.visible_row_text(0), "A");
    assert_eq!(t.visible_row_text(1), "中");
    assert_eq!(t.visible_row_text(2), "B");
    t.resize(8, 4);
    assert_eq!(t.visible_row_text(0), "A中B");
    assert_eq!(t.cursor_pos(), (4, 0));
}

#[test]
fn repeated_resizes_match_original_text_and_explicit_widths() {
    // Literal column counts, independent of the parser and the reflow algorithm.
    for (text, width) in [
        ("ABCDEFG", 7),
        ("A中B", 4),
        ("A 中B", 5),
        ("A  中 B", 7),
        ("A🙂B", 4),
        ("e\u{301}中B", 4),
        ("A👩‍💻B", 4),
        ("中A界🙂", 7),
        ("A中B中C", 7),
        ("Ae\u{301}B", 3),
    ] {
        for alt in [false, true] {
            for chunk in [1, text.len()] {
                let mut t = term(8, 4);
                for part in text.as_bytes().chunks(chunk) {
                    t.advance_bytes(part);
                }
                for _ in 0..3 {
                    if alt {
                        t.advance_bytes(b"\x1b[?1049hZ");
                    }
                    for cols in [width, 2, 1, 3, 5, 2, 8] {
                        t.resize(cols, 4);
                        if alt {
                            assert_eq!(t.visible_row_text(0), "Z");
                        }
                    }
                    if alt {
                        t.advance_bytes(b"\x1b[?1049l");
                    }
                    assert_eq!(t.visible_row_text(0), text, "alt={alt} chunk={chunk}");
                    assert_eq!(t.cursor_pos(), (width, 0), "{text} alt={alt} chunk={chunk}");
                    assert!(!t.state.wrap_next);
                }
                t.advance_bytes(b"!");
                assert_eq!(t.visible_row_text(0), format!("{text}!"));
            }
        }
    }
}

#[test]
fn saved_pending_wrap_and_explicit_last_cell_are_distinct() {
    for positioned in [false, true] {
        let mut t = term(8, 4);
        t.advance_bytes(b"ABCDEFGH");
        if positioned {
            t.advance_bytes(b"\x1b[1;8H");
        }
        t.advance_bytes(b"\x1b[?1049h\x1b[?7l");
        t.resize(4, 4);
        t.resize(8, 4);
        t.advance_bytes(b"\x1b[?1049l");
        assert_eq!(t.state.wrap_next, !positioned);
        t.advance_bytes(b"!");
        assert_eq!(
            t.visible_row_text(0),
            if positioned { "ABCDEFG!" } else { "ABCDEFGH" }
        );
        assert_eq!(t.visible_row_text(1), if positioned { "" } else { "!" });
    }
}

#[test]
fn direct_wide_wrap_preserves_gaps_and_spaces_in_history() {
    for (s, expected) in [
        ("A中B", "A中B"),
        ("A 中B", "A 中B"),
        ("A\x1b[3G中B", "A 中B"),
    ] {
        let mut t = term(if s == "A中B" { 2 } else { 3 }, 2);
        t.advance_bytes(s.as_bytes());
        t.resize(8, 2);
        assert_eq!(t.visible_row_text(0), expected);
    }
}

#[test]
fn wide_overflow_cells_reflow_without_padding() {
    let mut g = Grid::new(8, 2, 32);
    let mut d = DamageTracker::new(8, 2);
    let wide = Cell::from_char_z('界', CellWidth::Wide, 80_123, 90_456, 2);
    let spacer = Cell::wide_spacer_z(80_123, 90_456, 2);
    let a = Cell::ascii(b'A', 0, 0);
    let b = Cell::ascii(b'B', 0, 0);
    g.set_narrow_cell(0, 0, a, &mut d);
    g.set_wide_cell(0, 1, wide, spacer, &mut d);
    g.set_narrow_cell(0, 3, b, &mut d);
    let pos = g.resize_reflow(2, 2, 4, 0);
    assert_eq!(g.resize_reflow(8, 2, pos.0, pos.1), (4, 0));
    assert_eq!(&g.visible_row(0).as_slice()[..4], &[a, wide, spacer, b]);
}

#[test]
fn active_alt_preserves_insertion_if_no_content_was_cropped() {
    for (text, width) in [("ABCDEFG", 7), ("A中B", 4), ("e\u{301}🙂B", 4)] {
        let mut t = term(8, 4);
        t.advance_bytes(b"main\x1b[?1049h");
        t.advance_bytes(text.as_bytes());
        for _ in 0..3 {
            t.resize(width, 4);
            assert!(t.state.wrap_next);
            t.resize(8, 4);
        }
        t.advance_bytes(b"!");
        assert_eq!(t.visible_row_text(0), format!("{text}!"));
        t.advance_bytes(b"\x1b[?1049l!");
        assert_eq!(t.visible_row_text(0), "main!");
    }
}

#[test]
fn hidden_insertion_survives_without_enabling_autowrap() {
    for expand in [true, false] {
        let mut t = term(8, 4);
        t.advance_bytes(b"\x1b[?7lABCDEFG\x1b[?1049h");
        t.resize(7, 4);
        if expand {
            t.resize(8, 4);
        }
        t.advance_bytes(b"\x1b[?1049l");
        assert!(!t.state.wrap_next);
        t.advance_bytes(b"!");
        assert_eq!(
            t.visible_row_text(0),
            if expand { "ABCDEFG!" } else { "ABCDEF!" }
        );
    }
}

#[test]
fn wide_wrap_after_delete_and_write_into_padding() {
    for fill in [true, false] {
        let mut t = term(2, 4);
        t.advance_bytes("AX\x1b[2G\x1b[P中B".as_bytes());
        if fill {
            t.advance_bytes(b"\x1b[1;2HX");
        }
        t.resize(8, 4);
        assert_eq!(t.visible_row_text(0), if fill { "AX中B" } else { "A中B" });
    }
}
