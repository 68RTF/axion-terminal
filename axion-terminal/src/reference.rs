use axion_engine::{CursorShape, RenderSnapshot, StyleFlags, UnderlineStyle};

use crate::atlas::GlyphAtlas;
use crate::color::Palette;
use crate::font::FontEngine;
use crate::selection::Selection;

/// Completely independent pure-Rust software reference renderer (RGBA8) used in Section 2
/// verification to cross-check BOTH `GlesDirectRenderer` and `ShmRenderer` against an
/// independent pixel oracle (catches shared logic bugs that self-comparison could mask!).
pub fn render_reference_rgba(
    snap: &RenderSnapshot,
    width: u32,
    height: u32,
    pad_x: u32,
    pad_y: u32,
    font: &mut FontEngine,
    atlas: &mut GlyphAtlas,
    palette: &Palette,
    selection: Option<Selection>,
) -> Vec<u8> {
    let ww = width as usize;
    let wh = height as usize;
    let mut out = vec![0u8; ww * wh * 4];
    for px in out.chunks_exact_mut(4) {
        px.copy_from_slice(&palette.default_bg);
    }

    let cw = font.metrics.cell_w.max(6) as usize;
    let ch = font.metrics.cell_h.max(10) as usize;
    let ascent = font.metrics.ascent;
    let ul_pos = font.metrics.underline_pos.max(1) as usize;

    for r in 0..snap.rows {
        for c in 0..snap.cols {
            let cell = snap.cell(r, c);
            if cell.is_wide_spacer() {
                continue;
            }
            let x0 = pad_x as usize + c * cw;
            let y0 = pad_y as usize + r * ch;
            if x0 >= ww || y0 >= wh {
                continue;
            }
            let span = if cell.is_wide() && c + 1 < snap.cols { 2 } else { 1 };
            let px_w = (cw * span).min(ww - x0);
            let px_h = ch.min(wh - y0);

            let style = snap.style(cell);
            let (fg, bg, _) = palette.resolve_cell_colors(style, snap.reverse_video);
            let selected = selection.map_or(false, |s| {
                s.contains(r, c) || (span == 2 && s.contains(r, c + 1))
            });
            let is_cursor = snap.cursor.visible
                && snap.cursor.row == r
                && (snap.cursor.col == c || (span == 2 && snap.cursor.col == c + 1));
            let block_cur = is_cursor && snap.cursor.shape == CursorShape::Block;

            let (eff_fg, eff_bg) = if block_cur {
                (palette.default_bg, palette.cursor)
            } else if selected {
                (fg, palette.selection_bg)
            } else {
                (fg, bg)
            };

            // Fill cell background
            for dy in 0..px_h {
                for dx in 0..px_w {
                    let i = ((y0 + dy) * ww + x0 + dx) * 4;
                    out[i..i + 4].copy_from_slice(&eff_bg);
                }
            }

            let hidden = style.flags.contains(StyleFlags::HIDDEN);
            // Style face mask (bit0=bold, bit1=italic)
            let sm = (if style.flags.contains(StyleFlags::BOLD) { 1 } else { 0 })
                | (if style.flags.contains(StyleFlags::ITALIC) { 2 } else { 0 });

            let entry = if hidden { None } else if let Some(gs) = snap.grapheme(cell) {
                Some(atlas.get_or_insert_grapheme(font, gs, sm, span as u8))
            } else if let Some(ch_v) = cell.inline_char() {
                if ch_v == ' ' {
                    None
                } else {
                    Some(atlas.get_or_insert_char(font, ch_v, sm, span as u8))
                }
            } else {
                None
            };

            if let Some(e) = entry {
                if e.w > 0 && e.h > 0 {
                    let gx0 = x0 as i32 + e.bearing_x as i32;
                    let gy0 = y0 as i32 + ascent - e.bearing_y as i32;
                    for gy in 0..(e.h as usize) {
                        let py = gy0 + gy as i32;
                        if py < y0 as i32 || py >= (y0 + px_h) as i32 {
                            continue;
                        }
                        for gx in 0..(e.w as usize) {
                            let px = gx0 + gx as i32;
                            if px < x0 as i32 || px >= (x0 + px_w) as i32 {
                                continue;
                            }
                            let di = (py as usize * ww + px as usize) * 4;
                            if e.is_color {
                                let si = (((e.y as usize + gy) * atlas.color_w as usize)
                                    + e.x as usize
                                    + gx)
                                    * 4;
                                let a = atlas.color_pixels[si + 3] as f32 / 255.0;
                                for ch_i in 0..3 {
                                    let s_v = atlas.color_pixels[si + ch_i] as f32;
                                    let d_v = out[di + ch_i] as f32;
                                    out[di + ch_i] = (d_v * (1.0 - a) + s_v * a).round() as u8;
                                }
                            } else {
                                let si = (e.y as usize + gy) * atlas.mono_w as usize + e.x as usize + gx;
                                let a = atlas.mono_pixels[si] as f32 / 255.0;
                                for ch_i in 0..3 {
                                    let s_v = eff_fg[ch_i] as f32;
                                    let d_v = out[di + ch_i] as f32;
                                    out[di + ch_i] = (d_v * (1.0 - a) + s_v * a).round() as u8;
                                }
                            }
                        }
                    }
                }
            }

            if !hidden {
                let ul_col = if style.underline_color.is_default() {
                    eff_fg
                } else {
                    palette.resolve_color(style.underline_color, eff_fg)
                };
                let uy = (ascent.max(0) as usize + ul_pos).min(px_h - 1);
                for dx in 0..px_w {
                    let paint_col = |out: &mut [u8], line: usize, col: &[u8; 4]| {
                        if line < px_h {
                            let di = ((y0 + line) * ww + x0 + dx) * 4;
                            out[di..di + 4].copy_from_slice(col);
                        }
                    };
                    match style.flags.underline_style() {
                        UnderlineStyle::Single => paint_col(&mut out, uy, &ul_col),
                        UnderlineStyle::Double => { paint_col(&mut out, uy, &ul_col); paint_col(&mut out, uy.saturating_sub(2), &ul_col); }
                        UnderlineStyle::Curly => paint_col(&mut out, uy.saturating_add_signed((dx as f64 * 1.1).sin().round() as isize), &ul_col),
                        UnderlineStyle::Dotted if dx % 2 == 0 => paint_col(&mut out, uy, &ul_col),
                        UnderlineStyle::Dashed if dx % 6 < 4 => paint_col(&mut out, uy, &ul_col),
                        _ => (),
                    }
                    if style.flags.contains(StyleFlags::STRIKETHROUGH) { paint_col(&mut out, px_h / 2, &eff_fg); }
                    if style.flags.contains(StyleFlags::OVERLINE) { paint_col(&mut out, 0, &eff_fg); }
                }
            }
            if is_cursor && !block_cur {
                match snap.cursor.shape {
                    CursorShape::Underline => {
                        for dy in px_h.saturating_sub(2)..px_h {
                            for dx in 0..px_w {
                                let di = ((y0 + dy) * ww + x0 + dx) * 4;
                                out[di..di + 4].copy_from_slice(&palette.cursor);
                            }
                        }
                    }
                    CursorShape::Bar => {
                        for dy in 0..px_h {
                            for dx in 0..2.min(px_w) {
                                let di = ((y0 + dy) * ww + x0 + dx) * 4;
                                out[di..di + 4].copy_from_slice(&palette.cursor);
                            }
                        }
                    }
                    CursorShape::Block => {}
                }
            }
        }
    }
    out
}
