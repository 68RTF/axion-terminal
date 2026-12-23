use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RendererChoice {
    Auto,
    #[serde(alias = "gles-direct")]
    Gles,
    #[serde(alias = "cpu")]
    Shm,
}

impl Default for RendererChoice {
    fn default() -> Self {
        Self::Auto
    }
}

impl RendererChoice {
    pub fn from_str(s: &str) -> Result<Self, String> {
        Self::deserialize(serde::de::value::StrDeserializer::<serde::de::value::Error>::new(s))
            .map_err(|e| format!("invalid --renderer: {e}"))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SchedulingPolicy {
    /// Low-latency input edge: immediately commit fresh input when compositor isn't congested,
    /// coalesce under sustained PTY flood via wl_surface.frame.
    #[serde(rename = "low-latency", alias = "lowlatency", alias = "immediate")]
    LowLatency,
    /// Strict wl_surface.frame pacing on every commit (P1.0 behavior, for A/B comparison).
    #[serde(rename = "frame-cb", alias = "strictframecallback", alias = "strict")]
    StrictFrameCallback,
    /// Adaptive: immediate commit on quiet/interactive input, frame-paced during burst (>2 frames in 20ms).
    Adaptive,
}

impl Default for SchedulingPolicy {
    fn default() -> Self {
        Self::Adaptive
    }
}

impl SchedulingPolicy {
    pub fn from_str(s: &str) -> Result<Self, String> {
        Self::deserialize(serde::de::value::StrDeserializer::<serde::de::value::Error>::new(s))
            .map_err(|e| format!("invalid --scheduling: {e}"))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum GpuUploadStrategy {
    #[serde(rename = "partial", alias = "partialsubdata")]
    PartialSubData,
    #[serde(rename = "full", alias = "fullsubdata")]
    FullSubData,
    Orphan,
    Ring,
    Persistent,
    Adaptive,
}

impl Default for GpuUploadStrategy {
    fn default() -> Self {
        Self::Adaptive
    }
}

impl GpuUploadStrategy {
    pub fn from_str(s: &str) -> Result<Self, String> {
        Self::deserialize(serde::de::value::StrDeserializer::<serde::de::value::Error>::new(s))
            .map_err(|e| format!("invalid --gpu-upload: {e}"))
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct FontConfig {
    pub family: String,
    pub regular_path: Option<String>,
    pub bold_path: Option<String>,
    pub italic_path: Option<String>,
    pub size: f64,
    pub dpi: f64,
    pub ligatures: bool,
    pub async_fallbacks: bool,
}

impl Default for FontConfig {
    fn default() -> Self {
        Self {
            family: "JetBrains Mono".into(),
            regular_path: None,
            bold_path: None,
            italic_path: None,
            size: 12.0,
            dpi: 96.0,
            ligatures: false,
            async_fallbacks: true,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct BackgroundConfig {
    pub path: Option<String>,
    pub brightness: f32,
    pub opacity: f32,
    pub fit: String,
    pub align_x: f32,
    pub align_y: f32,
    pub sync_load: bool,
    pub downscale_max_dim: u32,
}

impl Default for BackgroundConfig {
    fn default() -> Self {
        Self {
            path: None,
            brightness: 0.45,
            opacity: 1.0,
            fit: "contain".into(),
            align_x: 1.0,
            align_y: 0.5,
            sync_load: false,
            downscale_max_dim: 4096,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct ColorsConfig {
    pub background: String,
    pub foreground: String,
    pub cursor: String,
    pub selection_bg: String,
    pub ansi: Option<Vec<String>>,
}

impl Default for ColorsConfig {
    fn default() -> Self {
        Self {
            background: "#1e1e2e".into(),
            foreground: "#cdd6f4".into(),
            cursor: "#f5e0dc".into(),
            selection_bg: "#585b70".into(),
            ansi: None,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct WindowConfig {
    pub cols: usize,
    pub rows: usize,
    pub scrollback: usize,
    pub windows_clipboard: bool,
    pub padding_x: u32,
    pub padding_y: u32,
    pub title: String,
    pub app_id: String,
    pub shell: String,
}

impl WindowConfig {
    // The grid uses u16 damage coordinates and struct winsize also stores
    // pixel dimensions as u16. A Wayland SHM pool has a signed i32 size.
    pub fn initial_pixels(
        &self,
        cell_w: i32,
        cell_h: i32,
        padded: bool,
    ) -> Result<(u32, u32), String> {
        let axis = |n: usize, cell: i32, pad: u32| -> Result<u32, String> {
            if !(1..=usize::from(u16::MAX)).contains(&n) {
                return Err("window rows and cols must be in 1..=65535".into());
            }
            let pixels = n as u64 * cell as u64 + if padded { 2 * u64::from(pad) } else { 0 };
            if pixels > u64::from(u16::MAX) {
                return Err("initial window exceeds the PTY pixel limit of 65535 per axis".into());
            }
            Ok(pixels as u32)
        };
        let w = axis(self.cols, cell_w.max(6), self.padding_x)?;
        let h = axis(self.rows, cell_h.max(10), self.padding_y)?;
        if u64::from(w) * u64::from(h) * 4 > i32::MAX as u64 {
            return Err("initial window exceeds the wl_shm pool size limit".into());
        }
        Ok((w, h))
    }
}

impl Default for WindowConfig {
    fn default() -> Self {
        Self {
            cols: 120,
            rows: 36,
            scrollback: 10_000,
            windows_clipboard: true,
            padding_x: 0,
            padding_y: 0,
            title: "Axion Term".into(),
            app_id: "org.axion.Terminal".into(),
            shell: "/usr/bin/fish".into(),
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct RenderTuningConfig {
    pub renderer: RendererChoice,
    pub scheduling: SchedulingPolicy,
    pub gpu_upload: GpuUploadStrategy,
    pub scissor_dirty: bool,
    pub gpu_timer_queries: bool,
    pub bsu_timeout_ms: u64,
    pub early_pty: bool,
    pub hybrid_shm_bootstrap: bool,
}

impl Default for RenderTuningConfig {
    fn default() -> Self {
        Self {
            renderer: RendererChoice::Auto,
            scheduling: SchedulingPolicy::Adaptive,
            gpu_upload: GpuUploadStrategy::Adaptive,
            scissor_dirty: true,
            gpu_timer_queries: false,
            bsu_timeout_ms: 16,
            early_pty: true,
            hybrid_shm_bootstrap: false,
        }
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct AppConfig {
    pub window: WindowConfig,
    pub font: FontConfig,
    pub background: BackgroundConfig,
    pub colors: ColorsConfig,
    pub render: RenderTuningConfig,
}

impl AppConfig {
    pub fn validate(&self) -> Result<(), String> {
        // Check the minimum geometry now and the actual metrics after font resolution.
        self.window.initial_pixels(6, 10, true)?;
        if self.window.scrollback > 64_000_000 {
            return Err("window.scrollback exceeds 64000000 rows".into());
        }
        if !(6.0..=48.0).contains(&self.font.size) || !(48.0..=384.0).contains(&self.font.dpi) {
            return Err("font.size must be in 6..=48 and font.dpi in 48..=384".into());
        }
        if !(1..=i32::MAX as u64).contains(&self.render.bsu_timeout_ms) {
            return Err("render.bsu_timeout_ms must be a positive signed 32-bit duration".into());
        }
        let bg = &self.background;
        if !["contain", "cover"]
            .iter()
            .any(|mode| bg.fit.eq_ignore_ascii_case(mode))
        {
            return Err("background.fit must be contain or cover".into());
        }
        if !(0.0..=2.0).contains(&bg.brightness)
            || [bg.opacity, bg.align_x, bg.align_y]
                .iter()
                .any(|v| !(0.0..=1.0).contains(v))
        {
            return Err(
                "background brightness must be in 0..=2, opacity and alignment in 0..=1".into(),
            );
        }
        let colors = &self.colors;
        for value in [
            &colors.background,
            &colors.foreground,
            &colors.cursor,
            &colors.selection_bg,
        ]
        .into_iter()
        .chain(colors.ansi.iter().flatten())
        {
            if crate::color::parse_hex_rgba(value).is_none() {
                return Err("expected an RGB or RGBA hex color".into());
            }
        }
        if [
            &self.window.title,
            &self.window.app_id,
            &self.window.shell,
            &self.font.family,
        ]
        .iter()
        .any(|s| s.contains('\0'))
        {
            return Err("window and font strings cannot contain NUL".into());
        }
        Ok(())
    }

    pub fn load_or_default(explicit_path: Option<&Path>) -> Result<Self, String> {
        let path = if let Some(p) = explicit_path {
            Some(p.to_path_buf())
        } else {
            default_config_path().filter(|p| p.exists())
        };
        if let Some(p) = path {
            let text = fs::read_to_string(&p)
                .map_err(|e| format!("failed to read config {}: {e}", p.display()))?;
            let config = toml::from_str::<Self>(&text)
                .map_err(|e| format!("failed to parse TOML {}: {e}", p.display()))?;
            config.validate()?;
            Ok(config)
        } else {
            Ok(Self::default())
        }
    }
}

pub fn default_config_path() -> Option<PathBuf> {
    if let Ok(xdg) = std::env::var("XDG_CONFIG_HOME") {
        if !xdg.is_empty() {
            return Some(PathBuf::from(xdg).join("axion").join("axion.toml"));
        }
    }
    std::env::var("HOME").ok().map(|h| {
        PathBuf::from(h)
            .join(".config")
            .join("axion")
            .join("axion.toml")
    })
}

pub fn cache_dir_path() -> Option<PathBuf> {
    if let Ok(xdg) = std::env::var("XDG_CACHE_HOME") {
        if !xdg.is_empty() {
            return Some(PathBuf::from(xdg).join("axion"));
        }
    }
    std::env::var("HOME")
        .ok()
        .map(|h| PathBuf::from(h).join(".cache").join("axion"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn toml_and_cli_agree_on_strategy_names_and_keep_legacy_aliases() {
        for (schedule, upload) in [
            ("low-latency", "partial"),
            ("lowlatency", "partialsubdata"),
            ("frame-cb", "full"),
            ("strictframecallback", "fullsubdata"),
            ("strict", "persistent"),
            ("immediate", "ring"),
            ("adaptive", "orphan"),
        ] {
            let config: AppConfig = toml::from_str(&format!(
                "[render]\nscheduling='{schedule}'\ngpu_upload='{upload}'"
            ))
            .unwrap();
            assert_eq!(
                config.render.scheduling,
                SchedulingPolicy::from_str(schedule).unwrap()
            );
            assert_eq!(
                config.render.gpu_upload,
                GpuUploadStrategy::from_str(upload).unwrap()
            );
        }
        assert!(toml::from_str::<AppConfig>("[render]\ngpu_upload='typo'").is_err());
    }

    #[test]
    fn config_guards_dimensions_after_font_resolution_and_before_allocation() {
        for input in [
            "[window]\ncols=0",
            "[window]\nrows=65536",
            "[window]\ncols=5000\nrows=5000",
            "[window]\npadding_y=4294967295",
            "[font]\ndpi=inf",
            "[font]\nsize=nan",
            "[render]\nbsu_timeout_ms=0",
            "[colors]\ncursor='#aé123'",
            "[background]\nfit='unknown'",
        ] {
            let cfg: AppConfig = toml::from_str(input).unwrap();
            assert!(cfg.validate().is_err(), "{input}");
        }
        let win = WindowConfig {
            cols: 4096,
            ..Default::default()
        };
        assert_eq!(win.initial_pixels(10, 22, true).unwrap(), (40960, 792));
        assert!(win.initial_pixels(16, 22, true).is_err());
    }
}
