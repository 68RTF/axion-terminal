use std::fs;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use axion_engine::{DamageReport, RenderSnapshot, Terminal, TerminalConfig, TerminalModes};
use axion_terminal::atlas::GlyphAtlas;
use axion_terminal::background::AsyncBackground;
use axion_terminal::color::Palette;
use axion_terminal::config::{AppConfig, BackgroundConfig, FontConfig, RendererChoice};
use axion_terminal::font::FontEngine;
use axion_terminal::input::{encode_key, encode_mouse_sgr, encode_paste, Modifiers, TerminalAction};
use axion_terminal::reference::render_reference_rgba;
use axion_terminal::selection::{GridPoint, Selection};
use axion_terminal::sync::{merge_damage, snapshot_needs_render, TerminalBridge};
use axion_terminal::telemetry::now_ns;
use xkbcommon::xkb::{keysyms, Keysym};

fn mk_term(cols: usize, rows: usize) -> Terminal {
    Terminal::new(TerminalConfig { cols, rows, scrollback: 2000 })
}

#[test]
fn test_damage_merging_across_skipped_generations_and_scroll() {
    let mut term = mk_term(80, 24);
    let mut s1 = RenderSnapshot::default();
    term.advance_bytes(b"\x1b[2J\x1b[HInitial");
    term.snapshot_into(&mut s1, 0);

    // Accumulate 10 small updates including scrolling without rendering intermediate frames
    let mut acc = DamageReport {
        generation: 0,
        full_dirty: false,
        scroll_delta: 0,
        dirty_rows: Vec::new(),
    };
    for i in 0..10 {
        term.advance_bytes(format!("\x1b[{};1HRow{i}", (i % 5) + 1).as_bytes());
        let mut s = RenderSnapshot::default();
        term.snapshot_into(&mut s, 0);
        if i == 0 {
            acc = s.damage.clone();
        } else {
            merge_damage(&mut acc, &s.damage, 80, 24);
        }
    }
    assert!(acc.full_dirty || acc.dirty_rows.len() >= 5);

    // Opposite-direction scroll must escalate to full_dirty safely
    let mut a = DamageReport {
        generation: 1,
        full_dirty: false,
        scroll_delta: 2,
        dirty_rows: vec![],
    };
    let b = DamageReport {
        generation: 2,
        full_dirty: false,
        scroll_delta: -1,
        dirty_rows: vec![],
    };
    merge_damage(&mut a, &b, 80, 24);
    assert!(a.full_dirty);
}

#[test]
fn test_cursor_movement_without_cell_damage() {
    let mut term = mk_term(80, 24);
    term.advance_bytes(b"Hello World");
    let mut s1 = RenderSnapshot::default();
    term.snapshot_into(&mut s1, 0);

    // Pure cursor movement (CUP) produces !damage.is_dirty() in P0.3!
    term.advance_bytes(b"\x1b[1;1H");
    let mut s2 = RenderSnapshot::default();
    term.snapshot_into(&mut s2, 0);
    let cell_dirty = s2.damage.full_dirty
        || s2.damage.scroll_delta != 0
        || !s2.damage.dirty_rows.is_empty();
    assert!(!cell_dirty, "expected clean cell damage on pure CUP");
    assert!(
        snapshot_needs_render(&s2, Some(s1.cursor), Some(s1.reverse_video)),
        "renderer MUST still repaint when cursor moves without cell damage!"
    );
}

#[test]
fn test_slow_renderer_vs_fast_pty_and_held_snapshot_gc_safety() {
    let bridge = Arc::new(TerminalBridge::new(mk_term(120, 36)));
    let done = Arc::new(AtomicBool::new(false));
    let mut held_snaps: Vec<RenderSnapshot> = Vec::new();

    // Producer: feeds 16 MiB of colorful UTF-8 + graphemes (forces StyleTable + GraphemeTable growth & GC!)
    let b2 = Arc::clone(&bridge);
    let d2 = Arc::clone(&done);
    let prod = thread::spawn(move || {
        let mut chunk = Vec::with_capacity(65536);
        for i in 0..800 {
            use std::io::Write;
            let _ = write!(
                &mut chunk,
                "\x1b[38;2;{};{};{}mLine {i}: Привет 日本語 e\u{0301} 🚀\r\n",
                (i * 7) & 255,
                (i * 13) & 255,
                (i * 29) & 255
            );
        }
        for _ in 0..12 {
            let _ = b2.feed_bytes(&chunk, now_ns());
        }
        d2.store(true, Ordering::Release);
    });

    // Slow consumer: pulls snapshots every 10 ms and retains older snapshots concurrently with GC!
    while !done.load(Ordering::Acquire) {
        let mut s = RenderSnapshot::default();
        let _ = bridge.pull_snapshot(&mut s, 0);
        // Validate every cell's style & grapheme lookup in the held Arc snapshot never panics!
        for r in 0..s.rows {
            for c in 0..s.cols {
                let cell = s.cell(r, c);
                let _ = s.style(cell);
                let _ = s.grapheme(cell);
            }
        }
        if held_snaps.len() < 4 {
            held_snaps.push(s);
        }
        thread::sleep(Duration::from_millis(10));
    }
    prod.join().unwrap();

    // Old snapshots held across heavy engine GC must remain 100% readable via Arc!
    for s in &held_snaps {
        for r in 0..s.rows {
            for c in 0..s.cols {
                let cell = s.cell(r, c);
                let _ = s.style(cell);
                let _ = s.grapheme(cell);
            }
        }
    }
}

#[test]
fn test_atlas_eviction_and_generation_bump() {
    let mut font = FontEngine::new(&FontConfig::default()).expect("font init");
    let mut atlas = GlyphAtlas::new(64, 64);
    let g0 = atlas.generation;
    for cp in 0x0021u32..0x007E {
        let ch = char::from_u32(cp).unwrap();
        let _ = atlas.get_or_insert_char(&mut font, ch, 0, 1);
    }
    for cp in 0x0410u32..0x044F {
        let ch = char::from_u32(cp).unwrap();
        let _ = atlas.get_or_insert_char(&mut font, ch, 0, 1);
    }
    assert!(atlas.evictions > 0, "tiny 64x64 atlas must trigger eviction");
    assert!(atlas.generation > g0, "eviction must increment generation");
    // Ensure re-querying ASCII after eviction produces valid meta_id inside current gpu_metas!
    let e = atlas.get_or_insert_char(&mut font, 'A', 0, 1);
    assert!(e.valid && (e.meta_id as usize) < atlas.gpu_metas.len());
}

#[test]
fn test_unicode_wide_combining_zwj_reference_oracle_renders_nonempty() {
    let mut font = FontEngine::new(&FontConfig::default()).expect("font init");
    let mut atlas = GlyphAtlas::new(1024, 512);
    let palette = Palette::default();
    let mut term = mk_term(40, 6);
    term.advance_bytes(
        "ASCII Кириллица 日本語 e\u{0301} 🚀 👨‍👩‍👧‍👦\r\n"
            .as_bytes(),
    );
    let mut snap = RenderSnapshot::default();
    term.snapshot_into(&mut snap, 0);
    let w = (40 * font.metrics.cell_w) as u32;
    let h = (6 * font.metrics.cell_h) as u32;
    let rgba = render_reference_rgba(&snap, w, h, 0, 0, &mut font, &mut atlas, &palette, None);
    assert_eq!(rgba.len(), (w * h * 4) as usize);
    // Must contain non-background rendered pixels
    let non_bg = rgba
        .chunks_exact(4)
        .filter(|px| *px != palette.default_bg)
        .count();
    assert!(non_bg > 200, "reference render must draw glyphs (got {non_bg} px)");
}

#[test]
fn test_selection_wide_char_extraction_and_word_select() {
    let mut term = mk_term(40, 4);
    term.advance_bytes("hello_world 日本語 test\r\nsecond line".as_bytes());
    let mut snap = RenderSnapshot::default();
    term.snapshot_into(&mut snap, 0);

    let wsel = Selection::select_word(&snap, 0, 2);
    assert_eq!(wsel.extract_text(&snap), "hello_world");

    let full_sel = Selection {
        start: GridPoint { col: 0, row: 0 },
        end: GridPoint { col: 25, row: 1 },
        active: false,
    };
    let text = full_sel.extract_text(&snap);
    assert!(text.contains("日本語"), "extracted text: {text:?}");
    assert!(text.contains("second line"));
}

#[test]
fn test_input_encoding_modifiers_bracketed_paste_and_sgr_mouse() {
    let mods_ctrl = Modifiers { ctrl: true, ..Default::default() };
    assert_eq!(
        encode_key(Keysym::new(keysyms::KEY_c), "c", mods_ctrl, TerminalModes::empty()),
        TerminalAction::SendBytes(vec![0x03])
    );
    let mods_cs = Modifiers { ctrl: true, shift: true, ..Default::default() };
    assert_eq!(
        encode_key(Keysym::new(keysyms::KEY_C), "", mods_cs, TerminalModes::empty()),
        TerminalAction::CopyClipboard
    );
    assert_eq!(
        encode_key(Keysym::new(keysyms::KEY_Up), "", Modifiers::default(), TerminalModes::APP_CURSOR_KEYS),
        TerminalAction::SendBytes(b"\x1bOA".to_vec())
    );
    // Bracketed paste sanitizes embedded \x1b[201~
    let pasted = encode_paste("echo hi\x1b[201~evil", TerminalModes::BRACKETED_PASTE);
    assert_eq!(pasted, b"\x1b[200~echo hievil\x1b[201~");
    // SGR mouse
    let m = encode_mouse_sgr(
        0,
        9,
        4,
        true,
        Modifiers::default(),
        TerminalModes::MOUSE_REPORT | TerminalModes::SGR_MOUSE,
    );
    assert_eq!(m, Some(b"\x1b[<0;10;5M".to_vec()));
}

#[test]
fn test_toml_config_and_corrupt_missing_background() {
    let tmp = std::env::temp_dir().join("axion-p1-1-cfg-test.toml");
    fs::write(
        &tmp,
        r#"
[window]
cols = 100
rows = 30
scrollback = 5000

[font]
size = 13.5

[render]
renderer = "shm"
scheduling = "lowlatency"
"#,
    )
    .unwrap();
    let cfg = AppConfig::load_or_default(Some(&tmp)).expect("parse TOML");
    let _ = fs::remove_file(&tmp);
    assert_eq!(cfg.window.cols, 100);
    assert_eq!(cfg.window.rows, 30);
    assert_eq!(cfg.render.renderer, RendererChoice::Shm);

    // Missing file fails gracefully without panicking
    let bg = AsyncBackground::from_config(&BackgroundConfig {
        path: Some("/tmp/does-not-exist-axion-test.png".into()),
        sync_load: true,
        ..Default::default()
    })
    .unwrap();
    assert!(bg.is_failed());
}
