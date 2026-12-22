use std::path::PathBuf;

use axion_terminal::app::{run, RunOptions};
use axion_terminal::config::{AppConfig, GpuUploadStrategy, RendererChoice, SchedulingPolicy};
use axion_terminal::telemetry::now_ns;

#[cfg(feature = "alloc-track")]
#[global_allocator]
static GLOBAL: axion_terminal::telemetry::CountingAlloc = axion_terminal::telemetry::CountingAlloc;

fn print_help() {
    println!(
        "Axion Term P1.1 — Native Wayland Terminal Emulator (GLES Direct + wl_shm)\n\
         \n\
         USAGE:\n\
           axion-terminal [OPTIONS]\n\
         \n\
         OPTIONS:\n\
           --config <path>          TOML config file\n\
           --renderer auto|gles|shm Graphics backend (default: auto)\n\
           --scheduling adaptive|low-latency|frame-cb\n\
           --gpu-upload adaptive|partial|full|orphan|ring|persistent\n\
           --scissor-dirty          Enable EGL_BUFFER_AGE + GL_SCISSOR_TEST dirty-region draw\n\
           --no-scissor-dirty       Disable scissor and draw the full frame\n\
           --gpu-timer              Enable GL_EXT_disjoint_timer_query GPU execution timing\n\
           --cols <n>               Initial columns (default: 120)\n\
           --rows <n>               Initial rows (default: 36)\n\
           --scrollback <n>         Scrollback lines (0..=64000000, default: 10000)\n\
           --font-size <pt>         Font size in points (6..=48, default: 12.0)\n\
           --sync-fallbacks         Load Fontconfig fallback list synchronously (A/B)\n\
           --bg <path>              Background image path (PNG/JPEG/WebP)\n\
           --bg-brightness <f>      Background brightness (default: 0.45)\n\
           --bg-sync                Decode background synchronously (A/B)\n\
           --bg-max-dim <px>        Max wallpaper dimension (0 = original, default: 0)\n\
           --no-early-pty           Delay PTY spawn until after Wayland/EGL init\n\
           --cmd <command>          Run command via /bin/sh -c instead of default shell\n\
           --mode <mode>            interactive|pty|latency-probe|replay|verify|idle|reopen|resize-storm|hybrid-test\n\
           --payload <path>         Payload file for --mode replay\n\
           --frames <n>             Frame / probe / cycle count (1..=1000000)\n\
           --chunk-bytes <n>        Bytes per replay chunk (default: 4096)\n\
           --interval-ms <n>        Keystroke spacing in --mode latency-probe\n\
           --exit-on-eof            Exit when PTY child terminates (pty mode)\n\
           --dsr-after-eof          Force final visual commit on EOF (pty mode)\n\
           --exit-after-frames <n>  Exit after N committed frames (pty mode)\n\
           --wait-bg                Wait for async wallpaper before exiting (pty mode)\n\
           --idle-ms <n>            Idle measurement duration in ms (default: 5000)\n\
           --simulate-egl-fail      Force EGL init failure to test auto->SHM fallback\n\
           --screenshot <path>      Save captured PNG screenshot\n\
           --json-out <path>        Write JSON telemetry to file\n"
    );
}

fn number<T: std::str::FromStr>(key: &str, value: &str) -> Result<T, String> {
    value
        .parse()
        .map_err(|_| format!("invalid numeric value for {key}"))
}

fn parse_options(args: &[String], process_start_ns: u64) -> Result<Option<RunOptions>, String> {
    // First pass: check --help and --config
    let mut config_path: Option<PathBuf> = None;
    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" => {
                return Ok(None);
            }
            "--config" if i + 1 < args.len() => {
                config_path = Some(PathBuf::from(&args[i + 1]));
                i += 2;
            }
            "--config" => return Err("--config requires a path".into()),
            "--renderer"
            | "--scheduling"
            | "--gpu-upload"
            | "--cols"
            | "--rows"
            | "--scrollback"
            | "--font-size"
            | "--bg"
            | "--bg-brightness"
            | "--bg-max-dim"
            | "--cmd"
            | "-e"
            | "--mode"
            | "--payload"
            | "--frames"
            | "--chunk-bytes"
            | "--interval-ms"
            | "--exit-after-frames"
            | "--idle-ms"
            | "--screenshot"
            | "--json-out" => i += 2,
            _ => i += 1,
        }
    }

    let config = AppConfig::load_or_default(config_path.as_deref())?;
    parse_overrides(args, process_start_ns, config)
}

fn parse_overrides(
    args: &[String],
    process_start_ns: u64,
    mut config: AppConfig,
) -> Result<Option<RunOptions>, String> {
    let mut opts = RunOptions {
        mode: "interactive".into(),
        config: config.clone(),
        cmd: None,
        payload: None,
        frames: 60,
        chunk_bytes: 4096,
        snapshot_per_chunk: true,
        exit_on_eof: false,
        dsr_after_eof: false,
        exit_after_frames: 0,
        wait_bg: false,
        idle_ms: 5000,
        interval_ms: 15,
        simulate_egl_fail: false,
        screenshot: None,
        json_out: None,
        process_start_ns,
    };

    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "--config" => i += 2,
            "--renderer" if i + 1 < args.len() => {
                config.render.renderer = RendererChoice::from_str(&args[i + 1])?;
                i += 2;
            }
            "--scheduling" if i + 1 < args.len() => {
                config.render.scheduling = SchedulingPolicy::from_str(&args[i + 1])?;
                i += 2;
            }
            "--gpu-upload" if i + 1 < args.len() => {
                config.render.gpu_upload = GpuUploadStrategy::from_str(&args[i + 1])?;
                i += 2;
            }
            "--scissor-dirty" => {
                config.render.scissor_dirty = true;
                i += 1;
            }
            "--no-scissor-dirty" => {
                config.render.scissor_dirty = false;
                i += 1;
            }
            "--gpu-timer" => {
                config.render.gpu_timer_queries = true;
                i += 1;
            }
            "--cols" if i + 1 < args.len() => {
                config.window.cols = number(&args[i], &args[i + 1])?;
                i += 2;
            }
            "--rows" if i + 1 < args.len() => {
                config.window.rows = number(&args[i], &args[i + 1])?;
                i += 2;
            }
            "--scrollback" if i + 1 < args.len() => {
                config.window.scrollback = number(&args[i], &args[i + 1])?;
                i += 2;
            }
            "--font-size" if i + 1 < args.len() => {
                config.font.size = number(&args[i], &args[i + 1])?;
                i += 2;
            }
            "--sync-fallbacks" => {
                config.font.async_fallbacks = false;
                i += 1;
            }
            "--bg" if i + 1 < args.len() => {
                config.background.path = Some(args[i + 1].clone());
                i += 2;
            }
            "--bg-brightness" if i + 1 < args.len() => {
                config.background.brightness = number(&args[i], &args[i + 1])?;
                i += 2;
            }
            "--bg-sync" => {
                config.background.sync_load = true;
                i += 1;
            }
            "--bg-max-dim" if i + 1 < args.len() => {
                config.background.downscale_max_dim = number(&args[i], &args[i + 1])?;
                i += 2;
            }
            "--no-early-pty" => {
                config.render.early_pty = false;
                i += 1;
            }
            "--cmd" | "-e" if i + 1 < args.len() => {
                opts.cmd = Some(args[i + 1].clone());
                i += 2;
            }
            "--mode" if i + 1 < args.len() => {
                let mode = &args[i + 1];
                if !matches!(
                    mode.as_str(),
                    "interactive"
                        | "pty"
                        | "latency-probe"
                        | "replay"
                        | "verify"
                        | "idle"
                        | "reopen"
                        | "resize-storm"
                        | "hybrid-test"
                ) {
                    return Err(format!("unknown --mode '{mode}'"));
                }
                opts.mode.clone_from(mode);
                i += 2;
            }
            "--payload" if i + 1 < args.len() => {
                opts.payload = Some(PathBuf::from(&args[i + 1]));
                i += 2;
            }
            "--frames" if i + 1 < args.len() => {
                opts.frames = number(&args[i], &args[i + 1])?;
                i += 2;
            }
            "--chunk-bytes" if i + 1 < args.len() => {
                opts.chunk_bytes = number(&args[i], &args[i + 1])?;
                i += 2;
            }
            "--interval-ms" if i + 1 < args.len() => {
                opts.interval_ms = number(&args[i], &args[i + 1])?;
                i += 2;
            }
            "--exit-on-eof" => {
                opts.exit_on_eof = true;
                i += 1;
            }
            "--dsr-after-eof" => {
                opts.dsr_after_eof = true;
                i += 1;
            }
            "--exit-after-frames" if i + 1 < args.len() => {
                opts.exit_after_frames = number(&args[i], &args[i + 1])?;
                if opts.exit_after_frames == 0 {
                    return Err("--exit-after-frames must be positive".into());
                }
                i += 2;
            }
            "--wait-bg" => {
                opts.wait_bg = true;
                i += 1;
            }
            "--idle-ms" if i + 1 < args.len() => {
                opts.idle_ms = number(&args[i], &args[i + 1])?;
                i += 2;
            }
            "--simulate-egl-fail" => {
                opts.simulate_egl_fail = true;
                i += 1;
            }
            "--screenshot" if i + 1 < args.len() => {
                opts.screenshot = Some(PathBuf::from(&args[i + 1]));
                i += 2;
            }
            "--json-out" if i + 1 < args.len() => {
                opts.json_out = Some(PathBuf::from(&args[i + 1]));
                i += 2;
            }
            other => {
                return Err(format!(
                    "unknown or incomplete argument '{other}' (use --help)"
                ))
            }
        }
    }

    // Replay reserves four vectors and latency-probe retains a sample per frame.
    if !(1..=1_000_000).contains(&opts.frames) {
        return Err("--frames must be in 1..=1000000".into());
    }
    if !(1..=isize::MAX as usize).contains(&opts.chunk_bytes) {
        return Err("--chunk-bytes must be a positive addressable slice length".into());
    }
    if !(1..=i32::MAX as u64).contains(&opts.idle_ms) || opts.interval_ms > i32::MAX as u64 {
        return Err(
            "poll durations must fit i32 milliseconds and --idle-ms must be positive".into(),
        );
    }
    config.validate()?;
    opts.config = config;
    Ok(Some(opts))
}

fn main() {
    let process_start_ns = now_ns();
    let args: Result<Vec<_>, _> = std::env::args_os().map(|arg| arg.into_string()).collect();
    let opts = match args
        .map_err(|_| "arguments must be UTF-8".to_string())
        .and_then(|args| parse_options(&args, process_start_ns))
    {
        Ok(Some(opts)) => opts,
        Ok(None) => return print_help(),
        Err(e) => {
            eprintln!("axion-terminal: {e}");
            std::process::exit(2);
        }
    };
    if let Err(e) = run(opts) {
        eprintln!("axion-terminal error: {e}");
        std::process::exit(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(flags: &[&str]) -> Result<RunOptions, String> {
        let args: Vec<_> = std::iter::once("axion-terminal")
            .chain(flags.iter().copied())
            .map(str::to_owned)
            .collect();
        parse_overrides(&args, 0, AppConfig::default())?.ok_or("unexpected help".into())
    }

    #[test]
    fn invalid_numbers_and_unknown_modes_do_not_start_a_session() {
        for (flag, value) in [
            ("--cols", "0"),
            ("--rows", "65536"),
            ("--cols", "abc"),
            ("--scrollback", "18446744073709551615"),
            ("--font-size", "NaN"),
            ("--bg-brightness", "inf"),
            ("--frames", "0"),
            ("--chunk-bytes", "0"),
            ("--interval-ms", "18446744073709551615"),
            ("--idle-ms", "0"),
            ("--exit-after-frames", "0"),
            ("--mode", "typo"),
            ("--gpu-upload", "typo"),
            ("--scheduling", "typo"),
            ("--renderer", "typo"),
        ] {
            assert!(parse(&[flag, value]).is_err(), "{flag} {value}");
        }
        assert!(parse_options(&["axion-terminal".into(), "--config".into()], 0).is_err());
    }

    #[test]
    fn explicit_full_screen_and_documented_zero_values_survive_parsing() {
        let opts = parse(&[
            "--scissor-dirty",
            "--no-scissor-dirty",
            "--interval-ms",
            "0",
            "--scrollback",
            "0",
            "--bg-max-dim",
            "0",
            "--gpu-upload",
            "full",
        ])
        .unwrap();
        assert!(!opts.config.render.scissor_dirty);
        assert_eq!(
            opts.config.render.gpu_upload,
            GpuUploadStrategy::FullSubData
        );
        assert_eq!(opts.interval_ms, 0);
        assert_eq!(opts.config.window.scrollback, 0);
        assert_eq!(opts.config.background.downscale_max_dim, 0);
    }
}
