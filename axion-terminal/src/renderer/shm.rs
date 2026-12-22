use std::sync::{Arc, atomic::{AtomicBool, Ordering}};
use std::os::fd::{AsFd, FromRawFd, OwnedFd};

use axion_engine::{CursorShape, CursorSnapshot, StyleFlags, UnderlineStyle};
use memmap2::MmapMut;
use wayland_client::protocol::{wl_buffer, wl_shm, wl_shm_pool};

use crate::renderer::{FrameRenderStats, RenderFrameParams};
use crate::selection::Selection;
use crate::telemetry::{bgra_to_rgba, now_ns};
use crate::wayland::WaylandWindow;

struct ShmSlot {
    busy: Arc<AtomicBool>,
    initialized: bool,
    _fd: OwnedFd,
    mmap: MmapMut,
    pool: wl_shm_pool::WlShmPool,
    buffer: wl_buffer::WlBuffer,
    width: u32,
    height: u32,
    _stride: u32,
}

impl Drop for ShmSlot {
    fn drop(&mut self) {
        self.buffer.destroy();
        self.pool.destroy();
    }
}

impl ShmSlot {
    fn new(win: &WaylandWindow, width: u32, height: u32) -> Result<Self, String> {
        let shm = win.shm().ok_or("wl_shm global missing")?;
        let stride = width.checked_mul(4).ok_or("SHM stride overflow")?;
        let size = stride.checked_mul(height).filter(|n| *n <= i32::MAX as u32)
            .ok_or("SHM pool exceeds protocol limit")? as usize;
        let fd = create_memfd(size)?;
        let mmap = unsafe { MmapMut::map_mut(&fd) }.map_err(|e| format!("mmap shm: {e}"))?;
        let pool = shm.create_pool(fd.as_fd(), size as i32, &win.qh, ());
        let busy = Arc::new(AtomicBool::new(false));
        let buffer = pool.create_buffer(
            0,
            width as i32,
            height as i32,
            stride as i32,
            wl_shm::Format::Xrgb8888,
            &win.qh,
            busy.clone(),
        );
        Ok(Self {
            busy, initialized: false,
            _fd: fd,
            mmap,
            pool,
            buffer,
            width,
            height,
            _stride: stride,
        })
    }
}

fn create_memfd(size: usize) -> Result<OwnedFd, String> {
    let name = b"axion-shm\0";
    let fd = unsafe {
        libc::memfd_create(
            name.as_ptr() as *const libc::c_char,
            libc::MFD_CLOEXEC | libc::MFD_ALLOW_SEALING,
        )
    };
    if fd < 0 {
        return Err(format!("memfd_create failed: {}", std::io::Error::last_os_error()));
    }
    let owned = unsafe { OwnedFd::from_raw_fd(fd) };
    if unsafe { libc::ftruncate(fd, size as libc::off_t) } != 0 {
        return Err(format!("ftruncate failed: {}", std::io::Error::last_os_error()));
    }
    Ok(owned)
}

pub struct ShmRenderer {
    slots: [ShmSlot; 2],
    cur_slot: usize,
    width: u32,
    height: u32,
    prev_cursor: Option<CursorSnapshot>,
    prev_reverse_video: bool,
    prev_selection: Option<Selection>,
    prev_dirty_rows: Vec<bool>,
    prev_had_bg: bool,
    last_pad_x: u32,
    last_pad_y: u32,
    last_cell_w: i32,
    last_cell_h: i32,
    has_ever_rendered: bool,
}

impl ShmRenderer {
    pub fn new(win: &WaylandWindow, width: u32, height: u32) -> Result<Self, String> {
        let w = width.max(1);
        let h = height.max(1);
        let s0 = ShmSlot::new(win, w, h)?;
        let s1 = ShmSlot::new(win, w, h)?;
        Ok(Self {
            slots: [s0, s1],
            cur_slot: 0,
            width: w,
            height: h,
            prev_cursor: None,
            prev_reverse_video: false,
            prev_selection: None,
            prev_dirty_rows: Vec::new(),
            prev_had_bg: false,
            last_pad_x: 0,
            last_pad_y: 0,
            last_cell_w: 0,
            last_cell_h: 0,
            has_ever_rendered: false,
        })
    }

    pub fn has_bg_rendered(&self) -> bool {
        self.prev_had_bg
    }

    pub fn resize(&mut self, win: &WaylandWindow, width: u32, height: u32) -> Result<(), String> {
        let w = width.max(1);
        let h = height.max(1);
        if w == self.width && h == self.height {
            return Ok(());
        }
        self.slots = [ShmSlot::new(win, w, h)?, ShmSlot::new(win, w, h)?];
        self.width = w;
        self.height = h;
        self.has_ever_rendered = false;
        self.prev_dirty_rows.clear();
        Ok(())
    }

    pub fn can_render(&self) -> bool {
        !self.slots[1 - self.cur_slot].busy.load(Ordering::Acquire)
    }

    pub fn render_frame(&mut self, mut p: RenderFrameParams<'_>) -> Result<FrameRenderStats, String> {
        // The interactive loop defers snapshots. Synchronous replay/verify
        // must preserve frame order and pump releases before writing.
        let deadline = now_ns() + 2_000_000_000;
        while !self.can_render() {
            if now_ns() >= deadline || p.win.state.closed {
                return Err("wl_buffer.release timeout".into());
            }
            p.win.poll_fds(&[], 50)?;
        }
        let t0 = now_ns();
        let mut stats = FrameRenderStats::default();
        let w = self.width as usize;
        let h = self.height as usize;
        let cw = p.font.metrics.cell_w.max(6) as usize;
        let ch = p.font.metrics.cell_h.max(10) as usize;
        let ascent = p.font.metrics.ascent;
        let ul_pos = p.font.metrics.underline_pos.max(1) as usize;
        let pad_x = p.pad_x as usize;
        let pad_y = p.pad_y as usize;
        let cols = p.snap.cols;
        let rows = p.snap.rows;

        // Build/fetch cached CPU BGRA wallpaper if ready
        let bg_slice_opt: Option<&[u8]> = p
            .bg
            .as_deref_mut()
            .and_then(|bg| bg.get_or_build_cpu_bgra(self.width, self.height, p.palette));
        let has_bg = bg_slice_opt.is_some();
        let bg_appeared = has_bg && !self.prev_had_bg;
        if bg_appeared {
            stats.bg_uploaded_this_frame = true;
        }
        if has_bg != self.prev_had_bg || self.last_pad_x != p.pad_x || self.last_pad_y != p.pad_y
            || self.last_cell_w != p.font.metrics.cell_w || self.last_cell_h != p.font.metrics.cell_h {
            for slot in &mut self.slots { slot.initialized = false; }
        }
        self.prev_had_bg = has_bg;

        let scroll_delta = p.snap.damage.scroll_delta;
        let full_redraw = !self.has_ever_rendered
            || p.force_full
            || bg_appeared
            || p.snap.damage.full_dirty
            || p.snap.reverse_video != self.prev_reverse_video
            || p.selection != self.prev_selection
            || p.pad_x != self.last_pad_x
            || p.pad_y != self.last_pad_y
            || p.font.metrics.cell_w != self.last_cell_w
            || p.font.metrics.cell_h != self.last_cell_h
            || self.prev_dirty_rows.len() != rows
            || (scroll_delta != 0 && has_bg); // scroll blit only safe on solid bg

        // Compute current frame's dirty rows
        let mut cur_dirty = vec![false; rows];
        if full_redraw {
            cur_dirty.fill(true);
        } else {
            for rd in &p.snap.damage.dirty_rows {
                let r = rd.row as usize;
                if r < rows {
                    cur_dirty[r] = true;
                }
            }
            if let Some(prev_c) = self.prev_cursor {
                if prev_c != p.snap.cursor {
                    if prev_c.row < rows {
                        cur_dirty[prev_c.row] = true;
                    }
                    if p.snap.cursor.row < rows {
                        cur_dirty[p.snap.cursor.row] = true;
                    }
                }
            }
        }

        // Because we double-buffer slots, slot `next` is 1 frame behind -> must repaint union(prev_dirty, cur_dirty)!
        let next_slot = 1 - self.cur_slot;
        let mut effective_dirty = vec![false; rows];
        if full_redraw || scroll_delta != 0 {
            effective_dirty.fill(true);
        } else {
            for r in 0..rows {
                effective_dirty[r] = cur_dirty[r] || self.prev_dirty_rows[r];
            }
        }

        // Optional fast scroll-blit from previous slot when scrolling on solid background!
        let mut used_scroll_blit = false;
        if self.slots[next_slot].initialized && !full_redraw && scroll_delta != 0 && !has_bg && (scroll_delta.unsigned_abs() as usize) < rows {
            let abs_d = scroll_delta.unsigned_abs() as usize;
            let row_px = ch * w * 4;
            let grid_px_h = rows * ch;
            if pad_y + grid_px_h <= h {
                // Copy current slot into next_slot shifted by scroll_delta rows
                let (s_prev, s_next) = if next_slot == 1 {
                    let (a, b) = self.slots.split_at_mut(1);
                    (&a[0].mmap[..], &mut b[0].mmap[..])
                } else {
                    let (a, b) = self.slots.split_at_mut(1);
                    (&b[0].mmap[..], &mut a[0].mmap[..])
                };
                if scroll_delta > 0 {
                    // Content scrolled UP by abs_d rows
                    let copy_rows = rows - abs_d;
                    let src_off = (pad_y + abs_d * ch) * w * 4;
                    let dst_off = pad_y * w * 4;
                    s_next[dst_off..dst_off + copy_rows * row_px]
                        .copy_from_slice(&s_prev[src_off..src_off + copy_rows * row_px]);
                    effective_dirty.fill(false);
                    for r in (rows - abs_d)..rows {
                        effective_dirty[r] = true;
                    }
                } else {
                    // Content scrolled DOWN by abs_d rows
                    let copy_rows = rows - abs_d;
                    let src_off = pad_y * w * 4;
                    let dst_off = (pad_y + abs_d * ch) * w * 4;
                    s_next[dst_off..dst_off + copy_rows * row_px]
                        .copy_from_slice(&s_prev[src_off..src_off + copy_rows * row_px]);
                    effective_dirty.fill(false);
                    for r in 0..abs_d {
                        effective_dirty[r] = true;
                    }
                }
                // Always repaint old/new cursor rows and any explicitly damaged rows
                for r in 0..rows {
                    if cur_dirty[r] {
                        effective_dirty[r] = true;
                    }
                }
                if let Some(prev_c) = self.prev_cursor {
                    if prev_c.row < rows {
                        let shifted = prev_c.row as i32 - scroll_delta;
                        if shifted >= 0 && (shifted as usize) < rows {
                            effective_dirty[shifted as usize] = true;
                        }
                    }
                }
                if p.snap.cursor.visible && p.snap.cursor.row < rows {
                    effective_dirty[p.snap.cursor.row] = true;
                }
                used_scroll_blit = true;
            }
        }

        let first_use = !self.slots[next_slot].initialized;
        let buf = &mut self.slots[next_slot].mmap[..];

        // Clear full framebuffer on full_redraw (covers margins/padding cleanly)
        if full_redraw || first_use {
            if let Some(bg_bgra) = bg_slice_opt {
                buf.copy_from_slice(bg_bgra);
            } else {
                let d = p.palette.default_bg;
                let px32 = (d[2] as u32) | ((d[1] as u32) << 8) | ((d[0] as u32) << 16) | 0xFF00_0000;
                let slice32: &mut [u32] = bytemuck::cast_slice_mut(buf);
                slice32.fill(px32);
            }
        }

        let mut min_dmg_y = h;
        let mut max_dmg_y = 0usize;

        for r in 0..rows {
            if !effective_dirty[r] {
                continue;
            }
            let y0 = pad_y + r * ch;
            if y0 >= h {
                continue;
            }
            let px_h = ch.min(h - y0);
            min_dmg_y = min_dmg_y.min(y0);
            max_dmg_y = max_dmg_y.max(y0 + px_h);

            let row_cells = &p.snap.cells[r * cols..(r + 1) * cols];
            for c in 0..cols {
                let cell = row_cells[c];
                if cell.is_wide_spacer() {
                    continue;
                }
                let x0 = pad_x + c * cw;
                if x0 >= w {
                    continue;
                }
                let span = if cell.is_wide() && c + 1 < cols { 2 } else { 1 };
                let px_w = (cw * span).min(w - x0);
                stats.cells_repacked += 1;

                let style = p.snap.styles.get(cell.style_id);
                let (fg, bg, bg_is_def) = p.palette.resolve_cell_colors(style, p.snap.reverse_video);
                let selected = p.selection.map_or(false, |s| {
                    s.contains(r, c) || (span == 2 && s.contains(r, c + 1))
                });
                let is_cursor = p.snap.cursor.visible
                    && p.snap.cursor.row == r
                    && (p.snap.cursor.col == c || (span == 2 && p.snap.cursor.col == c + 1));
                let block_cur = is_cursor && p.snap.cursor.shape == CursorShape::Block;

                let (eff_fg, use_bg_img, eff_bg) = if block_cur {
                    (p.palette.default_bg, false, p.palette.cursor)
                } else if selected {
                    (fg, false, p.palette.selection_bg)
                } else if bg_is_def && bg_slice_opt.is_some() {
                    (fg, true, bg)
                } else {
                    (fg, false, bg)
                };

                // Paint cell background
                if use_bg_img {
                    let bg_bgra = bg_slice_opt.unwrap();
                    for dy in 0..px_h {
                        let off = ((y0 + dy) * w + x0) * 4;
                        buf[off..off + px_w * 4].copy_from_slice(&bg_bgra[off..off + px_w * 4]);
                    }
                } else if !full_redraw || eff_bg != p.palette.default_bg || bg_slice_opt.is_some() {
                    let bg_b = eff_bg[2];
                    let bg_g = eff_bg[1];
                    let bg_r = eff_bg[0];
                    for dy in 0..px_h {
                        let row_off = ((y0 + dy) * w + x0) * 4;
                        for dx in 0..px_w {
                            let di = row_off + dx * 4;
                            buf[di] = bg_b;
                            buf[di + 1] = bg_g;
                            buf[di + 2] = bg_r;
                            buf[di + 3] = 255;
                        }
                    }
                }

                // Glyph lookup & blend
                let sm = (if style.flags.contains(StyleFlags::BOLD) { 1 } else { 0 })
                    | (if style.flags.contains(StyleFlags::ITALIC) { 2 } else { 0 });
                let hidden = style.flags.contains(StyleFlags::HIDDEN);
                let entry = if hidden { None } else if let Some(gs) = p.snap.grapheme(cell) {
                    Some(p.atlas.get_or_insert_grapheme(p.font, gs, sm, span as u8))
                } else if let Some(ch_v) = cell.inline_char() {
                    if ch_v == ' ' {
                        None
                    } else {
                        Some(p.atlas.get_or_insert_char(p.font, ch_v, sm, span as u8))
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
                                let di = (py as usize * w + px as usize) * 4;
                                if e.is_color {
                                    let si = (((e.y as usize + gy) * p.atlas.color_w as usize)
                                        + e.x as usize
                                        + gx)
                                        * 4;
                                    let a = p.atlas.color_pixels[si + 3] as u16;
                                    if a == 255 {
                                        buf[di] = p.atlas.color_pixels[si + 2];
                                        buf[di + 1] = p.atlas.color_pixels[si + 1];
                                        buf[di + 2] = p.atlas.color_pixels[si];
                                    } else if a > 0 {
                                        let inv = 255 - a;
                                        buf[di] = ((buf[di] as u16 * inv + p.atlas.color_pixels[si + 2] as u16 * a + 127) / 255) as u8;
                                        buf[di + 1] = ((buf[di + 1] as u16 * inv + p.atlas.color_pixels[si + 1] as u16 * a + 127) / 255) as u8;
                                        buf[di + 2] = ((buf[di + 2] as u16 * inv + p.atlas.color_pixels[si] as u16 * a + 127) / 255) as u8;
                                    }
                                } else {
                                    let si = (e.y as usize + gy) * p.atlas.mono_w as usize + e.x as usize + gx;
                                    let a = p.atlas.mono_pixels[si] as u16;
                                    if a == 255 {
                                        buf[di] = eff_fg[2];
                                        buf[di + 1] = eff_fg[1];
                                        buf[di + 2] = eff_fg[0];
                                    } else if a > 0 {
                                        let inv = 255 - a;
                                        buf[di] = ((buf[di] as u16 * inv + eff_fg[2] as u16 * a + 127) / 255) as u8;
                                        buf[di + 1] = ((buf[di + 1] as u16 * inv + eff_fg[1] as u16 * a + 127) / 255) as u8;
                                        buf[di + 2] = ((buf[di + 2] as u16 * inv + eff_fg[0] as u16 * a + 127) / 255) as u8;
                                    }
                                }
                            }
                        }
                    }
                }

                // Decorations
                let ul = if hidden { UnderlineStyle::None } else { style.flags.underline_style() };
                if ul != UnderlineStyle::None {
                    let ul_col = if style.underline_color.is_default() {
                        eff_fg
                    } else {
                        p.palette.resolve_color(style.underline_color, eff_fg)
                    };
                    let uy = (y0 + (ascent.max(0) as usize) + ul_pos).min(y0 + px_h - 1);
                    for dx in 0..px_w {
                        let draw = match ul {
                            UnderlineStyle::Dotted => (dx & 1) == 0,
                            UnderlineStyle::Dashed => (dx % 6) < 4,
                            _ => true,
                        };
                        if draw {
                            let y = if ul == UnderlineStyle::Curly {
                                uy.saturating_add_signed((dx as f32 * 1.1).sin().round() as isize)
                            } else { uy };
                            if !(y0..y0+px_h).contains(&y) { continue; }
                            let di = (y * w + x0 + dx) * 4;
                            buf[di] = ul_col[2];
                            buf[di + 1] = ul_col[1];
                            buf[di + 2] = ul_col[0];
                        }
                    }
                    if ul == UnderlineStyle::Double && uy >= y0 + 2 {
                        let uy2 = uy - 2;
                        for dx in 0..px_w {
                            let di = (uy2 * w + x0 + dx) * 4;
                            buf[di] = ul_col[2];
                            buf[di + 1] = ul_col[1];
                            buf[di + 2] = ul_col[0];
                        }
                    }
                }
                if !hidden && style.flags.contains(StyleFlags::STRIKETHROUGH) {
                    let sy = y0 + px_h / 2;
                    for dx in 0..px_w {
                        let di = (sy * w + x0 + dx) * 4;
                        buf[di] = eff_fg[2];
                        buf[di + 1] = eff_fg[1];
                        buf[di + 2] = eff_fg[0];
                    }
                }
                if !hidden && style.flags.contains(StyleFlags::OVERLINE) {
                    for dx in 0..px_w {
                        let di = (y0 * w + x0 + dx) * 4;
                        buf[di] = eff_fg[2];
                        buf[di + 1] = eff_fg[1];
                        buf[di + 2] = eff_fg[0];
                    }
                }

                if is_cursor && !block_cur {
                    let cc = p.palette.cursor;
                    match p.snap.cursor.shape {
                        CursorShape::Underline => {
                            for dy in px_h.saturating_sub(2)..px_h {
                                for dx in 0..px_w {
                                    let di = ((y0 + dy) * w + x0 + dx) * 4;
                                    buf[di] = cc[2];
                                    buf[di + 1] = cc[1];
                                    buf[di + 2] = cc[0];
                                }
                            }
                        }
                        CursorShape::Bar => {
                            for dy in 0..px_h {
                                for dx in 0..2.min(px_w) {
                                    let di = ((y0 + dy) * w + x0 + dx) * 4;
                                    buf[di] = cc[2];
                                    buf[di + 1] = cc[1];
                                    buf[di + 2] = cc[0];
                                }
                            }
                        }
                        CursorShape::Block => {}
                    }
                }
            }
        }

        let t_prep = now_ns();
        stats.prep_us = (t_prep - t0) / 1000;
        stats.full_redraw = full_redraw;
        stats.draw_calls = 1;

        self.cur_slot = next_slot;
        self.prev_cursor = Some(p.snap.cursor);
        self.prev_reverse_video = p.snap.reverse_video;
        self.prev_selection = p.selection;
        self.prev_dirty_rows = if full_redraw || used_scroll_blit {
            vec![true; rows]
        } else {
            cur_dirty
        };
        self.last_pad_x = p.pad_x;
        self.last_pad_y = p.pad_y;
        self.last_cell_w = p.font.metrics.cell_w;
        self.last_cell_h = p.font.metrics.cell_h;
        self.has_ever_rendered = true;

        // Attach & commit wl_shm buffer with precise surface damage
        let surf = p.win.surface().clone();
        self.slots[self.cur_slot].initialized = true;
        self.slots[self.cur_slot].busy.store(true, Ordering::Release);
        surf.attach(Some(&self.slots[self.cur_slot].buffer), 0, 0);
        if full_redraw || used_scroll_blit || min_dmg_y >= max_dmg_y {
            surf.damage_buffer(0, 0, self.width as i32, self.height as i32);
            stats.upload_bytes = (self.width * self.height * 4) as u64;
        } else {
            let dh = (max_dmg_y - min_dmg_y) as i32;
            surf.damage_buffer(0, min_dmg_y as i32, self.width as i32, dh);
            stats.upload_bytes = (self.width as u64) * (dh as u64) * 4;
        }
        if p.request_frame_cb {
            p.win.request_frame_callback();
        }
        let commit_ns = now_ns();
        p.win.request_presentation_feedback(commit_ns);
        surf.commit();
        p.win.flush()?;

        let t_end = now_ns();
        stats.submit_us = (t_end - t_prep) / 1000;
        stats.total_us = (t_end - t0) / 1000;
        stats.commit_ns = commit_ns;
        stats.submitted_ns = t_end;
        Ok(stats)
    }

    pub fn capture_rgba(&mut self) -> Result<(u32, u32, Vec<u8>), String> {
        let slot = &self.slots[self.cur_slot];
        Ok((slot.width, slot.height, bgra_to_rgba(&slot.mmap[..])))
    }
}
