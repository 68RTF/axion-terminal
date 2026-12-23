use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use axion_engine::{CursorSnapshot, RenderSnapshot, Terminal, TerminalConfig, TerminalModes};
use serde::Serialize;
use serde_json::json;

use crate::atlas::GlyphAtlas;
use crate::background::AsyncBackground;
use crate::color::Palette;
use crate::config::{AppConfig, BackgroundConfig, SchedulingPolicy};
use crate::font::FontEngine;
use crate::input::{alternate_wheel, encode_focus, local_key, encode_mouse_sgr, encode_paste, TerminalAction};
use crate::pty::PtyChild;
use crate::reference::render_reference_rgba;
use crate::renderer::{RenderFrameParams, Renderer};
use crate::selection::{GridPoint, Selection, SelectionState};
use crate::sync::{snapshot_needs_render, TerminalBridge, TimerFd};
use crate::telemetry::{
    alloc_stats_snapshot, compare_rgba, now_ns, percentile_u64, read_nvidia_state, read_pkg_temp_mc,
    read_proc_mem, read_rusage, save_rgba_png, InputLatencySample,
};
use crate::wayland::{InputEvent, KeyEvent, PointerEvent, WaylandWindow};

#[derive(Clone, Debug)]
pub struct RunOptions {
    pub mode: String,
    pub config: AppConfig,
    pub cmd: Option<String>,
    pub payload: Option<PathBuf>,
    pub frames: usize,
    pub chunk_bytes: usize,
    pub snapshot_per_chunk: bool,
    pub exit_on_eof: bool,
    pub dsr_after_eof: bool,
    pub exit_after_frames: usize,
    pub wait_bg: bool,
    pub idle_ms: u64,
    pub interval_ms: u64,
    pub simulate_egl_fail: bool,
    pub screenshot: Option<PathBuf>,
    pub json_out: Option<PathBuf>,
    pub process_start_ns: u64,
}

fn grid_dims_for_pixels(
    phys_w: u32,
    phys_h: u32,
    pad_x: u32,
    pad_y: u32,
    cell_w: i32,
    cell_h: i32,
) -> (usize, usize) {
    let usable_w = phys_w.saturating_sub(pad_x * 2) as usize;
    let usable_h = phys_h.saturating_sub(pad_y * 2) as usize;
    let cols = (usable_w / cell_w.max(6) as usize).max(2);
    let rows = (usable_h / cell_h.max(10) as usize).max(2);
    (cols, rows)
}

fn write_json_result(path: Option<&Path>, val: &serde_json::Value) -> Result<(), String> {
    let s = serde_json::to_string_pretty(val).unwrap_or_else(|_| "{}".into());
    if let Some(p) = path {
        if let Some(parent) = p.parent() {
            fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
        fs::write(p, &s).map_err(|e| e.to_string())?;
    }
    println!("{s}");
    Ok(())
}

fn snap_contains_ascii(snap: &RenderSnapshot, needle: &str) -> bool {
    let nbytes = needle.as_bytes();
    if nbytes.is_empty() {
        return true;
    }
    let mut row_str = String::with_capacity(snap.cols);
    for r in 0..snap.rows {
        row_str.clear();
        for c in 0..snap.cols {
            if let Some(ch) = snap.cell(r, c).inline_char() {
                row_str.push(ch);
            } else {
                row_str.push(' ');
            }
        }
        if row_str.contains(needle) {
            return true;
        }
    }
    false
}

fn snap_has_non_space(snap: &RenderSnapshot) -> bool {
    for r in 0..snap.rows {
        for c in 0..snap.cols {
            let cell = snap.cell(r, c);
            if cell.grapheme_id().is_some() {
                return true;
            }
            if let Some(ch) = cell.inline_char() {
                if ch != ' ' && ch != '\0' {
                    return true;
                }
            }
        }
    }
    false
}

/// Adaptive low-latency frame scheduler:
/// - In `LowLatency`: commits immediately on fresh input/output without blocking on `wl_surface.frame`.
/// - In `StrictFrameCallback`: behaves like P1.0, always pacing by `wl_surface.frame`.
/// - In `Adaptive`: commits immediately on interactive input edge or quiet period (<2 commits in 20ms),
///   and smoothly engages `wl_surface.frame` pacing during sustained high-rate PTY floods!
struct FrameScheduler {
    policy: SchedulingPolicy,
    recent_commits_ns: [u64; 4],
    commit_head: usize,
    pending_input_edge: bool,
}

impl FrameScheduler {
    fn new(policy: SchedulingPolicy) -> Self {
        Self {
            policy,
            recent_commits_ns: [0; 4],
            commit_head: 0,
            pending_input_edge: false,
        }
    }

    fn note_input(&mut self) {
        self.pending_input_edge = true;
    }

    fn is_burst(&self, now: u64) -> bool {
        let mut recent = 0u32;
        for &ts in &self.recent_commits_ns {
            if ts > 0 && now.saturating_sub(ts) < 20_000_000 {
                recent += 1;
            }
        }
        recent >= 2
    }

    fn can_commit(&self, frame_cb_pending: bool, now: u64) -> bool {
        match self.policy {
            SchedulingPolicy::StrictFrameCallback => !frame_cb_pending,
            SchedulingPolicy::LowLatency => true,
            SchedulingPolicy::Adaptive => {
                if self.pending_input_edge {
                    true
                } else if !frame_cb_pending {
                    true
                } else {
                    !self.is_burst(now)
                }
            }
        }
    }

    fn should_request_frame_cb(&self, now: u64) -> bool {
        match self.policy {
            SchedulingPolicy::StrictFrameCallback => true,
            SchedulingPolicy::LowLatency => false,
            SchedulingPolicy::Adaptive => !self.pending_input_edge && self.is_burst(now),
        }
    }

    fn on_commit(&mut self, commit_ns: u64) {
        self.recent_commits_ns[self.commit_head] = commit_ns;
        self.commit_head = (self.commit_head + 1) % self.recent_commits_ns.len();
        self.pending_input_edge = false;
    }
}

pub fn run(opts: RunOptions) -> Result<(), String> {
    match opts.mode.as_str() {
        "interactive" | "pty" => run_pty_or_interactive(opts),
        "latency-probe" => run_latency_probe(opts),
        "replay" => run_replay(opts),
        "verify" => run_verify(opts),
        "idle" => {
            // Use the real PTY loop, including pending wallpaper and compositor events.
            let mut opts = opts;
            opts.cmd = Some("printf A; exec sleep infinity".into());
            opts.exit_after_frames = 0;
            opts.exit_on_eof = true;
            run_pty_or_interactive(opts)
        }
        "reopen" => run_reopen(opts),
        "resize-storm" => run_resize_storm(opts),
        "hybrid-test" => run_hybrid_test(opts),
        other => Err(format!("unknown --mode '{other}'")),
    }
}

struct ReaderGuard {
    stop: Arc<AtomicBool>,
    wake: Arc<crate::sync::EventFdNotifier>,
    handle: Option<thread::JoinHandle<Result<(), String>>>,
}

impl ReaderGuard {
    fn finish(&mut self) -> Result<(), String> {
        self.stop.store(true, Ordering::Release);
        self.wake.notify_once();
        if let Some(h) = self.handle.take() {
            h.join().map_err(|_| "PTY reader panicked".to_owned())??;
        }
        Ok(())
    }
}
impl Drop for ReaderGuard {
    fn drop(&mut self) {
        if let Err(e) = self.finish() { eprintln!("axion-terminal: {e}"); }
    }
}

// Notify even on an error return or stack unwind. The UI joins the worker
// before inspecting the model again and never continues a failed session.
struct ReaderExit<'a> {
    eof: &'a AtomicBool,
    end: &'a AtomicU64,
    bridge: &'a TerminalBridge,
}
impl Drop for ReaderExit<'_> {
    fn drop(&mut self) {
        self.end.store(now_ns(), Ordering::Relaxed);
        self.eof.store(true, Ordering::Release);
        self.bridge.notifier.notify_once();
    }
}

/// Interactive Fish/shell terminal & PTY DSR benchmark mode (zero code duplication!).
fn run_pty_or_interactive(opts: RunOptions) -> Result<(), String> {
    let t_start = opts.process_start_ns;
    let is_interactive = opts.mode == "interactive";
    let palette = Palette::from_config(&opts.config.colors);

    // 1. Start async wallpaper decoding immediately (in parallel with Wayland + EGL + PTY!)
    let mut bg = AsyncBackground::from_config(&opts.config.background);

    // 2. Load primary font directly (skips Fontconfig via direct path / cache!)
    let mut font = FontEngine::new(&opts.config.font)?;
    let (init_w, init_h) = opts.config.window.initial_pixels(font.metrics.cell_w, font.metrics.cell_h, true)?;

    // 3. Optionally spawn PTY early (overlaps shell fork/exec with Wayland/EGL init!)
    let argv: Vec<String> = if let Some(cmd) = &opts.cmd {
        vec!["/bin/sh".into(), "-c".into(), cmd.clone()]
    } else {
        vec![opts.config.window.shell.clone()]
    };
    let mut early_pty_child = if opts.config.render.early_pty {
        Some(
            PtyChild::spawn(
                &argv,
                opts.config.window.cols as u16,
                opts.config.window.rows as u16,
                init_w as u16,
                init_h as u16,
            )
            .map_err(|e| format!("spawn pty: {e}"))?,
        )
    } else {
        None
    };

    // 4. Connect Wayland & wait for initial xdg_surface.configure
    let mut win = WaylandWindow::connect(
        &opts.config.window.title,
        &opts.config.window.app_id,
        init_w,
        init_h,
    )?;
    win.wait_configured()?;
    if win.state.scale_120 != 120 {
        let eff_dpi = opts.config.font.dpi * win.state.scale_factor();
        font.set_size_and_dpi(font.current_point_size, eff_dpi);
        win.state.scale_changed = false;
    }
    let (mut phys_w, mut phys_h) = win.state.physical_size();
    let (mut cols, mut rows) = grid_dims_for_pixels(
        phys_w,
        phys_h,
        opts.config.window.padding_x,
        opts.config.window.padding_y,
        font.metrics.cell_w,
        font.metrics.cell_h,
    );

    // 5. Initialize renderer (auto: GLES Direct with seamless fallback to wl_shm!)
    let (mut renderer, fell_back_to_shm) = Renderer::init(
        opts.config.render.renderer,
        &opts.config.render,
        &win,
        phys_w,
        phys_h,
        opts.simulate_egl_fail,
    )?;
    if opts.screenshot.is_some() || opts.mode == "verify" {
        if let Renderer::Gles(g) = &mut renderer { g.capture = Some(Vec::new()); }
    }
    let mut atlas = GlyphAtlas::new(1024, 512);

    // 6. Initialize Axion Engine + PTY reader thread (Model D Pull-on-VBlank)
    let pty_child = match early_pty_child.take() {
        Some(p) => {
            if cols != opts.config.window.cols || rows != opts.config.window.rows {
                p.resize(
                    cols as u16,
                    rows as u16,
                    phys_w.min(u16::MAX as u32) as u16,
                    phys_h.min(u16::MAX as u32) as u16,
                );
            }
            Arc::new(p)
        }
        None => Arc::new(
            PtyChild::spawn(
                &argv,
                cols as u16,
                rows as u16,
                phys_w.min(u16::MAX as u32) as u16,
                phys_h.min(u16::MAX as u32) as u16,
            )
            .map_err(|e| format!("spawn pty: {e}"))?,
        ),
    };

    let term = Terminal::new(TerminalConfig { cols, rows, scrollback: opts.config.window.scrollback });
    let bridge = Arc::new(TerminalBridge::new(term));
    let pty_eof = Arc::new(AtomicBool::new(false));
    let pty_bytes_total = Arc::new(AtomicU64::new(0));
    let pty_first_byte_ns = Arc::new(AtomicU64::new(0));
    let pty_eof_ns = Arc::new(AtomicU64::new(0));
    let stop_reader = Arc::new(AtomicBool::new(false));

    let wake = Arc::new(crate::sync::EventFdNotifier::new().map_err(|e|e.to_string())?);
    let reader_handle = {
        let interrupt = wake.clone();
        let b = Arc::clone(&bridge);
        let p = Arc::clone(&pty_child);
        let eof = Arc::clone(&pty_eof);
        let bytes_cnt = Arc::clone(&pty_bytes_total);
        let first_ns = Arc::clone(&pty_first_byte_ns);
        let end_ns = Arc::clone(&pty_eof_ns);
        let stop = Arc::clone(&stop_reader);
        thread::Builder::new()
            .name("axion-pty-reader".into())
            .spawn(move || {
                let _exit = ReaderExit { eof:&eof, end:&end_ns, bridge:&b };
                let mut buf = vec![0u8; 65536];
                let mut fds = [
                    libc::pollfd { fd:p.raw_fd(),events:libc::POLLIN,revents:0 },
                    libc::pollfd { fd:interrupt.raw_fd(),events:libc::POLLIN,revents:0 },
                ];
                while !stop.load(Ordering::Acquire) {
                    if unsafe { libc::poll(fds.as_mut_ptr(),2,-1) } < 0 {
                        let e=std::io::Error::last_os_error();
                        if e.kind()==std::io::ErrorKind::Interrupted { continue; }
                        return Err(format!("PTY poll: {e}"));
                    }
                    if fds[1].revents != 0 { break; }
                    for _ in 0..8 {
                        match p.read_nonblock(&mut buf) {
                            Ok(Some(0)) => return Ok(()),
                            Ok(None) => break,
                            Ok(Some(n)) => {
                                let now = now_ns();
                                let _ = first_ns.compare_exchange(0, now, Ordering::Relaxed, Ordering::Relaxed);
                                bytes_cnt.fetch_add(n as u64, Ordering::Relaxed);
                                let resp = b.feed_bytes(&buf[..n], now);
                                if !resp.is_empty() {
                                    match p.write_all_nonblock(&resp) {
                                        Ok(()) => {}
                                        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                                            // Backpressure on child not reading: drop response without killing session.
                                        }
                                        Err(e) => return Err(format!("PTY response: {e}")),
                                    }
                                }
                            }
                            Err(e) if e.kind()==std::io::ErrorKind::Interrupted => continue,
                            Err(e) => return Err(format!("PTY read: {e}")),
                        }
                    }
                }
                Ok(())
            })
            .map_err(|e| format!("spawn pty thread: {e}"))?
    };
    let mut reader = ReaderGuard { stop:stop_reader, wake, handle:Some(reader_handle) };

    // 7. Timers for zero-polling key repeat & BSU (?2026) watchdog
    let repeat_timer = TimerFd::new().map_err(|e| format!("repeat timerfd: {e}"))?;
    let bsu_timer = TimerFd::new().map_err(|e| format!("bsu timerfd: {e}"))?;
    let mut held_key: Option<KeyEvent> = None;
    let mut bsu_armed = false;

    let mut snap = RenderSnapshot::default();
    let mut prev_cursor: Option<CursorSnapshot>;
    let mut prev_reverse: Option<bool>;
    let mut viewport_offset: usize = 0;
    let mut selection = SelectionState::default();
    let mut mouse_button = None;
    let mut pointer_xy = (0.0f64, 0.0f64);
    let mut pointer_cell = GridPoint { col: 0, row: 0 };
    let mut force_full: bool;

    let mut scheduler = FrameScheduler::new(opts.config.render.scheduling);
    let mut frames_rendered: usize = 0;
    let idle_mode = opts.mode == "idle";
    let mut idle_sample = None;
    let mut idle_wakeups = 0u64;
    let first_commit_ns: u64;
    let mut first_text_ns: u64 = 0;
    let mut bg_uploaded_ns: u64 = 0;
    let mut fully_styled_ns: u64 = 0;
    if is_interactive {
        win.state.trace_presentations = false;
    }
    const MAX_TELEMETRY_SAMPLES: usize = 16_384;
    let mut frame_preps: Vec<u64> = Vec::with_capacity(256);
    let mut frame_totals: Vec<u64> = Vec::with_capacity(256);
    let mut gpu_execs: Vec<u64> = Vec::with_capacity(256);
    let mut frame_ring_idx: usize = 0;
    let mut gpu_ring_idx: usize = 0;

    let alloc_before = alloc_stats_snapshot();

    // Initial first commit immediately after configure!
    {
        while bridge.try_pull_snapshot(&mut snap, viewport_offset, opts.config.render.bsu_timeout_ms).is_none() {
            if win.state.closed { return Ok(()); }
            if pty_eof.load(Ordering::Acquire) { reader.finish()?; }
            let start = bridge.sync_started_ns.load(Ordering::Acquire);
            let remaining = opts.config.render.bsu_timeout_ms.saturating_sub(now_ns().saturating_sub(start)/1_000_000);
            win.poll_fds(&[bridge.notifier.raw_fd()],remaining as i32)?;
        }
        let st = renderer.render_frame(RenderFrameParams {
            win: &mut win,
            snap: &snap,
            font: &mut font,
            atlas: &mut atlas,
            palette: &palette,
            bg: bg.as_mut(),
            selection: selection.visible(&snap),
            pad_x: opts.config.window.padding_x,
            pad_y: opts.config.window.padding_y,
            force_full: true,
            request_frame_cb: scheduler.should_request_frame_cb(now_ns()),
        })?;
        first_commit_ns = st.commit_ns;
        scheduler.on_commit(st.commit_ns);
        prev_cursor = Some(snap.cursor);
        prev_reverse = Some(snap.reverse_video);
        frames_rendered += 1;
        force_full = false;
        if snap_has_non_space(&snap) {
            first_text_ns = st.commit_ns;
        }
        if st.bg_uploaded_this_frame {
            bg_uploaded_ns = st.commit_ns;
        }
        let bg_done = bg.as_ref().map_or(true, |b| !b.is_loading() && !b.is_ready());
        if bg_done {
            fully_styled_ns = st.commit_ns;
        }
    }

    let extra_fds = [
        bridge.notifier.raw_fd(),
        repeat_timer.raw_fd(),
        bsu_timer.raw_fd(),
        bg.as_ref().and_then(|b|b.completion.as_ref()).map_or(-1, |n|n.raw_fd()),
    ];

    loop {
        if win.state.closed {
            break;
        }
        win.dispatch_pending_and_read()?;
        if win.state.closed { break; }
        while let Some(txt) = win.take_paste() {
            if !txt.is_empty() {
                let bytes = encode_paste(&txt, bridge.modes());
                match pty_child.write_all_nonblock(&bytes) {
                    Ok(()) => {
                        force_full |= selection.clear() || viewport_offset != 0;
                        viewport_offset = 0;
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        eprintln!("paste skipped: PTY input queue full");
                    }
                    Err(e) => return Err(format!("paste: {e}")),
                }
            }
        }
        if pty_eof.load(Ordering::Acquire) { reader.finish()?; }
        if is_interactive { win.state.presentations.clear(); }

        // Check fractional scale or window resize
        let mut need_resize = false;
        if win.state.scale_changed {
            win.state.scale_changed = false;
            let eff_dpi = opts.config.font.dpi * win.state.scale_factor();
            if font.set_size_and_dpi(font.current_point_size, eff_dpi) {
                atlas.clear();
            }
            need_resize = true;
        }
        if win.state.resized {
            win.state.resized = false;
            need_resize = true;
        }
        if need_resize {
            win.apply_viewport();
            let (nw, nh) = win.state.physical_size();
            if nw != phys_w || nh != phys_h {
                phys_w = nw;
                phys_h = nh;
                renderer.resize(&win, phys_w, phys_h)?;
            }
            let (nc, nr) = grid_dims_for_pixels(
                phys_w,
                phys_h,
                opts.config.window.padding_x,
                opts.config.window.padding_y,
                font.metrics.cell_w,
                font.metrics.cell_h,
            );
            if nc != cols || nr != rows {
                cols = nc;
                rows = nr;
                {
                    let mut t = bridge.term.lock();
                    t.resize(cols, rows);
                }
                pty_child.resize(
                    cols as u16,
                    rows as u16,
                    phys_w.min(u16::MAX as u32) as u16,
                    phys_h.min(u16::MAX as u32) as u16,
                );
                selection.clear();
                viewport_offset = 0;
            }
            force_full = true;
        }

        if std::mem::take(&mut win.state.repeat_cancelled) || !win.state.focused || win.state.repeat_rate == 0
            || held_key.as_ref().is_some_and(|hk| win.state.pending_release(hk.keycode)) {
            if held_key.take().is_some() { repeat_timer.disarm(); }
        }
        // Focus events (?1004)
        if let Some(foc) = win.state.focus_changed.take() {
            let modes = bridge.modes();
            if let Some(seq) = encode_focus(foc, modes) {
                pty_child.write_all_nonblock(&seq).map_err(|e| format!("PTY input: {e}"))?;
            }
        }

        // A release and Ctrl+C may arrive in the same Wayland dispatch. Process
        // them in wire order, with the modifiers in effect at each event.
        while let Some(event) = win.state.input_events.pop_front() {
            let (pev, mods) = match event {
                InputEvent::Key(ev) => {
                    if !ev.pressed {
                        if held_key.as_ref().is_some_and(|k| k.keycode == ev.keycode) {
                            held_key = None;
                            repeat_timer.disarm();
                        }
                        continue;
                    }
                    scheduler.note_input();
                    let action = local_key(ev.sym, ev.fallback_sym, &ev.utf8, ev.mods, bridge.modes(),
                        opts.config.window.windows_clipboard, selection.selected());
                    let repeatable = matches!(action, TerminalAction::SendBytes(_) |
                        TerminalAction::ScrollPageUp | TerminalAction::ScrollPageDown);
                    handle_terminal_action(
                        action, &pty_child, &mut win, &bridge, &snap, &mut selection,
                        &mut viewport_offset, &mut font, &mut atlas, &mut cols, &mut rows,
                        phys_w, phys_h, &opts.config, &mut force_full,
                    )?;
                    if repeatable && win.state.focused && ev.repeatable && win.state.repeat_rate > 0 && !ev.mods.ctrl {
                        held_key = Some(ev);
                        repeat_timer.arm_repeat(win.state.repeat_delay_ms, win.state.repeat_rate);
                    }
                    continue;
                }
                InputEvent::Pointer(pev, mods) => (pev, mods),
            };
            let scale = win.state.scale_factor();
            let cw = font.metrics.cell_w.max(6) as f64;
            let ch = font.metrics.cell_h.max(10) as f64;
            let grid_y = |y: f64| (y * scale - opts.config.window.padding_y as f64) / ch;
            let previous = pointer_cell;
            if let PointerEvent::Motion { x, y } = pev { pointer_xy = (x, y); }
            let c = (((pointer_xy.0 * scale - opts.config.window.padding_x as f64) / cw) as usize).min(cols - 1);
            let r = (grid_y(pointer_xy.1) as usize).min(rows - 1);
            pointer_cell = GridPoint { col: c, row: r };
            match pev {
                PointerEvent::Cancel => {
                    mouse_button = None;
                    if selection.dragging() { force_full |= selection.clear(); }
                }
                PointerEvent::Motion { y, .. } => {
                    if selection.dragging() {
                        let point = history_point(&snap, viewport_offset, pointer_cell);
                        force_full |= selection.extend(&snap, point);
                        selection.edge(grid_y(y), rows, now_ns());
                    } else if previous != pointer_cell && !mods.shift {
                        let modes = bridge.modes();
                        if modes.contains(TerminalModes::MOUSE_MOTION)
                            || (mouse_button.is_some() && modes.contains(TerminalModes::MOUSE_DRAG)) {
                            if let Some(seq) = encode_mouse_sgr(32 + mouse_button.unwrap_or(3), c, r, true, mods, modes) {
                                pty_child.write_all_nonblock(&seq).map_err(|e|format!("PTY motion: {e}"))?;
                            }
                        }
                    }
                }
                PointerEvent::Button { button, pressed, time_ms, .. } => {
                    scheduler.note_input();
                    let modes = bridge.modes();
                    let bcode = match button { 272 => 0, 274 => 1, 273 => 2, _ => continue };
                    // Finish the gesture where it started, even if Shift changed mid-drag.
                    let report = modes.contains(TerminalModes::MOUSE_REPORT) &&
                        if pressed { !mods.shift && !selection.dragging() } else { mouse_button == Some(bcode) };
                    if !pressed && mouse_button == Some(bcode) { mouse_button = None; }
                    if report {
                        if pressed { mouse_button = Some(bcode); }
                        if let Some(seq) = encode_mouse_sgr(bcode, c, r, pressed, mods, modes) {
                            pty_child.write_all_nonblock(&seq).map_err(|e| format!("PTY input: {e}"))?;
                        }
                    } else if button == 272 {
                        if pressed && (cols, rows) == (snap.cols, snap.rows) {
                            selection.press(&snap, history_point(&snap, viewport_offset, pointer_cell), time_ms);
                            force_full = true;
                        } else if !pressed && selection.dragging() {
                            selection.release();
                            offer_primary(&mut win, &bridge, &snap, &mut selection);
                            force_full = true;
                        }
                    } else if button == 274 && pressed {
                        win.request_primary_selection();
                    } else if button == 273 && pressed && opts.config.window.windows_clipboard && !selection.dragging() {
                        if selection.selected() {
                            force_full |= copy_selection(&mut win, &bridge, &snap, &mut selection);
                        } else {
                            win.request_clipboard();
                        }
                    }
                }
                PointerEvent::AxisVertical { value } => {
                    if value == 0.0 { continue; }
                    scheduler.note_input();
                    let modes = bridge.modes();
                    let local = mods.shift || selection.dragging();
                    if modes.contains(TerminalModes::MOUSE_REPORT) && !local {
                        let bcode = if value < 0.0 { 64 } else { 65 };
                        if let Some(seq) = encode_mouse_sgr(bcode, c, r, true, mods, modes) {
                            pty_child.write_all_nonblock(&seq).map_err(|e| format!("PTY input: {e}"))?;
                        }
                    } else if let Some(seq) = alternate_wheel(modes, local, value < 0.0) {
                        pty_child.write_all_nonblock(&seq).map_err(|e| format!("PTY input: {e}"))?;
                    } else {
                        let delta = if value < 0.0 { 3 } else { -3 };
                        let old = viewport_offset;
                        viewport_offset = old.saturating_add_signed(delta).min(snap.total_scrollback);
                        force_full |= viewport_offset != old;
                    }
                }
            }
            if selection.dragging() && matches!(pev, PointerEvent::AxisVertical { .. }) {
                force_full |= selection.extend(&snap, history_point(&snap, viewport_offset, pointer_cell));
            }
        }
        if selection.tick(now_ns(), &mut viewport_offset, snap.total_scrollback) {
            selection.extend(&snap, history_point(&snap, viewport_offset, pointer_cell));
            force_full = true;
        }

        // Check BSU (?2026) synchronized output state
        let in_bsu = bridge.sync_output_active.load(Ordering::Acquire);
        let bsu_timed_out = if in_bsu {
            let started = bridge.sync_started_ns.load(Ordering::Relaxed);
            let elapsed_ms = now_ns().saturating_sub(started) / 1_000_000;
            if elapsed_ms >= opts.config.render.bsu_timeout_ms {
                true
            } else {
                if !bsu_armed {
                    bsu_timer.arm_oneshot_ms(opts.config.render.bsu_timeout_ms - elapsed_ms);
                    bsu_armed = true;
                }
                false
            }
        } else {
            if bsu_armed {
                bsu_timer.disarm();
                bsu_armed = false;
            }
            false
        };

        // Check whether async wallpaper has just become ready
        let bg_ready_now = bg.as_ref().map_or(false, |b| b.is_ready());
        let bg_still_loading = bg.as_ref().map_or(false, |b| b.is_loading());
        let pty_dirty = bridge.dirty_updates.load(Ordering::Acquire) > 0;

        let want_render = (force_full || bg_ready_now || pty_dirty) && (!in_bsu || bsu_timed_out);
        let now = now_ns();

        let ending = pty_eof.load(Ordering::Acquire) && (is_interactive || opts.exit_on_eof);
        // Final output must not depend on a compositor frame callback.
        // SHM still waits for release with a bounded deadline in render_frame.
        let can_draw = ending || (!matches!(&renderer, Renderer::Shm(shm) if !shm.can_render())
            && scheduler.can_commit(win.state.frame_callback_pending, now));
        if want_render && can_draw {
            let old_epoch = snap.screen_epoch;
            if !bridge.pull_interactive(&mut snap, viewport_offset, opts.config.render.bsu_timeout_ms) {
                let started = bridge.sync_started_ns.load(Ordering::Relaxed);
                let elapsed_ms = now_ns().saturating_sub(started) / 1_000_000;
                if elapsed_ms < opts.config.render.bsu_timeout_ms {
                    bsu_timer.arm_oneshot_ms(opts.config.render.bsu_timeout_ms - elapsed_ms);
                    bsu_armed = true;
                }
                // Fall through to poll_fds instead of spinning when BSU starts mid-iteration.
            } else {
                viewport_offset = snap.viewport_offset;
                force_full |= selection.reconcile(&snap, old_epoch);
                if selection.dragging() {
                    force_full |= selection.extend(&snap, history_point(&snap, viewport_offset, pointer_cell));
                }
                let needs = force_full
                    || bg_ready_now
                    || snapshot_needs_render(&snap, prev_cursor, prev_reverse);
                if needs {
                    let st = renderer.render_frame(RenderFrameParams {
                        win: &mut win,
                        snap: &snap,
                        font: &mut font,
                        atlas: &mut atlas,
                        palette: &palette,
                        bg: bg.as_mut(),
                        selection: selection.visible(&snap),
                        pad_x: opts.config.window.padding_x,
                        pad_y: opts.config.window.padding_y,
                        force_full,
                        request_frame_cb: scheduler.should_request_frame_cb(now),
                    })?;
                    scheduler.on_commit(st.commit_ns);
                    prev_cursor = Some(snap.cursor);
                    prev_reverse = Some(snap.reverse_video);
                    force_full = false;
                    frames_rendered += 1;
                    if !is_interactive {
                        if frame_preps.len() < MAX_TELEMETRY_SAMPLES {
                            frame_preps.push(st.prep_us);
                            frame_totals.push(st.total_us);
                        } else {
                            frame_preps[frame_ring_idx] = st.prep_us;
                            frame_totals[frame_ring_idx] = st.total_us;
                            frame_ring_idx = (frame_ring_idx + 1) % MAX_TELEMETRY_SAMPLES;
                        }
                        if let Some(g) = st.gpu_exec_us {
                            if gpu_execs.len() < MAX_TELEMETRY_SAMPLES {
                                gpu_execs.push(g);
                            } else {
                                gpu_execs[gpu_ring_idx] = g;
                                gpu_ring_idx = (gpu_ring_idx + 1) % MAX_TELEMETRY_SAMPLES;
                            }
                        }
                    }
                    if first_text_ns == 0 && snap_has_non_space(&snap) {
                        first_text_ns = st.commit_ns;
                    }
                    if st.bg_uploaded_this_frame && bg_uploaded_ns == 0 {
                        bg_uploaded_ns = st.commit_ns;
                    }
                    if fully_styled_ns == 0 && (!bg_still_loading && !bg.as_ref().map_or(false, |b| b.is_ready())) {
                        fully_styled_ns = st.commit_ns;
                    }
                }
            }
        }

        // Check exit conditions
        let child_eof = pty_eof.load(Ordering::Acquire);
        if !is_interactive {
            let bg_ok = !opts.wait_bg || (!bg_still_loading && !bg.as_ref().map_or(false, |b| b.is_ready()));
            if opts.exit_after_frames > 0 && frames_rendered >= opts.exit_after_frames && bg_ok {
                break;
            }
            if opts.exit_on_eof && child_eof && bridge.dirty_updates.load(Ordering::Acquire) == 0 && bg_ok {
                if opts.dsr_after_eof {
                    // Force one final render to guarantee all PTY bytes are visually committed!
                    let (_, _, _, _, _) = bridge.pull_snapshot(&mut snap, viewport_offset);
                    let st = renderer.render_frame(RenderFrameParams {
                        win: &mut win,
                        snap: &snap,
                        font: &mut font,
                        atlas: &mut atlas,
                        palette: &palette,
                        bg: bg.as_mut(),
                        selection: selection.visible(&snap),
                        pad_x: opts.config.window.padding_x,
                        pad_y: opts.config.window.padding_y,
                        force_full: false,
                        request_frame_cb: false,
                    })?;
                    frames_rendered += 1;
                    if first_text_ns == 0 && snap_has_non_space(&snap) {
                        first_text_ns = st.commit_ns;
                    }
                }
                break;
            }
        } else if child_eof && bridge.dirty_updates.load(Ordering::Acquire) == 0 {
            break;
        }

        // Sleep event-driven: `-1` (infinite zero-wakeup sleep!) when completely idle!
        if win.state.closed { break; }
        // A callback may be suppressed while occluded. Adaptive pacing
        // expires after 20 ms, even in the absence of another event.
        let mut timeout_ms = if want_render && win.state.frame_callback_pending
            && opts.config.render.scheduling == SchedulingPolicy::Adaptive
            && scheduler.is_burst(now_ns()) { 20 } else { -1 };
        if idle_mode {
            let now = now_ns();
            if first_text_ns != 0 && !bg_still_loading && !bg.as_ref().is_some_and(|b| b.is_ready()) {
                idle_sample.get_or_insert_with(|| (now, frames_rendered, read_rusage()));
            }
            let deadline = match idle_sample {
                Some((start, _, _)) => start + opts.idle_ms.max(1000) * 1_000_000,
                None => t_start + 10_000_000_000,
            };
            if now >= deadline { break; }
            let remaining = (deadline - now).div_ceil(1_000_000) as i32;
            if timeout_ms < 0 || remaining < timeout_ms { timeout_ms = remaining; }
        }
        if let Some(ms) = selection.timeout_ms(now_ns()) {
            if timeout_ms < 0 || ms < timeout_ms { timeout_ms = ms; }
        }
        let mask = win.poll_fds(&extra_fds, timeout_ms)?;
        if idle_sample.is_some() { idle_wakeups += 1; }
        if mask & 8 != 0 {
            if let Some(done) = bg.as_ref().and_then(|b|b.completion.as_ref()) { done.drain(); }
        }
        if std::mem::take(&mut win.state.repeat_cancelled) || !win.state.focused || win.state.repeat_rate == 0
            || held_key.as_ref().is_some_and(|hk| win.state.pending_release(hk.keycode)) {
            if held_key.take().is_some() { repeat_timer.disarm(); }
        }
        if (mask & 1) != 0 {
            bridge.notifier.drain();
        }
        if (mask & 2) != 0 {
            let ticks = repeat_timer.drain();
            if ticks > 0 {
                if let Some(hk) = held_key.clone() {
                    scheduler.note_input();
                    let modes = bridge.modes();
                    let act = local_key(hk.sym, hk.fallback_sym, &hk.utf8, hk.mods, modes,
                        opts.config.window.windows_clipboard, selection.selected());
                    handle_terminal_action(
                        act,
                        &pty_child,
                        &mut win,
                        &bridge,
                        &snap,
                        &mut selection,
                        &mut viewport_offset,
                        &mut font,
                        &mut atlas,
                        &mut cols,
                        &mut rows,
                        phys_w,
                        phys_h,
                        &opts.config,
                        &mut force_full,
                    )?;
                }
            }
        }
        if (mask & 4) != 0 {
            let _ = bsu_timer.drain();
            bsu_armed = false;
        }
    }

    if idle_mode {
        let end = now_ns();
        let usage = read_rusage();
        let (start, first_frame, base) = idle_sample.ok_or("idle measurement failed to start")?;
        if end - start < opts.idle_ms.max(1000) * 1_000_000 {
            return Err("idle measurement interrupted".into());
        }
        reader.finish()?;
        pty_child.finish_writer().map_err(|e|format!("PTY writer: {e}"))?;
        let mem = read_proc_mem();
        let nv = read_nvidia_state();
        return write_json_result(opts.json_out.as_deref(), &json!({
            "mode":"idle", "renderer":renderer.name(), "wall_ms":(end-start) as f64/1e6,
            "frames_during_idle":frames_rendered-first_frame, "poll_wakeups":idle_wakeups,
            "cpu_user_us":usage.user_us.saturating_sub(base.user_us),
            "cpu_sys_us":usage.sys_us.saturating_sub(base.sys_us),
            "vol_cs":usage.vol_cs.saturating_sub(base.vol_cs),
            "invol_cs":usage.invol_cs.saturating_sub(base.invol_cs),
            "rss_kib":mem.rss_kib, "pss_kib":mem.pss_kib, "uss_kib":mem.uss_kib,
            "nvidia_status":nv.status, "nvidia_active_ms":nv.active_ms,
        }));
    }

    // Drain any pending presentation feedback briefly in benchmark mode
    if !is_interactive {
        for _ in 0..4 {
            let _ = win.poll_fds(&[], 5);
        }
    }
    if let Some(sp) = &opts.screenshot {
        let (w,h,rgba) = renderer.capture_rgba()?;
        save_rgba_png(sp, &rgba, w, h)?;
    }

    reader.finish()?;
    pty_child.finish_writer().map_err(|e|format!("PTY writer: {e}"))?;

    if !is_interactive {
        let mem = read_proc_mem();
        let ru = read_rusage();
        let nv = read_nvidia_state();
        let alloc_after = alloc_stats_snapshot();
        let total_bytes = pty_bytes_total.load(Ordering::Relaxed);
        let t_first_b = pty_first_byte_ns.load(Ordering::Relaxed);
        let t_eof = pty_eof_ns.load(Ordering::Relaxed);
        let pty_dur_s = if t_eof > t_first_b && t_first_b > 0 {
            (t_eof - t_first_b) as f64 / 1e9
        } else {
            0.0
        };
        let pty_mib_s = if pty_dur_s > 0.0 {
            (total_bytes as f64 / (1024.0 * 1024.0)) / pty_dur_s
        } else {
            0.0
        };
        let pres_lats: Vec<u64> = win.state.presentations.iter().map(|p| p.latency_us).collect();
        let res = json!({
            "mode": opts.mode,
            "renderer": renderer.name(),
            "fell_back_to_shm": fell_back_to_shm || (opts.config.render.renderer == crate::config::RendererChoice::Auto && !renderer.is_gles()),
            "cols": cols,
            "rows": rows,
            "phys_w": phys_w,
            "phys_h": phys_h,
            "scale_120": win.state.scale_120,
            "frames": frames_rendered,
            "first_commit_ms": (first_commit_ns.saturating_sub(t_start)) as f64 / 1e6,
            "first_text_ms": if first_text_ns > 0 { Some((first_text_ns.saturating_sub(t_start)) as f64 / 1e6) } else { None },
            "bg_uploaded_ms": if bg_uploaded_ns > 0 { Some((bg_uploaded_ns.saturating_sub(t_start)) as f64 / 1e6) } else { None },
            "fully_styled_ms": if fully_styled_ns > 0 { Some((fully_styled_ns.saturating_sub(t_start)) as f64 / 1e6) } else { None },
            "pty_bytes": total_bytes,
            "pty_dur_s": pty_dur_s,
            "pty_mib_s": pty_mib_s,
            "frame_prep_p50_us": percentile_u64(&frame_preps, 0.50),
            "frame_total_p50_us": percentile_u64(&frame_totals, 0.50),
            "gpu_exec_p50_us": if gpu_execs.is_empty() { None } else { Some(percentile_u64(&gpu_execs, 0.50)) },
            "present_count": pres_lats.len(),
            "commit_to_present_p50_us": percentile_u64(&pres_lats, 0.50),
            "rss_kib": mem.rss_kib,
            "pss_kib": mem.pss_kib,
            "uss_kib": mem.uss_kib,
            "user_us": ru.user_us,
            "sys_us": ru.sys_us,
            "vol_cs": ru.vol_cs,
            "invol_cs": ru.invol_cs,
            "alloc_delta": alloc_after.allocs.saturating_sub(alloc_before.allocs),
            "realloc_delta": alloc_after.reallocs.saturating_sub(alloc_before.reallocs),
            "live_bytes": alloc_after.live_bytes,
            "pkg_temp_mc": read_pkg_temp_mc(),
            "nvidia_status": nv.status,
            "nvidia_active_ms": nv.active_ms,
        });
        write_json_result(opts.json_out.as_deref(), &res)?;
    }
    Ok(())
}

fn history_point(snap: &RenderSnapshot, offset: usize, point: GridPoint) -> GridPoint {
    GridPoint { row: snap.live_top() - offset + point.row, ..point }
}

fn offer_primary(win: &mut WaylandWindow, bridge: &TerminalBridge, snap: &RenderSnapshot, selection: &mut SelectionState) {
    if let Some(text) = selection.text(snap, &bridge.term) {
        win.set_primary_selection(text);
    }
}

fn copy_selection(win: &mut WaylandWindow, bridge: &TerminalBridge, snap: &RenderSnapshot, selection: &mut SelectionState) -> bool {
    if selection.selected() && selection.text(snap, &bridge.term).is_some_and(|text| win.set_clipboard(text)) {
        return selection.clear();
    }
    false
}

#[allow(clippy::too_many_arguments)]
fn handle_terminal_action(
    action: TerminalAction,
    pty: &PtyChild,
    win: &mut WaylandWindow,
    bridge: &TerminalBridge,
    snap: &RenderSnapshot,
    selection: &mut SelectionState,
    viewport_offset: &mut usize,
    font: &mut FontEngine,
    atlas: &mut GlyphAtlas,
    cols: &mut usize,
    rows: &mut usize,
    phys_w: u32,
    phys_h: u32,
    cfg: &AppConfig,
    force_full: &mut bool,
) -> Result<(), String> {
    match action {
        TerminalAction::SendBytes(bytes) => {
            *force_full |= selection.clear() || *viewport_offset != 0;
            *viewport_offset = 0;
            pty.write_all_nonblock(&bytes).map_err(|e| format!("PTY input: {e}"))?;
        }
        TerminalAction::SelectAll => {
            selection.select_all(snap);
            offer_primary(win, bridge, snap, selection);
            *force_full = true;
        }
        TerminalAction::ClearSelection => *force_full |= selection.clear(),
        TerminalAction::CopyClipboard => *force_full |= copy_selection(win, bridge, snap, selection),
        TerminalAction::PasteClipboard => win.request_clipboard(),
        TerminalAction::ScrollPageUp => {
            let page = (*rows / 2).max(1);
            *viewport_offset = (*viewport_offset + page).min(snap.total_scrollback);
            *force_full = true;
        }
        TerminalAction::ScrollPageDown => {
            let page = (*rows / 2).max(1);
            *viewport_offset = viewport_offset.saturating_sub(page);
            *force_full = true;
        }
        TerminalAction::ZoomIn | TerminalAction::ZoomOut | TerminalAction::ZoomReset => {
            let next_pt = match action {
                TerminalAction::ZoomIn => font.current_point_size + 1.0,
                TerminalAction::ZoomOut => font.current_point_size - 1.0,
                TerminalAction::ZoomReset => font.base_point_size,
                _ => font.current_point_size,
            };
            if font.set_size_and_dpi(next_pt, font.current_dpi) {
                atlas.clear();
                let (nc, nr) = grid_dims_for_pixels(
                    phys_w,
                    phys_h,
                    cfg.window.padding_x,
                    cfg.window.padding_y,
                    font.metrics.cell_w,
                    font.metrics.cell_h,
                );
                if nc != *cols || nr != *rows {
                    *cols = nc;
                    *rows = nr;
                    bridge.term.lock().resize(*cols, *rows);
                    pty.resize(
                        *cols as u16,
                        *rows as u16,
                        phys_w.min(u16::MAX as u32) as u16,
                        phys_h.min(u16::MAX as u32) as u16,
                    );
                    selection.clear();
                    *viewport_offset = 0;
                }
                *force_full = true;
            }
        }
        TerminalAction::None => {}
    }
    Ok(())
}

/// Section 4: Stage-by-stage input-to-presentation latency probe with sentinel verification!
fn run_latency_probe(opts: RunOptions) -> Result<(), String> {
    let palette = Palette::from_config(&opts.config.colors);
    let mut font = FontEngine::new(&opts.config.font)?;
    let (init_w, init_h) = opts.config.window.initial_pixels(font.metrics.cell_w, font.metrics.cell_h, false)?;
    let mut win = WaylandWindow::connect("Axion Latency Probe", &opts.config.window.app_id, init_w, init_h)?;
    win.wait_configured()?;
    let (phys_w, phys_h) = win.state.physical_size();
    let (cols, rows) = grid_dims_for_pixels(phys_w, phys_h, 0, 0, font.metrics.cell_w, font.metrics.cell_h);
    let (mut renderer, _) = Renderer::init(
        opts.config.render.renderer,
        &opts.config.render,
        &win,
        phys_w,
        phys_h,
        opts.simulate_egl_fail,
    )?;
    let mut atlas = GlyphAtlas::new(1024, 512);

    // Spawn a minimal raw-mode PTY echo helper (zero shell startup overhead, instant 1-line echo!)
    let py_echo = "import sys, os, termios; fd=0; a=termios.tcgetattr(fd); a[3]&=~(termios.ECHO|termios.ICANON); termios.tcsetattr(fd, termios.TCSANOW, a); os.write(1, b'READY\\n')\nwhile True:\n d=os.read(fd, 128)\n if not d: break\n os.write(1, b'\\x1b[2J\\x1b[H\\x1b[38;2;166;227;161m' + d + b'\\x1b[0m')\n";
    let argv = vec!["python3".into(), "-u".into(), "-c".into(), py_echo.into()];
    let pty = Arc::new(PtyChild::spawn(&argv, cols as u16, rows as u16, phys_w as u16, phys_h as u16).map_err(|e| e.to_string())?);
    let bridge = Arc::new(TerminalBridge::new(Terminal::new(TerminalConfig { cols, rows, scrollback: 1000 })));
    let stop = Arc::new(AtomicBool::new(false));

    let reader = {
        let b = Arc::clone(&bridge);
        let p = Arc::clone(&pty);
        let stp = Arc::clone(&stop);
        thread::spawn(move || {
            let mut buf = [0u8; 4096];
            let fd = p.raw_fd();
            while !stp.load(Ordering::Relaxed) {
                let mut pfd = libc::pollfd { fd, events: libc::POLLIN, revents: 0 };
                if unsafe { libc::poll(&mut pfd, 1, 20) } > 0 {
                    if let Ok(Some(n)) = p.read_nonblock(&mut buf) {
                        if n == 0 { break; }
                        let ts = now_ns();
                        let _ = b.feed_bytes(&buf[..n], ts);
                    }
                }
            }
            Ok(())
        })
    };

    let mut reader = ReaderGuard {
        stop, wake: Arc::new(crate::sync::EventFdNotifier::new().map_err(|e|e.to_string())?),
        handle:Some(reader),
    };
    // Wait for READY banner from echo child
    let mut snap = RenderSnapshot::default();
    let deadline = now_ns() + 3_000_000_000;
    while now_ns() < deadline {
        let _ = bridge.pull_snapshot(&mut snap, 0);
        if snap_contains_ascii(&snap, "READY") {
            break;
        }
        thread::sleep(Duration::from_millis(2));
    }

    if let Renderer::Gles(g) = &mut renderer { g.trace_timers = true; }
    // Warm up renderer (5 frames)
    let mut scheduler = FrameScheduler::new(opts.config.render.scheduling);
    for _ in 0..5 {
        let _ = bridge.pull_snapshot(&mut snap, 0);
        let st = renderer.render_frame(RenderFrameParams {
            win: &mut win,
            snap: &snap,
            font: &mut font,
            atlas: &mut atlas,
            palette: &palette,
            bg: None,
            selection: None,
            pad_x: 0,
            pad_y: 0,
            force_full: true,
            request_frame_cb: true,
        })?;
        scheduler.on_commit(st.commit_ns);
        let _ = win.poll_fds(&[], 12);
    }
    win.state.presentations.clear();
    win.state.trace_discards = true;

    let count = opts.frames.max(10);
    let mut samples: Vec<InputLatencySample> = Vec::with_capacity(count);
    let efd = [bridge.notifier.raw_fd()];

    for seq in 0..(count as u64) {
        // Optional inter-keystroke spacing (simulates human typing or rapid keystroke bursts!)
        if opts.interval_ms > 0 {
            let target = now_ns() + opts.interval_ms * 1_000_000;
            while now_ns() < target {
                let rem_ms = ((target.saturating_sub(now_ns())) / 1_000_000).max(1) as i32;
                let _ = win.poll_fds(&[], rem_ms.min(5));
            }
        }

        let token = format!("AXL{seq:04}");
        let input_ns = now_ns();
        scheduler.note_input();
        pty.write_all_nonblock(token.as_bytes()).map_err(|e| e.to_string())?;
        let pty_written_ns = now_ns();

        // Wait until PTY reader parses the echo response containing `token`
        let wait_deadline = now_ns() + 500_000_000;
        let mut verified = false;
        let mut lock_wait_us = 0;
        let mut snap_us = 0;
        let mut read_ns = 0;
        let mut parse_us = 0;
        while now_ns() < wait_deadline {
            let _ = win.poll_fds(&efd, 2);
            bridge.notifier.drain();
            if bridge.dirty_updates.load(Ordering::Acquire) > 0 {
                let (lw, su, rns, pu, _) = bridge.pull_snapshot(&mut snap, 0);
                lock_wait_us = lw;
                snap_us = su;
                read_ns = rns;
                parse_us = pu;
                if snap_contains_ascii(&snap, &token) {
                    verified = true;
                    break;
                }
            }
        }
        let ready_to_schedule_ns = now_ns();

        // Respect chosen scheduling policy (StrictFrameCallback waits here if frame_cb_pending!)
        while !scheduler.can_commit(win.state.frame_callback_pending, now_ns()) {
            let _ = win.poll_fds(&[], 2);
            if now_ns() > ready_to_schedule_ns + 50_000_000 {
                break;
            }
        }
        let schedule_done_ns = now_ns();
        let req_cb = scheduler.should_request_frame_cb(schedule_done_ns);

        let st = renderer.render_frame(RenderFrameParams {
            win: &mut win,
            snap: &snap,
            font: &mut font,
            atlas: &mut atlas,
            palette: &palette,
            bg: None,
            selection: None,
            pad_x: 0,
            pad_y: 0,
            force_full: false,
            request_frame_cb: req_cb,
        })?;
        scheduler.on_commit(st.commit_ns);

        // In burst-overlap mode (interval_ms == 2), do NOT stall waiting for wp_presentation
        // before sending the next keystroke — instead collect presentation asynchronously so we
        // measure real `frame_callback_pending` contention between StrictFrameCallback vs Adaptive!
        let mut commit_to_present_us = None;
        let mut input_to_present_us = None;
        if opts.interval_ms != 2 {
            let pres_deadline = now_ns() + 35_000_000;
            while now_ns() < pres_deadline {
                let _ = win.poll_fds(&[], 2);
                if let Some(pe) = win.state.presentations.iter().rev().find(|p| p.commit_ns == st.commit_ns) {
                    commit_to_present_us = Some(pe.latency_us);
                    if pe.presented_ns >= input_ns {
                        input_to_present_us = Some((pe.presented_ns - input_ns) / 1000);
                    }
                    break;
                }
            }
        } else {
            let _ = win.dispatch_pending_and_read();
        }

        samples.push(InputLatencySample {
            seq,
            input_ns,
            pty_write_us: pty_written_ns.saturating_sub(input_ns) / 1000,
            app_echo_and_read_us: read_ns.saturating_sub(pty_written_ns) / 1000,
            parse_us,
            schedule_wait_us: schedule_done_ns.saturating_sub(ready_to_schedule_ns) / 1000,
            lock_wait_us,
            snapshot_us: snap_us,
            render_prep_us: st.prep_us,
            gpu_submit_us: st.submit_us,
            gpu_exec_us: st.gpu_exec_us,
            input_to_submitted_us: st.submitted_ns.saturating_sub(input_ns) / 1000,
            input_to_commit_us: st.commit_ns.saturating_sub(input_ns) / 1000,
            commit_to_present_us,
            input_to_present_us,
            commit_ns: st.commit_ns,
            verified_sentinel: verified,
        });
    }

    // If async presentation collection (interval_ms == 2), drain & backfill matching presentations!
    if opts.interval_ms == 2 {
        let dl = now_ns() + 60_000_000;
        while now_ns() < dl {
            let _ = win.poll_fds(&[], 4);
        }
        for s in &mut samples {
            if let Some(pe) = win.state.presentations.iter().find(|p| p.commit_ns == s.commit_ns) {
                s.commit_to_present_us = Some(pe.latency_us);
                if pe.presented_ns >= s.input_ns {
                    s.input_to_present_us = Some((pe.presented_ns - s.input_ns) / 1000);
                }
            }
        }
    }

    reader.finish()?;
    pty.finish_writer().map_err(|e|format!("PTY writer: {e}"))?;

    let mut timer_log = None;
    if let Renderer::Gles(g) = &mut renderer {
        let timers = g.finish_timers();
        for &(id,ns) in &timers.samples_ns {
            if let Some(s) = id.checked_sub(6).and_then(|i|samples.get_mut(i as usize)) {
                s.gpu_exec_us = Some(ns / 1000);
            }
        }
        timer_log = Some(timers);
    }
    let i2c: Vec<u64> = samples.iter().map(|s| s.input_to_commit_us).collect();
    let c2p: Vec<u64> = samples.iter().filter_map(|s| s.commit_to_present_us).collect();
    let i2p: Vec<u64> = samples.iter().filter_map(|s| s.input_to_present_us).collect();
    let sched: Vec<u64> = samples.iter().map(|s| s.schedule_wait_us).collect();
    let prep: Vec<u64> = samples.iter().map(|s| s.render_prep_us).collect();
    let sub: Vec<u64> = samples.iter().map(|s| s.gpu_submit_us).collect();
    let gex: Vec<u64> = samples.iter().filter_map(|s| s.gpu_exec_us).collect();
    let echo: Vec<u64> = samples.iter().map(|s| s.app_echo_and_read_us).collect();
    let verified_count = samples.iter().filter(|s| s.verified_sentinel).count();
    let nv = read_nvidia_state();

    let out = json!({
        "mode": "latency-probe",
        "cols":cols,"rows":rows,"scrollback":1000,
        "draw_timers":timer_log,"warmup_frames":5,
        "discarded_commits":win.state.discarded_commits,
        "invalid_presentations":win.state.invalid_presentations,
        "input_to_submitted_p50_us":percentile_u64(&samples.iter().map(|s|s.input_to_submitted_us).collect::<Vec<_>>(),0.5),
        "renderer": renderer.name(),
        "scheduling": format!("{:?}", opts.config.render.scheduling),
        "interval_ms": opts.interval_ms,
        "scissor_dirty": opts.config.render.scissor_dirty,
        "count": samples.len(),
        "verified_sentinels": verified_count,
        "echo_p50_us": percentile_u64(&echo, 0.50),
        "schedule_wait_p50_us": percentile_u64(&sched, 0.50),
        "schedule_wait_p95_us": percentile_u64(&sched, 0.95),
        "render_prep_p50_us": percentile_u64(&prep, 0.50),
        "gpu_submit_p50_us": percentile_u64(&sub, 0.50),
        "gpu_exec_p50_us": if gex.is_empty() { None } else { Some(percentile_u64(&gex, 0.50)) },
        "input_to_commit_p50_us": percentile_u64(&i2c, 0.50),
        "input_to_commit_p95_us": percentile_u64(&i2c, 0.95),
        "input_to_commit_p99_us": percentile_u64(&i2c, 0.99),
        "commit_to_present_p50_us": percentile_u64(&c2p, 0.50),
        "commit_to_present_p95_us": percentile_u64(&c2p, 0.95),
        "input_to_present_p50_us": percentile_u64(&i2p, 0.50),
        "input_to_present_p95_us": percentile_u64(&i2p, 0.95),
        "input_to_present_p99_us": percentile_u64(&i2p, 0.99),
        "present_samples": c2p.len(),
        "discarded_presentations": win.state.discarded_presentations,
        "nvidia_status": nv.status,
        "nvidia_active_ms": nv.active_ms,
        "samples": samples,
    });
    write_json_result(opts.json_out.as_deref(), &out)?;
    Ok(())
}

/// Deterministic payload replay for GPU A/B ablations (scissor, SSBO strategies, Codex prep, etc.).
fn run_replay(opts: RunOptions) -> Result<(), String> {
    let payload_path = opts.payload.as_ref().ok_or("--payload required in replay mode")?;
    let payload = fs::read(payload_path).map_err(|e| format!("read payload: {e}"))?;
    let palette = Palette::from_config(&opts.config.colors);
    let mut bg = AsyncBackground::from_config(&opts.config.background);
    let mut font = FontEngine::new(&opts.config.font)?;
    let (init_w, init_h) = opts.config.window.initial_pixels(font.metrics.cell_w, font.metrics.cell_h, false)?;
    let mut win = WaylandWindow::connect("Axion Replay", &opts.config.window.app_id, init_w, init_h)?;
    win.wait_configured()?;
    let (phys_w, phys_h) = win.state.physical_size();
    let (cols, rows) = grid_dims_for_pixels(phys_w, phys_h, 0, 0, font.metrics.cell_w, font.metrics.cell_h);
    let (mut renderer, _) = Renderer::init(
        opts.config.render.renderer,
        &opts.config.render,
        &win,
        phys_w,
        phys_h,
        opts.simulate_egl_fail,
    )?;
    if opts.screenshot.is_some() || opts.mode == "verify" {
        if let Renderer::Gles(g) = &mut renderer { g.capture = Some(Vec::new()); }
    }
    let mut atlas = GlyphAtlas::new(1024, 512);
    let mut term = Terminal::new(TerminalConfig { cols, rows, scrollback: opts.config.window.scrollback });
    let mut snap = RenderSnapshot::default();

    if let Renderer::Gles(g) = &mut renderer { g.trace_timers = true; }
    // Warm up 2 frames
    for _ in 0..2 {
        term.snapshot_into(&mut snap, 0);
        let _ = renderer.render_frame(RenderFrameParams {
            win: &mut win,
            snap: &snap,
            font: &mut font,
            atlas: &mut atlas,
            palette: &palette,
            bg: bg.as_mut(),
            selection: None,
            pad_x: 0,
            pad_y: 0,
            force_full: true,
            request_frame_cb: false,
        })?;
        let _ = win.dispatch_pending_and_read();
    }

    let chunk = opts.chunk_bytes.max(1);
    let max_frames = opts.frames.max(1);
    let mut pos = 0usize;
    let mut preps = Vec::with_capacity(max_frames);
    let mut submits = Vec::with_capacity(max_frames);
    let mut totals = Vec::with_capacity(max_frames);
    let mut gpu_execs = Vec::with_capacity(max_frames);
    let mut upload_bytes_sum = 0u64;
    let mut cells_repacked_sum = 0u64;
    let mut scissor_frames = 0u64;
    let alloc_b = alloc_stats_snapshot();
    let ru_b = read_rusage();
    let t0 = now_ns();

    for _ in 0..max_frames {
        let end = (pos + chunk).min(payload.len());
        term.advance_bytes(&payload[pos..end]);
        pos = if end >= payload.len() { 0 } else { end };
        term.snapshot_into(&mut snap, 0);
        let st = renderer.render_frame(RenderFrameParams {
            win: &mut win,
            snap: &snap,
            font: &mut font,
            atlas: &mut atlas,
            palette: &palette,
            bg: bg.as_mut(),
            selection: None,
            pad_x: 0,
            pad_y: 0,
            force_full: false,
            request_frame_cb: false,
        })?;
        preps.push(st.prep_us);
        submits.push(st.submit_us);
        totals.push(st.total_us);
        if let Some(g) = st.gpu_exec_us {
            gpu_execs.push(g);
        }
        upload_bytes_sum += st.upload_bytes;
        cells_repacked_sum += st.cells_repacked;
        if st.scissor_used {
            scissor_frames += 1;
        }
        let _ = win.dispatch_pending_and_read();
    }

    let wall_us = (now_ns() - t0) / 1000;
    let ru_a = read_rusage();
    let mut timer_log = None;
    if let Renderer::Gles(g) = &mut renderer {
        let timers = g.finish_timers();
        gpu_execs = timers.samples_ns.iter().filter(|(id,_)| *id > 2).map(|(_,ns)|ns/1000).collect();
        timer_log = Some(timers);
    }
    let alloc_a = alloc_stats_snapshot();
    let mem = read_proc_mem();
    let nv = read_nvidia_state();

    if let Some(sp) = &opts.screenshot {
        let (w,h,rgba) = renderer.capture_rgba()?;
        save_rgba_png(sp, &rgba, w, h)?;
    }

    let out = json!({
        "mode": "replay",
        "draw_timers":timer_log,"warmup_frames":2,"scrollback":opts.config.window.scrollback,
        "renderer": renderer.name(),
        "gpu_upload": format!("{:?}", opts.config.render.gpu_upload),
        "scissor_dirty": opts.config.render.scissor_dirty,
        "scissor_frames": scissor_frames,
        "payload": payload_path.display().to_string(),
        "frames": max_frames,
        "cols": cols,
        "rows": rows,
        "wall_us": wall_us,
        "prep_p50_us": percentile_u64(&preps, 0.50),
        "prep_p95_us": percentile_u64(&preps, 0.95),
        "submit_p50_us": percentile_u64(&submits, 0.50),
        "total_p50_us": percentile_u64(&totals, 0.50),
        "total_p95_us": percentile_u64(&totals, 0.95),
        "total_p99_us": percentile_u64(&totals, 0.99),
        "gpu_exec_p50_us": if gpu_execs.is_empty() { None } else { Some(percentile_u64(&gpu_execs, 0.50)) },
        "gpu_exec_p95_us": if gpu_execs.is_empty() { None } else { Some(percentile_u64(&gpu_execs, 0.95)) },
        "upload_bytes_per_frame": upload_bytes_sum as f64 / max_frames as f64,
        "cells_repacked_per_frame": cells_repacked_sum as f64 / max_frames as f64,
        "cpu_user_us": ru_a.user_us.saturating_sub(ru_b.user_us),
        "cpu_sys_us": ru_a.sys_us.saturating_sub(ru_b.sys_us),
        "alloc_per_frame": alloc_a.allocs.saturating_sub(alloc_b.allocs) as f64 / max_frames as f64,
        "realloc_total": alloc_a.reallocs.saturating_sub(alloc_b.reallocs),
        "pss_kib": mem.pss_kib,
        "pkg_temp_mc": read_pkg_temp_mc(),
        "nvidia_status": nv.status,
        "nvidia_active_ms": nv.active_ms,
    });
    write_json_result(opts.json_out.as_deref(), &out)?;
    Ok(())
}

/// Section 2: Comprehensive Graphics Contract Verification + Independent Reference Oracle!
fn run_verify(opts: RunOptions) -> Result<(), String> {
    let palette = Palette::from_config(&opts.config.colors);
    let mut bg = AsyncBackground::from_config(&opts.config.background);
    // If wallpaper configured, wait briefly for async decode so we verify WITH wallpaper too
    if let Some(b) = &bg {
        let dl = now_ns() + 2_000_000_000;
        while b.is_loading() && now_ns() < dl {
            thread::sleep(Duration::from_millis(5));
        }
    }

    let mut font = FontEngine::new(&opts.config.font)?;
    let (init_w, init_h) = opts.config.window.initial_pixels(font.metrics.cell_w, font.metrics.cell_h, false)?;
    let mut win = WaylandWindow::connect("Axion Verify", &opts.config.window.app_id, init_w, init_h)?;
    win.wait_configured()?;
    let (mut phys_w, mut phys_h) = win.state.physical_size();
    let (cols, rows) = grid_dims_for_pixels(phys_w, phys_h, 0, 0, font.metrics.cell_w, font.metrics.cell_h);
    let (mut renderer, fell_back) = Renderer::init(
        opts.config.render.renderer,
        &opts.config.render,
        &win,
        phys_w,
        phys_h,
        opts.simulate_egl_fail,
    )?;
    if opts.screenshot.is_some() || opts.mode == "verify" {
        if let Renderer::Gles(g) = &mut renderer { g.capture = Some(Vec::new()); }
    }
    let mut atlas = GlyphAtlas::new(1024, 512);
    let mut term = Terminal::new(TerminalConfig { cols, rows, scrollback: 2000 });
    let mut snap = RenderSnapshot::default();

    // Multi-step incremental sequence testing ALL P1.1 §2 features!
    let steps: Vec<&[u8]> = vec![
        // 1. ASCII + Cyrillic + Wide CJK + Combining + ZWJ Emoji + TrueColor + BCE + styles
        concat!(
            "\x1b[2J\x1b[H",
            "\x1b[1;38;2;137;180;250mAxion Term P1.1 — Кириллица / 日本語 / 한국어 / 中文\x1b[0m\r\n",
            "\x1b[4mSingleUL\x1b[0m \x1b[4:2mDoubleUL\x1b[0m \x1b[4:3mCurlyUL\x1b[0m \x1b[4:4mDotUL\x1b[0m \x1b[4:5mDashUL\x1b[0m \x1b[9mStrike\x1b[0m \x1b[53mOver\x1b[0m\r\n",
            "\x1b[3mItalic\x1b[0m \x1b[1;3mBoldItalic\x1b[0m \x1b[2mDim\x1b[0m \x1b[7mInverse\x1b[0m \x1b[48;2;49;50;68mBCE-BG\x1b[K\x1b[0m\r\n",
            "Combining: e\u{0301} a\u{0308} n\u{0303}  Emoji: 🚀🔥✨  ZWJ: 👨‍👩‍👧‍👦\r\n",
        ).as_bytes(),
        // 2. Partial line update + ANSI 256 gradient
        b"\x1b[6;1H\x1b[38;5;208mPartial row 6 update\x1b[0m \x1b[48;5;24mBG24\x1b[0m",
        // 3. Cursor move WITHOUT cell damage! (P0.3 §6.3 contract)
        b"\x1b[1;20H",
        // 4. Cursor on wide CJK cell (tests wide block cursor highlight!)
        b"\x1b[1;30H",
        // 5. Reverse video DECSCNM on then off
        b"\x1b[?5h",
        b"\x1b[?5l",
        // 6. Scrollback generation + scroll
        b"\x1b[36;1HLineA\r\nLineB\r\nLineC\r\nLineD\r\n",
        // 7. Alternate screen enter + draw + exit
        b"\x1b[?1049h\x1b[2J\x1b[HALT SCREEN CONTENT\x1b[?1049l",
    ];

    for (idx, chunk) in steps.iter().enumerate() {
        term.advance_bytes(chunk);
        term.snapshot_into(&mut snap, 0);
        let _ = renderer.render_frame(RenderFrameParams {
            win: &mut win,
            snap: &snap,
            font: &mut font,
            atlas: &mut atlas,
            palette: &palette,
            bg: bg.as_mut(),
            selection: None,
            pad_x: 0,
            pad_y: 0,
            force_full: idx == 0,
            request_frame_cb: false,
        })?;
        let _ = win.dispatch_pending_and_read();
    }

    // Apply selection highlight incrementally and compare vs forced full_redraw!
    let sel = Some(Selection {
        start: GridPoint { col: 0, row: 0 },
        end: GridPoint { col: 25, row: 1 },
        active: false,
    });
    term.snapshot_into(&mut snap, 0);
    let _ = renderer.render_frame(RenderFrameParams {
        win: &mut win,
        snap: &snap,
        font: &mut font,
        atlas: &mut atlas,
        palette: &palette,
        bg: bg.as_mut(),
        selection: sel,
        pad_x: 0,
        pad_y: 0,
        force_full: false,
        request_frame_cb: false,
    })?;
    // Stabilize selection before comparing an actual incremental update.
    for n in 0..4 {
        term.advance_bytes(format!("\x1b[3;1H{n}").as_bytes());
        term.snapshot_into(&mut snap,0);
        let frame = renderer.render_frame(RenderFrameParams {
            win:&mut win, snap:&snap, font:&mut font, atlas:&mut atlas,
            palette:&palette, bg:bg.as_mut(), selection:sel, pad_x:0, pad_y:0,
            force_full:false, request_frame_cb:false,
        })?;
        if n == 3 && frame.full_redraw { return Err("expected incremental frame".into()); }
    }
    let (w_inc, h_inc, rgba_inc) = renderer.capture_rgba()?;

    // Forced full redraw of exact same snapshot & selection
    let _ = renderer.render_frame(RenderFrameParams {
        win: &mut win,
        snap: &snap,
        font: &mut font,
        atlas: &mut atlas,
        palette: &palette,
        bg: bg.as_mut(),
        selection: sel,
        pad_x: 0,
        pad_y: 0,
        force_full: true,
        request_frame_cb: false,
    })?;
    let (w_full, h_full, rgba_full) = renderer.capture_rgba()?;
    let full_vs_inc = compare_rgba(&rgba_inc, &rgba_full, w_full, h_full, 0);

    if let Some(sp) = &opts.screenshot {
        save_rgba_png(sp, &rgba_full, w_full, h_full)?;
    }

    // Independent pure-Rust CPU Reference Oracle check (when no wallpaper, compare solid-bg render!)
    let ref_diff_opt;
    {
        let mut ref_term = Terminal::new(TerminalConfig { cols, rows, scrollback: 100 });
        ref_term.advance_bytes(
            concat!(
                "\x1b[2J\x1b[H",
                "\x1b[38;2;137;180;250mOracle: ASCII Кириллица 日本語 e\u{0301} 🚀\x1b[0m\r\n",
                "\x1b[4:2mDouble\x1b[0m \x1b[4:3mCurly\x1b[0m \x1b[4:4mDot\x1b[0m \x1b[4:5mDash\x1b[0m \x1b[53mOver\x1b[0m\r\n",
                "\x1b[4mUnderline\x1b[0m \x1b[9mStrike\x1b[0m \x1b[7mInverse\x1b[0m\r\n",
            ).as_bytes(),
        );
        let mut rsnap = RenderSnapshot::default();
        ref_term.snapshot_into(&mut rsnap, 0);
        let _ = renderer.render_frame(RenderFrameParams {
            win: &mut win,
            snap: &rsnap,
            font: &mut font,
            atlas: &mut atlas,
            palette: &palette,
            bg: None,
            selection: sel,
            pad_x: 0,
            pad_y: 0,
            force_full: true,
            request_frame_cb: false,
        })?;
        let (rw, rh, r_actual) = renderer.capture_rgba()?;
        let mut ref_atlas = GlyphAtlas::new(1024, 512);
        let r_oracle = render_reference_rgba(&rsnap, rw, rh, 0, 0, &mut font, &mut ref_atlas, &palette, sel);
        // Allow channel tolerance 2 for GLES bilinear/float rounding vs CPU u16 rounding (0 for SHM!)
        let tol = if renderer.is_gles() { 2 } else { 1 };
        ref_diff_opt = Some(compare_rgba(&r_actual, &r_oracle, rw, rh, tol));
    }

    // Test 2: Atlas eviction under small 192x192 atlas across 2 screens (first screen fills,
    // second screen triggers eviction & generation bump, verifying zero stale GPU IDs!)
    let mut small_atlas = GlyphAtlas::new(192, 128);
    let mut evict_term = Terminal::new(TerminalConfig { cols, rows, scrollback: 100 });
    let mut screen1 = String::from("\x1b[2J\x1b[H");
    for cp in 0x0021u32..0x007E {
        if let Some(ch) = char::from_u32(cp) {
            screen1.push(ch);
        }
    }
    for cp in 0x0410u32..0x044F {
        if let Some(ch) = char::from_u32(cp) {
            screen1.push(ch);
        }
    }
    for cp in 0x0391u32..0x03C9 {
        if let Some(ch) = char::from_u32(cp) {
            screen1.push(ch);
        }
    }
    evict_term.advance_bytes(screen1.as_bytes());
    let mut esnap = RenderSnapshot::default();
    evict_term.snapshot_into(&mut esnap, 0);
    let _ = renderer.render_frame(RenderFrameParams {
        win: &mut win,
        snap: &esnap,
        font: &mut font,
        atlas: &mut small_atlas,
        palette: &palette,
        bg: None,
        selection: None,
        pad_x: 0,
        pad_y: 0,
        force_full: true,
        request_frame_cb: false,
    })?;
    // Second screen with distinct Unicode blocks forces eviction mid-frame!
    let mut screen2 = String::from("\x1b[2J\x1b[H");
    for cp in 0x2500u32..0x2550 {
        if let Some(ch) = char::from_u32(cp) {
            screen2.push(ch);
        }
    }
    screen2.push_str("\r\nPost-eviction ASCII + Кириллица OK");
    evict_term.advance_bytes(screen2.as_bytes());
    evict_term.snapshot_into(&mut esnap, 0);
    let _ = renderer.render_frame(RenderFrameParams {
        win: &mut win,
        snap: &esnap,
        font: &mut font,
        atlas: &mut small_atlas,
        palette: &palette,
        bg: None,
        selection: None,
        pad_x: 0,
        pad_y: 0,
        force_full: false,
        request_frame_cb: false,
    })?;
    let (ew, eh, ev_inc) = renderer.capture_rgba()?;
    let _ = renderer.render_frame(RenderFrameParams {
        win: &mut win,
        snap: &esnap,
        font: &mut font,
        atlas: &mut small_atlas,
        palette: &palette,
        bg: None,
        selection: None,
        pad_x: 0,
        pad_y: 0,
        force_full: true,
        request_frame_cb: false,
    })?;
    let (_, _, ev_full) = renderer.capture_rgba()?;
    let eviction_diff = compare_rgba(&ev_inc, &ev_full, ew, eh, 0);

    // Test 3: >65,535 simultaneously live unique TrueColor styles (compact GPU ID overflow safety!)
    let mut st_term = Terminal::new(TerminalConfig { cols: 100, rows: 36, scrollback: 2000 });
    let mut st_seq = Vec::with_capacity(1_800_000);
    for i in 0u32..66_500 {
        let r = (i & 0xFF) as u8;
        let g = ((i >> 8) & 0xFF) as u8;
        let b = ((i >> 16) & 0xFF) as u8;
        use std::io::Write;
        let _ = write!(&mut st_seq, "\x1b[48;2;{r};{g};{b}mX");
        if (i + 1) % 100 == 0 {
            st_seq.extend_from_slice(b"\r\n");
        }
    }
    st_term.advance_bytes(&st_seq);
    let mut st_snap = RenderSnapshot::default();
    st_term.snapshot_into(&mut st_snap, 0);
    let style_table_len = st_snap.styles.len();
    // Verify every ID, including values above u16::MAX, at an opaque
    // background pixel. Expected RGB is independent of the style lookup.
    st_snap.cols = cols;
    st_snap.rows = rows;
    st_snap.cursor.visible = false;
    st_snap.cells.resize(cols * rows,axion_engine::Cell::EMPTY);
    let mut style_errors = 0;
    for start in (0..66500usize).step_by(cols * rows) {
        let n = (66500-start).min(cols*rows);
        for (i,c) in st_snap.cells[..n].iter_mut().enumerate() {
            *c = axion_engine::Cell::blank_with_style((start+i+1) as u32);
        }
        renderer.render_frame(RenderFrameParams {
            win:&mut win, snap:&st_snap, font:&mut font, atlas:&mut atlas, palette:&palette,
            bg:None, selection:None, pad_x:0, pad_y:0, force_full:true, request_frame_cb:false,
        })?;
        let (width,_,image) = renderer.capture_rgba()?;
        for i in 0..n {
            let x = i%cols * font.metrics.cell_w.max(6) as usize;
            let y = i/cols * font.metrics.cell_h.max(10) as usize;
            let px = (y*width as usize+x)*4;
            if image.get(px..px+3) != Some(&(start+i).to_le_bytes()[..3]) { style_errors += 1; }
        }
    }

    // Test 4: Fractional scaling cycle (120 -> 150 -> 180 -> 120)
    let mut scale_diffs = Vec::new();
    for &sc in &[150u32, 180, 120] {
        let sf = sc as f64 / 120.0;
        font.set_size_and_dpi(font.base_point_size, opts.config.font.dpi * sf);
        atlas.clear();
        phys_w = ((win.state.logical_w as f64) * sf).round().max(1.0) as u32;
        phys_h = ((win.state.logical_h as f64) * sf).round().max(1.0) as u32;
        renderer.resize(&win, phys_w, phys_h)?;
        let _ = renderer.render_frame(RenderFrameParams {
            win: &mut win,
            snap: &snap,
            font: &mut font,
            atlas: &mut atlas,
            palette: &palette,
            bg: None,
            selection: None,
            pad_x: 0,
            pad_y: 0,
            force_full: false,
            request_frame_cb: false,
        })?;
        let (sw, sh, s_a) = renderer.capture_rgba()?;
        let _ = renderer.render_frame(RenderFrameParams {
            win: &mut win,
            snap: &snap,
            font: &mut font,
            atlas: &mut atlas,
            palette: &palette,
            bg: None,
            selection: None,
            pad_x: 0,
            pad_y: 0,
            force_full: true,
            request_frame_cb: false,
        })?;
        let (_, _, s_b) = renderer.capture_rgba()?;
        scale_diffs.push((sc, compare_rgba(&s_a, &s_b, sw, sh, 0).diff_pixels));
    }

    // Test 5: Missing & corrupt background image graceful handling
    let missing_bg = AsyncBackground::from_config(&BackgroundConfig {
        path: Some("/tmp/nonexistent-axion-bg-p1-1.png".into()),
        sync_load: true,
        ..Default::default()
    });
    let corrupt_path = std::env::temp_dir().join(format!("axion-invalid-{}.png",now_ns()));
    let mut file = fs::File::create_new(&corrupt_path).map_err(|e|e.to_string())?;
    std::io::Write::write_all(&mut file,b"NOT_A_VALID_PNG_FILE_123456").map_err(|e|e.to_string())?;
    drop(file);
    let corrupt_bg = AsyncBackground::from_config(&BackgroundConfig {
        path: Some(corrupt_path.to_string_lossy().into_owned()),
        sync_load: true,
        ..Default::default()
    });
    fs::remove_file(&corrupt_path).map_err(|e|e.to_string())?;
    let missing_bg_failed = missing_bg.as_ref().map_or(false, |b| b.is_failed());
    let corrupt_bg_failed = corrupt_bg.as_ref().map_or(false, |b| b.is_failed());

    let nv = read_nvidia_state();
    let passed = full_vs_inc.diff_pixels == 0
        && ref_diff_opt.map_or(true, |d| d.diff_pixels == 0)
        && eviction_diff.diff_pixels == 0
        && small_atlas.evictions > 0
        && style_table_len >= 66_501 && style_errors == 0
        && scale_diffs.iter().all(|(_, d)| *d == 0)
        && missing_bg_failed
        && corrupt_bg_failed;

    let out = json!({
        "mode": "verify",
        "renderer": renderer.name(),
        "fell_back_to_shm": fell_back || (opts.config.render.renderer == crate::config::RendererChoice::Auto && !renderer.is_gles()),
        "passed": passed,
        "full_vs_inc": full_vs_inc,
        "oracle_diff": ref_diff_opt,
        "atlas_evictions": small_atlas.evictions,
        "atlas_eviction_diff": eviction_diff,
        "style_pixel_errors":style_errors,
        "style_table_len_66k_test": style_table_len,
        "fractional_scale_diffs": scale_diffs,
        "missing_bg_handled": missing_bg_failed,
        "corrupt_bg_handled": corrupt_bg_failed,
        "dims": [w_inc, h_inc],
        "nvidia_status": nv.status,
        "nvidia_active_ms": nv.active_ms,
    });
    write_json_result(opts.json_out.as_deref(), &out)?;
    if !passed {
        return Err("verification suite failed!".into());
    }
    Ok(())
}

/// Section 2: Repeated window open/close lifecycle & GPU/SHM resource leak verification.
fn run_reopen(opts: RunOptions) -> Result<(), String> {
    let cycles = opts.frames.max(5);
    let palette = Palette::from_config(&opts.config.colors);
    let mut font = FontEngine::new(&opts.config.font)?;
    let mut pss_series = Vec::with_capacity(cycles);
    let mut renderer_name = "";

    for i in 0..cycles {
        let mut win = WaylandWindow::connect("Axion Reopen", &opts.config.window.app_id, 960, 640)?;
        win.wait_configured()?;
        let (pw, ph) = win.state.physical_size();
        let (cols, rows) = grid_dims_for_pixels(pw, ph, 0, 0, font.metrics.cell_w, font.metrics.cell_h);
        let (mut renderer, _) = Renderer::init(
            opts.config.render.renderer,
            &opts.config.render,
            &win,
            pw,
            ph,
            opts.simulate_egl_fail,
        )?;
        renderer_name = renderer.name();
        let mut atlas = GlyphAtlas::new(1024, 512);
        let mut term = Terminal::new(TerminalConfig { cols, rows, scrollback: 100 });
        term.advance_bytes(format!("Reopen cycle #{i}\r\n").as_bytes());
        let mut snap = RenderSnapshot::default();
        term.snapshot_into(&mut snap, 0);
        let _ = renderer.render_frame(RenderFrameParams {
            win: &mut win,
            snap: &snap,
            font: &mut font,
            atlas: &mut atlas,
            palette: &palette,
            bg: None,
            selection: None,
            pad_x: 0,
            pad_y: 0,
            force_full: true,
            request_frame_cb: false,
        })?;
        let _ = win.poll_fds(&[], 15);
        drop(renderer);
        drop(win);
        pss_series.push(read_proc_mem().pss_kib);
    }

    let first_pss = pss_series.first().copied().unwrap_or(0) as i64;
    let last_pss = pss_series.last().copied().unwrap_or(0) as i64;
    let nv = read_nvidia_state();
    let out = json!({
        "mode": "reopen",
        "renderer": renderer_name,
        "cycles": cycles,
        "pss_kib_series": pss_series,
        "pss_delta_kib": last_pss - first_pss,
        "nvidia_status": nv.status,
        "nvidia_active_ms": nv.active_ms,
    });
    write_json_result(opts.json_out.as_deref(), &out)?;
    Ok(())
}

/// Section 2: Rapid resize storm stability & memory test.
fn run_resize_storm(opts: RunOptions) -> Result<(), String> {
    let steps = opts.frames.max(20);
    let palette = Palette::from_config(&opts.config.colors);
    let mut font = FontEngine::new(&opts.config.font)?;
    let mut win = WaylandWindow::connect("Axion Resize Storm", &opts.config.window.app_id, 960, 640)?;
    win.wait_configured()?;
    let (pw, ph) = win.state.physical_size();
    let (mut renderer, _) = Renderer::init(
        opts.config.render.renderer,
        &opts.config.render,
        &win,
        pw,
        ph,
        opts.simulate_egl_fail,
    )?;
    let mut atlas = GlyphAtlas::new(1024, 512);
    let mut term = Terminal::new(TerminalConfig { cols: 80, rows: 24, scrollback: 100 });
    term.advance_bytes(b"Resize storm test: ASCII + \xd0\x9a\xd0\xb8\xd1\x80\xd0\xb8\xd0\xbb\xd0\xbb\xd0\xb8\xd1\x86\xd0\xb0 + \xe6\x97\xa5\xe6\x9c\xac\xe8\xaa\x9e\r\n");
    let mut snap = RenderSnapshot::default();
    let pss_start = read_proc_mem().pss_kib;
    let mut frame_us = Vec::with_capacity(steps);

    for i in 0..steps {
        let w = 640 + ((i * 53) % 1000) as u32;
        let h = 360 + ((i * 37) % 600) as u32;
        renderer.resize(&win, w, h)?;
        let (c, r) = grid_dims_for_pixels(w, h, 0, 0, font.metrics.cell_w, font.metrics.cell_h);
        term.resize(c, r);
        term.snapshot_into(&mut snap, 0);
        let st = renderer.render_frame(RenderFrameParams {
            win: &mut win,
            snap: &snap,
            font: &mut font,
            atlas: &mut atlas,
            palette: &palette,
            bg: None,
            selection: None,
            pad_x: 0,
            pad_y: 0,
            force_full: true,
            request_frame_cb: false,
        })?;
        frame_us.push(st.total_us);
        let _ = win.dispatch_pending_and_read();
    }

    let pss_end = read_proc_mem().pss_kib;
    let nv = read_nvidia_state();
    let out = json!({
        "mode": "resize-storm",
        "renderer": renderer.name(),
        "steps": steps,
        "frame_p50_us": percentile_u64(&frame_us, 0.50),
        "frame_p95_us": percentile_u64(&frame_us, 0.95),
        "pss_start_kib": pss_start,
        "pss_end_kib": pss_end,
        "pss_delta_kib": (pss_end as i64) - (pss_start as i64),
        "nvidia_status": nv.status,
        "nvidia_active_ms": nv.active_ms,
    });
    write_json_result(opts.json_out.as_deref(), &out)?;
    Ok(())
}

/// Section 5: Experimental Hybrid SHM -> GLES Startup Benchmark!
/// Measures exact 1st SHM commit, GLES handoff commit, fully styled frame, PSS overhead,
/// and verifies zero visual corruption after switching buffer types on the same wl_surface.
fn run_hybrid_test(opts: RunOptions) -> Result<(), String> {
    let t0 = opts.process_start_ns;
    let palette = Palette::from_config(&opts.config.colors);
    let mut bg = AsyncBackground::from_config(&opts.config.background);
    let mut font = FontEngine::new(&opts.config.font)?;
    let (init_w, init_h) = opts.config.window.initial_pixels(font.metrics.cell_w, font.metrics.cell_h, false)?;

    let mut win = WaylandWindow::connect("Axion Hybrid SHM->GLES", &opts.config.window.app_id, init_w, init_h)?;
    win.wait_configured()?;
    let (phys_w, phys_h) = win.state.physical_size();
    let (cols, rows) = grid_dims_for_pixels(phys_w, phys_h, 0, 0, font.metrics.cell_w, font.metrics.cell_h);
    let mut atlas = GlyphAtlas::new(1024, 512);
    let mut term = Terminal::new(TerminalConfig { cols, rows, scrollback: 100 });
    term.advance_bytes(b"\x1b[1;32mAxion Term Hybrid SHM->GLES Bootstrap Test\x1b[0m\r\n> ");
    let mut snap = RenderSnapshot::default();
    term.snapshot_into(&mut snap, 0);

    // Phase 1: Instant SHM first frame!
    let mut shm = crate::renderer::shm::ShmRenderer::new(&win, phys_w, phys_h)?;
    let st_shm = shm.render_frame(RenderFrameParams {
        win: &mut win,
        snap: &snap,
        font: &mut font,
        atlas: &mut atlas,
        palette: &palette,
        bg: None,
        selection: None,
        pad_x: 0,
        pad_y: 0,
        force_full: true,
        request_frame_cb: false,
    })?;
    let shm_commit_ms = (st_shm.commit_ns.saturating_sub(t0)) as f64 / 1e6;
    let pss_after_shm = read_proc_mem().pss_kib;

    // Phase 2: Initialize GLES Direct on the SAME wl_surface, drop SHM, hand off!
    let mut gles = crate::renderer::gles::GlesDirectRenderer::new(
        &win,
        phys_w,
        phys_h,
        &opts.config.render,
    )?;
    drop(shm);
    // Force full atlas upload into fresh GLES context
    atlas.full_reupload_mono = true;
    atlas.full_reupload_color = true;
    atlas.meta_dirty_from = 0;

    let st_gles = gles.render_frame(RenderFrameParams {
        win: &mut win,
        snap: &snap,
        font: &mut font,
        atlas: &mut atlas,
        palette: &palette,
        bg: bg.as_mut(),
        selection: None,
        pad_x: 0,
        pad_y: 0,
        force_full: true,
        request_frame_cb: false,
    })?;
    let gles_handoff_ms = (st_gles.commit_ns.saturating_sub(t0)) as f64 / 1e6;

    // Wait for async wallpaper if configured
    let mut fully_styled_ms = gles_handoff_ms;
    if bg.is_some() && !gles.has_bg_texture() {
        let dl = now_ns() + 2_000_000_000;
        while now_ns() < dl {
            if bg.as_ref().map_or(false, |b| b.is_ready()) {
                let st2 = gles.render_frame(RenderFrameParams {
                    win: &mut win,
                    snap: &snap,
                    font: &mut font,
                    atlas: &mut atlas,
                    palette: &palette,
                    bg: bg.as_mut(),
                    selection: None,
                    pad_x: 0,
                    pad_y: 0,
                    force_full: true,
                    request_frame_cb: false,
                })?;
                fully_styled_ms = (st2.commit_ns.saturating_sub(t0)) as f64 / 1e6;
                break;
            }
            if bg.as_ref().map_or(true, |b| b.is_failed()) {
                break;
            }
            let _ = win.poll_fds(&[], 5);
        }
    }
    let _ = win.poll_fds(&[], 20);
    let mem = read_proc_mem();
    let nv = read_nvidia_state();

    let out = json!({
        "mode": "hybrid-test",
        "shm_first_commit_ms": shm_commit_ms,
        "gles_handoff_commit_ms": gles_handoff_ms,
        "fully_styled_ms": fully_styled_ms,
        "pss_after_shm_kib": pss_after_shm,
        "pss_after_gles_kib": mem.pss_kib,
        "rss_after_gles_kib": mem.rss_kib,
        "has_bg_uploaded": gles.has_bg_texture(),
        "present_events": win.state.presentations.len(),
        "discarded_presentations": win.state.discarded_presentations,
        "nvidia_status": nv.status,
        "nvidia_active_ms": nv.active_ms,
    });
    write_json_result(opts.json_out.as_deref(), &out)?;
    Ok(())
}

#[allow(dead_code)]
#[derive(Serialize)]
struct _Unused(usize);

#[cfg(test)]
mod reader_tests {
    use super::*;
    #[test]
    fn failed_reader_signals_and_joins_without_another_pty_event() {
        let bridge = Arc::new(TerminalBridge::new(Terminal::new(TerminalConfig {
            cols:8, rows:4, scrollback:0,
        })));
        let b = bridge.clone();
        let handle = thread::spawn(move || {
            let eof = AtomicBool::new(false);
            let end = AtomicU64::new(0);
            let _signal = ReaderExit { eof:&eof, end:&end, bridge:&b };
            panic!("simulated reader failure");
        });
        let mut reader = ReaderGuard {
            stop:Arc::new(AtomicBool::new(false)),
            wake:Arc::new(crate::sync::EventFdNotifier::new().unwrap()),
            handle:Some(handle),
        };
        let mut p = libc::pollfd { fd:bridge.notifier.raw_fd(),events:libc::POLLIN,revents:0 };
        assert_eq!(unsafe {libc::poll(&mut p,1,1000)},1);
        assert!(reader.finish().unwrap_err().contains("panicked"));
        assert!(reader.handle.is_none());
    }

    #[test]
    fn bsu_contention_arms_timer_instead_of_spinning() {
        let bridge = TerminalBridge::new(Terminal::new(TerminalConfig {
            cols: 8,
            rows: 4,
            scrollback: 0,
        }));
        let bsu_timer = TimerFd::new().unwrap();
        let mut snap = RenderSnapshot::default();
        bridge.feed_bytes(b"\x1b[?2026hA", 1);
        assert!(bridge.try_pull_snapshot(&mut snap, 0, 50).is_none());
        let started = bridge.sync_started_ns.load(Ordering::Relaxed);
        let elapsed_ms = now_ns().saturating_sub(started) / 1_000_000;
        assert!(elapsed_ms < 50);
        bsu_timer.arm_oneshot_ms(50 - elapsed_ms);
        let mut p = libc::pollfd {
            fd: bsu_timer.raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        assert_eq!(unsafe { libc::poll(&mut p, 1, 0) }, 0);
        assert_eq!(unsafe { libc::poll(&mut p, 1, 200) }, 1);
        assert!(bsu_timer.drain() > 0);
    }
}
