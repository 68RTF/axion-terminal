pub mod gles;
pub mod shm;

use axion_engine::RenderSnapshot;

use crate::atlas::GlyphAtlas;
use crate::background::AsyncBackground;
use crate::color::Palette;
use crate::config::{RenderTuningConfig, RendererChoice};
use crate::font::FontEngine;
use crate::selection::Selection;
use crate::wayland::WaylandWindow;

#[derive(Clone, Copy, Debug, Default)]
pub struct FrameRenderStats {
    pub prep_us: u64,
    pub submit_us: u64,
    pub total_us: u64,
    pub gpu_exec_us: Option<u64>,
    pub draw_calls: u32,
    pub upload_bytes: u64,
    pub cells_repacked: u64,
    pub full_redraw: bool,
    pub scissor_used: bool,
    pub buffer_age: i32,
    pub commit_ns: u64,
    pub submitted_ns: u64,
    pub bg_uploaded_this_frame: bool,
}

pub struct RenderFrameParams<'a> {
    pub win: &'a mut WaylandWindow,
    pub snap: &'a RenderSnapshot,
    pub font: &'a mut FontEngine,
    pub atlas: &'a mut GlyphAtlas,
    pub palette: &'a Palette,
    pub bg: Option<&'a mut AsyncBackground>,
    pub selection: Option<Selection>,
    pub pad_x: u32,
    pub pad_y: u32,
    pub force_full: bool,
    pub request_frame_cb: bool,
}

/// Zero-vtable production renderer enum combining GLES Direct (primary) and wl_shm (fallback/lightweight).
pub enum Renderer {
    Gles(gles::GlesDirectRenderer),
    Shm(shm::ShmRenderer),
}

impl Renderer {
    pub fn init(
        choice: RendererChoice,
        tuning: &RenderTuningConfig,
        win: &WaylandWindow,
        width: u32,
        height: u32,
        simulate_egl_fail: bool,
    ) -> Result<(Self, bool), String> {
        match choice {
            RendererChoice::Shm => {
                let shm = shm::ShmRenderer::new(win, width, height)?;
                Ok((Self::Shm(shm), false))
            }
            RendererChoice::Gles => {
                if simulate_egl_fail {
                    return Err("simulated EGL initialization failure (--renderer gles)".into());
                }
                let g = gles::GlesDirectRenderer::new(win, width, height, tuning)?;
                Ok((Self::Gles(g), false))
            }
            RendererChoice::Auto => {
                if !simulate_egl_fail {
                    match gles::GlesDirectRenderer::new(win, width, height, tuning) {
                        Ok(mut g) => {
                            g.auto_fallback = true;
                            return Ok((Self::Gles(g), false));
                        }
                        Err(e) => {
                            eprintln!("axion-terminal: GLES init failed ({e}), falling back to wl_shm");
                        }
                    }
                } else {
                    eprintln!("axion-terminal: simulated EGL failure, falling back to wl_shm");
                }
                let shm = shm::ShmRenderer::new(win, width, height)?;
                Ok((Self::Shm(shm), true))
            }
        }
    }

    pub fn name(&self) -> &'static str {
        match self {
            Self::Gles(_) => "gles-direct",
            Self::Shm(_) => "wl-shm",
        }
    }

    pub fn is_gles(&self) -> bool {
        matches!(self, Self::Gles(_))
    }

    pub fn resize(&mut self, win: &WaylandWindow, width: u32, height: u32) -> Result<(), String> {
        match self {
            Self::Gles(g) => g.resize(width, height),
            Self::Shm(s) => s.resize(win, width, height),
        }
    }

    pub fn render_frame(&mut self, mut params: RenderFrameParams<'_>) -> Result<FrameRenderStats, String> {
        let (width, height) = match self {
            Self::Shm(s) => return s.render_frame(params),
            Self::Gles(g) => match g.draw(&mut params) {
                Err(e) if g.auto_fallback && g.failed_swap_size.is_some() => {
                    eprintln!("axion-terminal: {e}, switching to wl_shm");
                    g.failed_swap_size.take().unwrap()
                }
                result => return result,
            },
        };
        // Reuse the exact snapshot whose damage has already been consumed.
        // Destroy EGL before attaching a new buffer to this wl_surface.
        *self = Self::Shm(shm::ShmRenderer::new(params.win, width, height)?);
        if let Some(bg) = params.bg.as_deref_mut() {
            bg.restore_for_shm();
        }
        params.force_full = true;
        let Self::Shm(shm) = self else { unreachable!() };
        shm.render_frame(params)
    }

    pub fn capture_rgba(&mut self) -> Result<(u32, u32, Vec<u8>), String> {
        match self {
            Self::Gles(g) => g.capture_rgba(),
            Self::Shm(s) => s.capture_rgba(),
        }
    }

    pub fn has_bg_uploaded(&self) -> bool {
        match self {
            Self::Gles(g) => g.has_bg_texture(),
            Self::Shm(s) => s.has_bg_rendered(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axion_engine::{Terminal, TerminalConfig};

    #[test]
    #[ignore = "requires Wayland and GLES"]
    fn auto_recovers_the_failed_frame_and_wallpaper_but_explicit_gles_reports_error() {
        let config = crate::config::AppConfig::default();
        let mut font = FontEngine::new(&config.font).unwrap();
        let palette = Palette::from_config(&config.colors);
        let mut atlas = GlyphAtlas::new(1024, 512);
        let mut term = Terminal::new(TerminalConfig { cols: 8, rows: 4, scrollback: 0 });
        term.advance_bytes(b"\x1b[?25l\x1b[48;2;3;241;129m     ");
        let mut snap = RenderSnapshot::default();
        term.snapshot_into(&mut snap, 0);
        let file = std::env::temp_dir().join(format!("axion-recover-{}.png", crate::telemetry::now_ns()));
        let mut output = std::fs::File::create_new(&file).unwrap();
        image::RgbaImage::from_pixel(8, 8, image::Rgba([90u8, 100, 110, 255]))
            .write_to(&mut output, image::ImageFormat::Png).unwrap();
        drop(output);
        for choice in [RendererChoice::Auto, RendererChoice::Gles] {
            let mut bg = AsyncBackground::from_config(&crate::config::BackgroundConfig {
                path: Some(file.to_string_lossy().into_owned()), sync_load: true,
                ..Default::default()
            }).unwrap();
            let mut win = WaylandWindow::connect("Recovery", "org.axion.Terminal", 480, 240).unwrap();
            win.wait_configured().unwrap();
            let (w,h) = win.state.physical_size();
            let (mut renderer, _) = Renderer::init(choice,&config.render,&win,w,h,false).unwrap();
            let Renderer::Gles(g) = &mut renderer else { panic!("GLES unavailable") };
            g.inject_swap_error = true;
            let result = renderer.render_frame(RenderFrameParams {
                win:&mut win, snap:&snap, font:&mut font, atlas:&mut atlas, palette:&palette,
                bg:Some(&mut bg), selection:None, pad_x:0, pad_y:0,
                force_full:true, request_frame_cb:true,
            });
            if choice == RendererChoice::Auto {
                assert!(result.unwrap().bg_uploaded_this_frame);
                assert!(!renderer.is_gles());
                let (_,_,rgba) = renderer.capture_rgba().unwrap();
                assert_eq!(&rgba[..3], &[3,241,129]);
                assert!(!bg.is_ready());
            } else {
                assert!(result.unwrap_err().contains("swap failure"));
            }
        }
        std::fs::remove_file(file).unwrap();
    }
}
