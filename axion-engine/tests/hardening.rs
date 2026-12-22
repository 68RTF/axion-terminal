use axion_engine::{
    cell::INITIAL_GC_THRESHOLD, grid::RowViewIter, Cell, CellWidth, DamageTracker, Grid, PackedColor,
    RowView, Style, Terminal, TerminalConfig,
};

fn term() -> Terminal {
    Terminal::new(TerminalConfig {
        cols: 8,
        rows: 4,
        scrollback: 32,
    })
}

#[test]
fn scroll_up_entire_top_subregion_preserves_other_rows() {
    for enter in ["", "\x1b[?1049h"] {
        for n in [2, 3, 65535] {
            let mut t = term();
            t.advance_bytes(format!("{enter}A\r\nB\r\nC\r\nD\x1b[;2r").as_bytes());
            t.take_damage();
            t.advance_bytes(format!("\x1b[{n}S").as_bytes());
            assert_eq!(t.visible_row_text(0), "");
            assert_eq!(t.visible_row_text(1), "");
            assert_eq!(t.visible_row_text(2), "C");
            assert_eq!(t.visible_row_text(3), "D");
            assert_eq!(t.scrollback_len(), 0);
            let dirty = t.take_damage().dirty_rows;
            assert_eq!(dirty.iter().map(|d| d.row).collect::<Vec<_>>(), [0, 1]);
            t.advance_bytes(b"Z");
            assert_eq!(t.visible_row_text(0), "Z");
        }
    }
}

#[test]
fn scroll_regions_match_slice_model_for_small_viewports() {
    for h in 1..=8 {
        for top in 0..=h {
            for bottom in 0..=h {
                for n in (0..=h + 1).chain([usize::MAX]) {
                    for up in [false, true] {
                        let mut grid = Grid::new(1, h, 0);
                        let mut damage = DamageTracker::new(1, h);
                        let mut model = vec![Cell::EMPTY; h];
                        for (r, cell) in model.iter_mut().enumerate() {
                            *cell = Cell::ascii(b'A' + r as u8, 0, 0);
                            grid.set_narrow_cell(r, 0, *cell, &mut damage);
                        }
                        let fill = Cell::blank_with_style(7);
                        if up {
                            grid.scroll_up_region(top, bottom, n, fill, &mut damage);
                        } else {
                            grid.scroll_down_region(top, bottom, n, fill, &mut damage);
                        }
                        let end = (bottom + 1).min(h);
                        if top < end {
                            let region = &mut model[top..end];
                            let count = n.min(region.len());
                            let keep = region.len() - count;
                            if up {
                                region.rotate_left(count);
                                region[keep..].fill(fill);
                            } else {
                                region.rotate_right(count);
                                region[..count].fill(fill);
                            }
                        }
                        for (r, cell) in model.iter().enumerate() {
                            assert_eq!(grid.visible_cell(r, 0), *cell, "{h} {top} {bottom} {n} {up}");
                        }
                    }
                }
            }
        }
    }
}

#[test]
fn dangling_joiner_does_not_consume_printable_input() {
    for (s, row, col) in [
        ("\u{200d}X", 0, 0),
        ("👩\u{200d}\nX", 1, 2),
        ("👩\u{200d}\rX", 0, 0),
        ("👩\u{200d}\nЖ", 1, 2),
        ("a\u{200d}X", 0, 1),
    ] {
        for chunk in 1..=s.len() {
            let mut t = term();
            for bytes in s.as_bytes().chunks(chunk) {
                t.advance_bytes(bytes);
            }
            assert_eq!(t.state.primary.visible_cell(row, col).inline_char(), s.chars().last());
            assert_eq!(t.cursor_pos(), (col + 1, row));
        }
    }
    // A real ZWJ sequence still occupies one wide cell.
    let mut t = term();
    t.advance_bytes("👩‍💻!".as_bytes());
    assert_eq!(t.cursor_pos(), (3, 0));
    assert_eq!(t.visible_row_text(0), "👩‍💻!");
}

#[test]
fn reflow_uses_insertion_point_and_rearms_pending_wrap() {
    for (width, height) in [(8, 5), (4, 4), (9, 4)] {
        let mut t = term();
        t.advance_bytes(b"ABCDEFGH");
        assert!(t.state.wrap_next);
        t.resize(width, height);
        assert_eq!(t.state.wrap_next, width != 9);
        t.resize(9, 4);
        assert_eq!(t.cursor_pos(), (8, 0));
        t.advance_bytes(b"!");
        assert_eq!(t.visible_row_text(0), "ABCDEFGH!");
    }
    let mut t = term();
    t.advance_bytes(b"ABCDEFGH\x1b[1;8H");
    t.resize(9, 4);
    t.advance_bytes(b"!");
    assert_eq!(t.visible_row_text(0), "ABCDEFG!");
}

#[test]
fn one_column_reflow_restores_wide_pair_and_insertion_point() {
    for text in ["中", "A中", "👩‍💻", "A中B"] {
        let mut t = term();
        t.advance_bytes(text.as_bytes());
        let before = t.state.primary.visible_row(0);
        let cursor = t.cursor_pos();
        for _ in 0..3 {
            t.resize(1, 4);
            for row in 0..4 {
                let cell = t.state.primary.visible_cell(row, 0);
                assert!(!cell.is_wide() && !cell.is_wide_spacer());
            }
            t.resize(8, 4);
            assert_eq!(t.state.primary.visible_row(0), before);
            assert_eq!(t.cursor_pos(), cursor);
        }
        t.advance_bytes(b"!");
        assert_eq!(t.visible_row_text(0), format!("{text}!"));
    }
}

#[test]
fn one_column_general_reflow_preserves_overflow_and_semantic_zone() {
    let mut g = Grid::new(8, 4, 32);
    let mut d = DamageTracker::new(8, 4);
    let wide = Cell::from_char_z('界', CellWidth::Wide, 80_123, 90_456, 2);
    let spacer = Cell::wide_spacer_z(80_123, 90_456, 2);
    g.set_wide_cell(0, 0, wide, spacer, &mut d);
    g.resize_reflow(1, 4, 0, 0);
    g.resize_reflow(8, 4, 0, 0);
    assert_eq!(g.visible_cell(0, 0), wide);
    assert_eq!(g.visible_cell(0, 1), spacer);
}

#[test]
fn inline_view_and_iterator_bound_untrusted_lengths() {
    let row = RowView::Inline { buf: [Cell::EMPTY; 256], len: u16::MAX };
    assert_eq!(row.as_slice().len(), 256);
    assert_eq!(row.into_iter().count(), 256);
    for idx in [256, 257, u16::MAX] {
        let mut iter = RowViewIter::Inline { buf: [Cell::EMPTY; 256], idx, len: 257 };
        assert_eq!(iter.len(), 0);
        assert_eq!(iter.next(), None);
    }
}

#[test]
fn invalid_grid_spans_cannot_touch_neighboring_rows() {
    let mut g = Grid::new(8, 2, 0);
    let mut d = DamageTracker::new(8, 2);
    d.take();
    for row in [0, 1, 2, usize::MAX] {
        for col in [8, 9, usize::MAX] {
            g.clear_span(row, col, usize::MAX, Cell::blank_with_style(1), &mut d);
            assert_eq!(g.write_ascii_span(row, col, b"text", 0, 0, 0, &mut d), 0);
            g.set_wide_cell(row, col, Cell::ascii(b'X', 0, 0), Cell::EMPTY, &mut d);
        }
    }
    assert_eq!(g.write_ascii_span(usize::MAX, 0, b"X", 0, 0, 0, &mut d), 0);
    assert!(!d.is_dirty());
    assert!(g.visible_row(0).iter().chain(g.visible_row(1).iter()).all(|c| c.is_empty()));
    g.visible_meta_mut(1).len = u16::MAX;
    assert_eq!(g.write_ascii_span(1, 0, b"ABCDEFGH", 0, 0, 0, &mut d), 8);
}

#[test]
fn bce_compaction_during_ascii_wrap_uses_remapped_pen() {
    let mut t = Terminal::new(TerminalConfig { cols: 2, rows: 1, scrollback: 1 });
    for i in 0..INITIAL_GC_THRESHOLD - 2 {
        let mut style = Style::DEFAULT;
        style.fg = PackedColor::rgb((i >> 8) as u8, i as u8, 0);
        t.state.styles.intern_unbounded(style);
    }
    t.advance_bytes(b"\x1b[1;41mABC");
    assert_eq!(t.visible_row_text(0), "C");
    assert!(t.state.styles.len() < 10, "expected BCE-triggered compaction");
    let cell = t.state.primary.visible_cell(0, 0);
    assert_eq!(cell.style_id, t.state.pen_id);
    assert_eq!(t.state.cell_style(cell), t.state.pen);
    assert_eq!(t.state.primary.history_row(0)[0].style_id, cell.style_id);
}
