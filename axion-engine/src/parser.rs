//! High-speed, zero-allocation VT/ECMA-48/xterm & UTF-8 stream parser.
//!
//! Combines:
//! - AVX2/SSE2 SIMD printable-ASCII scanner in Ground state (32 bytes/iter on x86_64)
//! - Fast inline UTF-8 decoder for non-ASCII runs (Cyrillic, CJK, box-drawing, emoji)
//! - Fast inline CSI parameter/subparameter (`;` and `:`) parser for hot SGR/CUP/EL/ED paths
//! - Full Paul Williams VT500 state machine fallback for arbitrary chunk boundaries (down to 1 byte)

pub const MAX_CSI_PARAMS: usize = 32;
pub const MAX_INTERMEDIATES: usize = 4;
const MAX_OSC_BYTES: usize = 65536;

/// Packed CSI parameter list supporting both `;` parameters and `:` subparameters
/// (e.g. `\x1b[38:2::255:128:64m`, `\x1b[4:3m`) with zero heap allocations.
#[derive(Clone, Debug)]
pub struct CsiParams {
    pub values: [u16; MAX_CSI_PARAMS],
    /// Bit `i` is set if `values[i]` was preceded by `:` (subparameter of previous param).
    pub is_sub_mask: u32,
    /// Bit `i` is set if parameter slot was explicitly present (vs omitted default 0).
    pub has_val_mask: u32,
    pub len: usize,
    pub private_marker: u8, // 0, b'?', b'>', b'<', b'='
    pub intermediates: [u8; MAX_INTERMEDIATES],
    pub num_intermediates: usize,
}

impl Default for CsiParams {
    fn default() -> Self {
        Self::new()
    }
}

impl CsiParams {
    pub const fn new() -> Self {
        Self {
            values: [0; MAX_CSI_PARAMS],
            is_sub_mask: 0,
            has_val_mask: 0,
            len: 0,
            private_marker: 0,
            intermediates: [0; MAX_INTERMEDIATES],
            num_intermediates: 0,
        }
    }

    #[inline(always)]
    pub fn clear(&mut self) {
        self.len = 0;
        self.is_sub_mask = 0;
        self.has_val_mask = 0;
        self.private_marker = 0;
        self.num_intermediates = 0;
    }

    #[inline(always)]
    pub fn is_sub(&self, idx: usize) -> bool {
        idx < MAX_CSI_PARAMS && ((self.is_sub_mask >> idx) & 1) != 0
    }

    #[inline(always)]
    pub fn has_val(&self, idx: usize) -> bool {
        idx < MAX_CSI_PARAMS && ((self.has_val_mask >> idx) & 1) != 0
    }

    #[inline(always)]
    pub fn param(&self, idx: usize, default: u16) -> u16 {
        if idx < self.len && ((self.has_val_mask >> idx) & 1) != 0 {
            self.values[idx]
        } else {
            default
        }
    }

    #[inline(always)]
    pub fn param_nonzero(&self, idx: usize, default: u16) -> u16 {
        let v = self.param(idx, default);
        if v == 0 { default } else { v }
    }
}

pub trait Perform {
    /// Contiguous slice of printable ASCII (`0x20..=0x7e`).
    fn put_ascii_run(&mut self, run: &[u8]);
    /// Optional fast path for contiguous non-ASCII UTF-8 bytes (`bytes[0] >= 0xc2`).
    /// Returns number of bytes consumed (0 falls back to single-char `put_char`).
    #[inline(always)]
    fn put_utf8_run(&mut self, _bytes: &[u8]) -> usize {
        0
    }
    /// Single decoded Unicode scalar value (typically non-ASCII, or DEC line-drawing ASCII).
    fn put_char(&mut self, ch: char);
    /// C0/C1 control byte (e.g. `\r`, `\n`, `\t`, `\x08`, `\x07`, `\x0e`, `\x0f`).
    fn execute(&mut self, byte: u8);
    /// CSI sequence finalized by `action` (`0x40..=0x7e`).
    fn csi_dispatch(&mut self, params: &CsiParams, action: u8);
    /// Ultra-hot fast path for `\x1b[0m` / `\x1b[m` SGR reset.
    #[inline(always)]
    fn sgr_reset(&mut self) {
        let empty = CsiParams::new();
        self.csi_dispatch(&empty, b'm');
    }
    /// Direct SGR dispatch (bypasses general CSI switch on `\x1b[...m`).
    #[inline(always)]
    fn sgr_dispatch(&mut self, values: &[u16], is_sub_mask: u32) {
        let mut p = CsiParams::new();
        let n = values.len().min(MAX_CSI_PARAMS);
        p.values[..n].copy_from_slice(&values[..n]);
        p.len = n;
        p.is_sub_mask = is_sub_mask;
        self.csi_dispatch(&p, b'm');
    }
    /// Direct `\x1b[K` (erase to end of line) shortcut.
    #[inline(always)]
    fn erase_to_eol(&mut self) {
        let empty = CsiParams::new();
        self.csi_dispatch(&empty, b'K');
    }
    /// Direct `\x1b[row;colH` (1-based CUP) shortcut.
    #[inline(always)]
    fn cursor_pos_1based(&mut self, row: u16, col: u16) {
        let mut p = CsiParams::new();
        p.values[0] = row;
        p.values[1] = col;
        p.has_val_mask = 0b11;
        p.len = 2;
        self.csi_dispatch(&p, b'H');
    }
    /// ESC sequence finalized by `action` (`0x30..=0x7e`).
    fn esc_dispatch(&mut self, intermediates: &[u8], action: u8);
    /// Complete OSC payload bytes (without leading `ESC ]` or terminator BEL/ST).
    fn osc_dispatch(&mut self, data: &[u8]);
    /// DCS hook / put / unhook (default no-op).
    fn dcs_hook(&mut self, _params: &CsiParams, _action: u8) {}
    fn dcs_put(&mut self, _byte: u8) {}
    fn dcs_unhook(&mut self) {}
    /// Whether G0/G1 DEC special graphics charset is currently active (disables raw ASCII fast-path).
    #[inline(always)]
    fn ascii_fast_path_enabled(&self) -> bool {
        true
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum State {
    Ground,
    Escape,
    EscapeIntermediate,
    CsiEntry,
    CsiParam,
    CsiIntermediate,
    CsiIgnore,
    OscString,
    OscEsc,
    DcsEntry,
    DcsParam,
    DcsPassthrough,
    DcsEsc,
    SosPmApc,
    SosPmApcEsc,
}

pub struct Parser {
    state: State,
    csi: CsiParams,
    cur_param: u16,
    cur_has_digit: bool,
    cur_is_sub: bool,
    osc_buf: Vec<u8>,
    utf8_buf: [u8; 4],
    utf8_len: u8,
    utf8_need: u8,
}

impl Default for Parser {
    fn default() -> Self {
        Self::new()
    }
}

impl Parser {
    pub fn new() -> Self {
        Self {
            state: State::Ground,
            csi: CsiParams::new(),
            cur_param: 0,
            cur_has_digit: false,
            cur_is_sub: false,
            osc_buf: Vec::with_capacity(512),
            utf8_buf: [0; 4],
            utf8_len: 0,
            utf8_need: 0,
        }
    }

    pub fn reset(&mut self) {
        self.state = State::Ground;
        self.csi.clear();
        self.cur_param = 0;
        self.cur_has_digit = false;
        self.cur_is_sub = false;
        self.osc_buf.clear();
        self.utf8_len = 0;
        self.utf8_need = 0;
    }

    #[inline(always)]
    fn push_csi_param(&mut self) {
        if self.csi.len < MAX_CSI_PARAMS {
            let idx = self.csi.len;
            self.csi.values[idx] = self.cur_param;
            if self.cur_has_digit {
                self.csi.has_val_mask |= 1u32 << idx;
            }
            if self.cur_is_sub {
                self.csi.is_sub_mask |= 1u32 << idx;
            }
            self.csi.len += 1;
        }
        self.cur_param = 0;
        self.cur_has_digit = false;
        self.cur_is_sub = false;
    }

    #[inline(always)]
    fn clear_csi(&mut self) {
        self.csi.clear();
        self.cur_param = 0;
        self.cur_has_digit = false;
        self.cur_is_sub = false;
    }

    #[inline(always)]
    fn push_intermediate(&mut self, b: u8) {
        if self.csi.num_intermediates < MAX_INTERMEDIATES {
            self.csi.intermediates[self.csi.num_intermediates] = b;
            self.csi.num_intermediates += 1;
        }
    }

    /// Feed a slice of bytes from PTY / stream directly into `handler` with zero allocations.
    pub fn advance<P: Perform>(&mut self, bytes: &[u8], handler: &mut P) {
        let mut i = 0;
        let n = bytes.len();

        while i < n {
            if self.state == State::Ground && self.utf8_need == 0 {
                let b = bytes[i];

                // Fast Path 1: SIMD printable ASCII scan (ONLY when leading byte is printable ASCII!)
                if b >= 0x20 && b <= 0x7e && handler.ascii_fast_path_enabled() {
                    let adv = scan_printable_ascii(&bytes[i..]);
                    handler.put_ascii_run(&bytes[i..i + adv]);
                    i += adv;
                    continue;
                }

                // Fast Path 2: Common C0 controls
                if b == b'\r' || b == b'\n' || b == b'\t' || b == 0x08 || b == 0x07 {
                    handler.execute(b);
                    i += 1;
                    continue;
                }

                // Fast Path 3: Inline complete CSI (`ESC [ ... final`) inside current chunk
                if b == 0x1b && i + 1 < n && bytes[i + 1] == b'[' {
                    if let Some(consumed) = self.try_inline_csi(&bytes[i + 2..], handler) {
                        i += 2 + consumed;
                        continue;
                    }
                }

                // Fast Path 4: Inline complete OSC (`ESC ] ... BEL/ST`) inside current chunk
                if b == 0x1b && i + 1 < n && bytes[i + 1] == b']' {
                    if let Some(consumed) = self.try_inline_osc(&bytes[i + 2..], handler) {
                        i += 2 + consumed;
                        continue;
                    }
                }

                // Fast Path 5: Batched UTF-8 multi-byte run, with single-char fallback
                if b >= 0xc2 && handler.ascii_fast_path_enabled() {
                    let adv = handler.put_utf8_run(&bytes[i..]);
                    if adv > 0 {
                        i += adv;
                        continue;
                    }
                }
                if b >= 0x80 {
                    if let Some((ch, width)) = decode_utf8_inline(&bytes[i..]) {
                        handler.put_char(ch);
                        i += width;
                        continue;
                    }
                }
            }

            // General VT500 byte-by-byte state machine (handles arbitrary chunk splits)
            let b = bytes[i];
            i += 1;
            self.advance_byte(b, handler);
        }
    }

    /// Fast inline CSI parser when the full sequence is resident in `rest`.
    /// Returns `Some(bytes_consumed)` on completion, or `None` to fall back to state machine.
    #[inline(never)]
    fn try_inline_csi<P: Perform>(&mut self, rest: &[u8], handler: &mut P) -> Option<usize> {
        let len = rest.len();
        if len == 0 {
            return None;
        }
        let first = rest[0];

        // Ultra-hot 1-2 byte CSI shortcuts (`\x1b[0m`, `\x1b[m`, `\x1b[K`, `\x1b[H`)
        if first == b'0' && len >= 2 && rest[1] == b'm' {
            handler.sgr_reset();
            return Some(2);
        }
        if first == b'm' {
            handler.sgr_reset();
            return Some(1);
        }
        if first == b'K' {
            handler.erase_to_eol();
            return Some(1);
        }
        if first == b'H' {
            handler.cursor_pos_1based(1, 1);
            return Some(1);
        }

        let mut idx = 0;
        self.csi.private_marker = 0;
        self.csi.num_intermediates = 0;

        // Optional private prefix (`?`, `>`, `<`, `=`)
        if matches!(first, b'?' | b'>' | b'<' | b'=') {
            self.csi.private_marker = first;
            idx += 1;
        }

        let mut cur: u32 = 0;
        let mut has_digit = false;
        let mut is_sub_mask: u32 = 0;
        let mut has_val_mask: u32 = 0;
        let mut cur_is_sub = false;
        let mut np = 0usize;

        while idx < len {
            let b = unsafe { *rest.get_unchecked(idx) };
            let d = b.wrapping_sub(b'0');
            if d <= 9 {
                cur = d as u32;
                has_digit = true;
                idx += 1;
                // Tight inner digit loop (saturating so huge numbers match byte-by-byte VT500)
                while idx < len {
                    let d2 = unsafe { *rest.get_unchecked(idx) }.wrapping_sub(b'0');
                    if d2 > 9 {
                        break;
                    }
                    cur = cur.saturating_mul(10).saturating_add(d2 as u32);
                    idx += 1;
                }
                if cur > u16::MAX as u32 {
                    cur = u16::MAX as u32;
                }
                continue;
            }
            if b == b';' || b == b':' {
                if np < MAX_CSI_PARAMS {
                    unsafe { *self.csi.values.get_unchecked_mut(np) = cur as u16 };
                    has_val_mask |= (has_digit as u32) << np;
                    is_sub_mask |= (cur_is_sub as u32) << np;
                    np += 1;
                }
                cur = 0;
                has_digit = false;
                cur_is_sub = b == b':';
                idx += 1;
            } else if b >= 0x40 && b <= 0x7e {
                if has_digit || np > 0 {
                    if np < MAX_CSI_PARAMS {
                        unsafe { *self.csi.values.get_unchecked_mut(np) = cur as u16 };
                        has_val_mask |= (has_digit as u32) << np;
                        is_sub_mask |= (cur_is_sub as u32) << np;
                        np += 1;
                    }
                }
                if b == b'm' && self.csi.private_marker == 0 {
                    handler.sgr_dispatch(&self.csi.values[..np], is_sub_mask);
                } else if b == b'H' && self.csi.private_marker == 0 && np <= 2 {
                    let row = if np >= 1 && (has_val_mask & 1) != 0 { self.csi.values[0] } else { 1 };
                    let col = if np >= 2 && (has_val_mask & 2) != 0 { self.csi.values[1] } else { 1 };
                    handler.cursor_pos_1based(row, col);
                } else {
                    self.csi.len = np;
                    self.csi.has_val_mask = has_val_mask;
                    self.csi.is_sub_mask = is_sub_mask;
                    handler.csi_dispatch(&self.csi, b);
                }
                return Some(idx + 1);
            } else if b >= 0x20 && b <= 0x2f {
                if has_digit || np > 0 {
                    if np < MAX_CSI_PARAMS {
                        unsafe { *self.csi.values.get_unchecked_mut(np) = cur as u16 };
                        has_val_mask |= (has_digit as u32) << np;
                        is_sub_mask |= (cur_is_sub as u32) << np;
                        np += 1;
                    }
                }
                self.csi.len = np;
                self.csi.has_val_mask = has_val_mask;
                self.csi.is_sub_mask = is_sub_mask;
                self.push_intermediate(b);
                idx += 1;
                // Once an intermediate byte is seen, only further intermediates (0x20..=0x2f) or
                // a final byte (0x40..=0x7e) are valid; any parameter byte falls back to CsiIgnore.
                while idx < len {
                    let b2 = unsafe { *rest.get_unchecked(idx) };
                    if b2 >= 0x20 && b2 <= 0x2f {
                        self.push_intermediate(b2);
                        idx += 1;
                    } else if b2 >= 0x40 && b2 <= 0x7e {
                        handler.csi_dispatch(&self.csi, b2);
                        return Some(idx + 1);
                    } else {
                        self.clear_csi();
                        return None;
                    }
                }
                self.clear_csi();
                return None;
            } else {
                // Unexpected control/C0 inside CSI -> fall back to full state machine
                self.clear_csi();
                return None;
            }
        }
        // Incomplete at end of chunk -> fall back to state machine
        self.clear_csi();
        None
    }

    /// Single-pass inline SSE2 scan for the first C0 control byte (`b < 0x20`, i.e., `(b & 0xE0) == 0`).
    /// Catches `BEL (0x07)`, `ESC (0x1b)`, `CAN (0x18)`, `SUB (0x1a)`, and any rare C0 in one pass
    /// without a second `memchr2` scan over the OSC payload.
    #[inline(always)]
    fn find_first_c0(bytes: &[u8]) -> Option<usize> {
        let n = bytes.len();
        let mut i = 0usize;
        #[cfg(target_arch = "x86_64")]
        unsafe {
            use std::arch::x86_64::*;
            let ptr = bytes.as_ptr();
            let mask_e0 = _mm_set1_epi8(0xe0u8 as i8);
            let zero = _mm_setzero_si128();
            while i + 16 <= n {
                let v = _mm_loadu_si128(ptr.add(i) as *const __m128i);
                let c0 = _mm_cmpeq_epi8(_mm_and_si128(v, mask_e0), zero);
                let m = _mm_movemask_epi8(c0) as u32;
                if m != 0 {
                    return Some(i + m.trailing_zeros() as usize);
                }
                i += 16;
            }
        }
        while i < n {
            if unsafe { *bytes.get_unchecked(i) } < 0x20 {
                return Some(i);
            }
            i += 1;
        }
        None
    }

    /// Fast single-pass inline OSC scanner using SSE2 C0 detection.
    /// Applies the exact same `MAX_OSC_BYTES` cap as the buffered state machine so chunk
    /// boundaries never alter OSC payload truncation; aborts to byte machine on `CAN`/`SUB`/other C0.
    #[inline(always)]
    fn try_inline_osc<P: Perform>(&mut self, rest: &[u8], handler: &mut P) -> Option<usize> {
        let pos = Self::find_first_c0(rest)?;
        let term = unsafe { *rest.get_unchecked(pos) };
        if term == 0x07 {
            let payload = &rest[..pos.min(MAX_OSC_BYTES)];
            handler.osc_dispatch(payload);
            Some(pos + 1)
        } else if term == 0x1b && pos + 1 < rest.len() && unsafe { *rest.get_unchecked(pos + 1) } == b'\\' {
            let payload = &rest[..pos.min(MAX_OSC_BYTES)];
            handler.osc_dispatch(payload);
            Some(pos + 2)
        } else {
            None
        }
    }

    fn advance_byte<P: Perform>(&mut self, b: u8, handler: &mut P) {
        // Handle ongoing split UTF-8 sequence in Ground state
        if self.state == State::Ground && self.utf8_need > 0 {
            if (b & 0xc0) == 0x80 {
                let idx = self.utf8_len as usize;
                self.utf8_buf[idx] = b;
                self.utf8_len += 1;
                if self.utf8_len == self.utf8_need {
                    let s = &self.utf8_buf[..self.utf8_len as usize];
                    let ch = std::str::from_utf8(s)
                        .ok()
                        .and_then(|st| st.chars().next())
                        .unwrap_or('\u{FFFD}');
                    self.utf8_len = 0;
                    self.utf8_need = 0;
                    handler.put_char(ch);
                }
                return;
            } else {
                // Invalid continuation: emit replacement and reprocess `b`
                self.utf8_len = 0;
                self.utf8_need = 0;
                handler.put_char('\u{FFFD}');
            }
        }

        // Anywhere transitions (CAN=0x18, SUB=0x1a, ESC=0x1b)
        match b {
            0x18 | 0x1a => {
                if self.state == State::DcsPassthrough {
                    handler.dcs_unhook();
                }
                self.state = State::Ground;
                handler.execute(b);
                return;
            }
            0x1b => {
                match self.state {
                    State::OscString => {
                        self.state = State::OscEsc;
                        return;
                    }
                    State::DcsPassthrough => {
                        self.state = State::DcsEsc;
                        return;
                    }
                    State::SosPmApc => {
                        self.state = State::SosPmApcEsc;
                        return;
                    }
                    _ => {
                        self.clear_csi();
                        self.state = State::Escape;
                        return;
                    }
                }
            }
            _ => {}
        }

        match self.state {
            State::Ground => {
                if b < 0x20 {
                    handler.execute(b);
                } else if b <= 0x7e {
                    handler.put_char(b as char);
                } else if b == 0x7f {
                    // DEL ignored
                } else {
                    // Start of multi-byte UTF-8 sequence
                    let need = utf8_seq_len(b);
                    if need >= 2 {
                        self.utf8_buf[0] = b;
                        self.utf8_len = 1;
                        self.utf8_need = need;
                    } else {
                        handler.put_char('\u{FFFD}');
                    }
                }
            }
            State::Escape => match b {
                0x00..=0x17 | 0x19 | 0x1c..=0x1f => handler.execute(b),
                0x20..=0x2f => {
                    self.push_intermediate(b);
                    self.state = State::EscapeIntermediate;
                }
                b'[' => {
                    self.clear_csi();
                    self.state = State::CsiEntry;
                }
                b']' => {
                    self.osc_buf.clear();
                    self.state = State::OscString;
                }
                b'P' => {
                    self.clear_csi();
                    self.state = State::DcsEntry;
                }
                b'X' | b'^' | b'_' => {
                    self.state = State::SosPmApc;
                }
                0x30..=0x7e => {
                    handler.esc_dispatch(&[], b);
                    self.state = State::Ground;
                }
                _ => {
                    self.state = State::Ground;
                }
            },
            State::EscapeIntermediate => match b {
                0x00..=0x17 | 0x19 | 0x1c..=0x1f => handler.execute(b),
                0x20..=0x2f => self.push_intermediate(b),
                0x30..=0x7e => {
                    let n = self.csi.num_intermediates;
                    let ints = self.csi.intermediates;
                    handler.esc_dispatch(&ints[..n], b);
                    self.state = State::Ground;
                }
                0x7f => {}
                _ => self.state = State::Ground,
            },
            State::CsiEntry => match b {
                0x00..=0x17 | 0x19 | 0x1c..=0x1f => handler.execute(b),
                b'?' | b'>' | b'<' | b'=' => {
                    self.csi.private_marker = b;
                    self.state = State::CsiParam;
                }
                b'0'..=b'9' => {
                    self.cur_param = (b - b'0') as u16;
                    self.cur_has_digit = true;
                    self.state = State::CsiParam;
                }
                b';' | b':' => {
                    self.push_csi_param();
                    self.cur_is_sub = b == b':';
                    self.state = State::CsiParam;
                }
                0x20..=0x2f => {
                    self.push_intermediate(b);
                    self.state = State::CsiIntermediate;
                }
                0x40..=0x7e => {
                    handler.csi_dispatch(&self.csi, b);
                    self.state = State::Ground;
                }
                0x7f => {}
                _ => self.state = State::CsiIgnore,
            },
            State::CsiParam => match b {
                0x00..=0x17 | 0x19 | 0x1c..=0x1f => handler.execute(b),
                b'0'..=b'9' => {
                    self.cur_param = self
                        .cur_param
                        .saturating_mul(10)
                        .saturating_add((b - b'0') as u16);
                    self.cur_has_digit = true;
                }
                b';' | b':' => {
                    self.push_csi_param();
                    self.cur_is_sub = b == b':';
                }
                0x20..=0x2f => {
                    if self.cur_has_digit || self.csi.len > 0 {
                        self.push_csi_param();
                    }
                    self.push_intermediate(b);
                    self.state = State::CsiIntermediate;
                }
                0x40..=0x7e => {
                    if self.cur_has_digit || self.csi.len > 0 {
                        self.push_csi_param();
                    }
                    handler.csi_dispatch(&self.csi, b);
                    self.state = State::Ground;
                }
                0x7f => {}
                _ => self.state = State::CsiIgnore,
            },
            State::CsiIntermediate => match b {
                0x00..=0x17 | 0x19 | 0x1c..=0x1f => handler.execute(b),
                0x20..=0x2f => self.push_intermediate(b),
                0x40..=0x7e => {
                    handler.csi_dispatch(&self.csi, b);
                    self.state = State::Ground;
                }
                0x7f => {}
                _ => self.state = State::CsiIgnore,
            },
            State::CsiIgnore => {
                if b >= 0x40 && b <= 0x7e {
                    self.state = State::Ground;
                }
            }
            State::OscString => match b {
                0x07 => {
                    handler.osc_dispatch(&self.osc_buf);
                    self.osc_buf.clear();
                    self.state = State::Ground;
                }
                _ => {
                    // In UTF-8 mode raw 0x9C is a UTF-8 continuation byte (e.g. Cyrillic 'М' = D0 9C),
                    // NEVER an 8-bit C1 ST terminator! Only BEL (0x07) and 7-bit ST (ESC \) end OSC.
                    if self.osc_buf.len() < MAX_OSC_BYTES {
                        self.osc_buf.push(b);
                    }
                }
            },
            State::OscEsc => {
                if b == b'\\' {
                    handler.osc_dispatch(&self.osc_buf);
                    self.osc_buf.clear();
                    self.state = State::Ground;
                } else {
                    // Aborted OSC, start new ESC
                    self.osc_buf.clear();
                    self.clear_csi();
                    self.state = State::Escape;
                    self.advance_byte(b, handler);
                }
            }
            State::DcsEntry => match b {
                b'0'..=b'9' => {
                    self.cur_param = (b - b'0') as u16;
                    self.cur_has_digit = true;
                    self.state = State::DcsParam;
                }
                b';' => {
                    self.push_csi_param();
                    self.state = State::DcsParam;
                }
                0x20..=0x2f => self.push_intermediate(b),
                0x40..=0x7e => {
                    handler.dcs_hook(&self.csi, b);
                    self.state = State::DcsPassthrough;
                }
                _ => {}
            },
            State::DcsParam => match b {
                b'0'..=b'9' => {
                    self.cur_param = self
                        .cur_param
                        .saturating_mul(10)
                        .saturating_add((b - b'0') as u16);
                    self.cur_has_digit = true;
                }
                b';' => self.push_csi_param(),
                0x40..=0x7e => {
                    if self.cur_has_digit || self.csi.len > 0 {
                        self.push_csi_param();
                    }
                    handler.dcs_hook(&self.csi, b);
                    self.state = State::DcsPassthrough;
                }
                _ => {}
            },
            State::DcsPassthrough => {
                handler.dcs_put(b);
            }
            State::DcsEsc => {
                handler.dcs_unhook();
                if b == b'\\' {
                    self.state = State::Ground;
                } else {
                    self.clear_csi();
                    self.state = State::Escape;
                    self.advance_byte(b, handler);
                }
            }
            State::SosPmApc => {}
            State::SosPmApcEsc => {
                if b == b'\\' {
                    self.state = State::Ground;
                } else {
                    self.clear_csi();
                    self.state = State::Escape;
                    self.advance_byte(b, handler);
                }
            }
        }
    }
}

// ============================================================================
// SIMD Printable-ASCII Scanner (Hybrid Inline SSE2 + AVX2 for >= 128 B runs)
// ============================================================================
#[inline(always)]
pub fn scan_printable_ascii(bytes: &[u8]) -> usize {
    #[cfg(target_arch = "x86_64")]
    {
        use std::arch::x86_64::*;
        let n = bytes.len();
        let ptr = bytes.as_ptr();
        // Inline baseline SSE2 check on first 16 bytes (zero call overhead!)
        if n >= 16 {
            unsafe {
                let v_lo = _mm_set1_epi8(0x1f);
                let v_hi = _mm_set1_epi8(0x7f);
                let v = _mm_loadu_si128(ptr as *const __m128i);
                let ok = _mm_and_si128(_mm_cmpgt_epi8(v, v_lo), _mm_cmpgt_epi8(v_hi, v));
                let mask = _mm_movemask_epi8(ok) as u32;
                if mask != 0xffff {
                    return (!mask & 0xffff).trailing_zeros() as usize;
                }
                // Typical 48..120 B terminal lines stay inline SSE2 (avoids AVX2 call + scalar tail);
                // long bursts >= 128 B switch to AVX2 32B/iter with an SSE2 16B tail.
                if n >= 128 && std::is_x86_feature_detected!("avx2") {
                    return 16 + scan_printable_ascii_avx2(&bytes[16..]);
                }
                let mut i = 16;
                while i + 16 <= n {
                    let v = _mm_loadu_si128(ptr.add(i) as *const __m128i);
                    let ok = _mm_and_si128(_mm_cmpgt_epi8(v, v_lo), _mm_cmpgt_epi8(v_hi, v));
                    let mask = _mm_movemask_epi8(ok) as u32;
                    if mask != 0xffff {
                        return i + (!mask & 0xffff).trailing_zeros() as usize;
                    }
                    i += 16;
                }
                while i < n && *ptr.add(i) >= 0x20 && *ptr.add(i) <= 0x7e {
                    i += 1;
                }
                return i;
            }
        }
    }
    scan_printable_ascii_scalar(bytes)
}

#[inline(always)]
fn scan_printable_ascii_scalar(bytes: &[u8]) -> usize {
    let mut i = 0;
    let n = bytes.len();
    while i < n && bytes[i] >= 0x20 && bytes[i] <= 0x7e {
        i += 1;
    }
    i
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn scan_printable_ascii_avx2(bytes: &[u8]) -> usize {
    use std::arch::x86_64::*;
    let ptr = bytes.as_ptr();
    let n = bytes.len();
    let mut i = 0;
    let v_lo = _mm256_set1_epi8(0x1f);
    let v_hi = _mm256_set1_epi8(0x7f);
    while i + 32 <= n {
        let v = _mm256_loadu_si256(ptr.add(i) as *const __m256i);
        // Signed i8: byte in [0x20..0x7e] <=> (v > 0x1f) && (0x7f > v)
        let ok = _mm256_and_si256(_mm256_cmpgt_epi8(v, v_lo), _mm256_cmpgt_epi8(v_hi, v));
        let mask = _mm256_movemask_epi8(ok) as u32;
        if mask != 0xffff_ffff {
            return i + (!mask).trailing_zeros() as usize;
        }
        i += 32;
    }
    // 16-byte SSE2 tail before scalar fallback (prevents 16..31 B byte-by-byte tail)
    if i + 16 <= n {
        let s_lo = _mm_set1_epi8(0x1f);
        let s_hi = _mm_set1_epi8(0x7f);
        let v = _mm_loadu_si128(ptr.add(i) as *const __m128i);
        let ok = _mm_and_si128(_mm_cmpgt_epi8(v, s_lo), _mm_cmpgt_epi8(s_hi, v));
        let mask = _mm_movemask_epi8(ok) as u32;
        if mask != 0xffff {
            return i + (!mask & 0xffff).trailing_zeros() as usize;
        }
        i += 16;
    }
    while i < n && *ptr.add(i) >= 0x20 && *ptr.add(i) <= 0x7e {
        i += 1;
    }
    i
}

// ============================================================================
// Fast Inline UTF-8 Scalar Decoder
// ============================================================================
#[inline(always)]
fn utf8_seq_len(lead: u8) -> u8 {
    if (lead & 0xe0) == 0xc0 && lead >= 0xc2 {
        2
    } else if (lead & 0xf0) == 0xe0 {
        3
    } else if (lead & 0xf8) == 0xf0 && lead <= 0xf4 {
        4
    } else {
        0
    }
}

#[inline(always)]
pub(crate) fn decode_utf8_inline(bytes: &[u8]) -> Option<(char, usize)> {
    let b0 = bytes[0];
    if (b0 & 0xe0) == 0xc0 {
        if bytes.len() < 2 || b0 < 0xc2 {
            return None;
        }
        let b1 = bytes[1];
        if (b1 & 0xc0) != 0x80 {
            return None;
        }
        let cp = (((b0 & 0x1f) as u32) << 6) | ((b1 & 0x3f) as u32);
        return char::from_u32(cp).map(|c| (c, 2));
    }
    if (b0 & 0xf0) == 0xe0 {
        if bytes.len() < 3 {
            return None;
        }
        let b1 = bytes[1];
        let b2 = bytes[2];
        if (b1 & 0xc0) != 0x80 || (b2 & 0xc0) != 0x80 {
            return None;
        }
        let cp = (((b0 & 0x0f) as u32) << 12) | (((b1 & 0x3f) as u32) << 6) | ((b2 & 0x3f) as u32);
        if cp < 0x800 {
            return None;
        }
        return char::from_u32(cp).map(|c| (c, 3));
    }
    if (b0 & 0xf8) == 0xf0 && b0 <= 0xf4 {
        if bytes.len() < 4 {
            return None;
        }
        let b1 = bytes[1];
        let b2 = bytes[2];
        let b3 = bytes[3];
        if (b1 & 0xc0) != 0x80 || (b2 & 0xc0) != 0x80 || (b3 & 0xc0) != 0x80 {
            return None;
        }
        let cp = (((b0 & 0x07) as u32) << 18)
            | (((b1 & 0x3f) as u32) << 12)
            | (((b2 & 0x3f) as u32) << 6)
            | ((b3 & 0x3f) as u32);
        if cp < 0x10000 || cp > 0x10ffff {
            return None;
        }
        return char::from_u32(cp).map(|c| (c, 4));
    }
    None
}
