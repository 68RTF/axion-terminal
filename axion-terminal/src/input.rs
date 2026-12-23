use axion_engine::TerminalModes;
use xkbcommon::xkb::{self, keysyms};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Modifiers {
    pub shift: bool,
    pub ctrl: bool,
    pub alt: bool,
    pub logo: bool,
}

impl Modifiers {
    pub fn xterm_param(&self) -> u8 {
        let mut p = 1u8;
        if self.shift { p += 1; }
        if self.alt { p += 2; }
        if self.ctrl { p += 4; }
        p
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TerminalAction {
    SendBytes(Vec<u8>),
    CopyClipboard,
    SelectAll,
    ClearSelection,
    PasteClipboard,
    ScrollPageUp,
    ScrollPageDown,
    ZoomIn,
    ZoomOut,
    ZoomReset,
    None,
}

fn is_ascii_ctrl_sym(raw_sym: u32) -> bool {
    matches!(
        raw_sym,
        0x41..=0x5a
            | 0x61..=0x7a
            | keysyms::KEY_space
            | keysyms::KEY_at
            | keysyms::KEY_2
            | keysyms::KEY_bracketleft
            | keysyms::KEY_backslash
            | keysyms::KEY_bracketright
            | keysyms::KEY_asciicircum
            | keysyms::KEY_6
            | keysyms::KEY_underscore
            | keysyms::KEY_slash
    )
}

/// Encode an xkb key press into terminal bytes or local UI action (Copy/Paste/Scroll/Zoom).
pub fn encode_key(
    sym: xkb::Keysym,
    utf8: &str,
    mods: Modifiers,
    modes: TerminalModes,
) -> TerminalAction {
    encode_key_with_fallback(sym, sym, utf8, mods, modes)
}

/// Encode an xkb key press using a Latin group-0 `fallback_sym` for `Ctrl` shortcuts
/// when the active layout produces a non-ASCII keysym (e.g. Cyrillic `Ctrl+С` / `Ctrl+Shift+С/М`).
pub fn encode_key_with_fallback(
    sym: xkb::Keysym,
    fallback_sym: xkb::Keysym,
    utf8: &str,
    mods: Modifiers,
    modes: TerminalModes,
) -> TerminalAction {
    let raw_sym = sym.raw();
    let ctrl_sym = if mods.ctrl && !is_ascii_ctrl_sym(raw_sym) {
        fallback_sym.raw()
    } else {
        raw_sym
    };

    // Terminal-local shortcuts (Ctrl+Shift+C/V, Shift+PgUp/PgDn, Ctrl+=/Ctrl+-/Ctrl+0)
    if mods.ctrl && mods.shift && !mods.alt && !mods.logo {
        match ctrl_sym {
            keysyms::KEY_A | keysyms::KEY_a => return TerminalAction::SelectAll,
            keysyms::KEY_C | keysyms::KEY_c => return TerminalAction::CopyClipboard,
            keysyms::KEY_V | keysyms::KEY_v => return TerminalAction::PasteClipboard,
            _ => {}
        }
    }
    if mods.ctrl && !mods.alt {
        match ctrl_sym {
            keysyms::KEY_plus | keysyms::KEY_equal | keysyms::KEY_KP_Add => return TerminalAction::ZoomIn,
            keysyms::KEY_minus | keysyms::KEY_KP_Subtract => return TerminalAction::ZoomOut,
            keysyms::KEY_0 | keysyms::KEY_KP_0 => return TerminalAction::ZoomReset,
            _ => {}
        }
    }
    if mods.shift && !mods.ctrl && !mods.alt {
        match raw_sym {
            keysyms::KEY_Page_Up => return TerminalAction::ScrollPageUp,
            keysyms::KEY_Page_Down => return TerminalAction::ScrollPageDown,
            _ => {}
        }
    }

    let app_cursor = modes.contains(TerminalModes::APP_CURSOR_KEYS);
    let m = mods.xterm_param();

    let seq: Option<Vec<u8>> = match raw_sym {
        keysyms::KEY_Return | keysyms::KEY_KP_Enter => Some(if mods.alt { b"\x1b\r".to_vec() } else { b"\r".to_vec() }),
        keysyms::KEY_BackSpace => Some(if mods.alt { b"\x1b\x7f".to_vec() } else if mods.ctrl { b"\x08".to_vec() } else { b"\x7f".to_vec() }),
        keysyms::KEY_Tab => Some(if mods.shift { b"\x1b[Z".to_vec() } else { b"\t".to_vec() }),
        keysyms::KEY_ISO_Left_Tab => Some(b"\x1b[Z".to_vec()),
        keysyms::KEY_Escape => Some(b"\x1b".to_vec()),
        keysyms::KEY_Up => Some(arrow_seq(b'A', m, app_cursor)),
        keysyms::KEY_Down => Some(arrow_seq(b'B', m, app_cursor)),
        keysyms::KEY_Right => Some(arrow_seq(b'C', m, app_cursor)),
        keysyms::KEY_Left => Some(arrow_seq(b'D', m, app_cursor)),
        keysyms::KEY_Home => Some(arrow_seq(b'H', m, app_cursor)),
        keysyms::KEY_End => Some(arrow_seq(b'F', m, app_cursor)),
        keysyms::KEY_Insert => Some(tilde_seq(2, m)),
        keysyms::KEY_Delete => Some(tilde_seq(3, m)),
        keysyms::KEY_Page_Up => Some(tilde_seq(5, m)),
        keysyms::KEY_Page_Down => Some(tilde_seq(6, m)),
        keysyms::KEY_F1 => Some(fn_ss3_seq(b'P', m)),
        keysyms::KEY_F2 => Some(fn_ss3_seq(b'Q', m)),
        keysyms::KEY_F3 => Some(fn_ss3_seq(b'R', m)),
        keysyms::KEY_F4 => Some(fn_ss3_seq(b'S', m)),
        keysyms::KEY_F5 => Some(tilde_seq(15, m)),
        keysyms::KEY_F6 => Some(tilde_seq(17, m)),
        keysyms::KEY_F7 => Some(tilde_seq(18, m)),
        keysyms::KEY_F8 => Some(tilde_seq(19, m)),
        keysyms::KEY_F9 => Some(tilde_seq(20, m)),
        keysyms::KEY_F10 => Some(tilde_seq(21, m)),
        keysyms::KEY_F11 => Some(tilde_seq(23, m)),
        keysyms::KEY_F12 => Some(tilde_seq(24, m)),
        _ => None,
    };

    if let Some(bytes) = seq {
        return TerminalAction::SendBytes(bytes);
    }

    // Ctrl + ASCII letter/punctuation (with Latin group-0 fallback for non-Latin layouts)
    if mods.ctrl {
        let ctrl_byte = match ctrl_sym {
            0x61..=0x7a => Some((ctrl_sym as u8) - b'a' + 1),
            0x41..=0x5a => Some((ctrl_sym as u8) - b'A' + 1),
            keysyms::KEY_space | keysyms::KEY_at | keysyms::KEY_2 => Some(0x00),
            keysyms::KEY_bracketleft => Some(0x1b),
            keysyms::KEY_backslash => Some(0x1c),
            keysyms::KEY_bracketright => Some(0x1d),
            keysyms::KEY_asciicircum | keysyms::KEY_6 => Some(0x1e),
            keysyms::KEY_underscore | keysyms::KEY_slash => Some(0x1f),
            _ => None,
        };
        if let Some(b) = ctrl_byte {
            let mut out = Vec::with_capacity(2);
            if mods.alt {
                out.push(0x1b);
            }
            out.push(b);
            return TerminalAction::SendBytes(out);
        }
    }

    if !utf8.is_empty() {
        let mut out = Vec::with_capacity(utf8.len() + 1);
        if mods.alt {
            out.push(0x1b);
        }
        out.extend_from_slice(utf8.as_bytes());
        return TerminalAction::SendBytes(out);
    }

    TerminalAction::None
}

/// Keep Ctrl+C as ETX without a selection and leave Ctrl+V to full-screen apps.
pub fn local_key(
    sym: xkb::Keysym, fallback: xkb::Keysym, utf8: &str, mods: Modifiers,
    modes: TerminalModes, windows_clipboard: bool, selected: bool,
) -> TerminalAction {
    if !mods.alt && !mods.logo {
        if !mods.shift && !mods.ctrl && sym.raw() == keysyms::KEY_Escape && selected {
            return TerminalAction::ClearSelection;
        }
        if windows_clipboard {
            let key = if is_ascii_ctrl_sym(sym.raw()) { sym.raw() } else { fallback.raw() };
            if mods.ctrl && !mods.shift {
                match key {
                    keysyms::KEY_c | keysyms::KEY_C if selected => return TerminalAction::CopyClipboard,
                    keysyms::KEY_v | keysyms::KEY_V if !modes.contains(TerminalModes::ALT_SCREEN) => {
                        return TerminalAction::PasteClipboard;
                    }
                    _ => {}
                }
            }
            if sym.raw() == keysyms::KEY_Insert {
                if mods.ctrl && !mods.shift { return TerminalAction::CopyClipboard; }
                if mods.shift && !mods.ctrl { return TerminalAction::PasteClipboard; }
            }
        }
    }
    encode_key_with_fallback(sym, fallback, utf8, mods, modes)
}

/// Match the three-line wheel step with one PTY write in fullscreen programs.
pub(crate) fn alternate_wheel(modes: TerminalModes, local: bool, up: bool) -> Option<[u8; 9]> {
    if local || !modes.contains(TerminalModes::ALT_SCREEN) || modes.contains(TerminalModes::MOUSE_REPORT) {
        return None;
    }
    let prefix = if modes.contains(TerminalModes::APP_CURSOR_KEYS) { b'O' } else { b'[' };
    let key = if up { b'A' } else { b'B' };
    Some([0x1b, prefix, key, 0x1b, prefix, key, 0x1b, prefix, key])
}

#[test]
fn alternate_wheel_respects_cursor_mode_and_local_selection() {
    let alt = TerminalModes::ALT_SCREEN;
    assert_eq!(alternate_wheel(alt, false, true), Some(*b"\x1b[A\x1b[A\x1b[A"));
    assert_eq!(alternate_wheel(alt | TerminalModes::APP_CURSOR_KEYS, false, false),
        Some(*b"\x1bOB\x1bOB\x1bOB"));
    assert_eq!(alternate_wheel(alt, true, true), None);
    assert_eq!(alternate_wheel(alt | TerminalModes::MOUSE_REPORT, false, true), None);
    assert_eq!(alternate_wheel(TerminalModes::empty(), false, true), None);
}

fn arrow_seq(letter: u8, m: u8, app_cursor: bool) -> Vec<u8> {
    if m > 1 {
        format!("\x1b[1;{m}{}", letter as char).into_bytes()
    } else if app_cursor {
        vec![0x1b, b'O', letter]
    } else {
        vec![0x1b, b'[', letter]
    }
}

fn fn_ss3_seq(letter: u8, m: u8) -> Vec<u8> {
    if m > 1 {
        format!("\x1b[1;{m}{}", letter as char).into_bytes()
    } else {
        vec![0x1b, b'O', letter]
    }
}

fn tilde_seq(code: u8, m: u8) -> Vec<u8> {
    if m > 1 {
        format!("\x1b[{code};{m}~").into_bytes()
    } else {
        format!("\x1b[{code}~").into_bytes()
    }
}

/// Wrap pasted UTF-8 text in bracketed paste markers when `?2004` is active.
pub fn encode_paste(text: &str, modes: TerminalModes) -> Vec<u8> {
    let text = text.replace("\r\n", "\n");
    if modes.contains(TerminalModes::BRACKETED_PASTE) {
        let mut out = Vec::with_capacity(text.len() + 12);
        out.extend_from_slice(b"\x1b[200~");
        // A single replacement can reassemble a terminator from two fragments.
        let safe = text.replace("\x1b[201~", "").replace('\x1b', "");
        out.extend_from_slice(safe.as_bytes());
        out.extend_from_slice(b"\x1b[201~");
        out
    } else {
        text.replace('\n', "\r").into_bytes()
    }
}

/// Encode SGR 1006 mouse event (`\x1b[<btn;col;rowM` or `m`) when mouse reporting is enabled.
pub fn encode_mouse_sgr(
    button_code: u8,
    col_0: usize,
    row_0: usize,
    pressed: bool,
    mods: Modifiers,
    modes: TerminalModes,
) -> Option<Vec<u8>> {
    if !modes.contains(TerminalModes::MOUSE_REPORT) {
        return None;
    }
    let mut cb = button_code;
    if mods.shift { cb |= 4; }
    if mods.alt { cb |= 8; }
    if mods.ctrl { cb |= 16; }
    let x = col_0 + 1;
    let y = row_0 + 1;
    if modes.contains(TerminalModes::SGR_MOUSE) {
        let suffix = if pressed { 'M' } else { 'm' };
        Some(format!("\x1b[<{cb};{x};{y}{suffix}").into_bytes())
    } else {
        // Legacy X10/normal encoding (clamped to 223)
        let bx = (x.min(223) as u8) + 32;
        let by = (y.min(223) as u8) + 32;
        let bc = if pressed { cb + 32 } else { 3 + 32 };
        Some(vec![0x1b, b'[', b'M', bc, bx, by])
    }
}

pub fn encode_focus(focused: bool, modes: TerminalModes) -> Option<Vec<u8>> {
    if modes.contains(TerminalModes::FOCUS_EVENTS) {
        Some(if focused { b"\x1b[I".to_vec() } else { b"\x1b[O".to_vec() })
    } else {
        None
    }
}
