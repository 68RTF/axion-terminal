use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use axion_engine::{
    CursorSnapshot, DamageReport, RenderSnapshot, RowDamage, Terminal, TerminalModes,
};
use parking_lot::Mutex;

use crate::telemetry::now_ns;

/// Merges two sequential `DamageReport`s (`acc` then `next`) so skipping intermediate snapshots
/// NEVER loses damage or corrupts scroll/row coordinates.
pub fn merge_damage(acc: &mut DamageReport, next: &DamageReport, cols: usize, rows: usize) {
    acc.generation = next.generation;
    if acc.full_dirty || next.full_dirty {
        acc.full_dirty = true;
        acc.scroll_delta = 0;
        acc.dirty_rows.clear();
        return;
    }

    if next.scroll_delta != 0 {
        if acc.scroll_delta != 0 && acc.scroll_delta.signum() != next.scroll_delta.signum() {
            acc.full_dirty = true;
            acc.scroll_delta = 0;
            acc.dirty_rows.clear();
            return;
        }
        let new_scroll = acc.scroll_delta.saturating_add(next.scroll_delta);
        if new_scroll.unsigned_abs() as usize >= rows {
            acc.full_dirty = true;
            acc.scroll_delta = 0;
            acc.dirty_rows.clear();
            return;
        }
        acc.scroll_delta = new_scroll;
        let d = next.scroll_delta;
        let mut shifted = Vec::with_capacity(acc.dirty_rows.len() + d.unsigned_abs() as usize);
        for rd in &acc.dirty_rows {
            let nr = rd.row as i32 - d;
            if nr >= 0 && (nr as usize) < rows {
                shifted.push(RowDamage {
                    row: nr as u16,
                    col_start: rd.col_start,
                    col_end: rd.col_end,
                });
            }
        }
        let abs_d = d.unsigned_abs() as usize;
        if d > 0 {
            for r in (rows - abs_d)..rows {
                shifted.push(RowDamage {
                    row: r as u16,
                    col_start: 0,
                    col_end: cols as u16,
                });
            }
        } else {
            for r in 0..abs_d {
                shifted.push(RowDamage {
                    row: r as u16,
                    col_start: 0,
                    col_end: cols as u16,
                });
            }
        }
        acc.dirty_rows = shifted;
    }

    if next.dirty_rows.is_empty() {
        return;
    }
    let mut row_min = vec![u16::MAX; rows];
    let mut row_max = vec![0u16; rows];
    for rd in acc.dirty_rows.iter().chain(next.dirty_rows.iter()) {
        let r = rd.row as usize;
        if r < rows && rd.col_start < rd.col_end {
            row_min[r] = row_min[r].min(rd.col_start);
            row_max[r] = row_max[r].max(rd.col_end.min(cols as u16));
        }
    }
    acc.dirty_rows.clear();
    for r in 0..rows {
        if row_min[r] < row_max[r] {
            acc.dirty_rows.push(RowDamage {
                row: r as u16,
                col_start: row_min[r],
                col_end: row_max[r],
            });
        }
    }
}

/// P0.3 contract §6.3: cursor movement may occur with `!damage.is_dirty()`.
pub fn snapshot_needs_render(
    snap: &RenderSnapshot,
    prev_cursor: Option<CursorSnapshot>,
    prev_reverse_video: Option<bool>,
) -> bool {
    let cell_dirty = snap.damage.full_dirty
        || snap.damage.scroll_delta != 0
        || !snap.damage.dirty_rows.is_empty();
    let cursor_changed = prev_cursor.map_or(true, |c| c != snap.cursor);
    let rev_changed = prev_reverse_video.map_or(true, |r| r != snap.reverse_video);
    cell_dirty || cursor_changed || rev_changed
}

/// Edge-triggered Linux `eventfd` for zero-polling, zero-wakeup-storm notifications.
pub struct EventFdNotifier {
    fd: OwnedFd,
    armed: AtomicBool,
}

impl EventFdNotifier {
    pub fn new() -> std::io::Result<Self> {
        let fd = unsafe { libc::eventfd(0, libc::EFD_NONBLOCK | libc::EFD_CLOEXEC) };
        if fd < 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(Self {
            fd: unsafe { OwnedFd::from_raw_fd(fd) },
            armed: AtomicBool::new(false),
        })
    }

    pub fn raw_fd(&self) -> RawFd {
        self.fd.as_raw_fd()
    }

    #[inline]
    pub fn notify_once(&self) {
        if !self.armed.swap(true, Ordering::AcqRel) {
            let val: u64 = 1;
            unsafe {
                while libc::write(self.fd.as_raw_fd(), &val as *const u64 as *const _, 8) < 0 {
                    if std::io::Error::last_os_error().kind() != std::io::ErrorKind::Interrupted { break; }
                }
            }
        }
    }

    #[inline]
    pub fn drain(&self) {
        let mut val: u64 = 0;
        unsafe {
            let _ = libc::read(self.fd.as_raw_fd(), &mut val as *mut u64 as *mut _, 8);
        }
        self.armed.swap(false, Ordering::AcqRel);
    }
}

/// Non-blocking Linux `timerfd` for zero-polling key repeat and BSU/ESU (?2026) watchdog.
pub struct TimerFd {
    fd: OwnedFd,
}

impl TimerFd {
    pub fn new() -> std::io::Result<Self> {
        let fd = unsafe {
            libc::timerfd_create(libc::CLOCK_MONOTONIC, libc::TFD_NONBLOCK | libc::TFD_CLOEXEC)
        };
        if fd < 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(Self {
            fd: unsafe { OwnedFd::from_raw_fd(fd) },
        })
    }

    pub fn raw_fd(&self) -> RawFd {
        self.fd.as_raw_fd()
    }

    pub fn arm_oneshot_ms(&self, delay_ms: u64) {
        let spec = libc::itimerspec {
            it_interval: libc::timespec { tv_sec: 0, tv_nsec: 0 },
            it_value: libc::timespec {
                tv_sec: (delay_ms / 1000) as libc::time_t,
                tv_nsec: ((delay_ms % 1000) * 1_000_000) as libc::c_long,
            },
        };
        unsafe {
            libc::timerfd_settime(self.fd.as_raw_fd(), 0, &spec, std::ptr::null_mut());
        }
    }

    pub fn arm_repeat(&self, initial_delay_ms: u64, rate_hz: u32) {
        if rate_hz == 0 {
            self.disarm();
            return;
        }
        let interval_ns = 1_000_000_000u64 / (rate_hz as u64);
        let spec = libc::itimerspec {
            it_interval: libc::timespec {
                tv_sec: (interval_ns / 1_000_000_000) as libc::time_t,
                tv_nsec: (interval_ns % 1_000_000_000) as libc::c_long,
            },
            it_value: libc::timespec {
                tv_sec: (initial_delay_ms / 1000) as libc::time_t,
                tv_nsec: ((initial_delay_ms % 1000) * 1_000_000) as libc::c_long,
            },
        };
        unsafe {
            libc::timerfd_settime(self.fd.as_raw_fd(), 0, &spec, std::ptr::null_mut());
        }
    }

    pub fn disarm(&self) {
        let spec = libc::itimerspec {
            it_interval: libc::timespec { tv_sec: 0, tv_nsec: 0 },
            it_value: libc::timespec { tv_sec: 0, tv_nsec: 0 },
        };
        unsafe {
            libc::timerfd_settime(self.fd.as_raw_fd(), 0, &spec, std::ptr::null_mut());
        }
    }

    pub fn drain(&self) -> u64 {
        let mut exp: u64 = 0;
        let n = unsafe { libc::read(self.fd.as_raw_fd(), &mut exp as *mut u64 as *mut _, 8) };
        if n == 8 { exp } else { 0 }
    }
}

/// Pull-on-VBlank shared terminal bridge (Model D) with:
/// - Fine-grained PTY chunk locking (`~2-5 us` snapshot pull)
/// - Edge-triggered `eventfd` wakeup (0 syscall storm under 350+ MiB/s PTY flood!)
/// - Detailed input-latency stage timestamps (PTY read ns, parse end ns)
/// - Synchronized Output (`?2026` BSU/ESU) tracking so frames never tear!
pub struct TerminalBridge {
    pub term: Mutex<Terminal>,
    pub notifier: EventFdNotifier,
    pub last_read_ns: AtomicU64,
    pub last_parse_done_ns: AtomicU64,
    pub last_parse_dur_ns: AtomicU64,
    pub dirty_updates: AtomicU64,
    pub sync_output_active: AtomicBool,
    pub sync_started_ns: AtomicU64,
}

impl TerminalBridge {
    pub fn new(term: Terminal) -> Self {
        Self {
            term: Mutex::new(term),
            notifier: EventFdNotifier::new().expect("eventfd"),
            last_read_ns: AtomicU64::new(0),
            last_parse_done_ns: AtomicU64::new(0),
            last_parse_dur_ns: AtomicU64::new(0),
            dirty_updates: AtomicU64::new(0),
            sync_output_active: AtomicBool::new(false),
            sync_started_ns: AtomicU64::new(0),
        }
    }

    pub fn feed_bytes(&self, bytes: &[u8], read_ts_ns: u64) -> Vec<u8> {
        let p0 = now_ns();
        let mut t = self.term.lock();
        let previous_batch = t.state.sync_output_frames;
        t.advance_bytes(bytes);
        let resp = t.take_responses();
        let in_sync = t.state.modes.contains(TerminalModes::SYNC_OUTPUT);
        let p1 = now_ns();
        self.last_read_ns.store(read_ts_ns, Ordering::Relaxed);
        self.last_parse_done_ns.store(p1, Ordering::Relaxed);
        self.last_parse_dur_ns.store(p1.saturating_sub(p0), Ordering::Relaxed);
        let was_dirty = self.dirty_updates.fetch_add(1, Ordering::Release) != 0;
        let was_sync = self.sync_output_active.load(Ordering::Relaxed);

        if in_sync && (previous_batch != t.state.sync_output_frames || !was_sync) {
            self.sync_started_ns.store(p1, Ordering::Relaxed);
        }
        self.sync_output_active.store(in_sync, Ordering::Release);
        drop(t);
        // The outstanding BSU already has a wake or a watchdog. A watchdog
        // snapshot clears dirty, so the first subsequent write must wake it.
        if !in_sync || !was_sync || !was_dirty {
            self.notifier.notify_once();
        }
        resp
    }

    pub fn pull_snapshot(
        &self,
        snap: &mut RenderSnapshot,
        viewport_offset: usize,
    ) -> (u64, u64, u64, u64, TerminalModes) {
        self.try_pull_snapshot(snap, viewport_offset, 0).unwrap()
    }

    /// Check the BSU deadline under the same lock as the snapshot. A producer
    /// can enter a new batch between the scheduler's decision and this pull.
    pub fn try_pull_snapshot(
        &self, snap: &mut RenderSnapshot, viewport_offset: usize, timeout_ms: u64,
    ) -> Option<(u64,u64,u64,u64,TerminalModes)> {
        self.pull_inner(snap, viewport_offset, timeout_ms, false)
    }

    pub(crate) fn pull_interactive(
        &self, snap: &mut RenderSnapshot, offset: usize, timeout_ms: u64,
    ) -> bool {
        self.pull_inner(snap, offset, timeout_ms, true).is_some()
    }

    fn pull_inner(
        &self, snap: &mut RenderSnapshot, mut viewport_offset: usize, timeout_ms: u64, anchor: bool,
    ) -> Option<(u64,u64,u64,u64,TerminalModes)> {
        self.notifier.drain();
        let l0 = now_ns();
        let mut t = self.term.lock();
        let l1 = now_ns();
        if timeout_ms != 0 && t.state.modes.contains(TerminalModes::SYNC_OUTPUT)
            && l1.saturating_sub(self.sync_started_ns.load(Ordering::Relaxed)) / 1_000_000 < timeout_ms {
            return None;
        }
        // Preserve the same top line while reading history, even at ring capacity.
        if anchor && viewport_offset != 0 {
            let grid = t.state.active_grid();
            viewport_offset = if snap.screen_epoch == t.state.screen_epoch {
                let top = snap.live_top().saturating_sub(viewport_offset);
                (grid.first_row() + grid.scrollback_len()).saturating_sub(top)
            } else { 0 };
        }
        t.snapshot_into(snap, viewport_offset);
        let s1 = now_ns();
        let modes = t.state.modes;
        self.dirty_updates.store(0, Ordering::Release);
        let lock_wait_us = (l1 - l0) / 1000;
        let snap_us = (s1 - l1) / 1000;
        let read_ns = self.last_read_ns.load(Ordering::Relaxed);
        let parse_us = self.last_parse_dur_ns.load(Ordering::Relaxed) / 1000;
        drop(t);
        Some((lock_wait_us, snap_us, read_ns, parse_us, modes))
    }

    pub fn modes(&self) -> TerminalModes {
        self.term.lock().state.modes
    }

    pub fn scrollback_len(&self) -> usize {
        self.term.lock().scrollback_len()
    }
}
