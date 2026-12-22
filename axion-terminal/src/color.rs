use axion_engine::{PackedColor, Style, StyleFlags};

use crate::config::ColorsConfig;

#[derive(Clone, Copy, Debug)]
pub struct Palette {
    pub default_bg: [u8; 4],
    pub default_fg: [u8; 4],
    pub cursor: [u8; 4],
    pub selection_bg: [u8; 4],
    pub ansi16: [[u8; 3]; 16],
}

impl Default for Palette {
    fn default() -> Self {
        Self {
            default_bg: [0x1e, 0x1e, 0x2e, 0xff],
            default_fg: [0xcd, 0xd6, 0xf4, 0xff],
            cursor: [0xf5, 0xe0, 0xdc, 0xff],
            selection_bg: [0x58, 0x5b, 0x70, 0xff],
            ansi16: [
                [0x45, 0x47, 0x5a],
                [0xf3, 0x8b, 0xa8],
                [0xa6, 0xe3, 0xa1],
                [0xf9, 0xe2, 0xaf],
                [0x89, 0xb4, 0xfa],
                [0xf5, 0xc2, 0xe7],
                [0x94, 0xe2, 0xd5],
                [0xba, 0xc2, 0xde],
                [0x58, 0x5b, 0x70],
                [0xf3, 0x8b, 0xa8],
                [0xa6, 0xe3, 0xa1],
                [0xf9, 0xe2, 0xaf],
                [0x89, 0xb4, 0xfa],
                [0xf5, 0xc2, 0xe7],
                [0x94, 0xe2, 0xd5],
                [0xa6, 0xad, 0xc8],
            ],
        }
    }
}

impl Palette {
    pub fn from_config(cfg: &ColorsConfig) -> Self {
        let mut pal = Self::default();
        if let Some(c) = parse_hex_rgba(&cfg.background) {
            pal.default_bg = c;
        }
        if let Some(c) = parse_hex_rgba(&cfg.foreground) {
            pal.default_fg = c;
        }
        if let Some(c) = parse_hex_rgba(&cfg.cursor) {
            pal.cursor = c;
        }
        if let Some(c) = parse_hex_rgba(&cfg.selection_bg) {
            pal.selection_bg = c;
        }
        if let Some(list) = &cfg.ansi {
            for (i, hex) in list.iter().take(16).enumerate() {
                if let Some(c) = parse_hex_rgba(hex) {
                    pal.ansi16[i] = [c[0], c[1], c[2]];
                }
            }
        }
        pal
    }

    #[inline(always)]
    pub fn resolve_indexed(&self, idx: u8) -> [u8; 3] {
        if idx < 16 {
            self.ansi16[idx as usize]
        } else if idx < 232 {
            let v = idx - 16;
            let r = v / 36;
            let g = (v % 36) / 6;
            let b = v % 6;
            let map = |c: u8| if c == 0 { 0 } else { 55 + c * 40 };
            [map(r), map(g), map(b)]
        } else {
            let g = 8 + (idx - 232) * 10;
            [g, g, g]
        }
    }

    #[inline(always)]
    pub fn resolve_color(&self, c: PackedColor, default: [u8; 4]) -> [u8; 4] {
        if c.is_default() {
            default
        } else if let Some((r, g, b)) = c.as_rgb() {
            [r, g, b, 255]
        } else if let Some(idx) = c.as_indexed() {
            let [r, g, b] = self.resolve_indexed(idx);
            [r, g, b, 255]
        } else {
            default
        }
    }

    #[inline(always)]
    pub fn resolve_cell_colors(
        &self,
        style: Style,
        reverse_video: bool,
    ) -> ([u8; 4], [u8; 4], bool) {
        let inverse = style.flags.contains(StyleFlags::INVERSE) ^ reverse_video;
        let mut fg = self.resolve_color(style.fg, self.default_fg);
        let mut bg = self.resolve_color(style.bg, self.default_bg);
        let mut bg_is_default = style.bg.is_default();
        if inverse {
            std::mem::swap(&mut fg, &mut bg);
            bg_is_default = false;
        }
        if style.flags.contains(StyleFlags::DIM) {
            fg[0] = ((fg[0] as u16 * 170) >> 8) as u8;
            fg[1] = ((fg[1] as u16 * 170) >> 8) as u8;
            fg[2] = ((fg[2] as u16 * 170) >> 8) as u8;
        }
        if style.flags.contains(StyleFlags::HIDDEN) {
            fg = bg;
        }
        (fg, bg, bg_is_default)
    }
}

pub fn parse_hex_rgba(s: &str) -> Option<[u8; 4]> {
    let value = s.trim();
    let hex = value.strip_prefix('#').unwrap_or(value);
    if !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    if hex.len() == 6 {
        let r = u8::from_str_radix(&hex[0..2], 16).ok()?;
        let g = u8::from_str_radix(&hex[2..4], 16).ok()?;
        let b = u8::from_str_radix(&hex[4..6], 16).ok()?;
        Some([r, g, b, 255])
    } else if hex.len() == 8 {
        let r = u8::from_str_radix(&hex[0..2], 16).ok()?;
        let g = u8::from_str_radix(&hex[2..4], 16).ok()?;
        let b = u8::from_str_radix(&hex[4..6], 16).ok()?;
        let a = u8::from_str_radix(&hex[6..8], 16).ok()?;
        Some([r, g, b, a])
    } else {
        None
    }
}

#[inline(always)]
pub fn pack_rgba_u32(c: [u8; 4]) -> u32 {
    (c[0] as u32) | ((c[1] as u32) << 8) | ((c[2] as u32) << 16) | ((c[3] as u32) << 24)
}

#[cfg(test)]
mod tests {
    use super::parse_hex_rgba;

    #[test]
    fn hex_parser_rejects_non_ascii_before_byte_slices() {
        for s in ["#aé123", "b🚀123", "#ab1日", "+f0000", "##000000"] {
            assert_eq!(parse_hex_rgba(s), None);
        }
        assert_eq!(parse_hex_rgba(" #aAbBcc80 "), Some([170, 187, 204, 128]));
    }
}
