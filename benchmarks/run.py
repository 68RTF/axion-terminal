#!/usr/bin/env python3
"""Unified external benchmark runner for Axion Term v0.1.0 and competitors.

Suites: pty, sync, startup, memory, idle (or 'all').
All synchronization uses real events (PTY worker control socket, DSR \\x1b[6n,
and Wayland wire wl_surface.commit via wayland_proxy.py). Stdlib only.
"""

from __future__ import annotations

import argparse
import base64
import csv
import fcntl
import json
import os
import random
import re
import select
import shlex
import shutil
import signal
import socket
import struct
import subprocess
import sys
import tempfile
import termios
import time
import tty
from dataclasses import dataclass
from pathlib import Path
from typing import Dict, List, Optional, Sequence, Tuple

_BENCH_DIR = Path(__file__).resolve().parent
_REPO_ROOT = _BENCH_DIR.parent
if str(_BENCH_DIR) not in sys.path:
    sys.path.insert(0, str(_BENCH_DIR))

from metrics import ProcessSample, collect_env_metadata, collect_sample  # noqa: E402
from wayland_proxy import WaylandProxy  # noqa: E402
from workloads import (  # noqa: E402
    DEFAULT_SEED,
    WORKLOAD_GENERATORS,
    gen_memory_10k,
    gen_sync_frames,
)

DEFAULT_AXION_BIN = _REPO_ROOT / "axion-terminal" / "target" / "release" / "axion-terminal"
BENCH_CLASS_REGEX = r"^(org\.axion\.Bench|axion-bench|axion-bench-alacritty)$"
_STARTUP_PROBE_SRC = _BENCH_DIR / "startup_probe.c"
_STARTUP_PROBE_BIN = _BENCH_DIR / "startup_probe"
DEFAULT_TERMINALS = [
    "axion-shm",
    "axion-gles",
    "foot",
    "foot-daemon",
    "kitty-default",
    "kitty-uncapped",
    "ghostty",
    "alacritty",
]
_DSR_RE = re.compile(rb"\x1b\[\d+;\d+R")


# ---------------------------------------------------------------------------
# Native startup probe & Hyprland float guard
# ---------------------------------------------------------------------------

def ensure_startup_probe() -> Tuple[Optional[Path], str]:
    """Build benchmarks/startup_probe from startup_probe.c when possible."""
    if _STARTUP_PROBE_SRC.is_file():
        needs_build = (
            not _STARTUP_PROBE_BIN.is_file()
            or _STARTUP_PROBE_BIN.stat().st_mtime < _STARTUP_PROBE_SRC.stat().st_mtime
        )
        if needs_build:
            cc = shutil.which("cc") or shutil.which("gcc") or shutil.which("clang")
            if cc:
                try:
                    res = subprocess.run(
                        [cc, "-O2", "-Wall", "-Wextra", "-o", str(_STARTUP_PROBE_BIN), str(_STARTUP_PROBE_SRC)],
                        capture_output=True,
                        text=True,
                        timeout=15.0,
                        check=False,
                    )
                    if res.returncode != 0:
                        return None, f"cc_failed:{res.stderr.strip()[:120]}"
                except (OSError, subprocess.TimeoutExpired) as exc:
                    return None, f"cc_error:{exc}"
            else:
                return None, "no_cc"
        if _STARTUP_PROBE_BIN.is_file() and os.access(_STARTUP_PROBE_BIN, os.X_OK):
            return _STARTUP_PROBE_BIN, "native_c"
    return None, "python_fallback"


def _hypr_float_cmd_candidates() -> List[Tuple[str, List[str]]]:
    """Return (label, argv) candidates for Hyprland 0.57+ Lua eval and legacy keyword."""
    lua_class = BENCH_CLASS_REGEX.replace("\\", "\\\\")
    # Alacritty 0.17 on Wayland ignores window.dimensions under Hyprland floating (opens 800x600);
    # size 1080x720 aligns JetBrains Mono 11pt to exact 120x36 cells without touching other terminals.
    lua_code = (
        f'hl.window_rule({{ match = {{ class = "{lua_class}" }}, float = true }}); '
        'hl.window_rule({ match = { class = "^(axion-bench-alacritty)$" }, float = true, size = { 1080, 720 } })'
    )
    return [
        ("lua_eval", ["hyprctl", "eval", lua_code]),
        ("keyword_match_first", ["hyprctl", "keyword", "windowrule", f"match:class {BENCH_CLASS_REGEX}, float on"]),
        ("keyword_float_on", ["hyprctl", "keyword", "windowrule", f"float on, match:class {BENCH_CLASS_REGEX}"]),
        ("keyword_float_match", ["hyprctl", "keyword", "windowrule", f"float, match:class {BENCH_CLASS_REGEX}"]),
        ("keyword_legacy", ["hyprctl", "keyword", "windowrule", f"float,class:{BENCH_CLASS_REGEX}"]),
    ]


def _hypr_cmd_succeeded(returncode: int, stdout: str, stderr: str) -> bool:
    """hyprctl returns rc=0 even for 'unknown request', so check output explicitly."""
    combined = f"{stdout}\n{stderr}".strip().lower()
    if returncode != 0:
        return False
    if "unknown request" in combined or "error" in combined or "not enough arguments" in combined:
        return False
    return combined == "ok" or combined.startswith("ok")


class HyprlandFloatGuard:
    """Temporarily floats benchmark windows on Hyprland and restores config on exit."""

    def __init__(self, enabled: bool = True) -> None:
        self.enabled = enabled
        self.applied_rule: Optional[str] = None
        self.status: str = "disabled"
        self.errors: List[str] = []

    def __enter__(self) -> "HyprlandFloatGuard":
        if not self.enabled:
            self.status = "disabled"
            return self
        if not os.environ.get("HYPRLAND_INSTANCE_SIGNATURE") or not shutil.which("hyprctl"):
            self.status = "not_hyprland"
            return self
        for label, cmd in _hypr_float_cmd_candidates():
            try:
                res = subprocess.run(
                    cmd,
                    capture_output=True,
                    text=True,
                    timeout=3.0,
                    check=False,
                )
                out = (res.stdout or "").strip()
                err = (res.stderr or "").strip()
                if _hypr_cmd_succeeded(res.returncode, out, err):
                    self.applied_rule = label
                    self.status = f"active:{label}"
                    return self
                self.errors.append(f"{label}: rc={res.returncode} stdout={out!r} stderr={err!r}")
            except (OSError, subprocess.TimeoutExpired) as exc:
                self.errors.append(f"{label}: exc={exc}")
                break
        self.status = "rule_apply_failed"
        for msg in self.errors:
            print(f"[hypr-float] attempt failed: {msg}", file=sys.stderr)
        return self

    def __exit__(self, exc_type, exc, tb) -> None:
        if self.applied_rule is not None:
            try:
                res = subprocess.run(
                    ["hyprctl", "reload", "config-only"],
                    capture_output=True,
                    text=True,
                    timeout=3.0,
                    check=False,
                )
                if res.returncode != 0:
                    print(
                        f"[hypr-float] reload warning: rc={res.returncode} "
                        f"stdout={res.stdout.strip()!r} stderr={res.stderr.strip()!r}",
                        file=sys.stderr,
                    )
            except (OSError, subprocess.TimeoutExpired) as exc:
                print(f"[hypr-float] reload warning: {exc}", file=sys.stderr)
            self.applied_rule = None


# ---------------------------------------------------------------------------
# Internal PTY worker (runs inside each terminal under test)
# ---------------------------------------------------------------------------

def _get_winsize(fd: int) -> Tuple[int, int]:
    """Return (cols, rows) via TIOCGWINSZ."""
    try:
        packed = fcntl.ioctl(fd, termios.TIOCGWINSZ, b"\x00" * 8)
        rows, cols, _xpix, _ypix = struct.unpack("HHHH", packed)
        return int(cols), int(rows)
    except OSError:
        return 0, 0


def _write_all(fd: int, data: memoryview | bytes) -> bool:
    """Write all bytes to fd; returns False on pipe/terminal close."""
    view = memoryview(data)
    sent = 0
    total = len(view)
    while sent < total:
        try:
            n = os.write(fd, view[sent:])
        except InterruptedError:
            continue
        except OSError:
            return False
        if n <= 0:
            return False
        sent += n
    return True


def _drain_fd(fd: int, max_bytes: int = 65536) -> None:
    """Drop any stale pending input before issuing a fresh synchronous DSR."""
    drained = 0
    while drained < max_bytes:
        try:
            rlist, _, _ = select.select([fd], [], [], 0.0)
        except (OSError, ValueError):
            break
        if not rlist:
            break
        try:
            chunk = os.read(fd, 4096)
        except (InterruptedError, BlockingIOError):
            continue
        except OSError:
            break
        if not chunk:
            break
        drained += len(chunk)


def _wait_dsr(out_fd: int, in_fd: int, timeout_s: float = 30.0) -> Tuple[bool, str]:
    """Write DSR \\x1b[6n to out_fd and wait for \\x1b[row;colR on raw in_fd."""
    _drain_fd(in_fd)
    _write_all(out_fd, b"\x1b[6n")
    buf = bytearray()
    deadline = time.monotonic() + timeout_s
    while True:
        remaining = deadline - time.monotonic()
        if remaining <= 0:
            return False, repr(bytes(buf[-128:]))
        rlist, _, _ = select.select([in_fd], [], [], min(remaining, 0.25))
        if not rlist:
            continue
        try:
            chunk = os.read(in_fd, 4096)
        except InterruptedError:
            continue
        except OSError:
            return False, "oserror"
        if not chunk:
            return False, "eof"
        buf.extend(chunk)
        if _DSR_RE.search(buf):
            return True, ""
        if len(buf) > 65536:
            del buf[:-256]


def _recv_line(sock: socket.socket, buf: bytearray) -> Optional[str]:
    while True:
        nl = buf.find(b"\n")
        if nl != -1:
            line = bytes(buf[:nl]).decode("utf-8", errors="replace")
            del buf[: nl + 1]
            return line
        chunk = sock.recv(65536)
        if not chunk:
            return None
        buf.extend(chunk)


def _send_json(sock: socket.socket, obj: Dict[str, object]) -> None:
    sock.sendall((json.dumps(obj) + "\n").encode("utf-8"))


def _worker_main(ctrl_sock_path: str) -> int:
    ready_ns = time.monotonic_ns()
    tty_fd = sys.stdout.fileno()
    in_fd = sys.stdin.fileno()
    cols, rows = _get_winsize(tty_fd)

    saved_attrs = None
    try:
        saved_attrs = termios.tcgetattr(in_fd)
        tty.setraw(in_fd)
    except termios.error:
        saved_attrs = None

    sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    sock.connect(ctrl_sock_path)
    buf = bytearray()
    try:
        _send_json(
            sock,
            {"event": "ready", "ready_ns": ready_ns, "cols": cols, "rows": rows},
        )
        while True:
            line = _recv_line(sock, buf)
            if line is None:
                break
            req = json.loads(line)
            op = req.get("op")

            if op == "check_size":
                c, r = _get_winsize(tty_fd)
                _send_json(sock, {"event": "size", "cols": c, "rows": r})
            elif op == "stream_file":
                path = req["path"]
                use_dsr = bool(req.get("dsr", True))
                chunk_size = int(req.get("chunk_bytes", 65536))
                total = 0
                t0 = time.monotonic_ns()
                with open(path, "rb") as f:
                    while True:
                        data = f.read(chunk_size)
                        if not data:
                            break
                        if not _write_all(tty_fd, data):
                            _send_json(sock, {"event": "error", "message": "tty write failed during stream_file"})
                            return 1
                        total += len(data)
                if use_dsr:
                    dsr_ok, dsr_tail = _wait_dsr(
                        tty_fd, in_fd, timeout_s=float(req.get("timeout_s", 30.0))
                    )
                else:
                    dsr_ok, dsr_tail = True, ""
                t1 = time.monotonic_ns()
                _send_json(
                    sock,
                    {
                        "event": "done",
                        "elapsed_ns": t1 - t0,
                        "bytes": total,
                        "dsr_ok": dsr_ok,
                        "dsr_tail": dsr_tail,
                    },
                )
            elif op == "stream_sync_frames":
                path = req["path"]
                hz = float(req.get("hz", 60.0))
                interval_ns = int(1e9 / hz) if hz > 0 else 0
                total_bytes = 0
                frames = 0
                t0 = time.monotonic_ns()
                with open(path, "rb") as f:
                    while True:
                        hdr = f.read(4)
                        if len(hdr) < 4:
                            break
                        (flen,) = struct.unpack("<I", hdr)
                        payload = f.read(flen)
                        if len(payload) < flen:
                            break
                        if not _write_all(tty_fd, payload):
                            _send_json(sock, {"event": "error", "message": "tty write failed during stream_sync_frames"})
                            return 1
                        total_bytes += flen
                        frames += 1
                        if interval_ns > 0:
                            target_ns = t0 + frames * interval_ns
                            rem_ns = target_ns - time.monotonic_ns()
                            if rem_ns > 0:
                                time.sleep(rem_ns / 1e9)
                dsr_ok, dsr_tail = _wait_dsr(
                    tty_fd, in_fd, timeout_s=float(req.get("timeout_s", 30.0))
                )
                t1 = time.monotonic_ns()
                _send_json(
                    sock,
                    {
                        "event": "done",
                        "elapsed_ns": t1 - t0,
                        "bytes": total_bytes,
                        "frames": frames,
                        "dsr_ok": dsr_ok,
                        "dsr_tail": dsr_tail,
                    },
                )
            elif op == "send_frame":
                raw = base64.b64decode(req["data_b64"])
                _write_all(tty_fd, raw)
                _send_json(sock, {"event": "sent", "bytes": len(raw)})
            elif op == "ris":
                _write_all(tty_fd, b"\x1b[3J\x1b[2J\x1bc")
                dsr_ok, dsr_tail = _wait_dsr(tty_fd, in_fd, timeout_s=15.0)
                _send_json(sock, {"event": "done", "dsr_ok": dsr_ok, "dsr_tail": dsr_tail})
            elif op == "write_bytes":
                raw = base64.b64decode(req["data_b64"])
                _write_all(tty_fd, raw)
                if req.get("dsr", True):
                    dsr_ok, dsr_tail = _wait_dsr(tty_fd, in_fd, timeout_s=15.0)
                else:
                    dsr_ok, dsr_tail = True, ""
                _send_json(sock, {"event": "done", "dsr_ok": dsr_ok, "dsr_tail": dsr_tail})
            elif op == "quit":
                _send_json(sock, {"event": "bye"})
                break
            else:
                _send_json(sock, {"event": "error", "message": f"unknown op: {op}"})
    finally:
        sock.close()
        if saved_attrs is not None:
            try:
                termios.tcsetattr(in_fd, termios.TCSADRAIN, saved_attrs)
            except termios.error:
                pass
    return 0


# ---------------------------------------------------------------------------
# Terminal specs & launchers
# ---------------------------------------------------------------------------

@dataclass
class TerminalSpec:
    name: str
    bin_path: Optional[str]
    config_path: Optional[Path]
    is_daemon_client: bool = False
    daemon_bin_path: Optional[str] = None
    extra_note: str = ""


def resolve_terminals(
    requested: Sequence[str],
    axion_bin: Path,
    wallpaper: Optional[Path] = None,
) -> Tuple[List[TerminalSpec], List[Tuple[str, str]]]:
    """Return (available_specs, skipped[(name, reason)])."""
    cfg_dir = _BENCH_DIR / "configs"
    axion_str = str(axion_bin) if axion_bin.is_file() else None
    foot_bin = shutil.which("foot")
    footclient_bin = shutil.which("footclient")
    kitty_bin = shutil.which("kitty")
    ghostty_bin = shutil.which("ghostty")
    alacritty_bin = shutil.which("alacritty")

    catalog: Dict[str, TerminalSpec] = {
        "axion-shm": TerminalSpec("axion-shm", axion_str, cfg_dir / "axion-shm.toml"),
        "axion-gles": TerminalSpec("axion-gles", axion_str, cfg_dir / "axion-gles.toml"),
        "axion-gles-wallpaper": TerminalSpec(
            "axion-gles-wallpaper",
            axion_str,
            cfg_dir / "axion-gles.toml",
            extra_note="separate row with --bg wallpaper",
        ),
        "foot": TerminalSpec("foot", foot_bin, cfg_dir / "foot.ini"),
        "foot-daemon": TerminalSpec(
            "foot-daemon",
            footclient_bin,
            cfg_dir / "foot.ini",
            is_daemon_client=True,
            daemon_bin_path=foot_bin,
            extra_note="memory/idle summed across foot --server + footclient",
        ),
        "kitty-default": TerminalSpec("kitty-default", kitty_bin, cfg_dir / "kitty-default.conf"),
        "kitty-uncapped": TerminalSpec("kitty-uncapped", kitty_bin, cfg_dir / "kitty-uncapped.conf"),
        "ghostty": TerminalSpec("ghostty", ghostty_bin, cfg_dir / "ghostty.conf"),
        "alacritty": TerminalSpec("alacritty", alacritty_bin, cfg_dir / "alacritty.toml"),
    }

    available: List[TerminalSpec] = []
    skipped: List[Tuple[str, str]] = []
    for name in requested:
        spec = catalog.get(name)
        if spec is None:
            skipped.append((name, "unknown terminal profile"))
            continue
        if name == "axion-gles-wallpaper" and (wallpaper is None or not wallpaper.is_file()):
            skipped.append((name, "no --wallpaper file provided"))
            continue
        if not spec.bin_path:
            skipped.append((name, "binary not found"))
            continue
        if spec.is_daemon_client and not spec.daemon_bin_path:
            skipped.append((name, "foot server binary not found"))
            continue
        if spec.config_path and not spec.config_path.is_file():
            skipped.append((name, f"missing config {spec.config_path}"))
            continue
        available.append(spec)
    return available, skipped


def build_launch_cmd(
    spec: TerminalSpec,
    worker_argv: List[str],
    cols: int,
    rows: int,
    foot_sock: Optional[Path] = None,
    wallpaper: Optional[Path] = None,
    use_exec_prefix: bool = False,
) -> List[str]:
    assert spec.bin_path is not None
    worker_shell = " ".join(shlex.quote(a) for a in worker_argv)
    if use_exec_prefix:
        worker_shell = f"exec {worker_shell}"
    cfg = str(spec.config_path) if spec.config_path else ""

    if spec.name == "axion-shm":
        return [
            spec.bin_path, "--config", cfg, "--renderer", "shm",
            "--cols", str(cols), "--rows", str(rows),
            "--cmd", worker_shell, "--exit-on-eof",
        ]
    if spec.name == "axion-gles":
        return [
            spec.bin_path, "--config", cfg, "--renderer", "gles",
            "--cols", str(cols), "--rows", str(rows),
            "--cmd", worker_shell, "--exit-on-eof",
        ]
    if spec.name == "axion-gles-wallpaper":
        assert wallpaper is not None
        return [
            spec.bin_path, "--config", cfg, "--renderer", "gles",
            "--cols", str(cols), "--rows", str(rows),
            "--bg", str(wallpaper),
            "--cmd", worker_shell, "--exit-on-eof",
        ]
    if spec.name == "foot":
        return [
            spec.bin_path, "--config", cfg, "--app-id=axion-bench",
            "--window-size-chars", f"{cols}x{rows}", *worker_argv,
        ]
    if spec.name == "foot-daemon":
        assert foot_sock is not None
        return [
            spec.bin_path, "--server-socket", str(foot_sock),
            "--app-id=axion-bench", "--window-size-chars", f"{cols}x{rows}",
            *worker_argv,
        ]
    if spec.name in ("kitty-default", "kitty-uncapped"):
        return [
            spec.bin_path, "--config", cfg, "--class=axion-bench",
            "-o", f"initial_window_width={cols}c",
            "-o", f"initial_window_height={rows}c",
            "-o", "remember_window_size=no",
            "--", *worker_argv,
        ]
    if spec.name == "ghostty":
        return [
            spec.bin_path, f"--config-file={cfg}", "--class=org.axion.Bench",
            f"--window-width={cols}", f"--window-height={rows}",
            "-e", *worker_argv,
        ]
    if spec.name == "alacritty":
        return [
            spec.bin_path, "--config-file", cfg, "--class=axion-bench-alacritty",
            "-o", f"window.dimensions.columns={cols}",
            "-o", f"window.dimensions.lines={rows}",
            "-e", *worker_argv,
        ]
    raise ValueError(f"Unsupported terminal: {spec.name}")


# ---------------------------------------------------------------------------
# Managed terminal session
# ---------------------------------------------------------------------------

class TerminalSession:
    """Runs a terminal attached to a WaylandProxy and an internal PTY worker."""

    def __init__(
        self,
        spec: TerminalSpec,
        cols: int,
        rows: int,
        tmp_dir: Path,
        wallpaper: Optional[Path] = None,
    ) -> None:
        self.spec = spec
        self.cols = cols
        self.rows = rows
        self.tmp_dir = tmp_dir
        self.wallpaper = wallpaper
        self.proxy: Optional[WaylandProxy] = None
        self.daemon_proc: Optional[subprocess.Popen] = None
        self.proc: Optional[subprocess.Popen] = None
        self.ctrl_listen: Optional[socket.socket] = None
        self.ctrl_conn: Optional[socket.socket] = None
        self.ctrl_buf = bytearray()
        self.ctrl_path = tmp_dir / f"ctrl-{spec.name}-{time.monotonic_ns()}.sock"
        self.foot_sock = tmp_dir / f"foot-{time.monotonic_ns()}.sock"
        self.stderr_path = tmp_dir / f"stderr-{spec.name}-{time.monotonic_ns()}.log"
        self._stderr_file = None
        self.exec_ns: int = 0
        self.ready_ns: int = 0
        self.first_commit_ns: Optional[int] = None
        self.actual_cols: int = 0
        self.actual_rows: int = 0

    def stderr_tail(self, max_chars: int = 300) -> str:
        try:
            if self._stderr_file is not None:
                self._stderr_file.flush()
            text = self.stderr_path.read_text(encoding="utf-8", errors="replace").strip()
            if len(text) > max_chars:
                text = text[-max_chars:]
            return " | ".join(line.strip() for line in text.splitlines() if line.strip())
        except OSError:
            return ""

    def _diag_suffix(self) -> str:
        rc = self.proc.poll() if self.proc is not None else None
        tail = self.stderr_tail()
        parts = [f"terminal={self.spec.name}", f"rc={rc}"]
        if tail:
            parts.append(f"stderr={tail!r}")
        return " ".join(parts)

    def start(self, timeout_s: float = 15.0) -> None:
        self.proxy = WaylandProxy()
        self.proxy.start()

        lsock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        lsock.bind(str(self.ctrl_path))
        lsock.listen(1)
        lsock.settimeout(timeout_s)
        self.ctrl_listen = lsock

        env = os.environ.copy()
        env["WAYLAND_DISPLAY"] = self.proxy.socket_name
        self._stderr_file = self.stderr_path.open("w+", encoding="utf-8", errors="replace")

        # For foot-daemon, start foot --server BEFORE measuring footclient exec.
        if self.spec.is_daemon_client:
            assert self.spec.daemon_bin_path and self.spec.config_path
            dcmd = [
                self.spec.daemon_bin_path,
                "--server=" + str(self.foot_sock),
                "--config", str(self.spec.config_path),
                "--app-id=axion-bench",
                "--window-size-chars", f"{self.cols}x{self.rows}",
            ]
            self.daemon_proc = subprocess.Popen(
                dcmd, env=env, stdout=subprocess.DEVNULL, stderr=self._stderr_file
            )
            deadline = time.monotonic() + 5.0
            while not self.foot_sock.exists() and time.monotonic() < deadline:
                time.sleep(0.005)
            self.proxy.reset_commits()

        worker_argv = [sys.executable, str(Path(__file__).resolve()), "--worker", str(self.ctrl_path)]
        cmd = build_launch_cmd(
            self.spec,
            worker_argv,
            cols=self.cols,
            rows=self.rows,
            foot_sock=self.foot_sock if self.spec.is_daemon_client else None,
            wallpaper=self.wallpaper,
        )

        self.exec_ns = time.monotonic_ns()
        self.proc = subprocess.Popen(
            cmd, env=env, stdout=subprocess.DEVNULL, stderr=self._stderr_file
        )

        try:
            conn, _ = lsock.accept()
        except OSError as exc:
            raise RuntimeError(f"worker connect failed ({exc}) {self._diag_suffix()}") from exc
        conn.settimeout(timeout_s)
        self.ctrl_conn = conn
        msg = self._recv()
        if not msg or msg.get("event") != "ready":
            raise RuntimeError(f"worker failed to report ready: {msg!r} {self._diag_suffix()}")
        self.ready_ns = int(msg["ready_ns"])
        self.actual_cols = int(msg["cols"])
        self.actual_rows = int(msg["rows"])

        # Wait for real first wl_surface.commit from the Wayland proxy,
        # then re-query TIOCGWINSZ so post-configure floating size is captured.
        self.first_commit_ns = self.proxy.wait_for_commit(min_count=1, timeout=timeout_s)
        if self.first_commit_ns is not None:
            self.check_grid()

    def _recv(self) -> Optional[Dict[str, object]]:
        assert self.ctrl_conn is not None
        line = _recv_line(self.ctrl_conn, self.ctrl_buf)
        return json.loads(line) if line is not None else None

    def request(self, payload: Dict[str, object], timeout_s: float = 60.0) -> Dict[str, object]:
        assert self.ctrl_conn is not None
        self.ctrl_conn.settimeout(timeout_s)
        try:
            _send_json(self.ctrl_conn, payload)
            resp = self._recv()
        except OSError as exc:
            raise RuntimeError(
                f"worker error during {payload.get('op')}: {exc} {self._diag_suffix()}"
            ) from exc
        if resp is None:
            raise RuntimeError(f"worker disconnected during {payload.get('op')} {self._diag_suffix()}")
        if resp.get("event") == "error":
            raise RuntimeError(
                f"worker error during {payload.get('op')}: {resp.get('message')} {self._diag_suffix()}"
            )
        return resp

    def check_grid(self) -> Tuple[int, int, bool]:
        resp = self.request({"op": "check_size"}, timeout_s=5.0)
        self.actual_cols = int(resp["cols"])
        self.actual_rows = int(resp["rows"])
        return self.actual_cols, self.actual_rows, (
            self.actual_cols == self.cols and self.actual_rows == self.rows
        )

    def collect_resources(self, elapsed_s: float = 0.0) -> ProcessSample:
        assert self.proc is not None
        s = collect_sample(self.proc.pid, elapsed_s=elapsed_s)
        if self.daemon_proc is not None and self.daemon_proc.poll() is None:
            d = collect_sample(self.daemon_proc.pid, elapsed_s=elapsed_s)
            regions: Dict[str, int] = {}
            for src in (s.gpu_regions_kib, d.gpu_regions_kib):
                if src:
                    for k, v in src.items():
                        regions[k] = regions.get(k, 0) + v
            return ProcessSample(
                elapsed_s=round(elapsed_s, 3),
                rss_kib=s.rss_kib + d.rss_kib,
                pss_kib=s.pss_kib + d.pss_kib,
                uss_kib=s.uss_kib + d.uss_kib,
                swap_pss_kib=s.swap_pss_kib + d.swap_pss_kib,
                gpu_drm_kib=s.gpu_drm_kib + d.gpu_drm_kib,
                fds=s.fds + d.fds,
                threads=s.threads + d.threads,
                cpu_ms=round(s.cpu_ms + d.cpu_ms, 3),
                vol_ctxt=s.vol_ctxt + d.vol_ctxt,
                invol_ctxt=s.invol_ctxt + d.invol_ctxt,
                gpu_regions_kib=regions or None,
            )
        return s

    def close(self) -> None:
        if self.ctrl_conn is not None:
            try:
                _send_json(self.ctrl_conn, {"op": "quit"})
                self.ctrl_conn.settimeout(1.5)
                self._recv()
            except OSError:
                pass
            try:
                self.ctrl_conn.close()
            except OSError:
                pass
            self.ctrl_conn = None
        if self.ctrl_listen is not None:
            try:
                self.ctrl_listen.close()
            except OSError:
                pass
            self.ctrl_listen = None
        for p in (self.proc, self.daemon_proc):
            if p is not None:
                pid = p.pid
                if p.poll() is None:
                    try:
                        p.terminate()
                        p.wait(timeout=0.8)
                    except (OSError, subprocess.TimeoutExpired):
                        try:
                            p.kill()
                            p.wait(timeout=0.5)
                        except OSError:
                            pass
                # Ensure process is fully reaped before the next terminal launches.
                deadline = time.monotonic() + 0.4
                while os.path.exists(f"/proc/{pid}") and time.monotonic() < deadline:
                    time.sleep(0.005)
        self.proc = None
        self.daemon_proc = None
        if self._stderr_file is not None:
            try:
                self._stderr_file.close()
            except OSError:
                pass
            self._stderr_file = None
        if self.proxy is not None:
            self.proxy.stop()
            self.proxy = None
        for path in (self.ctrl_path, self.foot_sock, self.stderr_path):
            if path.exists():
                try:
                    path.unlink()
                except OSError:
                    pass

    def __enter__(self) -> "TerminalSession":
        self.start()
        return self

    def __exit__(self, exc_type, exc, tb) -> None:
        self.close()


# ---------------------------------------------------------------------------
# Statistics & Reporting
# ---------------------------------------------------------------------------

def percentile(values: Sequence[float], q: float) -> float:
    if not values:
        return 0.0
    xs = sorted(values)
    idx = (len(xs) - 1) * q
    lo = int(idx)
    hi = min(lo + 1, len(xs) - 1)
    frac = idx - lo
    return xs[lo] * (1.0 - frac) + xs[hi] * frac


def median(values: Sequence[float]) -> float:
    return percentile(values, 0.5)


def p95(values: Sequence[float]) -> float:
    return percentile(values, 0.95)


def _format_summary_rows(raw: Dict[str, object]) -> List[Dict[str, object]]:
    rows: List[Dict[str, object]] = []
    suites = raw.get("suites", {})
    assert isinstance(suites, dict)

    # PTY
    for rec in suites.get("pty", []):
        err = rec.get("error")
        notes = f"n={len(rec['samples_mib_s'])} dsr_ok={rec['all_dsr_ok']}" + (f" err={err}" if err else "")
        rows.append({
            "suite": "pty",
            "terminal": rec["terminal"],
            "metric": rec["workload"],
            "unit": "MiB/s",
            "median": round(rec["median_mib_s"], 2),
            "p95": round(rec["p95_mib_s"], 2),
            "status": rec["status"],
            "grid": rec["grid"],
            "notes": notes,
        })
    # SYNC
    for rec in suites.get("sync", []):
        mode = rec.get("sync_mode", "paced")
        err = rec.get("error")
        if mode == "lockstep":
            notes = (
                f"mode=lockstep commits_med={rec['median_commits']:.0f}/{rec['target_frames']} "
                f"ratio={rec['median_commit_ratio']:.2f} "
                f"frame_med={rec.get('median_frame_ms', 0):.2f}ms"
            )
        else:
            notes = (
                f"mode=paced@{rec.get('sync_hz', 60)}Hz "
                f"commits_med={rec['median_commits']:.0f}/{rec['target_frames']} "
                f"ratio={rec['median_commit_ratio']:.2f} "
                f"in_fps={rec.get('median_input_fps', 0):.1f}"
            )
        if err:
            notes += f" err={err}"
        rows.append({
            "suite": "sync",
            "terminal": rec["terminal"],
            "metric": f"{rec['target_frames']}_frames_{mode}",
            "unit": "commit_fps",
            "median": round(rec["median_commit_fps"], 2),
            "p95": round(rec["p95_commit_fps"], 2),
            "status": rec["status"],
            "grid": rec["grid"],
            "notes": notes,
        })
    # STARTUP
    for rec in suites.get("startup", []):
        err = rec.get("error")
        notes = f"n={len(rec['samples_ms'])} probe={rec.get('probe_kind', 'native_c')}" + (f" err={err}" if err else "")
        rows.append({
            "suite": "startup",
            "terminal": rec["terminal"],
            "metric": "ready_and_first_commit",
            "unit": "ms",
            "median": round(rec["median_ms"], 2),
            "p95": round(rec["p95_ms"], 2),
            "status": rec["status"],
            "grid": rec["grid"],
            "notes": notes,
        })
    # MEMORY
    for rec in suites.get("memory", []):
        if rec.get("status") == "ERROR" or not rec.get("states"):
            rows.append({
                "suite": "memory",
                "terminal": rec["terminal"],
                "metric": "memory_error",
                "unit": "KiB",
                "median": 0,
                "p95": 0,
                "status": rec.get("status", "ERROR"),
                "grid": rec.get("grid", ""),
                "notes": f"err={rec.get('error', '')}",
            })
            continue
        for state in ("empty", "after_10k", "after_ris"):
            st = rec["states"].get(state, {})
            if not st:
                continue
            rows.append({
                "suite": "memory",
                "terminal": rec["terminal"],
                "metric": f"{state}_pss",
                "unit": "KiB",
                "median": st["pss_kib"],
                "p95": st["uss_kib"],
                "status": rec["status"],
                "grid": rec["grid"],
                "notes": f"gpu_drm_kib={st['gpu_drm_kib']} rss_kib={st['rss_kib']}",
            })
    # IDLE
    for rec in suites.get("idle", []):
        if rec.get("status") == "ERROR":
            rows.append({
                "suite": "idle",
                "terminal": rec["terminal"],
                "metric": f"idle_{rec.get('idle_secs', 0)}s",
                "unit": "cpu_ms",
                "median": 0,
                "p95": 0,
                "status": "ERROR",
                "grid": rec.get("grid", ""),
                "notes": f"err={rec.get('error', '')}",
            })
            continue
        rows.append({
            "suite": "idle",
            "terminal": rec["terminal"],
            "metric": f"idle_{rec['idle_secs']}s",
            "unit": "cpu_ms",
            "median": round(rec["delta_cpu_ms"], 2),
            "p95": round(rec["delta_vol_ctxt"] + rec["delta_invol_ctxt"], 0),
            "status": rec["status"],
            "grid": rec["grid"],
            "notes": f"commits={rec['commits']} vol={rec['delta_vol_ctxt']} invol={rec['delta_invol_ctxt']}",
        })
    return rows


def render_report(raw: Dict[str, object], summary_rows: List[Dict[str, object]]) -> str:
    meta = raw["metadata"]
    assert isinstance(meta, dict)
    target_grid = raw["target_grid"]
    lines: List[str] = [
        "# Axion Term v0.1.0 — Independent Benchmark Report",
        "",
        f"- **Mode:** `{raw['mode']}`",
        f"- **Target grid:** `{target_grid}`",
        f"- **Seed:** `{raw['seed']}`",
        f"- **Startup probe:** `{meta.get('startup_probe', 'unknown')}` | **Hyprland float:** `{meta.get('hypr_float_guard', 'n/a')}`",
        f"- **Sync mode:** `{raw.get('sync_mode', 'paced')}@{raw.get('sync_hz', 60)}Hz`",
        f"- **Git HEAD:** `{meta['git_head']}` (dirty: `{meta['git_dirty']}`)",
        f"- **Axion binary:** `{meta['axion_bin']}` ({meta['axion_bin_bytes']} bytes)",
        f"- **Axion SHA-256:** `{meta['axion_bin_sha256']}`",
        f"- **CPU:** {meta['cpu_model']} (governor: `{meta['cpu_governor']}`)",
        f"- **GPU:** {meta['gpu']}",
        f"- **Kernel / Arch:** `{meta['kernel']}` / `{meta['arch']}`",
        f"- **Compositor:** {meta['compositor']}",
        "",
    ]

    skipped = raw.get("skipped_terminals", [])
    if skipped:
        lines.append("## Skipped Terminals")
        lines.append("")
        lines.append("| Terminal | Reason |")
        lines.append("| --- | --- |")
        for name, reason in skipped:
            lines.append(f"| `{name}` | {reason} |")
        lines.append("")

    aligned = [r for r in summary_rows if r["status"] != "GRID_MISMATCH"]
    mismatched = [r for r in summary_rows if r["status"] == "GRID_MISMATCH"]

    lines.append("## Results (Aligned Grid Only)")
    lines.append("")
    if aligned:
        lines.append("| Suite | Terminal | Metric | Unit | Median | p95 / Aux | Status | Grid | Notes |")
        lines.append("| --- | --- | --- | --- | ---: | ---: | --- | --- | --- |")
        for r in aligned:
            lines.append(
                f"| {r['suite']} | `{r['terminal']}` | {r['metric']} | {r['unit']} "
                f"| {r['median']} | {r['p95']} | {r['status']} | `{r['grid']}` | {r['notes']} |"
            )
    else:
        lines.append("_No live aligned measurements were collected in this run._")
    lines.append("")

    if mismatched:
        lines.append("## GRID_MISMATCH (Excluded from Comparable Totals)")
        lines.append("")
        lines.append("| Suite | Terminal | Metric | Unit | Median | p95 / Aux | Actual Grid | Notes |")
        lines.append("| --- | --- | --- | --- | ---: | ---: | --- | --- |")
        for r in mismatched:
            lines.append(
                f"| {r['suite']} | `{r['terminal']}` | {r['metric']} | {r['unit']} "
                f"| {r['median']} | {r['p95']} | `{r['grid']}` | {r['notes']} |"
            )
        lines.append("")

    lines.extend([
        "## Methodology & Caveats",
        "",
        "- **Uniform external harness:** Every terminal runs the exact same internal PTY worker (`run.py --worker`) and connects through `benchmarks/wayland_proxy.py` (which forwards `SCM_RIGHTS` FDs verbatim and counts real `wl_surface.commit` frames).",
        "- **Zero guesswork sleeps:** PTY ingestion and RIS completion are synchronized on `DSR` (`\\x1b[6n` -> `\\x1b[row;colR`). Startup requires **both** the child worker's `ready` marker and the first `wl_surface.commit` observed by the Wayland proxy.",
        "- **Separate Axion rows:** `axion-shm` (CPU `wl_shm`) and `axion-gles` (GLES Direct SSBO) are always reported on separate rows. Optional `axion-gles-wallpaper` is strictly separate and never mixed with plain profiles.",
        "- **Condition alignment:** All configs share `JetBrains Mono 11pt`, `scale = 1.0`, `scrollback = 10_000`, non-blinking cursor, and zero padding. Any terminal whose actual `TIOCGWINSZ` grid differs from the target is flagged `GRID_MISMATCH` and separated above.",
        "- **Memory columns:** For `memory` rows, the `Median` column reports `PSS (KiB)` and `p95 / Aux` reports `USS (KiB)`; `gpu_drm_kib` (deduplicated `drm-resident-*` from `/proc/<pid>/fdinfo/*`) and `rss_kib` appear in `Notes`.",
        "- **Idle columns:** For `idle` rows, `Median` reports delta `CPU ms` and `p95 / Aux` reports total delta context switches (`vol + invol`); exact `wl_surface.commit` count appears in `Notes`.",
        "- **foot-daemon accounting:** `memory` and `idle` sum `foot --server` and `footclient` resources together so daemonization cannot hide resident memory or background wakeups.",
        "- **GPU memory availability:** Some virtual/sandboxed or older kernel drivers do not expose `drm-resident-*` in `/proc/<pid>/fdinfo/*`; in that case `gpu_drm_kib` reports `0`.",
        "",
    ])
    return "\n".join(lines)


def write_outputs(out_dir: Path, raw: Dict[str, object]) -> None:
    out_dir.mkdir(parents=True, exist_ok=True)
    summary_rows = _format_summary_rows(raw)
    (out_dir / "raw.json").write_text(json.dumps(raw, indent=2), encoding="utf-8")
    with (out_dir / "summary.csv").open("w", newline="", encoding="utf-8") as f:
        writer = csv.DictWriter(
            f,
            fieldnames=["suite", "terminal", "metric", "unit", "median", "p95", "status", "grid", "notes"],
        )
        writer.writeheader()
        writer.writerows(summary_rows)
    (out_dir / "REPORT.md").write_text(render_report(raw, summary_rows), encoding="utf-8")


# ---------------------------------------------------------------------------
# Suite implementations
# ---------------------------------------------------------------------------

def _build_payloads(tmp_dir: Path, cols: int, rows: int, pty_mib: float, sync_frames: int, seed: int) -> Dict[str, Path]:
    target_bytes = max(16 * 1024, int(pty_mib * 1024 * 1024))
    paths: Dict[str, Path] = {}
    for name, fn in WORKLOAD_GENERATORS.items():
        p = tmp_dir / f"wl-{name}.bin"
        if name in ("htop", "codex"):
            data = fn(target_bytes, cols=cols, rows=rows, seed=seed)
        else:
            data = fn(target_bytes, cols=cols, seed=seed)
        p.write_bytes(data)
        paths[name] = p

    frames = gen_sync_frames(num_frames=sync_frames, cols=cols, rows=rows, seed=seed)
    sync_path = tmp_dir / "wl-sync-frames.bin"
    with sync_path.open("wb") as f:
        for fr in frames:
            f.write(struct.pack("<I", len(fr)))
            f.write(fr)
    paths["sync_frames"] = sync_path

    mem_path = tmp_dir / "wl-memory-10k.bin"
    mem_path.write_bytes(gen_memory_10k(cols=cols, lines=10_000, seed=seed))
    paths["memory_10k"] = mem_path
    return paths


def run_pty_suite(
    specs: List[TerminalSpec],
    payloads: Dict[str, Path],
    rounds: int,
    cols: int,
    rows: int,
    tmp_dir: Path,
    rng: random.Random,
    wallpaper: Optional[Path],
    fresh_session_per_round: bool = False,
) -> List[Dict[str, object]]:
    """Run strictly one terminal window at a time; reuse session across rounds by default."""
    results_map: Dict[Tuple[str, str], Dict[str, object]] = {
        (spec.name, wl): {
            "terminal": spec.name,
            "workload": wl,
            "grid": "",
            "status": "OK",
            "samples_mib_s": [],
            "all_dsr_ok": True,
            "dsr_failures": [],
        }
        for spec in specs
        for wl in WORKLOAD_GENERATORS
    }

    def _run_workloads_on_session(sess: TerminalSession, spec: TerminalSpec) -> None:
        ok_grid = (sess.actual_cols == cols and sess.actual_rows == rows)
        grid_str = f"{sess.actual_cols}x{sess.actual_rows}"
        wls = list(WORKLOAD_GENERATORS.keys())
        rng.shuffle(wls)
        for wl in wls:
            sess.request({"op": "ris"})
            resp = sess.request(
                {"op": "stream_file", "path": str(payloads[wl]), "dsr": True, "timeout_s": 20.0},
                timeout_s=45.0,
            )
            elapsed_s = max(1e-9, float(resp["elapsed_ns"]) / 1e9)
            mib_s = (float(resp["bytes"]) / (1024.0 * 1024.0)) / elapsed_s
            rec = results_map[(spec.name, wl)]
            rec["grid"] = grid_str
            if not ok_grid:
                rec["status"] = "GRID_MISMATCH"
            rec["samples_mib_s"].append(round(mib_s, 3))
            if not resp.get("dsr_ok"):
                rec["all_dsr_ok"] = False
                tail = str(resp.get("dsr_tail", ""))
                if tail:
                    rec["dsr_failures"].append(tail)

    if fresh_session_per_round:
        for r in range(rounds):
            order = list(specs)
            rng.shuffle(order)
            for idx, spec in enumerate(order, 1):
                t0 = time.monotonic()
                try:
                    with TerminalSession(spec, cols, rows, tmp_dir, wallpaper=wallpaper) as sess:
                        for _ in range(1):
                            _run_workloads_on_session(sess, spec)
                        print(
                            f"  [pty r{r + 1}/{rounds} {idx}/{len(order)}] {spec.name} "
                            f"({sess.actual_cols}x{sess.actual_rows}) {time.monotonic() - t0:.1f}s",
                            flush=True,
                        )
                except (RuntimeError, OSError, TimeoutError) as exc:
                    print(f"  [pty ERROR] {spec.name}: {exc}", flush=True)
                    for wl in WORKLOAD_GENERATORS:
                        rec = results_map[(spec.name, wl)]
                        rec["status"] = "ERROR"
                        rec["error"] = str(exc)
    else:
        order = list(specs)
        rng.shuffle(order)
        for idx, spec in enumerate(order, 1):
            t0 = time.monotonic()
            try:
                with TerminalSession(spec, cols, rows, tmp_dir, wallpaper=wallpaper) as sess:
                    for _ in range(rounds):
                        _run_workloads_on_session(sess, spec)
                    print(
                        f"  [pty {idx}/{len(order)}] {spec.name} "
                        f"({sess.actual_cols}x{sess.actual_rows}) x{rounds} {time.monotonic() - t0:.1f}s",
                        flush=True,
                    )
            except (RuntimeError, OSError, TimeoutError) as exc:
                print(f"  [pty ERROR] {spec.name}: {exc}", flush=True)
                for wl in WORKLOAD_GENERATORS:
                    rec = results_map[(spec.name, wl)]
                    if not rec["samples_mib_s"]:
                        rec["status"] = "ERROR"
                    rec["error"] = str(exc)

    out: List[Dict[str, object]] = []
    for spec in specs:
        for wl in WORKLOAD_GENERATORS:
            rec = results_map[(spec.name, wl)]
            vals = rec["samples_mib_s"]
            rec["median_mib_s"] = median(vals)
            rec["p95_mib_s"] = p95(vals)
            if not rec["all_dsr_ok"] and rec["status"] == "OK":
                rec["status"] = "DSR_TIMEOUT"
            out.append(rec)
    return out


def _wait_commits_quiesce(proxy: WaylandProxy, quiet_s: float = 0.05, max_wait_s: float = 0.25) -> int:
    """Wait briefly after DSR so trailing compositor commits are counted."""
    start = time.monotonic()
    last_count = proxy.commit_count
    last_change = start
    while True:
        now = time.monotonic()
        cur = proxy.commit_count
        if cur != last_count:
            last_count = cur
            last_change = now
        if now - last_change >= quiet_s or now - start >= max_wait_s:
            return cur
        time.sleep(0.01)


def run_sync_suite(
    specs: List[TerminalSpec],
    payloads: Dict[str, Path],
    rounds: int,
    sync_frames: int,
    sync_mode: str,
    sync_hz: float,
    cols: int,
    rows: int,
    tmp_dir: Path,
    rng: random.Random,
    wallpaper: Optional[Path],
    fresh_session_per_round: bool = False,
) -> List[Dict[str, object]]:
    frame_list: List[bytes] = []
    if sync_mode == "lockstep":
        raw_blob = payloads["sync_frames"].read_bytes()
        pos = 0
        while pos + 4 <= len(raw_blob):
            (flen,) = struct.unpack_from("<I", raw_blob, pos)
            pos += 4
            if pos + flen > len(raw_blob):
                break
            frame_list.append(raw_blob[pos : pos + flen])
            pos += flen

    results_map: Dict[str, Dict[str, object]] = {
        spec.name: {
            "terminal": spec.name,
            "sync_mode": sync_mode,
            "sync_hz": sync_hz,
            "target_frames": sync_frames,
            "grid": "",
            "status": "OK",
            "samples_commit_fps": [],
            "samples_input_fps": [],
            "samples_commits": [],
            "samples_commit_ratio": [],
            "samples_frame_ms": [],
            "samples_ms": [],
        }
        for spec in specs
    }

    def _run_sync_round(sess: TerminalSession, spec: TerminalSpec) -> None:
        assert sess.proxy is not None
        rec = results_map[spec.name]
        rec["grid"] = f"{sess.actual_cols}x{sess.actual_rows}"
        if sess.actual_cols != cols or sess.actual_rows != rows:
            rec["status"] = "GRID_MISMATCH"
        sess.request({"op": "ris"})
        _wait_commits_quiesce(sess.proxy, quiet_s=0.04, max_wait_s=0.15)
        sess.proxy.reset_commits()

        if sync_mode == "lockstep":
            t_start = time.monotonic_ns()
            latencies: List[float] = []
            for fr in frame_list:
                prev = sess.proxy.commit_count
                t_f = time.monotonic_ns()
                sess.request(
                    {"op": "send_frame", "data_b64": base64.b64encode(fr).decode("ascii")},
                    timeout_s=10.0,
                )
                res = sess.proxy.wait_for_commit_count(prev + 1, timeout=0.5)
                if res is not None and res[1] is not None:
                    latencies.append((res[1] - t_f) / 1e6)
            elapsed_s = max(1e-9, (time.monotonic_ns() - t_start) / 1e9)
            commits = sess.proxy.commit_count
            frames_sent = len(frame_list)
            rec["samples_frame_ms"].extend(round(x, 3) for x in latencies)
        else:
            resp = sess.request(
                {
                    "op": "stream_sync_frames",
                    "path": str(payloads["sync_frames"]),
                    "hz": sync_hz,
                    "timeout_s": 20.0,
                },
                timeout_s=60.0,
            )
            commits = _wait_commits_quiesce(sess.proxy)
            elapsed_s = max(1e-9, float(resp["elapsed_ns"]) / 1e9)
            frames_sent = int(resp["frames"])
            if not resp.get("dsr_ok") and rec["status"] == "OK":
                rec["status"] = "DSR_TIMEOUT"

        input_fps = frames_sent / elapsed_s
        commit_fps = commits / elapsed_s
        ratio = commits / max(1, frames_sent)
        rec["samples_input_fps"].append(round(input_fps, 3))
        rec["samples_commit_fps"].append(round(commit_fps, 3))
        rec["samples_commits"].append(commits)
        rec["samples_commit_ratio"].append(round(ratio, 3))
        rec["samples_ms"].append(round(elapsed_s * 1000.0, 2))

    if fresh_session_per_round:
        for r in range(rounds):
            order = list(specs)
            rng.shuffle(order)
            for idx, spec in enumerate(order, 1):
                t0 = time.monotonic()
                try:
                    with TerminalSession(spec, cols, rows, tmp_dir, wallpaper=wallpaper) as sess:
                        _run_sync_round(sess, spec)
                        rec = results_map[spec.name]
                        last_c = rec["samples_commits"][-1] if rec["samples_commits"] else 0
                        print(
                            f"  [sync r{r + 1}/{rounds} {idx}/{len(order)}] {spec.name} "
                            f"({sess.actual_cols}x{sess.actual_rows}) commits={last_c}/{sync_frames} "
                            f"{time.monotonic() - t0:.1f}s",
                            flush=True,
                        )
                except (RuntimeError, OSError, TimeoutError) as exc:
                    print(f"  [sync ERROR] {spec.name}: {exc}", flush=True)
                    rec = results_map[spec.name]
                    if not rec["samples_commit_fps"]:
                        rec["status"] = "ERROR"
                    rec["error"] = str(exc)
    else:
        order = list(specs)
        rng.shuffle(order)
        for idx, spec in enumerate(order, 1):
            t0 = time.monotonic()
            try:
                with TerminalSession(spec, cols, rows, tmp_dir, wallpaper=wallpaper) as sess:
                    for _ in range(rounds):
                        _run_sync_round(sess, spec)
                    rec = results_map[spec.name]
                    med_c = median(rec["samples_commits"])
                    print(
                        f"  [sync {idx}/{len(order)}] {spec.name} "
                        f"({sess.actual_cols}x{sess.actual_rows}) commits_med={med_c:.0f}/{sync_frames} "
                        f"x{rounds} {time.monotonic() - t0:.1f}s",
                        flush=True,
                    )
            except (RuntimeError, OSError, TimeoutError) as exc:
                print(f"  [sync ERROR] {spec.name}: {exc}", flush=True)
                rec = results_map[spec.name]
                if not rec["samples_commit_fps"]:
                    rec["status"] = "ERROR"
                rec["error"] = str(exc)

    out: List[Dict[str, object]] = []
    for spec in specs:
        rec = results_map[spec.name]
        rec["median_commit_fps"] = median(rec["samples_commit_fps"])
        rec["p95_commit_fps"] = p95(rec["samples_commit_fps"])
        rec["median_input_fps"] = median(rec["samples_input_fps"])
        rec["median_commits"] = median(rec["samples_commits"])
        rec["median_commit_ratio"] = median(rec["samples_commit_ratio"])
        if rec["samples_frame_ms"]:
            rec["median_frame_ms"] = median(rec["samples_frame_ms"])
            rec["p95_frame_ms"] = p95(rec["samples_frame_ms"])
        out.append(rec)
    return out


def _run_native_startup_once(
    spec: TerminalSpec,
    probe_bin: Optional[Path],
    probe_kind: str,
    cols: int,
    rows: int,
    tmp_dir: Path,
    wallpaper: Optional[Path],
    timeout_s: float = 15.0,
) -> Tuple[int, int, Optional[int], int, int]:
    """Run one terminal startup using native C probe (or /bin/sh fallback)."""
    ctrl_path = tmp_dir / f"sp-{spec.name}-{time.monotonic_ns()}.sock"
    foot_sock = tmp_dir / f"sp-foot-{time.monotonic_ns()}.sock"
    proxy = WaylandProxy()
    proxy.start()
    lsock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    lsock.bind(str(ctrl_path))
    lsock.listen(1)
    lsock.settimeout(timeout_s)

    daemon_proc: Optional[subprocess.Popen] = None
    proc: Optional[subprocess.Popen] = None
    conn: Optional[socket.socket] = None
    try:
        env = os.environ.copy()
        env["WAYLAND_DISPLAY"] = proxy.socket_name
        if spec.is_daemon_client:
            assert spec.daemon_bin_path and spec.config_path
            daemon_proc = subprocess.Popen(
                [
                    spec.daemon_bin_path,
                    "--server=" + str(foot_sock),
                    "--config", str(spec.config_path),
                    "--app-id=axion-bench",
                    "--window-size-chars", f"{cols}x{rows}",
                ],
                env=env,
                stdout=subprocess.DEVNULL,
                stderr=subprocess.DEVNULL,
            )
            deadline = time.monotonic() + 5.0
            while not foot_sock.exists() and time.monotonic() < deadline:
                time.sleep(0.01)
            proxy.reset_commits()

        if probe_bin is not None:
            worker_argv = [str(probe_bin), str(ctrl_path)]
            use_exec = spec.name.startswith("axion")
        else:
            # Minimal fallback without Python startup overhead if cc is missing
            worker_argv = [sys.executable, str(Path(__file__).resolve()), "--worker", str(ctrl_path)]
            use_exec = False

        cmd = build_launch_cmd(
            spec,
            worker_argv,
            cols=cols,
            rows=rows,
            foot_sock=foot_sock if spec.is_daemon_client else None,
            wallpaper=wallpaper,
            use_exec_prefix=use_exec,
        )

        exec_ns = time.monotonic_ns()
        proc = subprocess.Popen(cmd, env=env, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        conn, _ = lsock.accept()
        conn.settimeout(timeout_s)
        buf = bytearray()
        line = _recv_line(conn, buf)
        if not line:
            raise RuntimeError(f"startup probe closed without READY ({probe_kind})")
        if line.startswith("READY "):
            parts = line.split()
            ready_ns = int(parts[1])
            act_cols = int(parts[2])
            act_rows = int(parts[3])
        else:
            msg = json.loads(line)
            ready_ns = int(msg["ready_ns"])
            act_cols = int(msg["cols"])
            act_rows = int(msg["rows"])
        first_commit_ns = proxy.wait_for_commit(min_count=1, timeout=timeout_s)
        return exec_ns, ready_ns, first_commit_ns, act_cols, act_rows
    finally:
        if conn is not None:
            try:
                conn.close()
            except OSError:
                pass
        lsock.close()
        for p in (proc, daemon_proc):
            if p is not None:
                pid = p.pid
                if p.poll() is None:
                    try:
                        p.terminate()
                        p.wait(timeout=2.0)
                    except (OSError, subprocess.TimeoutExpired):
                        try:
                            p.kill()
                            p.wait(timeout=1.0)
                        except OSError:
                            pass
                deadline = time.monotonic() + 1.0
                while os.path.exists(f"/proc/{pid}") and time.monotonic() < deadline:
                    time.sleep(0.01)
        proxy.stop()
        for path in (ctrl_path, foot_sock):
            if path.exists():
                try:
                    path.unlink()
                except OSError:
                    pass


def run_startup_suite(
    specs: List[TerminalSpec],
    rounds: int,
    cols: int,
    rows: int,
    tmp_dir: Path,
    rng: random.Random,
    wallpaper: Optional[Path],
    probe_bin: Optional[Path],
    probe_kind: str,
) -> List[Dict[str, object]]:
    results_map: Dict[str, Dict[str, object]] = {
        spec.name: {
            "terminal": spec.name,
            "probe_kind": probe_kind,
            "grid": "",
            "status": "OK",
            "samples_ms": [],
            "worker_ready_ms": [],
            "first_commit_ms": [],
        }
        for spec in specs
    }

    for r in range(rounds):
        order = list(specs)
        rng.shuffle(order)
        for spec in order:
            rec = results_map[spec.name]
            try:
                exec_ns, ready_ns, first_commit_ns, act_cols, act_rows = _run_native_startup_once(
                    spec, probe_bin, probe_kind, cols, rows, tmp_dir, wallpaper
                )
            except (RuntimeError, OSError, TimeoutError) as exc:
                print(f"  [startup ERROR] {spec.name}: {exc}", flush=True)
                if not rec["samples_ms"]:
                    rec["status"] = "ERROR"
                rec["error"] = str(exc)
                continue
            rec["grid"] = f"{act_cols}x{act_rows}"
            if act_cols != cols or act_rows != rows:
                rec["status"] = "GRID_MISMATCH"
            wr_ms = (ready_ns - exec_ns) / 1e6
            if first_commit_ns is None:
                rec["status"] = "NO_COMMIT"
                continue
            fc_ms = (first_commit_ns - exec_ns) / 1e6
            both_ms = max(wr_ms, fc_ms)
            rec["worker_ready_ms"].append(round(wr_ms, 3))
            rec["first_commit_ms"].append(round(fc_ms, 3))
            rec["samples_ms"].append(round(both_ms, 3))
        print(f"  [startup] round {r + 1}/{rounds} done", flush=True)

    out: List[Dict[str, object]] = []
    for spec in specs:
        rec = results_map[spec.name]
        rec["median_ms"] = median(rec["samples_ms"])
        rec["p95_ms"] = p95(rec["samples_ms"])
        out.append(rec)
    return out


def run_memory_suite(
    specs: List[TerminalSpec],
    payloads: Dict[str, Path],
    cols: int,
    rows: int,
    tmp_dir: Path,
    wallpaper: Optional[Path],
) -> List[Dict[str, object]]:
    out: List[Dict[str, object]] = []
    for idx, spec in enumerate(specs, 1):
        t0 = time.monotonic()
        try:
            with TerminalSession(spec, cols, rows, tmp_dir, wallpaper=wallpaper) as sess:
                ok_grid = (sess.actual_cols == cols and sess.actual_rows == rows)
                sess.request({"op": "write_bytes", "data_b64": base64.b64encode(b"").decode(), "dsr": True})
                s_empty = sess.collect_resources()

                sess.request({"op": "stream_file", "path": str(payloads["memory_10k"]), "dsr": True, "timeout_s": 30.0}, timeout_s=60.0)
                s_10k = sess.collect_resources()

                sess.request({"op": "ris"})
                time.sleep(0.15)
                s_ris = sess.collect_resources()

                out.append({
                    "terminal": spec.name,
                    "grid": f"{sess.actual_cols}x{sess.actual_rows}",
                    "status": "OK" if ok_grid else "GRID_MISMATCH",
                    "states": {
                        "empty": s_empty.to_dict(),
                        "after_10k": s_10k.to_dict(),
                        "after_ris": s_ris.to_dict(),
                    },
                })
                print(
                    f"  [memory {idx}/{len(specs)}] {spec.name} "
                    f"({sess.actual_cols}x{sess.actual_rows}) {time.monotonic() - t0:.1f}s",
                    flush=True,
                )
        except (RuntimeError, OSError, TimeoutError) as exc:
            print(f"  [memory ERROR] {spec.name}: {exc}", flush=True)
            out.append({
                "terminal": spec.name,
                "grid": "",
                "status": "ERROR",
                "error": str(exc),
                "states": {},
            })
    return out


def run_idle_suite(
    specs: List[TerminalSpec],
    idle_secs: int,
    cols: int,
    rows: int,
    tmp_dir: Path,
    wallpaper: Optional[Path],
) -> List[Dict[str, object]]:
    out: List[Dict[str, object]] = []
    burst = base64.b64encode(b"Axion idle probe: \x1b[32mREADY\x1b[0m\r\n").decode("ascii")
    for idx, spec in enumerate(specs, 1):
        try:
            with TerminalSession(spec, cols, rows, tmp_dir, wallpaper=wallpaper) as sess:
                assert sess.proxy is not None
                ok_grid = (sess.actual_cols == cols and sess.actual_rows == rows)
                sess.request({"op": "write_bytes", "data_b64": burst, "dsr": True})
                sess.proxy.wait_for_commit(min_count=sess.proxy.commit_count + 1, timeout=0.5)
                sess.proxy.reset_commits()
                s0 = sess.collect_resources(elapsed_s=0.0)
                time.sleep(idle_secs)
                s1 = sess.collect_resources(elapsed_s=float(idle_secs))
                commits = sess.proxy.commit_count
                delta_cpu = round(s1.cpu_ms - s0.cpu_ms, 3)
                out.append({
                    "terminal": spec.name,
                    "grid": f"{sess.actual_cols}x{sess.actual_rows}",
                    "status": "OK" if ok_grid else "GRID_MISMATCH",
                    "idle_secs": idle_secs,
                    "commits": commits,
                    "delta_cpu_ms": delta_cpu,
                    "delta_vol_ctxt": s1.vol_ctxt - s0.vol_ctxt,
                    "delta_invol_ctxt": s1.invol_ctxt - s0.invol_ctxt,
                    "start": s0.to_dict(),
                    "end": s1.to_dict(),
                })
                print(
                    f"  [idle {idx}/{len(specs)}] {spec.name} "
                    f"({sess.actual_cols}x{sess.actual_rows}) cpu={delta_cpu:.1f}ms commits={commits}",
                    flush=True,
                )
        except (RuntimeError, OSError, TimeoutError) as exc:
            print(f"  [idle ERROR] {spec.name}: {exc}", flush=True)
            out.append({
                "terminal": spec.name,
                "grid": "",
                "status": "ERROR",
                "idle_secs": idle_secs,
                "error": str(exc),
            })
    return out


# ---------------------------------------------------------------------------
# CLI
# ---------------------------------------------------------------------------

def parse_args(argv: Optional[Sequence[str]] = None) -> argparse.Namespace:
    p = argparse.ArgumentParser(description="Independent external benchmarks for Axion Term v0.1.0")
    p.add_argument("--worker", help=argparse.SUPPRESS)
    p.add_argument(
        "--suite",
        default="all",
        choices=["all", "pty", "sync", "startup", "memory", "idle"],
        help="Benchmark suite to run (default: all)",
    )
    p.add_argument(
        "--terminals",
        nargs="+",
        default=DEFAULT_TERMINALS,
        help="Terminal profiles to test",
    )
    p.add_argument("--rounds", type=int, default=20, help="Rounds per terminal (default: 20)")
    p.add_argument("--idle-secs", type=int, default=180, help="Idle observation duration in seconds (default: 180)")
    p.add_argument("--quick", action="store_true", help="Fast smoke profile: 2 rounds, 3s idle, 1 MiB PTY, 30 sync frames")
    p.add_argument("--fresh-session-per-round", action="store_true", help="Re-launch terminal window on every pty/sync round")
    p.add_argument("--axion-bin", type=Path, default=DEFAULT_AXION_BIN, help="Path to axion-terminal release binary")
    p.add_argument("--wallpaper", type=Path, default=None, help="Optional wallpaper path for axion-gles-wallpaper")
    p.add_argument("--cols", type=int, default=120, help="Target grid columns (default: 120)")
    p.add_argument("--rows", type=int, default=36, help="Target grid rows (default: 36)")
    p.add_argument("--pty-mib", type=float, default=8.0, help="Payload size per PTY workload in MiB (default: 8.0)")
    p.add_argument("--sync-frames", type=int, default=120, help="Frame count for sync suite (default: 120)")
    p.add_argument("--sync-mode", choices=["paced", "lockstep"], default="paced", help="Sync suite mode (default: paced)")
    p.add_argument("--sync-hz", type=float, default=60.0, help="Target Hz for paced sync mode (default: 60.0)")
    p.add_argument("--no-hypr-float", action="store_true", help="Do not add temporary Hyprland float windowrule")
    p.add_argument("--seed", type=lambda s: int(s, 0), default=DEFAULT_SEED, help="Deterministic RNG seed")
    p.add_argument("--out-dir", type=Path, default=_REPO_ROOT / "benchmarks" / "out", help="Output directory")
    p.add_argument("--dry-run", action="store_true", help="Validate environment, configs, payloads without launching Wayland")
    return p.parse_args(argv)


def main(argv: Optional[Sequence[str]] = None) -> int:
    args = parse_args(argv)
    if args.worker:
        return _worker_main(args.worker)

    if args.quick:
        args.rounds = 2
        args.idle_secs = 3
        args.pty_mib = min(args.pty_mib, 1.0)
        args.sync_frames = min(args.sync_frames, 30)

    specs, skipped = resolve_terminals(args.terminals, args.axion_bin, wallpaper=args.wallpaper)
    probe_bin, probe_kind = ensure_startup_probe()
    term_bins = {s.name: s.bin_path for s in specs}
    for name, _reason in skipped:
        term_bins[name] = None
    metadata = collect_env_metadata(args.axion_bin, _REPO_ROOT, terminal_bins=term_bins)
    metadata["startup_probe"] = probe_kind

    suites_to_run = (
        ["pty", "sync", "startup", "memory", "idle"] if args.suite == "all" else [args.suite]
    )

    raw: Dict[str, object] = {
        "mode": "dry-run" if args.dry_run else "live",
        "target_grid": f"{args.cols}x{args.rows}",
        "seed": hex(args.seed),
        "rounds": args.rounds,
        "idle_secs": args.idle_secs,
        "pty_mib": args.pty_mib,
        "sync_frames": args.sync_frames,
        "sync_mode": args.sync_mode,
        "sync_hz": args.sync_hz,
        "startup_probe": probe_kind,
        "requested_suites": suites_to_run,
        "active_terminals": [s.name for s in specs],
        "skipped_terminals": skipped,
        "metadata": metadata,
        "suites": {},
    }

    with tempfile.TemporaryDirectory(prefix="axion-bench-") as tmp_str:
        tmp_dir = Path(tmp_str)
        if args.dry_run:
            # Verify payload generation works cleanly with zero Wayland requirement.
            payloads = _build_payloads(
                tmp_dir, args.cols, args.rows, min(args.pty_mib, 0.25), min(args.sync_frames, 10), args.seed
            )
            raw["dry_run_payload_bytes"] = {k: p.stat().st_size for k, p in payloads.items()}
            raw["planned_commands"] = {
                s.name: build_launch_cmd(
                    s,
                    [sys.executable, str(Path(__file__).resolve()), "--worker", "<ctrl.sock>"],
                    args.cols,
                    args.rows,
                    foot_sock=Path("<foot.sock>"),
                    wallpaper=args.wallpaper,
                )
                for s in specs
            }
            write_outputs(args.out_dir, raw)
            print(f"[dry-run] active={len(specs)} skipped={len(skipped)} probe={probe_kind} out={args.out_dir}")
            print(f"[dry-run] git_head={metadata['git_head']} sha256={metadata['axion_bin_sha256']}")
            return 0

        # Live Wayland check (fail-fast with clear message)
        xdg = os.environ.get("XDG_RUNTIME_DIR", "")
        disp = os.environ.get("WAYLAND_DISPLAY", "")
        upstream = disp if os.path.isabs(disp) else (os.path.join(xdg, disp) if xdg and disp else "")
        if not upstream or not os.path.exists(upstream):
            print(
                f"ERROR: Live Wayland socket not found (XDG_RUNTIME_DIR={xdg!r}, WAYLAND_DISPLAY={disp!r}).\n"
                "Run on a live Wayland/Hyprland session, or pass --dry-run to validate offline.",
                file=sys.stderr,
            )
            return 2

        if not specs:
            print("ERROR: No terminals available to benchmark.", file=sys.stderr)
            return 2

        payloads = _build_payloads(tmp_dir, args.cols, args.rows, args.pty_mib, args.sync_frames, args.seed)
        rng = random.Random(args.seed)
        suites_data: Dict[str, object] = {}

        with HyprlandFloatGuard(enabled=not args.no_hypr_float) as float_guard:
            metadata["hypr_float_guard"] = float_guard.status
            print(f"[hypr-float] {float_guard.status} | startup_probe={probe_kind}", flush=True)
            raw["suites"] = suites_data
            t_all = time.monotonic()

            if "pty" in suites_to_run:
                t_s = time.monotonic()
                print(
                    f"[suite:pty] {len(specs)} terminals x {args.rounds} rounds "
                    f"({args.pty_mib} MiB each, reuse={not args.fresh_session_per_round})",
                    flush=True,
                )
                suites_data["pty"] = run_pty_suite(
                    specs, payloads, args.rounds, args.cols, args.rows, tmp_dir, rng, args.wallpaper,
                    fresh_session_per_round=args.fresh_session_per_round,
                )
                write_outputs(args.out_dir, raw)
                print(f"[suite:pty] done in {time.monotonic() - t_s:.1f}s", flush=True)
            if "sync" in suites_to_run:
                t_s = time.monotonic()
                print(
                    f"[suite:sync] {len(specs)} terminals x {args.rounds} rounds "
                    f"({args.sync_frames} frames, mode={args.sync_mode}@{args.sync_hz}Hz, "
                    f"reuse={not args.fresh_session_per_round})",
                    flush=True,
                )
                suites_data["sync"] = run_sync_suite(
                    specs,
                    payloads,
                    args.rounds,
                    args.sync_frames,
                    args.sync_mode,
                    args.sync_hz,
                    args.cols,
                    args.rows,
                    tmp_dir,
                    rng,
                    args.wallpaper,
                    fresh_session_per_round=args.fresh_session_per_round,
                )
                write_outputs(args.out_dir, raw)
                print(f"[suite:sync] done in {time.monotonic() - t_s:.1f}s", flush=True)
            if "startup" in suites_to_run:
                t_s = time.monotonic()
                print(f"[suite:startup] {len(specs)} terminals x {args.rounds} rounds (probe={probe_kind})", flush=True)
                suites_data["startup"] = run_startup_suite(
                    specs, args.rounds, args.cols, args.rows, tmp_dir, rng, args.wallpaper, probe_bin, probe_kind
                )
                write_outputs(args.out_dir, raw)
                print(f"[suite:startup] done in {time.monotonic() - t_s:.1f}s", flush=True)
            if "memory" in suites_to_run:
                t_s = time.monotonic()
                print(f"[suite:memory] {len(specs)} terminals (empty / 10k / RIS)", flush=True)
                suites_data["memory"] = run_memory_suite(
                    specs, payloads, args.cols, args.rows, tmp_dir, args.wallpaper
                )
                write_outputs(args.out_dir, raw)
                print(f"[suite:memory] done in {time.monotonic() - t_s:.1f}s", flush=True)
            if "idle" in suites_to_run:
                t_s = time.monotonic()
                print(f"[suite:idle] {len(specs)} terminals x {args.idle_secs}s", flush=True)
                suites_data["idle"] = run_idle_suite(
                    specs, args.idle_secs, args.cols, args.rows, tmp_dir, args.wallpaper
                )
                write_outputs(args.out_dir, raw)
                print(f"[suite:idle] done in {time.monotonic() - t_s:.1f}s", flush=True)

        print(f"Done in {time.monotonic() - t_all:.1f}s. Report written to {args.out_dir / 'REPORT.md'}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
