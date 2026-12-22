use std::ffi::{CStr, CString};
use std::fs;
use std::os::raw::{c_char, c_double, c_int};
use std::path::Path;
use std::ptr;

use crate::config::{cache_dir_path, FontConfig};

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct AxGlyphBitmapRaw {
    pub width: c_int,
    pub height: c_int,
    pub bearing_x: c_int,
    pub bearing_y: c_int,
    pub advance_x: c_int,
    pub pitch: c_int,
    pub is_color: c_int,
    pub coverage_bits: c_int,
    pub pixels: *const u8,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FontMetrics {
    pub cell_w: c_int,
    pub cell_h: c_int,
    pub ascent: c_int,
    pub descent: c_int,
    pub underline_pos: c_int,
    pub underline_thickness: c_int,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct ShapedGlyph {
    gid: u32,
    xoff: i32,
    yoff: i32,
    xadv: i32,
}

#[repr(C)]
struct AxFontEngineRaw {
    _private: [u8; 0],
}

extern "C" {
    fn ax_font_create(
        primary_family: *const c_char,
        direct_regular_path: *const c_char,
        direct_bold_path: *const c_char,
        direct_italic_path: *const c_char,
        point_size: c_double,
        dpi: c_double,
        enable_ligatures: c_int,
        async_fallbacks: c_int,
    ) -> *mut AxFontEngineRaw;
    fn ax_font_resolved_primary_path(eng: *const AxFontEngineRaw) -> *const c_char;
    fn ax_font_metrics(eng: *const AxFontEngineRaw, out: *mut FontMetrics);
    fn ax_font_resize(eng: *mut AxFontEngineRaw, point_size: c_double, dpi: c_double) -> c_int;
    fn ax_font_rasterize_cp(
        eng: *mut AxFontEngineRaw,
        cp: u32,
        style_mask: c_int,
        target_cols: c_int,
        out: *mut AxGlyphBitmapRaw,
    ) -> c_int;
    fn ax_font_shape_cluster(
        eng: *mut AxFontEngineRaw,
        utf8: *const c_char,
        len: c_int,
        first_cp: u32,
        style_mask: c_int,
        out: *mut ShapedGlyph,
        max_glyphs: c_int,
        out_face_idx: *mut c_int,
    ) -> c_int;
    fn ax_font_rasterize_gid(
        eng: *mut AxFontEngineRaw,
        face_idx: c_int,
        gid: u32,
        target_cols: c_int,
        out: *mut AxGlyphBitmapRaw,
    ) -> c_int;
    fn ax_font_destroy(eng: *mut AxFontEngineRaw);
}

#[derive(Clone, Debug, Default)]
pub struct RasterizedGlyph {
    pub width: u32,
    pub height: u32,
    pub bearing_x: i32,
    pub bearing_y: i32,
    pub advance_x: i32,
    pub is_color: bool,
    pub data: Vec<u8>,
}

pub struct FontEngine {
    raw: *mut AxFontEngineRaw,
    pub metrics: FontMetrics,
    pub base_point_size: f64,
    pub current_point_size: f64,
    pub current_dpi: f64,
}

impl Drop for FontEngine {
    fn drop(&mut self) {
        if !self.raw.is_null() {
            unsafe { ax_font_destroy(self.raw) };
        }
    }
}

fn known_direct_paths(family: &str) -> (Option<String>, Option<String>, Option<String>) {
    // 1. Check user disk micro-cache first (~/.cache/axion/font-path.txt)
    if let Some(cdir) = cache_dir_path() {
        let p = cdir.join("font-path.txt");
        if let Ok(txt) = fs::read_to_string(&p) {
            for line in txt.lines() {
                if let Some((fam, path)) = line.split_once('\t') {
                    if fam == family && Path::new(path).exists() {
                        let bold = derive_variant_path(path, "Bold");
                        let italic = derive_variant_path(path, "Italic");
                        return (Some(path.to_string()), bold, italic);
                    }
                }
            }
        }
    }
    // 2. Well-known Arch Linux fast path for JetBrains Mono (avoids 10–224 ms Fontconfig!)
    if family.eq_ignore_ascii_case("JetBrains Mono") {
        let reg = "/usr/share/fonts/TTF/JetBrainsMono-Regular.ttf";
        if Path::new(reg).exists() {
            return (
                Some(reg.into()),
                derive_variant_path(reg, "Bold"),
                derive_variant_path(reg, "Italic"),
            );
        }
    }
    (None, None, None)
}

fn derive_variant_path(regular_path: &str, variant: &str) -> Option<String> {
    if regular_path.contains("-Regular.") {
        let cand = regular_path.replace("-Regular.", &format!("-{variant}."));
        if Path::new(&cand).exists() {
            return Some(cand);
        }
    }
    None
}

fn save_cached_font_path(family: &str, path: &str) {
    if path.is_empty() || !Path::new(path).exists() {
        return;
    }
    if let Some(cdir) = cache_dir_path() {
        let _ = fs::create_dir_all(&cdir);
        let p = cdir.join("font-path.txt");
        let _ = fs::write(p, format!("{family}\t{path}\n"));
    }
}

/// The allocation must be live until this copy completes. The next FreeType
/// load may overwrite the glyph slot or the C downsampling scratch buffer.
unsafe fn copy_bitmap(raw: &AxGlyphBitmapRaw) -> Option<RasterizedGlyph> {
    let w = usize::try_from(raw.width).ok()?;
    let h = usize::try_from(raw.height).ok()?;
    let mut glyph = RasterizedGlyph {
        width: w as u32,
        height: h as u32,
        bearing_x: raw.bearing_x,
        bearing_y: raw.bearing_y,
        advance_x: raw.advance_x,
        is_color: raw.is_color == 1,
        data: Vec::new(),
    };
    if w == 0 || h == 0 {
        return Some(glyph);
    }
    let bits = match (raw.is_color, raw.coverage_bits) {
        (0, n @ (1 | 2 | 4 | 8)) => n as usize,
        (1, _) => 32,
        _ => return None,
    };
    let pitch = raw.pitch.unsigned_abs() as usize;
    let row_bytes = w.checked_mul(bits)?.div_ceil(8);
    if raw.pixels.is_null() || pitch < row_bytes || pitch.checked_mul(h)? > isize::MAX as usize {
        return None;
    }
    let dst_width = w.checked_mul(if glyph.is_color { 4 } else { 1 })?;
    glyph
        .data
        .try_reserve_exact(dst_width.checked_mul(h)?)
        .ok()?;
    for y in 0..h {
        // Like FT_Bitmap_Convert, start at the last physical row for upward flow.
        let row = if raw.pitch < 0 { h - 1 - y } else { y };
        // SAFETY: FreeType owns rows * abs(pitch) bytes, and the checked row
        // width excludes any uninitialized padding.
        let src = unsafe { std::slice::from_raw_parts(raw.pixels.add(row * pitch), row_bytes) };
        match bits {
            32 => {
                for bgra in src.chunks_exact(4) {
                    // FreeType premultiplies BGRA. Both renderers expect straight RGBA.
                    let a = u16::from(bgra[3]);
                    let straight = |c: u8| {
                        if a == 0 {
                            0
                        } else {
                            ((u16::from(c) * 255 + a / 2) / a).min(255) as u8
                        }
                    };
                    glyph.data.extend_from_slice(&[
                        straight(bgra[2]),
                        straight(bgra[1]),
                        straight(bgra[0]),
                        bgra[3],
                    ]);
                }
            }
            8 => glyph.data.extend_from_slice(src),
            _ => {
                let max = (1u8 << bits) - 1;
                for x in 0..w {
                    let bit = x * bits;
                    let level = (src[bit / 8] >> (8 - bits - bit % 8)) & max;
                    glyph.data.push(level * (255 / max));
                }
            }
        }
    }
    Some(glyph)
}

impl FontEngine {
    pub fn new(cfg: &FontConfig) -> Result<Self, String> {
        let (auto_reg, auto_bold, auto_ital) = known_direct_paths(&cfg.family);
        let reg_path = cfg.regular_path.clone().or(auto_reg);
        let bold_path = cfg.bold_path.clone().or(auto_bold);
        let ital_path = cfg.italic_path.clone().or(auto_ital);

        let c_fam = CString::new(cfg.family.as_str()).map_err(|_| "invalid font family")?;
        let c_reg = reg_path.as_deref().and_then(|s| CString::new(s).ok());
        let c_bold = bold_path.as_deref().and_then(|s| CString::new(s).ok());
        let c_ital = ital_path.as_deref().and_then(|s| CString::new(s).ok());

        let raw = unsafe {
            ax_font_create(
                c_fam.as_ptr(),
                c_reg.as_ref().map_or(ptr::null(), |s| s.as_ptr()),
                c_bold.as_ref().map_or(ptr::null(), |s| s.as_ptr()),
                c_ital.as_ref().map_or(ptr::null(), |s| s.as_ptr()),
                cfg.size,
                cfg.dpi,
                if cfg.ligatures { 1 } else { 0 },
                if cfg.async_fallbacks { 1 } else { 0 },
            )
        };
        if raw.is_null() {
            return Err("Failed to initialize FreeType font engine".into());
        }
        let mut metrics = FontMetrics::default();
        unsafe { ax_font_metrics(raw, &mut metrics) };

        if reg_path.is_none() {
            let resolved = unsafe {
                let p = ax_font_resolved_primary_path(raw);
                if p.is_null() {
                    ""
                } else {
                    CStr::from_ptr(p).to_str().unwrap_or("")
                }
            };
            save_cached_font_path(&cfg.family, resolved);
        }

        Ok(Self {
            raw,
            metrics,
            base_point_size: cfg.size,
            current_point_size: cfg.size,
            current_dpi: cfg.dpi,
        })
    }

    pub fn set_size_and_dpi(&mut self, point_size: f64, dpi: f64) -> bool {
        if !point_size.is_finite() || !dpi.is_finite() {
            return false;
        }
        let clamped_pt = point_size.clamp(6.0, 48.0);
        let clamped_dpi = dpi.clamp(48.0, 384.0);
        if (clamped_pt - self.current_point_size).abs() < 0.05
            && (clamped_dpi - self.current_dpi).abs() < 0.5
        {
            return false;
        }
        self.current_point_size = clamped_pt;
        self.current_dpi = clamped_dpi;
        unsafe {
            ax_font_resize(self.raw, clamped_pt, clamped_dpi);
            ax_font_metrics(self.raw, &mut self.metrics);
        }
        true
    }

    pub fn rasterize_char(
        &mut self,
        ch: char,
        style_mask: u8,
        target_cols: i32,
    ) -> RasterizedGlyph {
        let target_cols = target_cols.clamp(1, 2);
        let mut raw = AxGlyphBitmapRaw::default();
        let rc = unsafe {
            ax_font_rasterize_cp(
                self.raw,
                ch as u32,
                style_mask as c_int,
                target_cols,
                &mut raw,
            )
        };
        if rc == 0 {
            if let Some(glyph) = unsafe { copy_bitmap(&raw) } {
                return glyph;
            }
        }
        RasterizedGlyph {
            advance_x: self.metrics.cell_w.saturating_mul(target_cols),
            ..Default::default()
        }
    }

    fn shape<'a>(
        &mut self,
        cluster: &str,
        first: char,
        style_mask: u8,
        stack: &'a mut [ShapedGlyph],
        overflow: &'a mut Vec<ShapedGlyph>,
    ) -> Option<(i32, &'a [ShapedGlyph])> {
        let len = c_int::try_from(cluster.len()).ok()?;
        let mut face = 0;
        let mut fill = |out: &mut [ShapedGlyph]| unsafe {
            ax_font_shape_cluster(
                self.raw,
                cluster.as_ptr().cast(),
                len,
                first as u32,
                style_mask.into(),
                out.as_mut_ptr(),
                out.len() as c_int,
                &mut face,
            )
        };
        let n = usize::try_from(fill(stack)).ok()?;
        let result = if n > stack.len() {
            overflow.try_reserve_exact(n).ok()?;
            overflow.resize(n, ShapedGlyph::default());
            if fill(overflow) != n as c_int {
                return None;
            }
            &overflow[..]
        } else {
            &stack[..n]
        };
        Some((face, result))
    }

    /// Rasterize multi-codepoint grapheme cluster (`e\u{0301}`, ZWJ emoji, etc.) using
    /// on-demand HarfBuzz shaping with proper combining-mark anchor positioning (no negative-x clipping!).
    pub fn rasterize_grapheme(
        &mut self,
        cluster: &str,
        style_mask: u8,
        target_cols: i32,
    ) -> RasterizedGlyph {
        let target_cols = target_cols.clamp(1, 2);
        let mut chars = cluster.chars();
        let Some(first) = chars.next() else {
            return self.rasterize_char(' ', style_mask, target_cols);
        };
        if chars.next().is_none() {
            return self.rasterize_char(first, style_mask, target_cols);
        }

        let cell_w = self.metrics.cell_w.saturating_mul(target_cols).max(1) as usize;
        let cell_h = self.metrics.cell_h.max(1) as usize;
        let ascent = self.metrics.ascent;

        let mut stack = [ShapedGlyph::default(); 12];
        let mut overflow = Vec::new();
        if let Some((face, glyphs)) =
            self.shape(cluster, first, style_mask, &mut stack, &mut overflow)
        {
            let mut canvas = Vec::new();
            let mut color = false;
            let mut pen_x = 0i64;
            let total_advance: i64 = glyphs.iter().map(|g| i64::from(g.xadv)).sum();
            for item in glyphs {
                let x = pen_x + i64::from(item.xoff);
                pen_x += i64::from(item.xadv);
                if item.gid == 0 {
                    continue;
                }
                let mut raw = AxGlyphBitmapRaw::default();
                if unsafe { ax_font_rasterize_gid(self.raw, face, item.gid, target_cols, &mut raw) }
                    != 0
                {
                    continue;
                }
                let Some(g) = (unsafe { copy_bitmap(&raw) }) else {
                    continue;
                };
                if glyphs.len() == 1 {
                    return g;
                }
                if g.data.is_empty() {
                    continue;
                }
                if canvas.is_empty() {
                    canvas.resize(cell_w * cell_h, 0);
                }
                // Color strikes often use advances at their native bitmap size.
                // Fit every advancing component into its share of the cell.
                let scaled = g.is_color && total_advance > cell_w as i64;
                let scale = if scaled {
                    cell_w as f64 / total_advance as f64
                } else {
                    1.0
                };
                let ox = ((x as f64 * scale).round() as i32).saturating_add(g.bearing_x);
                let oy = ascent.saturating_sub(g.bearing_y).saturating_sub(item.yoff);
                let width = if scaled && item.xadv > 0 {
                    g.width
                        .min(((item.xadv as f64 * scale).round() as u32).max(1))
                } else {
                    g.width
                };
                composite(
                    &mut canvas,
                    &mut color,
                    (cell_w, cell_h),
                    &g,
                    (ox, oy),
                    width,
                );
            }
            if !canvas.is_empty() {
                return RasterizedGlyph {
                    width: cell_w as u32,
                    height: cell_h as u32,
                    bearing_x: 0,
                    bearing_y: ascent,
                    advance_x: cell_w as i32,
                    is_color: color,
                    data: canvas,
                };
            }
        }

        // Fallback manual compositing: base + combining marks centered over base
        let mut canvas = vec![0u8; cell_w * cell_h];
        let mut color = false;
        for (i, ch) in cluster.chars().enumerate() {
            let g = self.rasterize_char(ch, style_mask, target_cols);
            let ox = if i > 0 && g.bearing_x < 0 {
                (cell_w as i32 + g.bearing_x).max(0)
            } else {
                g.bearing_x
            };
            let oy = ascent.saturating_sub(g.bearing_y);
            composite(
                &mut canvas,
                &mut color,
                (cell_w, cell_h),
                &g,
                (ox, oy),
                g.width,
            );
        }
        RasterizedGlyph {
            width: cell_w as u32,
            height: cell_h as u32,
            bearing_x: 0,
            bearing_y: ascent,
            advance_x: cell_w as i32,
            is_color: color,
            data: canvas,
        }
    }
}

fn composite(
    canvas: &mut Vec<u8>,
    color: &mut bool,
    (cw, ch): (usize, usize),
    g: &RasterizedGlyph,
    (ox, oy): (i32, i32),
    width: u32,
) {
    if g.is_color && !*color {
        *canvas = canvas.iter().flat_map(|&a| [255, 255, 255, a]).collect();
        *color = true;
    }
    if *color {
        blit_color(canvas, cw, ch, g, ox, oy, width);
    } else {
        blit_mono_clamped(canvas, cw, ch, g, ox, oy);
    }
}

// Composite straight RGBA using source-over. A mixed run cannot carry an
// independent text color in the atlas, so use white for its coverage layers.
fn blit_color(
    canvas: &mut [u8],
    cw: usize,
    ch: usize,
    g: &RasterizedGlyph,
    ox: i32,
    oy: i32,
    width: u32,
) {
    for y in 0..g.height {
        let dy = i64::from(oy) + i64::from(y);
        if !(0..ch as i64).contains(&dy) {
            continue;
        }
        for x in 0..width {
            let dx = i64::from(ox) + i64::from(x);
            if !(0..cw as i64).contains(&dx) {
                continue;
            }
            let sx = x as usize * g.width as usize / width as usize;
            let i = y as usize * g.width as usize + sx;
            let src: [u8; 4] = if g.is_color {
                g.data[i * 4..i * 4 + 4].try_into().unwrap()
            } else {
                [255, 255, 255, g.data[i]]
            };
            let j = (dy as usize * cw + dx as usize) * 4;
            let dst = &mut canvas[j..j + 4];
            let a = u32::from(src[3]) * 255;
            let b = u32::from(dst[3]) * (255 - u32::from(src[3]));
            if a + b > 0 {
                for c in 0..3 {
                    dst[c] = ((u32::from(src[c]) * a + u32::from(dst[c]) * b + (a + b) / 2)
                        / (a + b)) as u8;
                }
            }
            dst[3] = ((a + b + 127) / 255) as u8;
        }
    }
}

fn blit_mono_clamped(
    canvas: &mut [u8],
    cw: usize,
    ch: usize,
    g: &RasterizedGlyph,
    ox: i32,
    oy: i32,
) {
    for y in 0..(g.height as usize) {
        let dy = oy.saturating_add(y as i32);
        if dy < 0 || dy >= ch as i32 {
            continue;
        }
        for x in 0..(g.width as usize) {
            let dx = ox.saturating_add(x as i32);
            if dx < 0 || dx >= cw as i32 {
                continue;
            }
            let a = g.data[y * g.width as usize + x];
            let slot = &mut canvas[dy as usize * cw + dx as usize];
            *slot = (*slot).max(a);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn coverage_respects_packed_bits_padding_and_bottom_up_rows() {
        for (bits, pixels, expected) in [
            (
                1,
                [0x40, 0xee, 0xb0, 0xff],
                [255, 0, 255, 255, 0, 255, 0, 0],
            ),
            (
                2,
                [0xe4, 0xee, 0x1b, 0xff],
                [0, 85, 170, 255, 255, 170, 85, 0],
            ),
            (
                4,
                [0x89, 0xab, 0x01, 0x23],
                [0, 17, 34, 51, 136, 153, 170, 187],
            ),
        ] {
            let raw = AxGlyphBitmapRaw {
                width: 4,
                height: 2,
                pitch: -2,
                coverage_bits: bits,
                pixels: pixels.as_ptr(),
                ..Default::default()
            };
            assert_eq!(unsafe { copy_bitmap(&raw) }.unwrap().data, expected);
        }
    }

    #[test]
    fn rejects_invalid_formats_and_short_rows_before_reading() {
        let pixels = [0u8; 8];
        let mut raw = AxGlyphBitmapRaw {
            width: 4,
            height: 1,
            pitch: 3,
            coverage_bits: 8,
            pixels: pixels.as_ptr(),
            ..Default::default()
        };
        assert!(unsafe { copy_bitmap(&raw) }.is_none());
        raw.pitch = 4;
        raw.coverage_bits = 3;
        assert!(unsafe { copy_bitmap(&raw) }.is_none());
        raw.is_color = 1;
        assert!(unsafe { copy_bitmap(&raw) }.is_none());
        raw.width = 1;
        raw.pixels = ptr::null();
        assert!(unsafe { copy_bitmap(&raw) }.is_none());
        raw.height = 0;
        assert!(unsafe { copy_bitmap(&raw) }.unwrap().data.is_empty());
    }

    #[test]
    fn bottom_up_premultiplied_bgra_is_converted_once_and_layers_compose() {
        let pixels = [255, 0, 0, 255, 0, 0, 128, 128];
        let raw = AxGlyphBitmapRaw {
            width: 1,
            height: 2,
            pitch: -4,
            is_color: 1,
            pixels: pixels.as_ptr(),
            ..Default::default()
        };
        let g = unsafe { copy_bitmap(&raw) }.unwrap();
        assert_eq!(g.data, [255, 0, 0, 128, 0, 0, 255, 255]);
        let mut canvas = [0; 8];
        blit_color(&mut canvas, 1, 2, &g, 0, 0, 1);
        blit_color(&mut canvas, 1, 2, &g, 0, 1, 1);
        assert_eq!(canvas, [255, 0, 0, 128, 128, 0, 127, 255]);
    }

    #[test]
    fn harfbuzz_output_can_exceed_stack_capacity() {
        let mut font = FontEngine::new(&FontConfig::default()).unwrap();
        let mut stack = [ShapedGlyph::default(); 12];
        let mut overflow = Vec::new();
        let text = "M".repeat(25);
        let (_, glyphs) = font
            .shape(&text, 'M', 0, &mut stack, &mut overflow)
            .unwrap();
        assert_eq!(glyphs.len(), 25);
        assert!(glyphs.iter().all(|g| g.gid != 0));
    }

    #[test]
    fn resize_during_async_fontconfig_then_drop() {
        for drain in [false, true] {
            let mut font = FontEngine::new(&FontConfig {
                async_fallbacks: true,
                ..Default::default()
            })
            .unwrap();
            for dpi in [120., 144., 96.].into_iter().cycle().take(48) {
                assert!(font.set_size_and_dpi(12., dpi));
            }
            if drain {
                let _ = font.rasterize_char('中', 0, 2);
            }
            assert!(font.metrics.cell_w > 0 && font.metrics.cell_h > 0);
        }
    }
}
