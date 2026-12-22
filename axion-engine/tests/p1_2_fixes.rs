use axion_engine::{
    cell::HyperlinkTable, CursorShape, Terminal, TerminalConfig,
};

fn mk_term() -> Terminal {
    Terminal::new(TerminalConfig {
        cols: 80,
        rows: 24,
        scrollback: 100,
    })
}

#[test]
fn dsr_flood_is_bounded_in_response_buf() {
    let mut t = mk_term();
    let flood = "\x1b[6n".repeat(100_000);
    t.advance_bytes(flood.as_bytes());
    let resp = t.take_responses();
    assert!(!resp.is_empty());
    assert!(
        resp.len() <= 65_536,
        "response_buf must be capped at 64 KiB, got {} bytes",
        resp.len()
    );
    // Subsequent DA1/DSR responses work again after draining
    t.advance_bytes(b"\x1b[5n");
    assert_eq!(t.take_responses(), b"\x1b[0n");
}

#[test]
fn sgr_rgb_overflow_clamps_instead_of_wrapping() {
    let mut t = mk_term();
    t.advance_bytes(b"\x1b[38;2;999;300;256mA\x1b[38:2::999:300:256mB");
    let st_semi = t.state.cell_style(t.state.primary.visible_cell(0, 0));
    let st_colon = t.state.cell_style(t.state.primary.visible_cell(0, 1));
    assert_eq!(st_semi.fg.as_rgb(), Some((255, 255, 255)));
    assert_eq!(st_colon.fg.as_rgb(), Some((255, 255, 255)));
}

#[test]
fn ris_resets_title_cursor_shape_saved_cursors_and_gcs_tables() {
    let mut t = mk_term();
    t.advance_bytes(
        b"\x1b]2;OLDTITLE\x07\x1b[5 q\x1b[38;2;1;2;3mA\x1b[38;2;4;5;6mB\x1b[?1049h\x1b[10;20H\x1bc",
    );
    assert_eq!(t.state.title, "");
    assert_eq!(t.state.cursor_shape, CursorShape::Block);
    assert_eq!(t.state.saved_primary.col, 0);
    assert_eq!(t.state.saved_primary.row, 0);
    assert_eq!(t.state.saved_alt.col, 0);
    assert_eq!(t.state.saved_alt.row, 0);
    // Only Style::DEFAULT remains after viewport clear + GC
    assert_eq!(t.state.styles.len(), 1);
}

#[test]
fn osc_title_strips_controls_and_truncates_utf8_safely() {
    let mut t = mk_term();
    let mut seq = b"\x1b]2;hi\r\n\t\x7f".to_vec();
    seq.extend("Ж".repeat(1000).as_bytes());
    seq.push(0x07);
    t.advance_bytes(&seq);
    assert!(!t.state.title.contains('\r'));
    assert!(!t.state.title.contains('\n'));
    assert!(!t.state.title.contains('\t'));
    assert!(!t.state.title.contains('\x7f'));
    assert!(t.state.title.starts_with("hiЖ"));
    assert!(
        t.state.title.len() <= 1024,
        "title len {} exceeds 1024",
        t.state.title.len()
    );
}

#[test]
fn hyperlink_table_deduplicates_over_u16_max_length() {
    let mut tbl = HyperlinkTable::new();
    let long_id = "i".repeat(70_000);
    let long_uri = format!("https://example.com/{}", "a".repeat(70_000));
    let id1 = tbl.try_intern(&long_id, &long_uri).unwrap();
    let id2 = tbl.try_intern(&long_id, &long_uri).unwrap();
    assert_eq!(id1, id2);
    assert_eq!(tbl.len(), 2); // slot 0 (none) + 1 deduplicated entry
}
