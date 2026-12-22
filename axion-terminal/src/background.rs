use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::thread;

use crate::color::Palette;
use crate::config::BackgroundConfig;
use crate::telemetry::now_ns;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FitMode {
    Contain,
    Cover,
}

#[derive(Clone, Debug)]
pub struct DecodedBackground {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
    pub decode_done_ns: u64,
    pub decode_dur_us: u64,
}

#[derive(Clone, Debug)]
pub enum BgLoadState {
    Loading,
    Ready(DecodedBackground),
    Failed(String),
    ConsumedByGpu,
}

pub struct AsyncBackground {
    source: (PathBuf, u32),
    pub completion: Option<Arc<crate::sync::EventFdNotifier>>,
    worker: Option<thread::JoinHandle<()>>,
    state: Arc<Mutex<BgLoadState>>,
    pub brightness: f32,
    pub opacity: f32,
    pub fit: FitMode,
    pub align_x: f32,
    pub align_y: f32,
    cached_cpu_bgra: Option<(u32, u32, Vec<u8>)>,
}

impl AsyncBackground {
    pub fn from_config(cfg: &BackgroundConfig) -> Option<Self> {
        let path_str = cfg.path.as_deref()?;
        if path_str.is_empty() {
            return None;
        }
        let path = PathBuf::from(path_str);
        let fit = if cfg.fit.eq_ignore_ascii_case("cover") {
            FitMode::Cover
        } else {
            FitMode::Contain
        };
        let max_dim = cfg.downscale_max_dim;
        if cfg.sync_load {
            let st = match decode_image_file(&path, max_dim) {
                Ok(dec) => BgLoadState::Ready(dec),
                Err(e) => {
                    eprintln!("axion-terminal: background warning: {e}");
                    BgLoadState::Failed(e)
                }
            };
            Some(Self {
                source: (path, max_dim),
                completion: None, worker: None,
                state: Arc::new(Mutex::new(st)),
                brightness: cfg.brightness,
                opacity: cfg.opacity,
                fit,
                align_x: cfg.align_x,
                align_y: cfg.align_y,
                cached_cpu_bgra: None,
            })
        } else {
            let state = Arc::new(Mutex::new(BgLoadState::Loading));
            let slot = Arc::clone(&state);
            let completion = Arc::new(crate::sync::EventFdNotifier::new().ok()?);
            let wake = completion.clone();
            let source = (path.clone(), max_dim);
            let worker = thread::Builder::new()
                .name("axion-bg-decode".into())
                .spawn(move || {
                    // A decoder panic must still wake --wait-bg and leave a
                    // terminal failure state. Never publish partial pixels.
                    struct Finish(Arc<Mutex<BgLoadState>>, Arc<crate::sync::EventFdNotifier>);
                    impl Drop for Finish {
                        fn drop(&mut self) {
                            let mut state = self.0.lock().unwrap();
                            if matches!(*state,BgLoadState::Loading) {
                                *state = BgLoadState::Failed("decoder stopped".into());
                            }
                            drop(state);
                            self.1.notify_once();
                        }
                    }
                    let finish = Finish(slot,wake);
                    let result = match decode_image_file(&path, max_dim) {
                        Ok(dec) => BgLoadState::Ready(dec),
                        Err(e) => {
                            eprintln!("axion-terminal: background warning: {e}");
                            BgLoadState::Failed(e)
                        }
                    };
                    *finish.0.lock().unwrap() = result;
                }).ok()?;
            Some(Self {
                source, completion: Some(completion), worker: Some(worker),
                state,
                brightness: cfg.brightness,
                opacity: cfg.opacity,
                fit,
                align_x: cfg.align_x,
                align_y: cfg.align_y,
                cached_cpu_bgra: None,
            })
        }
    }

    pub fn is_loading(&self) -> bool {
        matches!(*self.state.lock().unwrap(), BgLoadState::Loading)
    }

    pub fn is_failed(&self) -> bool {
        matches!(*self.state.lock().unwrap(), BgLoadState::Failed(_))
    }

    /// Decoded pixels have not yet been consumed by either renderer.
    /// SHM retains the original for future resizes, which are separate damage.
    pub fn is_ready(&self) -> bool {
        if self.cached_cpu_bgra.is_some() { return false; }
        matches!(*self.state.lock().unwrap(), BgLoadState::Ready(_))
    }

    /// Take decoded RGBA buffer and immediately release CPU copy once uploaded to GPU!
    pub fn take_ready_for_gpu(&self) -> Option<DecodedBackground> {
        let mut g = self.state.lock().unwrap();
        if matches!(*g, BgLoadState::Ready(_)) {
            let prev = std::mem::replace(&mut *g, BgLoadState::ConsumedByGpu);
            if let BgLoadState::Ready(dec) = prev {
                return Some(dec);
            }
        }
        None
    }

    /// Recovery only. The normal GLES path retains no decoded CPU copy.
    pub(crate) fn restore_for_shm(&mut self) {
        if !matches!(*self.state.lock().unwrap(), BgLoadState::ConsumedByGpu) {
            return;
        }
        let restored = match decode_image_file(&self.source.0, self.source.1) {
            Ok(pixels) => BgLoadState::Ready(pixels),
            Err(e) => {
                eprintln!("axion-terminal: cannot reload wallpaper after EGL failure: {e}");
                BgLoadState::Failed(e)
            }
        };
        *self.state.lock().unwrap() = restored;
    }

    pub fn compute_dest_rect(
        &self,
        img_w: u32,
        img_h: u32,
        win_w: u32,
        win_h: u32,
    ) -> (f32, f32, f32, f32) {
        let iw = img_w.max(1) as f32;
        let ih = img_h.max(1) as f32;
        let ww = win_w.max(1) as f32;
        let wh = win_h.max(1) as f32;
        let scale = match self.fit {
            FitMode::Contain => (ww / iw).min(wh / ih),
            FitMode::Cover => (ww / iw).max(wh / ih),
        };
        let dw = iw * scale;
        let dh = ih * scale;
        let dx = (ww - dw) * self.align_x;
        let dy = (wh - dh) * self.align_y;
        (dx, dy, dw, dh)
    }

    pub fn get_or_build_cpu_bgra(
        &mut self,
        win_w: u32,
        win_h: u32,
        palette: &Palette,
    ) -> Option<&[u8]> {
        if let Some((cw, ch, _)) = &self.cached_cpu_bgra {
            if *cw == win_w && *ch == win_h {
                return self.cached_cpu_bgra.as_ref().map(|x| x.2.as_slice());
            }
        }
        let guard = self.state.lock().unwrap();
        let BgLoadState::Ready(dec) = &*guard else {
            return None;
        };
        let (dx, dy, dw, dh) = self.compute_dest_rect(dec.width, dec.height, win_w, win_h);
        let ww = win_w as usize;
        let wh = win_h as usize;
        let mut out = vec![0u8; ww * wh * 4];
        let base_bg = palette.default_bg;
        for px in out.chunks_exact_mut(4) {
            px[0] = base_bg[2];
            px[1] = base_bg[1];
            px[2] = base_bg[0];
            px[3] = 255;
        }
        let bright = self.brightness.clamp(0.0, 2.0);
        let opa = self.opacity.clamp(0.0, 1.0);
        // Match GLES GL_LINEAR + CLAMP_TO_EDGE at pixel centers. Compute
        // coefficients once per column, outside the per-pixel loop.
        let axis = |origin: f32, extent: f32, src: u32, dst: u32| {
            let lo = (origin - 0.5).ceil().max(0.0) as usize;
            let hi = ((origin + extent - 0.5).floor() as i64 + 1).clamp(0, dst as i64) as usize;
            (lo..hi).map(|i| {
                let t = (((i as f32 + 0.5 - origin) / extent) * src as f32 - 0.5)
                    .clamp(0.0, (src-1) as f32);
                let a = t as usize;
                (i, a, (a+1).min(src as usize-1), t-a as f32)
            }).collect::<Vec<_>>()
        };
        let xs = axis(dx,dw,dec.width,win_w);
        let stride = dec.width as usize * 4;
        for (y,sy,sy1,fy) in axis(dy,dh,dec.height,win_h) {
            let top = &dec.rgba[sy*stride..];
            let bottom = &dec.rgba[sy1*stride..];
            let drow = &mut out[y*ww*4..];
            for &(x,sx,sx1,fx) in &xs {
                let sample = |c:usize| {
                    let horizontal = |line:&[u8]| {
                        let a = line[sx*4+c] as f32;
                        a + (line[sx1*4+c] as f32 - a)*fx
                    };
                    let v = horizontal(top);
                    v + (horizontal(bottom)-v)*fy
                };
                let alpha = sample(3) * (opa/255.0);
                for c in 0..3 {
                    let channel = sample(c)*bright*alpha + base_bg[c] as f32*(1.0-alpha);
                    drow[x*4+2-c] = channel.round() as u8;
                }
            }
        }
        drop(guard);
        self.cached_cpu_bgra = Some((win_w, win_h, out));
        self.cached_cpu_bgra.as_ref().map(|x| x.2.as_slice())
    }
}

const MAX_BG_DIMENSION: u32 = 16_384;
const MAX_BG_PIXELS: u64 = 64_000_000;

pub fn decode_image_file(path: &Path, max_dim: u32) -> Result<DecodedBackground, String> {
    if !path.is_file() {
        return Err(format!("background image not found: {}", path.display()));
    }
    let t0 = now_ns();
    let reader = image::ImageReader::open(path)
        .map_err(|e| format!("open {}: {e}", path.display()))?
        .with_guessed_format()
        .map_err(|e| format!("format {}: {e}", path.display()))?;
    let (hdr_w, hdr_h) = reader
        .into_dimensions()
        .map_err(|e| format!("dimensions {}: {e}", path.display()))?;
    if hdr_w == 0
        || hdr_h == 0
        || hdr_w > MAX_BG_DIMENSION
        || hdr_h > MAX_BG_DIMENSION
        || (hdr_w as u64).saturating_mul(hdr_h as u64) > MAX_BG_PIXELS
    {
        return Err(format!(
            "background image {} dimensions {}x{} exceed safety limit",
            path.display(),
            hdr_w,
            hdr_h
        ));
    }
    let img = image::open(path).map_err(|e| format!("decode {}: {e}", path.display()))?;
    let mut rgba = img.to_rgba8();
    let (mut w, mut h) = rgba.dimensions();
    if max_dim > 0 && (w > max_dim || h > max_dim) {
        let scale = (max_dim as f32 / w.max(h) as f32).min(1.0);
        let nw = ((w as f32 * scale).round() as u32).max(1);
        let nh = ((h as f32 * scale).round() as u32).max(1);
        rgba = image::imageops::resize(&rgba, nw, nh, image::imageops::FilterType::Triangle);
        w = nw;
        h = nh;
    }
    let t1 = now_ns();
    Ok(DecodedBackground {
        width: w,
        height: h,
        rgba: rgba.into_raw(),
        decode_done_ns: t1,
        decode_dur_us: (t1 - t0) / 1000,
    })
}

impl Drop for AsyncBackground {
    fn drop(&mut self) {
        if let Some(worker) = self.worker.take() {
            if worker.join().is_err() { eprintln!("axion-terminal: background decoder failed"); }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cpu_bg_cache_clears_ready_flag_for_f08_repaint() {
        let path = std::env::temp_dir().join(format!("axion-bg-ready-{}.png", now_ns()));
        image::RgbaImage::from_pixel(4, 4, image::Rgba([80, 120, 160, 255]))
            .save(&path)
            .unwrap();
        let mut bg = AsyncBackground::from_config(&BackgroundConfig {
            path: Some(path.to_string_lossy().into_owned()),
            sync_load: true,
            ..Default::default()
        })
        .unwrap();
        let _ = std::fs::remove_file(&path);
        assert!(bg.is_ready());
        let pal = Palette::default();
        assert!(bg.get_or_build_cpu_bgra(16, 16, &pal).is_some());
        assert!(!bg.is_ready(), "cached CPU background must not stay ready");
    }

    #[test]
    fn decode_rejects_oversized_dimensions_before_full_decode() {
        // Minimal valid PNG header claiming 20000x20000 RGBA (no real pixel allocation)
        let mut data = vec![137, 80, 78, 71, 13, 10, 26, 10];
        let mut ihdr_payload = Vec::with_capacity(13);
        ihdr_payload.extend_from_slice(&20_000u32.to_be_bytes());
        ihdr_payload.extend_from_slice(&20_000u32.to_be_bytes());
        ihdr_payload.extend_from_slice(&[8, 6, 0, 0, 0]);
        let push_chunk = |out: &mut Vec<u8>, tag: &[u8; 4], payload: &[u8]| {
            out.extend_from_slice(&(payload.len() as u32).to_be_bytes());
            let mut crc: u32 = !0;
            for &b in tag.iter().chain(payload.iter()) {
                crc ^= u32::from(b);
                for _ in 0..8 {
                    crc = if (crc & 1) != 0 { (crc >> 1) ^ 0xEDB8_8320 } else { crc >> 1 };
                }
            }
            out.extend_from_slice(tag);
            out.extend_from_slice(payload);
            out.extend_from_slice(&(!crc).to_be_bytes());
        };
        push_chunk(&mut data, b"IHDR", &ihdr_payload);
        push_chunk(&mut data, b"IDAT", &[]);
        push_chunk(&mut data, b"IEND", &[]);
        let path = std::env::temp_dir().join(format!("axion-bg-bomb-{}.png", now_ns()));
        std::fs::write(&path, &data).unwrap();
        let res = decode_image_file(&path, 0);
        let _ = std::fs::remove_file(&path);
        let err = res.unwrap_err();
        assert!(err.contains("exceed safety limit"), "unexpected error: {err}");
    }
}
