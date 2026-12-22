use axion_engine::{RenderSnapshot, Terminal, TerminalConfig, TerminalModes};
use axion_terminal::atlas::GlyphAtlas;
use axion_terminal::color::Palette;
use axion_terminal::config::{BackgroundConfig, FontConfig};
use axion_terminal::font::FontEngine;
use axion_terminal::input::{encode_key_with_fallback, Modifiers, TerminalAction};
use axion_terminal::pty::PtyChild;
use axion_terminal::reference::render_reference_rgba;
use axion_terminal::wayland::MAX_PRESENTATION_SAMPLES;
use xkbcommon::xkb::{keysyms, Keysym};

#[test]
fn ru_layout_ctrl_hotkeys_use_latin_fallback() {
    let ctrl = Modifiers {
        ctrl: true,
        ..Default::default()
    };
    let ctrl_shift = Modifiers {
        ctrl: true,
        shift: true,
        ..Default::default()
    };
    assert_eq!(
        encode_key_with_fallback(
            Keysym::new(keysyms::KEY_Cyrillic_es),
            Keysym::new(keysyms::KEY_c),
            "",
            ctrl,
            TerminalModes::empty(),
        ),
        TerminalAction::SendBytes(vec![0x03])
    );
    assert_eq!(
        encode_key_with_fallback(
            Keysym::new(keysyms::KEY_Cyrillic_ve),
            Keysym::new(keysyms::KEY_d),
            "",
            ctrl,
            TerminalModes::empty(),
        ),
        TerminalAction::SendBytes(vec![0x04])
    );
    assert_eq!(
        encode_key_with_fallback(
            Keysym::new(keysyms::KEY_Cyrillic_ya),
            Keysym::new(keysyms::KEY_z),
            "",
            ctrl,
            TerminalModes::empty(),
        ),
        TerminalAction::SendBytes(vec![0x1a])
    );
    assert_eq!(
        encode_key_with_fallback(
            Keysym::new(keysyms::KEY_Cyrillic_ES),
            Keysym::new(keysyms::KEY_c),
            "",
            ctrl_shift,
            TerminalModes::empty(),
        ),
        TerminalAction::CopyClipboard
    );
    assert_eq!(
        encode_key_with_fallback(
            Keysym::new(keysyms::KEY_Cyrillic_EM),
            Keysym::new(keysyms::KEY_v),
            "",
            ctrl_shift,
            TerminalModes::empty(),
        ),
        TerminalAction::PasteClipboard
    );
}

#[test]
fn sgr58_underline_color_rendered_in_reference_oracle() {
    let mut font = FontEngine::new(&FontConfig::default()).expect("font init");
    let mut atlas = GlyphAtlas::new(512, 256);
    let palette = Palette::default();
    let mut term = Terminal::new(TerminalConfig {
        cols: 4,
        rows: 2,
        scrollback: 0,
    });
    // Space with single underline and bright magenta SGR 58 color (255, 0, 128)
    term.advance_bytes(b"\x1b[?25l\x1b[4;58;2;255;0;128m \x1b[0m");
    let mut snap = RenderSnapshot::default();
    term.snapshot_into(&mut snap, 0);
    let w = (4 * font.metrics.cell_w) as u32;
    let h = (2 * font.metrics.cell_h) as u32;
    let rgba = render_reference_rgba(&snap, w, h, 0, 0, &mut font, &mut atlas, &palette, None);
    let uy = (font.metrics.ascent.max(0) + font.metrics.underline_pos.max(1))
        .min(font.metrics.cell_h - 1) as usize;
    let px = (uy * w as usize) * 4;
    assert_eq!(&rgba[px..px + 3], &[255, 0, 128]);
}

#[test]
fn pty_writer_queue_bytes_bounded_when_child_stops_reading() {
    let code = "import os,tty,time\ntty.setraw(0);os.write(1,b'R');time.sleep(3)";
    let p = PtyChild::spawn(
        &["python3".into(), "-c".into(), code.into()],
        80,
        24,
        800,
        600,
    )
    .unwrap();
    let mut ready = [0u8; 16];
    let dl = std::time::Instant::now() + std::time::Duration::from_secs(2);
    while std::time::Instant::now() < dl {
        if let Ok(Some(n)) = p.read_nonblock(&mut ready) {
            if n > 0 {
                break;
            }
        }
        std::thread::sleep(std::time::Duration::from_millis(2));
    }
    let chunk = vec![b'A'; 4 * 1024 * 1024];
    let mut hit_would_block = false;
    for _ in 0..8 {
        match p.write_all_nonblock(&chunk) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                hit_would_block = true;
                break;
            }
            Err(e) => panic!("unexpected error: {e}"),
        }
    }
    assert!(
        hit_would_block,
        "PTY writer queue must reject writes past 16 MiB total cap"
    );
}

#[test]
fn defaults_bound_background_dim_and_presentations() {
    assert_eq!(BackgroundConfig::default().downscale_max_dim, 4096);
    assert!(MAX_PRESENTATION_SAMPLES <= 65_536);
}
