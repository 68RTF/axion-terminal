//! Stage P0.1 Regression Suite & Independent Software Screen Reconstructor.
//!
//! Every test here corresponds to a concrete defect found in `INDEPENDENT_P0_AUDIT.md`.
//! All of these tests MUST FAIL on the untouched P0 baseline (`audit/p0-baseline`)
//! and PASS on P0.1.

use axion_engine::{
    Cell, PackedColor, RenderSnapshot, Style, StyleFlags, Terminal, TerminalConfig,
};

#[derive(Clone, PartialEq, Eq, Debug)]
struct ResolvedCell {
    text: String,
    width: usize,
    fg: PackedColor,
    bg: PackedColor,
    ul: PackedColor,
    flags: StyleFlags,
    hyperlink: Option<(String, String)>,
}

impl ResolvedCell {
    fn from_terminal(t: &Terminal, vis_row: usize, col: usize) -> Self {
        let c = t.state.active_grid().visible_row(vis_row)[col];
        let s = t.state.cell_style(c);
        let text = if c.is_wide_spacer() {
            String::new()
        } else if let Some(gid) = c.grapheme_id() {
            t.state.graphemes.get(gid).to_owned()
        } else {
            c.inline_char().unwrap_or(' ').to_string()
        };
        let hyperlink = t
            .state
            .cell_hyperlink(c)
            .map(|h| (h.id.to_owned(), h.uri.to_owned()));
        Self {
            text,
            width: c.display_width(),
            fg: s.fg,
            bg: s.bg,
            ul: s.underline_color,
            flags: s.flags,
            hyperlink,
        }
    }

    fn from_snapshot(snap: &RenderSnapshot, row: usize, col: usize) -> Self {
        let c: Cell = snap.cells[row * snap.cols + col];
        let s: Style = snap.styles[c.style_id as usize];
        let text = if c.is_wide_spacer() {
            String::new()
        } else if let Some(gid) = c.grapheme_id() {
            snap.graphemes.get(gid).to_owned()
        } else {
            c.inline_char().unwrap_or(' ').to_string()
        };
        let hyperlink = snap
            .hyperlinks
            .get(c.hyperlink_id)
            .map(|h| (h.id.to_owned(), h.uri.to_owned()));
        Self {
            text,
            width: c.display_width(),
            fg: s.fg,
            bg: s.bg,
            ul: s.underline_color,
            flags: s.flags,
            hyperlink,
        }
    }
}

/// Independent software screen reconstructor: maintains a shadow screen updated
/// EXCLUSIVELY via `RenderSnapshot` + `DamageReport` (never reading `Terminal` directly).
struct SoftwareReconstructor {
    cols: usize,
    rows: usize,
    cells: Vec<ResolvedCell>,
}

impl SoftwareReconstructor {
    fn new() -> Self {
        Self {
            cols: 0,
            rows: 0,
            cells: Vec::new(),
        }
    }

    fn apply(&mut self, snap: &RenderSnapshot) {
        let d = &snap.damage;
        if d.full_dirty || self.cols != snap.cols || self.rows != snap.rows {
            self.cols = snap.cols;
            self.rows = snap.rows;
            self.cells.clear();
            self.cells.reserve(self.rows * self.cols);
            for r in 0..self.rows {
                for c in 0..self.cols {
                    self.cells.push(ResolvedCell::from_snapshot(snap, r, c));
                }
            }
            return;
        }

        // Apply scroll_delta shift first (same contract a GPU scroll-blit renderer uses)
        if d.scroll_delta != 0 {
            let mut next = self.cells.clone();
            for r in 0..self.rows {
                let src = r as i32 + d.scroll_delta;
                if (0..self.rows as i32).contains(&src) {
                    let s_off = (src as usize) * self.cols;
                    let d_off = r * self.cols;
                    next[d_off..d_off + self.cols]
                        .clone_from_slice(&self.cells[s_off..s_off + self.cols]);
                } else {
                    // Newly exposed row: reconstruct from snapshot
                    for c in 0..self.cols {
                        next[r * self.cols + c] = ResolvedCell::from_snapshot(snap, r, c);
                    }
                }
            }
            self.cells = next;
        }

        // Apply ONLY dirty row spans reported in DamageReport
        for rd in &d.dirty_rows {
            let r = rd.row as usize;
            for c in (rd.col_start as usize)..(rd.col_end as usize) {
                self.cells[r * self.cols + c] = ResolvedCell::from_snapshot(snap, r, c);
            }
        }
    }

    fn assert_matches_terminal(&self, t: &Terminal, ctx: &str) {
        assert_eq!(self.cols, t.cols(), "[{ctx}] cols mismatch");
        assert_eq!(self.rows, t.rows(), "[{ctx}] rows mismatch");
        for r in 0..self.rows {
            for c in 0..self.cols {
                let got = &self.cells[r * self.cols + c];
                let expected = ResolvedCell::from_terminal(t, r, c);
                assert_eq!(
                    got, &expected,
                    "[{ctx}] reconstructed cell mismatch at (row={r}, col={c})"
                );
            }
        }
    }
}

// ============================================================================
// 1. Storage overflow (> 65,535 simultaneously live styles / hyperlinks / graphemes)
// ============================================================================
#[test]
fn reg_overflow_live_styles_over_65535() {
    let mut t = Terminal::new(TerminalConfig {
        cols: 120,
        rows: 36,
        scrollback: 600,
    });
    let total = 65_600usize;
    let mut input = String::with_capacity(total * 24);
    for i in 0..total {
        use std::fmt::Write;
        write!(
            input,
            "\x1b[38;2;{};{};{}mX",
            i & 0xff,
            (i >> 8) & 0xff,
            (i >> 16) & 0xff
        )
        .unwrap();
    }
    t.advance_bytes(input.as_bytes());

    for i in 0..total {
        let cell = t.state.primary.history_row(i / 120)[i % 120];
        let expected = PackedColor::rgb(i as u8, (i >> 8) as u8, (i >> 16) as u8);
        assert_eq!(
            t.state.cell_style(cell).fg,
            expected,
            "lost live style at index {i}"
        );
    }
}

#[test]
fn reg_overflow_live_hyperlinks_over_65535() {
    let mut t = Terminal::new(TerminalConfig {
        cols: 120,
        rows: 36,
        scrollback: 600,
    });
    let total = 65_600usize;
    let mut input = String::with_capacity(total * 44);
    for i in 0..total {
        use std::fmt::Write;
        write!(input, "\x1b]8;id={i};https://example.invalid/{i}\x07X").unwrap();
    }
    t.advance_bytes(input.as_bytes());

    for i in 0..total {
        let cell = t.state.primary.history_row(i / 120)[i % 120];
        let hl = t
            .state
            .cell_hyperlink(cell)
            .unwrap_or_else(|| panic!("lost live hyperlink at index {i}"));
        assert_eq!(hl.uri, format!("https://example.invalid/{i}"));
    }
}

#[test]
fn reg_overflow_live_graphemes_over_65535() {
    let mut t = Terminal::new(TerminalConfig {
        cols: 121,
        rows: 36,
        scrollback: 600,
    });
    let total = 65_600usize;
    let mut input = String::with_capacity(total * 8);
    for i in 0..total {
        if i > 0 && i % 120 == 0 {
            input.push_str("\r\n");
        }
        let base = char::from_u32(0xe000 + (i % 6400) as u32).unwrap();
        let comb = char::from_u32(0x0300 + ((i / 6400) % 112) as u32).unwrap();
        input.push(base);
        input.push(comb);
    }
    t.advance_bytes(input.as_bytes());

    for i in 0..total {
        let cell = t.state.primary.history_row(i / 120)[i % 120];
        let gid = cell
            .grapheme_id()
            .unwrap_or_else(|| panic!("lost live grapheme at index {i}"));
        let base = char::from_u32(0xe000 + (i % 6400) as u32).unwrap();
        let comb = char::from_u32(0x0300 + ((i / 6400) % 112) as u32).unwrap();
        assert!(
            t.state.graphemes.get(gid).chars().eq([base, comb]),
            "grapheme text mismatch at index {i}"
        );
    }
}

// ============================================================================
// 2. RenderSnapshot self-containment & survival across mutations, GC, resize, drop
// ============================================================================
#[test]
fn reg_render_snapshot_self_contained_and_survives_gc_and_drop() {
    let mut t = Terminal::new(TerminalConfig {
        cols: 20,
        rows: 4,
        scrollback: 10,
    });
    t.advance_bytes(
        "\x1b[38;2;1;2;3m\x1b]8;id=a;https://example.invalid/x\x07e\u{0301}\x1b]8;;\x07\x1b[0m"
            .as_bytes(),
    );
    let mut old_snap = RenderSnapshot::default();
    t.snapshot_into(&mut old_snap, 0);

    // Mutate, clear, resize, churn >70k styles (forcing GC), and drop Terminal!
    t.advance_bytes(b"\x1b[3J\x1b[2J\x1b[H");
    t.resize(10, 3);
    for i in 0..70_000u32 {
        let s = format!("\x1b[38;2;{};{};{}mZ", i & 255, (i >> 8) & 255, (i >> 16) & 255);
        t.advance_bytes(s.as_bytes());
    }
    drop(t);

    // Old snapshot MUST still resolve exact RGB, grapheme cluster, and OSC 8 hyperlink!
    let r0 = ResolvedCell::from_snapshot(&old_snap, 0, 0);
    assert_eq!(r0.text, "e\u{0301}");
    assert_eq!(r0.fg, PackedColor::rgb(1, 2, 3));
    assert_eq!(
        r0.hyperlink,
        Some(("a".to_owned(), "https://example.invalid/x".to_owned()))
    );
}

// ============================================================================
// 3. DamageReport completeness via independent SoftwareReconstructor
// ============================================================================
#[test]
fn reg_damage_reconstructor_covers_all_scenarios() {
    let scenarios: &[(&str, &str, &[&str])] = &[
        ("wide_left", "中", &["\rZ"]),
        ("wide_right", "中", &["\x1b[1;2HZ"]),
        ("wide_erase", "中", &["\x1b[1;2H\x1b[X"]),
        ("wide_rewrite", "中", &["\rЯ"]),
        ("pure_scroll", "a\r\nb\r\nc", &["\r\n"]),
        ("bg_scroll", "a\r\nb\r\nc", &["\x1b[41m\r\n"]),
        ("write_then_scroll", "a\r\nb\r\nc", &["Z\r\n"]),
        ("scroll_then_write", "a\r\nb\r\nc", &["\r\nZ"]),
        ("multi_scroll", "a\r\nb\r\nc", &["Z\r\nY\r\nX"]),
        ("decstbm_scroll", "1\r\n2\r\n3", &["\x1b[1;2r\x1b[2;1H\r\nN"]),
        ("alt_screen", "primary", &["\x1b[?1049hALT", "\x1b[?1049l"]),
        ("bsu_esu", "old", &["\x1b[?2026h\x1b[1;1Hnew\x1b[?2026l"]),
        ("skipped_frames", "abc", &["\x1b[2;1Hdef", "\r\n\r\nghi"]),
    ];

    for (name, before, steps) in scenarios {
        let mut t = Terminal::new(TerminalConfig {
            cols: 12,
            rows: 3,
            scrollback: 10,
        });
        let mut snap = RenderSnapshot::default();
        let mut recon = SoftwareReconstructor::new();

        t.advance_bytes(before.as_bytes());
        t.snapshot_into(&mut snap, 0);
        recon.apply(&snap);
        recon.assert_matches_terminal(&t, &format!("{name}@init"));

        for (idx, step) in steps.iter().enumerate() {
            t.advance_bytes(step.as_bytes());
            if *name == "pure_scroll" || *name == "bg_scroll" {
                assert!(
                    t.state.damage.is_dirty(),
                    "[{name}] pure scroll must report is_dirty() == true"
                );
            }
            t.snapshot_into(&mut snap, 0);
            recon.apply(&snap);
            recon.assert_matches_terminal(&t, &format!("{name}@step{idx}"));
        }

        // Also verify resize through reconstructor
        t.resize(8, 4);
        t.snapshot_into(&mut snap, 0);
        recon.apply(&snap);
        recon.assert_matches_terminal(&t, &format!("{name}@resize"));
    }
}

// ============================================================================
// 4. Parser, OSC UTF-8 0x9C, EL right margin, numeric CUP, OSC 133, Unicode
// ============================================================================
#[test]
fn reg_osc_utf8_0x9c_and_length_invariance() {
    let cases = [
        ("osc2_moscow", "\x1b]2;Москва\x07!".to_string()),
        (
            "osc8_moscow",
            "\x1b]8;;https://example.org/Москва\x1b\\x\x1b]8;;\x1b\\!".to_string(),
        ),
        ("osc_long", format!("\x1b]2;{}\x07!", "x".repeat(65538))),
    ];
    for (name, data) in cases {
        let mut ref_t = Terminal::new(TerminalConfig {
            cols: 16,
            rows: 4,
            scrollback: 0,
        });
        ref_t.advance_bytes(data.as_bytes());

        for blk in [1, 2, 7, 64, 4096] {
            let mut t = Terminal::new(TerminalConfig {
                cols: 16,
                rows: 4,
                scrollback: 0,
            });
            for ch in data.as_bytes().chunks(blk) {
                t.advance_bytes(ch);
            }
            assert_eq!(t.state.title, ref_t.state.title, "[{name}] title diff at blk={blk}");
            assert_eq!(t.visible_row_text(0), ref_t.visible_row_text(0), "[{name}] text diff at blk={blk}");
            assert_eq!(t.state.bell_count, ref_t.state.bell_count, "[{name}] bell diff at blk={blk}");
            let hl_ref = ref_t.state.cell_hyperlink(ref_t.state.active_grid().visible_row(0)[0]);
            let hl_cur = t.state.cell_hyperlink(t.state.active_grid().visible_row(0)[0]);
            assert_eq!(hl_cur.map(|h| h.uri), hl_ref.map(|h| h.uri), "[{name}] link diff at blk={blk}");
        }
    }
}

#[test]
fn reg_el_and_numeric_cup_chunk_invariance() {
    for (name, data) in [
        ("right_el", b"0123456789abcdef\x1b[K".as_slice()),
        ("right_el_explicit", b"0123456789abcdef\x1b[0K".as_slice()),
        ("numeric_cup", b"\x1b[4294967297;2HX".as_slice()),
    ] {
        let mut ref_t = Terminal::new(TerminalConfig {
            cols: 16,
            rows: 6,
            scrollback: 0,
        });
        ref_t.advance_bytes(data);

        for blk in [1, 2, 7, 64] {
            let mut t = Terminal::new(TerminalConfig {
                cols: 16,
                rows: 6,
                scrollback: 0,
            });
            for ch in data.chunks(blk) {
                t.advance_bytes(ch);
            }
            assert_eq!(t.cursor_pos(), ref_t.cursor_pos(), "[{name}] cursor diff at blk={blk}");
            for r in 0..6 {
                assert_eq!(t.visible_row_text(r), ref_t.visible_row_text(r), "[{name}] row {r} diff at blk={blk}");
            }
        }
    }
    // EL with omitted param and explicit 0 must produce identical results
    let mut a = Terminal::new(TerminalConfig { cols: 16, rows: 6, scrollback: 0 });
    let mut b = Terminal::new(TerminalConfig { cols: 16, rows: 6, scrollback: 0 });
    a.advance_bytes(b"0123456789abcdef\x1b[K");
    b.advance_bytes(b"0123456789abcdef\x1b[0K");
    assert_eq!(a.visible_row_text(0), b.visible_row_text(0));
}

#[test]
fn reg_osc133_semantic_zones_written_to_cells() {
    let mut t = Terminal::new(TerminalConfig {
        cols: 16,
        rows: 4,
        scrollback: 0,
    });
    t.advance_bytes(b"\x1b]133;A\x07P\x1b]133;B\x07I\x1b]133;C\x07O");
    let row = t.state.active_grid().visible_row(0);
    assert_eq!(row[0].semantic_zone(), 2, "Prompt cell must have zone 2");
    assert_eq!(row[1].semantic_zone(), 1, "Input cell must have zone 1");
    assert_eq!(row[2].semantic_zone(), 0, "Output cell must have zone 0");
}

#[test]
fn reg_unicode_combining_at_right_edge_flags_and_vs16() {
    // 1. Combining mark at right edge must attach to col cols-1 without prematurely wrapping
    let mut t = Terminal::new(TerminalConfig { cols: 16, rows: 4, scrollback: 0 });
    t.advance_bytes("0123456789abcdeX\u{0301}".as_bytes());
    assert_eq!(t.visible_row_text(0), "0123456789abcdeX\u{0301}");
    assert_eq!(t.cursor_pos(), (15, 0));

    // 2. Regional indicator flag pair forms ONE width-2 grapheme cluster
    let mut f = Terminal::new(TerminalConfig { cols: 16, rows: 4, scrollback: 0 });
    f.advance_bytes("🇯🇵X".as_bytes());
    let row = f.state.active_grid().visible_row(0);
    assert!(row[0].is_wide());
    assert!(row[1].is_wide_spacer());
    assert_eq!(f.state.graphemes.get(row[0].grapheme_id().unwrap()), "🇯🇵");
    assert_eq!(row[2].inline_char(), Some('X'));

    // 3. VS16 on plain ASCII letter 'a' must NOT promote width to 2
    let mut v = Terminal::new(TerminalConfig { cols: 16, rows: 4, scrollback: 0 });
    v.advance_bytes("a\u{fe0f}b".as_bytes());
    let vrow = v.state.active_grid().visible_row(0);
    assert_eq!(vrow[0].display_width(), 1);
    assert_eq!(vrow[1].inline_char(), Some('b'));

    // 4. Non-Latin zero-width combining marks & ZWJ conjuncts (Devanagari) attach cleanly
    let mut d = Terminal::new(TerminalConfig { cols: 16, rows: 4, scrollback: 0 });
    d.advance_bytes("क\u{0941} क्\u{200D}ष 🏳️‍🌈 ❤️".as_bytes());
    assert_eq!(d.visible_row_text(0), "क\u{0941} क्\u{200D}ष 🏳️‍🌈 ❤️");
    let drow = d.state.active_grid().visible_row(0);
    assert!(drow[0].is_grapheme());
    assert_eq!(d.state.graphemes.get(drow[0].grapheme_id().unwrap()), "क\u{0941}");
    assert_eq!(drow[1].inline_char(), Some(' '));
    assert!(drow[2].is_grapheme());
    assert_eq!(d.state.graphemes.get(drow[2].grapheme_id().unwrap()), "क्\u{200D}ष");
    assert_eq!(drow[3].inline_char(), Some(' '));
    assert!(drow[4].is_wide());
    assert_eq!(d.state.graphemes.get(drow[4].grapheme_id().unwrap()), "🏳️‍🌈");
    assert_eq!(drow[6].inline_char(), Some(' '));
    assert!(drow[7].is_wide());
    assert_eq!(d.state.graphemes.get(drow[7].grapheme_id().unwrap()), "❤️");
    assert_eq!(d.cursor_pos(), (9, 0));

    // 5. Chunk-split invariance across all complex Unicode clusters (1, 2, 3, 7, full)
    let payload = "0123456789abcdeX\u{0301}\r\n🇯🇵🇺🇸☀️👍🏽👩‍💻👨‍👩‍👧‍👦🏳️‍🌈❤️a\u{fe0f}b क\u{0941} क्\u{200D}ष\r\n";
    let mut full = Terminal::new(TerminalConfig { cols: 16, rows: 6, scrollback: 0 });
    full.advance_bytes(payload.as_bytes());
    for chunk_sz in [1usize, 2, 3, 5, 7, 13] {
        let mut t = Terminal::new(TerminalConfig { cols: 16, rows: 6, scrollback: 0 });
        for c in payload.as_bytes().chunks(chunk_sz) {
            t.advance_bytes(c);
        }
        assert_eq!(t.cursor_pos(), full.cursor_pos(), "cursor mismatch at chunk={chunk_sz}");
        for r in 0..6 {
            assert_eq!(t.visible_row_text(r), full.visible_row_text(r), "row {r} mismatch at chunk={chunk_sz}");
        }
    }
}

#[test]
fn reg_bce_bg_only_htop_spaces_and_zero_gc_storm() {
    // 1. Standards-compliant BCE (ECMA-48 / VT520 / xterm / Ghostty / Foot / Alacritty):
    // ECH / EL / ED / scroll fill copy ONLY active bg, never fg/bold/underline!
    // Matches real htop sequence: `\x1b[0;1m[\x1b[90m\x1b[19X`
    let mut t = Terminal::new(TerminalConfig { cols: 24, rows: 4, scrollback: 0 });
    t.advance_bytes(b"\x1b[0;1m[\x1b[90m\x1b[19X");
    let row = t.state.active_grid().visible_row(0);
    assert_eq!(row[0].inline_char(), Some('['));
    assert!(t.state.styles.get(row[0].style_id).flags.contains(axion_engine::StyleFlags::BOLD));
    // Erased cells 1..20 must have DEFAULT fg and NO bold (since bg is Default)
    for c in 1..20 {
        let st = t.state.styles.get(row[c].style_id);
        assert_eq!(st, Style::DEFAULT, "col {c} must not inherit fg/BOLD on ECH");
    }
    // With colored bg + colored fg + bold, EL must copy ONLY bg!
    t.advance_bytes(b"\x1b[2;1H\x1b[1;38;2;255;0;0;48;2;10;20;30mA\x1b[K");
    let row2 = t.state.active_grid().visible_row(1);
    let st_a = t.state.styles.get(row2[0].style_id);
    assert_eq!(st_a.fg, PackedColor::rgb(255, 0, 0));
    assert_eq!(st_a.bg, PackedColor::rgb(10, 20, 30));
    let st_erased = t.state.styles.get(row2[1].style_id);
    assert_eq!(st_erased.fg, PackedColor::DEFAULT);
    assert_eq!(st_erased.bg, PackedColor::rgb(10, 20, 30));
    assert!(st_erased.flags.is_empty());

    // 2. Saturated style table (>100,000 live) must NOT enter a repeated useless GC storm
    // and RenderSnapshot must stay O(1) fast at 100,000 live styles!
    let mut big = Terminal::new(TerminalConfig { cols: 400, rows: 260, scrollback: 0 });
    let t0 = std::time::Instant::now();
    let mut buf = Vec::with_capacity(3_600_000);
    for i in 0..100_000u32 {
        use std::io::Write;
        let r = (i & 0xff) as u8;
        let g = ((i >> 8) & 0xff) as u8;
        let b = ((i >> 16) & 0xff) as u8;
        let _ = write!(&mut buf, "\x1b[38;2;{r};{g};{b}mX");
    }
    big.advance_bytes(&buf);
    let ingest_ms = t0.elapsed().as_millis();
    assert!(
        ingest_ms < 2500,
        "100k live styles took {ingest_ms}ms (GC storm regression!)"
    );
    assert!(big.state.styles.len() >= 100_000);
    let mut snap = RenderSnapshot::default();
    let s0 = std::time::Instant::now();
    for _ in 0..100 {
        big.snapshot_into(&mut snap, 0);
    }
    let snap_us = s0.elapsed().as_micros() / 100;
    assert!(snap_us < 1000, "100 snapshots at 100k styles averaged {snap_us}us");
    // Verify last style resolves accurately through self-contained snapshot
    let last_cell = snap.cell(99_999 / 400, 99_999 % 400);
    let expected_last = PackedColor::rgb(
        (99_999u32 & 0xff) as u8,
        ((99_999u32 >> 8) & 0xff) as u8,
        ((99_999u32 >> 16) & 0xff) as u8,
    );
    assert_eq!(snap.style(last_cell).fg, expected_last);
}

// ============================================================================
// 5. Resize / Scrollback: temporary narrow -> wide must NOT lose history!
// ============================================================================
#[test]
fn reg_resize_narrow_then_wide_preserves_all_logical_lines() {
    let mut t = Terminal::new(TerminalConfig {
        cols: 120,
        rows: 36,
        scrollback: 1000,
    });
    // Populate 500 wrapped lines (each 160 chars => 2 rows at 120 cols = 1000 rows, fits in 1036)
    for i in 0..500u32 {
        let line = format!(
            "\x1b[38;2;{};{};200mREF{:05} {}\x1b[0m\r\n",
            (i * 7) & 255,
            (i * 13) & 255,
            i,
            "a".repeat(150)
        );
        t.advance_bytes(line.as_bytes());
    }
    t.advance_bytes(b"END_MARK");

    // Temporarily narrow to 60 cols (3 rows/line = 1500 rows > 1024), then widen back to 120 cols!
    t.resize(60, 24);
    t.resize(120, 36);

    // REF00000 MUST STILL BE PRESENT at the top of scrollback (zero data loss!)
    let g = t.state.active_grid();
    let mut oldest = String::new();
    for c in g.history_row(0) {
        if let Some(ch) = c.inline_char() {
            oldest.push(ch);
        }
    }
    assert!(
        oldest.starts_with("REF00000 "),
        "Temporary narrowing lost oldest history! Got: {:?}",
        &oldest[..oldest.len().min(30)]
    );
}

// ============================================================================
// 6. P0.2: Multiple concurrent held RenderSnapshots across continuous mutations & GC
//    + Overflow >65,535 IDs surviving cold eviction, GC compaction, and narrow->wide reflow!
// ============================================================================
#[test]
fn reg_multiple_held_snapshots_across_continuous_mutations_and_gc() {
    use std::fmt::Write;
    let mut t = Terminal::new(TerminalConfig {
        cols: 64,
        rows: 16,
        scrollback: 64,
    });

    let mut held: Vec<(usize, RenderSnapshot)> = Vec::new();
    let mut buf = String::with_capacity(2048);

    // Take 8 distinct snapshots across continuous table growth, GC compactions, and viewport churn
    for epoch in 0..8usize {
        buf.clear();
        // Write a distinctive row 0 carrying epoch-specific RGB style, OSC 8 hyperlink, and grapheme
        let r = ((epoch * 31 + 17) & 0xff) as u8;
        let g = ((epoch * 53 + 29) & 0xff) as u8;
        let b = ((epoch * 79 + 41) & 0xff) as u8;
        let _ = write!(
            &mut buf,
            "\x1b[2J\x1b[H\x1b[38;2;{r};{g};{b}m\x1b]8;id=ep{epoch};https://axion.test/ep/{epoch}\x07e\u{0301}E{epoch}\x1b]8;;\x07\x1b[0m"
        );
        t.advance_bytes(buf.as_bytes());

        let mut snap = RenderSnapshot::default();
        t.snapshot_into(&mut snap, 0);
        held.push((epoch, snap));

        // Now churn >15,000 unique styles, hyperlinks, and graphemes per epoch so GC compacts repeatedly!
        buf.clear();
        let base = epoch * 20_000;
        for k in 0..15_000usize {
            let id = base + k;
            let cr = (id & 0xff) as u8;
            let cg = ((id >> 8) & 0xff) as u8;
            let cb = ((id >> 16) & 0xff) as u8;
            let _ = write!(
                &mut buf,
                "\x1b[16;1H\x1b[38;2;{cr};{cg};{cb}m\x1b]8;id=c{id};https://churn/{id}\x07a\u{0301}\x1b]8;;\x07"
            );
        }
        t.advance_bytes(buf.as_bytes());
    }

    // Mutate further: resize, clear, and drop the Terminal completely!
    t.resize(32, 8);
    t.advance_bytes(b"\x1b[2J\x1b[3J");
    drop(t);

    // EVERY SINGLE ONE of the 8 concurrently held RenderSnapshots must still resolve 100% accurately!
    for (epoch, snap) in &held {
        let r = ((epoch * 31 + 17) & 0xff) as u8;
        let g = ((epoch * 53 + 29) & 0xff) as u8;
        let b = ((epoch * 79 + 41) & 0xff) as u8;
        let c0 = snap.cell(0, 0);
        assert_eq!(snap.style(c0).fg, PackedColor::rgb(r, g, b), "epoch {epoch} fg corrupted");
        assert_eq!(snap.grapheme(c0), Some("e\u{0301}"), "epoch {epoch} grapheme corrupted");
        let h = snap.hyperlink(c0).expect("epoch hyperlink missing");
        assert_eq!(h.id, format!("ep{epoch}"));
        assert_eq!(h.uri, format!("https://axion.test/ep/{epoch}"));
    }
}

#[test]
fn reg_p0_2_overflow_ids_survive_cold_eviction_gc_and_reflow() {
    use std::fmt::Write;
    let cols = 120usize;
    let rows = 36usize;
    let mut t = Terminal::new(TerminalConfig {
        cols,
        rows,
        scrollback: 1000,
    });

    // Write 67,200 cells (560 full rows -> 524 evicted to ColdPage8 + 36 in HotViewport)
    // with 67,200 distinct live RGB styles and 67,200 distinct live OSC 8 hyperlinks!
    let total_cells = 560 * cols;
    let mut buf = String::with_capacity(total_cells * 42);
    for i in 0..total_cells {
        let r = (i & 0xff) as u8;
        let g = ((i >> 8) & 0xff) as u8;
        let b = ((i >> 16) & 0xff) as u8;
        let _ = write!(
            &mut buf,
            "\x1b[38;2;{r};{g};{b}m\x1b]8;id=L{i};https://ov/{i}\x07X"
        );
    }
    t.advance_bytes(buf.as_bytes());
    assert_eq!(t.total_rows(), 560);

    // 1. Verify ALL 67,200 cells across ColdPage8 AND HotViewport (including IDs > 65,535!)
    for r in 0..560 {
        let row = t.state.primary.history_row(r);
        assert_eq!(row.len(), cols);
        for c in 0..cols {
            let i = r * cols + c;
            let cell = row[c];
            let expected_fg = PackedColor::rgb((i & 0xff) as u8, ((i >> 8) & 0xff) as u8, ((i >> 16) & 0xff) as u8);
            assert_eq!(t.state.styles.get(cell.style_id).fg, expected_fg, "pre-reflow fg mismatch at {i}");
            let h = t.state.hyperlinks.get(cell.hyperlink_id).expect("pre-reflow link missing");
            assert_eq!(h.id, format!("L{i}"));
        }
    }

    // 2. Narrow -> wide resize reflow must preserve EVERY SINGLE overflow style & hyperlink!
    t.resize(60, 36);
    t.resize(120, 36);
    assert_eq!(t.total_rows(), 560);
    for r in [0usize, 100, 540, 546, 559] {
        let row = t.state.primary.history_row(r);
        for c in [0usize, 15, 60, 119] {
            let i = r * cols + c;
            let cell = row[c];
            let expected_fg = PackedColor::rgb((i & 0xff) as u8, ((i >> 8) & 0xff) as u8, ((i >> 16) & 0xff) as u8);
            assert_eq!(t.state.styles.get(cell.style_id).fg, expected_fg, "post-reflow fg mismatch at {i}");
            let h = t.state.hyperlinks.get(cell.hyperlink_id).expect("post-reflow link missing");
            assert_eq!(h.id, format!("L{i}"));
        }
    }
}
