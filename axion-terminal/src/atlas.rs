use bytemuck::{Pod, Zeroable};
use rustc_hash::FxHashMap;

use crate::font::{FontEngine, RasterizedGlyph};

/// 16-byte GPU glyph metadata entry shared directly by `GlyphAtlas` and `GlesDirectRenderer`!
/// Index 0 is strictly empty/space.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Pod, Zeroable)]
pub struct GpuGlyphMeta {
    /// atlas x (u16) | atlas y (u16) << 16
    pub xy: u32,
    /// atlas w (u16) | atlas h (u16) << 16
    pub wh: u32,
    /// bearing_x (i16) | bearing_y (i16) << 16
    pub bearing_xy: u32,
    /// 0 = mono R8, 1 = color RGBA8
    pub is_color: u32,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct AtlasEntry {
    pub meta_id: u32,
    pub x: u16,
    pub y: u16,
    pub w: u16,
    pub h: u16,
    pub bearing_x: i16,
    pub bearing_y: i16,
    pub is_color: bool,
    pub valid: bool,
}

#[derive(Clone, Copy, Debug)]
pub struct DirtyRect {
    pub x: u32,
    pub y: u32,
    pub w: u32,
    pub h: u32,
    pub is_color: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum GlyphKey {
    Char(u32, u8, u8),       // (cp, style_mask, cols)
    Grapheme(String, u8, u8), // (cluster, style_mask, cols)
}

/// Unified shelf-packed Glyph Atlas with:
/// - Flat O(1) `[AtlasEntry; 128]` lookup table for ASCII across 4 style faces (0 hashing on hot path!)
/// - Integrated `gpu_metas: Vec<GpuGlyphMeta>` so GPU renderers need ZERO secondary hash maps!
/// - Monotonic `generation` counter incremented on every clear/eviction so GPU/SHM caches
///   never retain stale glyph IDs after atlas overflow!
pub struct GlyphAtlas {
    pub mono_w: u32,
    pub mono_h: u32,
    pub mono_pixels: Vec<u8>,
    mono_pen_x: u32,
    mono_pen_y: u32,
    mono_row_h: u32,

    pub color_w: u32,
    pub color_h: u32,
    pub color_pixels: Vec<u8>,
    color_pen_x: u32,
    color_pen_y: u32,
    color_row_h: u32,

    ascii_cache: [[AtlasEntry; 128]; 4],
    unicode_cache: FxHashMap<GlyphKey, AtlasEntry>,

    pub gpu_metas: Vec<GpuGlyphMeta>,
    pub meta_dirty_from: usize,
    pub pending_uploads: Vec<DirtyRect>,
    pub full_reupload_mono: bool,
    pub full_reupload_color: bool,
    pub generation: u64,
    exhausted_color: bool,
    pub evictions: u64,
    pub rasterize_count: u64,
}

fn next_generation() -> u64 {
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(1);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

impl GlyphAtlas {
    pub(crate) fn grow_exhausted(&mut self, gl_limit: u32) -> Result<(), String> {
        let (w,h,pixels,bpp) = if self.exhausted_color {
            (&mut self.color_w,&mut self.color_h,&mut self.color_pixels,4usize)
        } else {
            (&mut self.mono_w,&mut self.mono_h,&mut self.mono_pixels,1usize)
        };
        let n = w.saturating_mul(2).min(gl_limit).min(4096);
        if n <= *w { return Err("visible glyphs exceed atlas capacity".into()); }
        pixels.resize(n as usize * n as usize * bpp,0);
        *w = n;
        *h = n;
        Ok(())
    }

    pub fn new(mono_size: u32, color_size: u32) -> Self {
        Self {
            mono_w: mono_size,
            mono_h: mono_size,
            mono_pixels: vec![0u8; (mono_size * mono_size) as usize],
            mono_pen_x: 1,
            mono_pen_y: 1,
            mono_row_h: 0,
            color_w: color_size,
            color_h: color_size,
            color_pixels: vec![0u8; (color_size * color_size * 4) as usize],
            color_pen_x: 1,
            color_pen_y: 1,
            color_row_h: 0,
            ascii_cache: [[AtlasEntry::default(); 128]; 4],
            unicode_cache: FxHashMap::default(),
            gpu_metas: vec![GpuGlyphMeta::default()], // 0 = empty/space
            meta_dirty_from: 0,
            pending_uploads: Vec::with_capacity(64),
            full_reupload_mono: true,
            full_reupload_color: true,
            exhausted_color: false,
            generation: next_generation(),
            evictions: 0,
            rasterize_count: 0,
        }
    }

    pub fn clear(&mut self) {
        self.mono_pixels.fill(0);
        self.mono_pen_x = 1;
        self.mono_pen_y = 1;
        self.mono_row_h = 0;
        self.color_pixels.fill(0);
        self.color_pen_x = 1;
        self.color_pen_y = 1;
        self.color_row_h = 0;
        self.ascii_cache = [[AtlasEntry::default(); 128]; 4];
        self.unicode_cache.clear();
        self.gpu_metas.truncate(1);
        self.meta_dirty_from = 0;
        self.pending_uploads.clear();
        self.full_reupload_mono = true;
        self.full_reupload_color = true;
        self.generation = next_generation();
    }

    #[inline(always)]
    pub fn get_or_insert_char(
        &mut self,
        font: &mut FontEngine,
        ch: char,
        style_mask: u8,
        cols: u8,
    ) -> AtlasEntry {
        let cp = ch as u32;
        let sm = (style_mask & 3) as usize;
        if cp < 128 && cols == 1 {
            let e = self.ascii_cache[sm][cp as usize];
            if e.valid {
                return e;
            }
            let glyph = font.rasterize_char(ch, sm as u8, 1);
            let entry = self.insert_glyph(&glyph);
            self.ascii_cache[sm][cp as usize] = entry;
            return entry;
        }
        let key = GlyphKey::Char(cp, sm as u8, cols);
        if let Some(&e) = self.unicode_cache.get(&key) {
            return e;
        }
        let glyph = font.rasterize_char(ch, sm as u8, cols as i32);
        let entry = self.insert_glyph(&glyph);
        self.unicode_cache.insert(key, entry);
        entry
    }

    pub fn get_or_insert_grapheme(
        &mut self,
        font: &mut FontEngine,
        cluster: &str,
        style_mask: u8,
        cols: u8,
    ) -> AtlasEntry {
        let sm = style_mask & 3;
        let key = GlyphKey::Grapheme(cluster.to_owned(), sm, cols);
        if let Some(&e) = self.unicode_cache.get(&key) {
            return e;
        }
        let glyph = font.rasterize_grapheme(cluster, sm, cols as i32);
        let entry = self.insert_glyph(&glyph);
        self.unicode_cache.insert(key, entry);
        entry
    }

    fn insert_glyph(&mut self, g: &RasterizedGlyph) -> AtlasEntry {
        self.rasterize_count += 1;
        if g.width == 0 || g.height == 0 {
            return AtlasEntry {
                meta_id: 0,
                x: 0,
                y: 0,
                w: 0,
                h: 0,
                bearing_x: g.bearing_x as i16,
                bearing_y: g.bearing_y as i16,
                is_color: g.is_color,
                valid: true,
            };
        }
        let pad = 1u32;
        let (ax, ay) = if g.is_color {
            if self.color_pen_x + g.width + pad > self.color_w {
                self.color_pen_x = 1;
                self.color_pen_y += self.color_row_h + pad;
                self.color_row_h = 0;
            }
            if self.color_pen_y + g.height + pad > self.color_h {
                // Evict cleanly and bump generation so GPU cell grid triggers full_dirty rebuild!
                self.exhausted_color = g.is_color;
                self.evictions += 1;
                self.clear();
            }
            let x = self.color_pen_x;
            let y = self.color_pen_y;
            let cw = g.width.min(self.color_w.saturating_sub(x));
            let ch = g.height.min(self.color_h.saturating_sub(y));
            for row in 0..ch {
                let src = (row * g.width * 4) as usize;
                let dst = (((y + row) * self.color_w + x) * 4) as usize;
                self.color_pixels[dst..dst + (cw * 4) as usize]
                    .copy_from_slice(&g.data[src..src + (cw * 4) as usize]);
            }
            self.color_pen_x += cw + pad;
            self.color_row_h = self.color_row_h.max(ch);
            self.pending_uploads.push(DirtyRect {
                x,
                y,
                w: cw,
                h: ch,
                is_color: true,
            });
            (x, y)
        } else {
            if self.mono_pen_x + g.width + pad > self.mono_w {
                self.mono_pen_x = 1;
                self.mono_pen_y += self.mono_row_h + pad;
                self.mono_row_h = 0;
            }
            if self.mono_pen_y + g.height + pad > self.mono_h {
                self.exhausted_color = g.is_color;
                self.evictions += 1;
                self.clear();
            }
            let x = self.mono_pen_x;
            let y = self.mono_pen_y;
            let gw = g.width.min(self.mono_w.saturating_sub(x));
            let gh = g.height.min(self.mono_h.saturating_sub(y));
            for row in 0..gh {
                let src = (row * g.width) as usize;
                let dst = ((y + row) * self.mono_w + x) as usize;
                self.mono_pixels[dst..dst + gw as usize]
                    .copy_from_slice(&g.data[src..src + gw as usize]);
            }
            self.mono_pen_x += gw + pad;
            self.mono_row_h = self.mono_row_h.max(gh);
            self.pending_uploads.push(DirtyRect {
                x,
                y,
                w: gw,
                h: gh,
                is_color: false,
            });
            (x, y)
        };

        // Guard 24-bit compact GPU glyph ID limit (16,777,215 entries — unreachable before atlas eviction)
        if self.gpu_metas.len() >= 0x00FF_FFFE {
            self.evictions += 1;
            self.clear();
            return self.insert_glyph(g);
        }

        let rect = self.pending_uploads.last().unwrap();
        let (width, height) = (rect.w, rect.h);
        let meta_id = self.gpu_metas.len() as u32;
        self.gpu_metas.push(GpuGlyphMeta {
            xy: (ax & 0xFFFF) | ((ay & 0xFFFF) << 16),
            wh: width | (height << 16),
            bearing_xy: ((g.bearing_x as i16 as u16) as u32)
                | (((g.bearing_y as i16 as u16) as u32) << 16),
            is_color: if g.is_color { 1 } else { 0 },
        });
        AtlasEntry {
            meta_id,
            x: ax as u16,
            y: ay as u16,
            w: width as u16,
            h: height as u16,
            bearing_x: g.bearing_x as i16,
            bearing_y: g.bearing_y as i16,
            is_color: g.is_color,
            valid: true,
        }
    }

    pub fn take_dirty_uploads(&mut self) -> Vec<DirtyRect> {
        std::mem::take(&mut self.pending_uploads)
    }
}
