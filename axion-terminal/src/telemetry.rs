use std::fs::{self, File};
use std::io::BufWriter;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};

use serde::Serialize;

#[inline(always)]
pub fn now_ns() -> u64 {
    let mut ts = libc::timespec { tv_sec: 0, tv_nsec: 0 };
    unsafe {
        libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts);
    }
    (ts.tv_sec as u64) * 1_000_000_000 + (ts.tv_nsec as u64)
}

#[derive(Clone, Copy, Debug, Default, Serialize)]
pub struct ProcMemSnapshot {
    pub rss_kib: u64,
    pub pss_kib: u64,
    pub uss_kib: u64,
}

pub fn read_proc_mem() -> ProcMemSnapshot {
    let mut snap = ProcMemSnapshot::default();
    if let Ok(text) = fs::read_to_string("/proc/self/smaps_rollup") {
        let mut pc = 0u64;
        let mut pd = 0u64;
        for line in text.lines() {
            if let Some(rest) = line.strip_prefix("Rss:") {
                snap.rss_kib = parse_kb(rest);
            } else if let Some(rest) = line.strip_prefix("Pss:") {
                snap.pss_kib = parse_kb(rest);
            } else if let Some(rest) = line.strip_prefix("Private_Clean:") {
                pc = parse_kb(rest);
            } else if let Some(rest) = line.strip_prefix("Private_Dirty:") {
                pd = parse_kb(rest);
            }
        }
        snap.uss_kib = pc + pd;
    }
    snap
}

fn parse_kb(s: &str) -> u64 {
    s.split_whitespace()
        .next()
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(0)
}

#[derive(Clone, Copy, Debug, Default, Serialize)]
pub struct RusageSnapshot {
    pub user_us: u64,
    pub sys_us: u64,
    pub maxrss_kib: u64,
    pub vol_cs: u64,
    pub invol_cs: u64,
    pub minflt: u64,
}

pub fn read_rusage() -> RusageSnapshot {
    let mut ru: libc::rusage = unsafe { std::mem::zeroed() };
    unsafe {
        libc::getrusage(libc::RUSAGE_SELF, &mut ru);
    }
    RusageSnapshot {
        user_us: (ru.ru_utime.tv_sec as u64) * 1_000_000 + (ru.ru_utime.tv_usec as u64),
        sys_us: (ru.ru_stime.tv_sec as u64) * 1_000_000 + (ru.ru_stime.tv_usec as u64),
        maxrss_kib: ru.ru_maxrss.max(0) as u64,
        vol_cs: ru.ru_nvcsw.max(0) as u64,
        invol_cs: ru.ru_nivcsw.max(0) as u64,
        minflt: ru.ru_minflt.max(0) as u64,
    }
}

pub fn read_pkg_temp_mc() -> Option<i64> {
    for idx in 0..16 {
        let tpath = format!("/sys/class/thermal/thermal_zone{idx}/type");
        if let Ok(ty) = fs::read_to_string(&tpath) {
            if ty.trim() == "x86_pkg_temp" {
                let vpath = format!("/sys/class/thermal/thermal_zone{idx}/temp");
                if let Ok(v) = fs::read_to_string(&vpath) {
                    return v.trim().parse::<i64>().ok();
                }
            }
        }
    }
    None
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct NvidiaPowerState {
    pub status: String,
    pub active_ms: u64,
}

pub fn read_nvidia_state() -> NvidiaPowerState {
    let status = fs::read_to_string("/sys/bus/pci/devices/0000:01:00.0/power/runtime_status")
        .unwrap_or_else(|_| "unknown".into())
        .trim()
        .to_string();
    let active_ms = fs::read_to_string("/sys/bus/pci/devices/0000:01:00.0/power/runtime_active_time")
        .ok()
        .and_then(|s| s.trim().parse::<u64>().ok())
        .unwrap_or(0);
    NvidiaPowerState { status, active_ms }
}

pub static ALLOC_COUNT: AtomicU64 = AtomicU64::new(0);
pub static ALLOC_BYTES: AtomicU64 = AtomicU64::new(0);
pub static REALLOC_COUNT: AtomicU64 = AtomicU64::new(0);
pub static LIVE_BYTES: AtomicU64 = AtomicU64::new(0);

#[derive(Clone, Copy, Debug, Default, Serialize)]
pub struct AllocStats {
    pub allocs: u64,
    pub bytes: u64,
    pub reallocs: u64,
    pub live_bytes: u64,
}

pub fn alloc_stats_snapshot() -> AllocStats {
    AllocStats {
        allocs: ALLOC_COUNT.load(Ordering::Relaxed),
        bytes: ALLOC_BYTES.load(Ordering::Relaxed),
        reallocs: REALLOC_COUNT.load(Ordering::Relaxed),
        live_bytes: LIVE_BYTES.load(Ordering::Relaxed),
    }
}

#[cfg(feature = "alloc-track")]
pub struct CountingAlloc;

#[cfg(feature = "alloc-track")]
unsafe impl std::alloc::GlobalAlloc for CountingAlloc {
    unsafe fn alloc(&self, layout: std::alloc::Layout) -> *mut u8 {
        ALLOC_COUNT.fetch_add(1, Ordering::Relaxed);
        ALLOC_BYTES.fetch_add(layout.size() as u64, Ordering::Relaxed);
        LIVE_BYTES.fetch_add(layout.size() as u64, Ordering::Relaxed);
        std::alloc::System.alloc(layout)
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: std::alloc::Layout) {
        LIVE_BYTES.fetch_sub(layout.size() as u64, Ordering::Relaxed);
        std::alloc::System.dealloc(ptr, layout)
    }
    unsafe fn realloc(&self, ptr: *mut u8, layout: std::alloc::Layout, new_size: usize) -> *mut u8 {
        REALLOC_COUNT.fetch_add(1, Ordering::Relaxed);
        if new_size > layout.size() {
            let d = (new_size - layout.size()) as u64;
            ALLOC_BYTES.fetch_add(d, Ordering::Relaxed);
            LIVE_BYTES.fetch_add(d, Ordering::Relaxed);
        } else {
            let d = (layout.size() - new_size) as u64;
            LIVE_BYTES.fetch_sub(d, Ordering::Relaxed);
        }
        std::alloc::System.realloc(ptr, layout, new_size)
    }
}

/// Stage-by-stage input-to-presentation trace (Section 4).
#[derive(Clone, Debug, Default, Serialize)]
pub struct InputLatencySample {
    pub seq: u64,
    pub input_ns: u64,
    pub pty_write_us: u64,
    pub app_echo_and_read_us: u64,
    pub parse_us: u64,
    pub schedule_wait_us: u64,
    pub lock_wait_us: u64,
    pub snapshot_us: u64,
    pub render_prep_us: u64,
    pub gpu_submit_us: u64,
    pub gpu_exec_us: Option<u64>,
    pub input_to_commit_us: u64,
    pub input_to_submitted_us: u64,
    pub commit_to_present_us: Option<u64>,
    pub input_to_present_us: Option<u64>,
    pub commit_ns: u64,
    pub verified_sentinel: bool,
}

#[derive(Clone, Copy, Debug, Default, Serialize)]
pub struct ImageDiffResult {
    pub total_pixels: u64,
    pub diff_pixels: u64,
    pub max_channel_diff: u8,
    pub first_diff_xy: Option<(u32, u32)>,
}

pub fn compare_rgba(a: &[u8], b: &[u8], w: u32, h: u32, tolerance: u8) -> ImageDiffResult {
    assert_eq!(a.len(), (w * h * 4) as usize);
    assert_eq!(b.len(), (w * h * 4) as usize);
    let mut diff_pixels = 0u64;
    let mut max_channel_diff = 0u8;
    let mut first_diff_xy = None;
    for y in 0..h {
        for x in 0..w {
            let i = ((y * w + x) * 4) as usize;
            let m = a[i]
                .abs_diff(b[i])
                .max(a[i + 1].abs_diff(b[i + 1]))
                .max(a[i + 2].abs_diff(b[i + 2]))
                .max(a[i + 3].abs_diff(b[i + 3]));
            if m > tolerance {
                diff_pixels += 1;
                if first_diff_xy.is_none() {
                    first_diff_xy = Some((x, y));
                }
            }
            if m > max_channel_diff {
                max_channel_diff = m;
            }
        }
    }
    ImageDiffResult {
        total_pixels: (w as u64) * (h as u64),
        diff_pixels,
        max_channel_diff,
        first_diff_xy,
    }
}

pub fn save_rgba_png(path: &Path, rgba: &[u8], w: u32, h: u32) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let file = File::create(path).map_err(|e| e.to_string())?;
    let w_buf = BufWriter::new(file);
    let mut enc = png::Encoder::new(w_buf, w, h);
    enc.set_color(png::ColorType::Rgba);
    enc.set_depth(png::BitDepth::Eight);
    let mut writer = enc.write_header().map_err(|e| e.to_string())?;
    writer.write_image_data(rgba).map_err(|e| e.to_string())?;
    Ok(())
}

pub fn bgra_to_rgba(bgra: &[u8]) -> Vec<u8> {
    let mut out = vec![0u8; bgra.len()];
    for (src, dst) in bgra.chunks_exact(4).zip(out.chunks_exact_mut(4)) {
        dst[0] = src[2];
        dst[1] = src[1];
        dst[2] = src[0];
        dst[3] = 255;
    }
    out
}

pub fn percentile_u64(vals: &[u64], pct: f64) -> f64 {
    if vals.is_empty() {
        return 0.0;
    }
    let mut s = vals.to_vec();
    s.sort_unstable();
    let idx = ((s.len() - 1) as f64 * pct).round() as usize;
    s[idx.min(s.len() - 1)] as f64
}
