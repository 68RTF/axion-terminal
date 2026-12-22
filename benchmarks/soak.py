#!/usr/bin/env python3
"""30-minute mixed-workload soak test for Axion Term v0.1.0.

Zero hardcoded SHA-256 hashes: dynamically records git HEAD, binary size, and
SHA-256. Drives continuous mixed load (TrueColor, UTF-8/ZWJ, ?2026 BSU/ESU,
htop redraws, Codex partial updates, alt screen toggles, CSI 3J, CPR/DSR, and
optional periodic window resizes via hyprctl) while sampling Linux memory,
GPU drm-resident, FD count, thread count, and CPU time to soak.csv.
"""

from __future__ import annotations

import argparse
import csv
import fcntl
import json
import os
import re
import select
import shlex
import shutil
import socket
import struct
import subprocess
import sys
import tempfile
import termios
import time
import tty
from pathlib import Path
from typing import Dict, List, Optional, Sequence, Tuple

_BENCH_DIR = Path(__file__).resolve().parent
_REPO_ROOT = _BENCH_DIR.parent
if str(_BENCH_DIR) not in sys.path:
    sys.path.insert(0, str(_BENCH_DIR))

from metrics import ProcessSample, collect_env_metadata, collect_sample  # noqa: E402
from workloads import DEFAULT_SEED, gen_memory_10k, gen_soak_frame  # noqa: E402
from run import HyprlandFloatGuard  # noqa: E402

DEFAULT_AXION_BIN = _REPO_ROOT / "axion-terminal" / "target" / "release" / "axion-terminal"
_DSR_RE = re.compile(rb"\x1b\[\d+;\d+R")


def _write_all(fd: int, data: bytes) -> None:
    view = memoryview(data)
    sent = 0
    while sent < len(view):
        try:
            n = os.write(fd, view[sent:])
        except InterruptedError:
            continue
        if n <= 0:
            break
        sent += n


def _wait_dsr(fd: int, timeout_s: float = 5.0) -> bool:
    _write_all(fd, b"\x1b[6n")
    buf = bytearray()
    deadline = time.monotonic() + timeout_s
    while True:
        rem = deadline - time.monotonic()
        if rem <= 0:
            return False
        rlist, _, _ = select.select([fd], [], [], min(rem, 0.2))
        if not rlist:
            continue
        try:
            chunk = os.read(fd, 4096)
        except (InterruptedError, BlockingIOError):
            continue
        except OSError:
            return False
        if not chunk:
            return False
        buf.extend(chunk)
        if _DSR_RE.search(buf):
            return True
        if len(buf) > 8192:
            del buf[:-256]


def _worker_main(
    ctrl_sock_path: str, cols: int, rows: int, seed: int, cycle_mode: str = "10k_ris"
) -> int:
    in_fd = sys.stdin.fileno()
    out_fd = sys.stdout.fileno()
    saved = None
    try:
        saved = termios.tcgetattr(in_fd)
        tty.setraw(in_fd)
    except termios.error:
        saved = None

    sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    sock.connect(ctrl_sock_path)
    sock.settimeout(0.05)

    # Pre-generate one deterministic 10k TrueColor+UTF-8 payload for aggressive 10k->RIS cycles.
    payload_10k = gen_memory_10k(cols=cols, lines=10_000, seed=seed) if cycle_mode == "10k_ris" else b""

    step = 0
    dsr_checks = 0
    dsr_failures = 0
    stop = False
    try:
        sock.sendall(b"READY\n")
        while not stop:
            try:
                cmd = sock.recv(1024)
                if b"STOP" in cmd or cmd == b"":
                    stop = True
                    break
            except socket.timeout:
                pass
            except OSError:
                break

            if cycle_mode == "10k_ris":
                _write_all(out_fd, payload_10k)
                dsr_checks += 1
                if not _wait_dsr(in_fd, timeout_s=15.0):
                    dsr_failures += 1
                # Full reset + scrollback clear, then wait for terminal to process RIS.
                _write_all(out_fd, b"\x1b[3J\x1b[2J\x1bc")
                dsr_checks += 1
                if not _wait_dsr(in_fd, timeout_s=15.0):
                    dsr_failures += 1
                # Mix in one alt-screen / ?2026 / htop / codex frame each cycle.
                _write_all(out_fd, gen_soak_frame(step, cols=cols, rows=rows, seed=seed))
                step += 1
                time.sleep(0.05)
            else:
                frame = gen_soak_frame(step, cols=cols, rows=rows, seed=seed)
                _write_all(out_fd, frame)
                if step % 16 == 0:
                    dsr_checks += 1
                    if not _wait_dsr(in_fd, timeout_s=5.0):
                        dsr_failures += 1
                step += 1
                time.sleep(0.02)

        stats = json.dumps({"steps": step, "dsr_checks": dsr_checks, "dsr_failures": dsr_failures})
        try:
            sock.sendall((stats + "\n").encode("utf-8"))
        except OSError:
            pass
    finally:
        sock.close()
        if saved is not None:
            try:
                termios.tcsetattr(in_fd, termios.TCSADRAIN, saved)
            except termios.error:
                pass
    return 0


def _try_hyprctl_resize(pid: int, w: int, h: int) -> bool:
    """Resize floating window via Hyprland 0.57+ Lua hl.dispatch (with legacy fallback)."""
    if not shutil.which("hyprctl"):
        return False
    try:
        res = subprocess.run(
            ["hyprctl", "clients", "-j"],
            capture_output=True,
            text=True,
            timeout=2.0,
            check=False,
        )
        if res.returncode != 0:
            return False
        clients = json.loads(res.stdout)
        addr = None
        for c in clients:
            if c.get("pid") == pid:
                addr = c.get("address")
                break
        if not addr:
            return False
        lua = (
            f'hl.dispatch(hl.dsp.window.resize({{ exact = true, x = {int(w)}, y = {int(h)}, '
            f'window = "address:{addr}" }}))'
        )
        r_lua = subprocess.run(
            ["hyprctl", "eval", lua],
            capture_output=True,
            text=True,
            timeout=2.0,
            check=False,
        )
        out_lua = (r_lua.stdout or "").strip().lower()
        if r_lua.returncode == 0 and out_lua.startswith("ok"):
            return True
        if "unknown request" in out_lua or "unknown request" in (r_lua.stderr or "").lower():
            r_leg = subprocess.run(
                ["hyprctl", "dispatch", "resizewindowpixel", f"exact {w} {h},address:{addr}"],
                capture_output=True,
                text=True,
                timeout=2.0,
                check=False,
            )
            return r_leg.returncode == 0 and "ok" in (r_leg.stdout or "").lower()
        return False
    except (OSError, ValueError, subprocess.TimeoutExpired):
        return False


def _pick_checkpoints(samples: Sequence[Dict[str, float]], targets_s: Sequence[float]) -> List[Dict[str, float]]:
    if not samples:
        return []
    out: List[Dict[str, float]] = []
    seen = set()
    for target in targets_s:
        if target > float(samples[-1]["elapsed_s"]) + 5.0 and target != 0.0:
            continue
        best = min(samples, key=lambda s: abs(float(s["elapsed_s"]) - target))
        key = float(best["elapsed_s"])
        if key not in seen:
            seen.add(key)
            out.append(dict(best))
    if float(samples[-1]["elapsed_s"]) not in seen:
        out.append(dict(samples[-1]))
    return out


def _linear_slope_per_min(xs_sec: Sequence[float], ys: Sequence[float]) -> float:
    n = len(xs_sec)
    if n < 2:
        return 0.0
    mx = sum(xs_sec) / n
    my = sum(ys) / n
    num = sum((x - mx) * (y - my) for x, y in zip(xs_sec, ys))
    den = sum((x - mx) ** 2 for x in xs_sec)
    if den <= 1e-12:
        return 0.0
    return (num / den) * 60.0  # units per minute


def evaluate_plateau(
    samples: Sequence[Dict[str, float]],
    max_pss_slope_kib_min: float = 512.0,
    max_gpu_slope_kib_min: float = 512.0,
    max_fd_delta: int = 4,
) -> Dict[str, object]:
    """Evaluate second-half memory slope and FD drift to determine PASS/FAIL."""
    if len(samples) < 4:
        return {
            "verdict": "FAIL",
            "reason": "insufficient samples (<4)",
            "sample_count": len(samples),
        }
    mid = len(samples) // 2
    second_half = samples[mid:]
    xs = [float(s["elapsed_s"]) for s in second_half]
    pss_vals = [float(s["pss_kib"]) for s in second_half]
    rss_vals = [float(s["rss_kib"]) for s in second_half]
    gpu_vals = [float(s["gpu_drm_kib"]) for s in second_half]
    fds_vals = [int(s["fds"]) for s in second_half]

    pss_slope = _linear_slope_per_min(xs, pss_vals)
    rss_slope = _linear_slope_per_min(xs, rss_vals)
    gpu_slope = _linear_slope_per_min(xs, gpu_vals)
    fd_delta = max(fds_vals) - fds_vals[0]

    reasons: List[str] = []
    if pss_slope > max_pss_slope_kib_min:
        reasons.append(f"pss_slope={pss_slope:.1f} KiB/min > {max_pss_slope_kib_min}")
    if gpu_slope > max_gpu_slope_kib_min:
        reasons.append(f"gpu_slope={gpu_slope:.1f} KiB/min > {max_gpu_slope_kib_min}")
    if fd_delta > max_fd_delta:
        reasons.append(f"fd_delta={fd_delta} > {max_fd_delta}")

    return {
        "verdict": "PASS" if not reasons else "FAIL",
        "reasons": reasons,
        "sample_count": len(samples),
        "second_half_window_s": round(xs[-1] - xs[0], 2),
        "pss_slope_kib_per_min": round(pss_slope, 2),
        "rss_slope_kib_per_min": round(rss_slope, 2),
        "gpu_drm_slope_kib_per_min": round(gpu_slope, 2),
        "fd_start_2nd_half": fds_vals[0],
        "fd_end": fds_vals[-1],
        "fd_max_drift_2nd_half": fd_delta,
        "thresholds": {
            "max_pss_slope_kib_min": max_pss_slope_kib_min,
            "max_gpu_slope_kib_min": max_gpu_slope_kib_min,
            "max_fd_delta": max_fd_delta,
        },
    }


def parse_args(argv: Optional[Sequence[str]] = None) -> argparse.Namespace:
    p = argparse.ArgumentParser(description="30-minute mixed-workload soak test for Axion Term v0.1.0")
    p.add_argument("--worker", help=argparse.SUPPRESS)
    p.add_argument("--axion-bin", type=Path, default=DEFAULT_AXION_BIN, help="Path to axion-terminal release binary")
    p.add_argument("--backend", choices=["gles", "shm"], default="gles", help="Graphics backend (default: gles)")
    p.add_argument("--duration-secs", type=int, default=1800, help="Total duration in seconds (default: 1800)")
    p.add_argument("--sample-secs", type=int, default=5, help="Sampling interval in seconds (default: 5)")
    p.add_argument("--resize-secs", type=float, default=15.0, help="Window resize interval in seconds (default: 15)")
    p.add_argument("--cycle-mode", choices=["10k_ris", "mixed"], default="10k_ris", help="Soak workload mode (default: 10k_ris)")
    p.add_argument("--cols", type=int, default=120, help="Initial grid columns (default: 120)")
    p.add_argument("--rows", type=int, default=36, help="Initial grid rows (default: 36)")
    p.add_argument("--seed", type=lambda s: int(s, 0), default=DEFAULT_SEED, help="Deterministic seed")
    p.add_argument("--no-resize", action="store_true", help="Disable periodic hyprctl window resizes")
    p.add_argument("--out-dir", type=Path, default=_REPO_ROOT / "benchmarks" / "out-soak", help="Output directory")
    return p.parse_args(argv)


def main(argv: Optional[Sequence[str]] = None) -> int:
    args = parse_args(argv)
    if args.worker:
        return _worker_main(args.worker, args.cols, args.rows, args.seed, cycle_mode=args.cycle_mode)

    xdg = os.environ.get("XDG_RUNTIME_DIR", "")
    disp = os.environ.get("WAYLAND_DISPLAY", "")
    upstream = disp if os.path.isabs(disp) else (os.path.join(xdg, disp) if xdg and disp else "")
    if not upstream or not os.path.exists(upstream):
        print(
            f"ERROR: Live Wayland socket not found (XDG_RUNTIME_DIR={xdg!r}, WAYLAND_DISPLAY={disp!r}).\n"
            "Run soak.py inside a live Wayland/Hyprland session.",
            file=sys.stderr,
        )
        return 2

    if not args.axion_bin.is_file():
        print(f"ERROR: Axion binary not found: {args.axion_bin}", file=sys.stderr)
        return 2

    cfg_path = _BENCH_DIR / "configs" / f"axion-{args.backend}.toml"
    meta = collect_env_metadata(args.axion_bin, _REPO_ROOT, {f"axion-{args.backend}": str(args.axion_bin)})
    args.out_dir.mkdir(parents=True, exist_ok=True)
    csv_path = args.out_dir / "soak.csv"

    resize_cycle = [(960, 640), (1440, 900), (1080, 720), (1280, 760)]
    resize_idx = 0
    resizes_applied = 0

    with tempfile.TemporaryDirectory(prefix="axion-soak-") as tmp_str, HyprlandFloatGuard(
        enabled=not args.no_resize
    ) as float_guard:
        ctrl_path = Path(tmp_str) / "soak-ctrl.sock"
        lsock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        lsock.bind(str(ctrl_path))
        lsock.listen(1)
        lsock.settimeout(15.0)

        worker_argv = [
            sys.executable, str(Path(__file__).resolve()),
            "--worker", str(ctrl_path),
            "--cols", str(args.cols), "--rows", str(args.rows),
            "--seed", hex(args.seed),
            "--cycle-mode", args.cycle_mode,
        ]
        worker_cmd = " ".join(shlex.quote(a) for a in worker_argv)
        cmd = [
            str(args.axion_bin),
            "--config", str(cfg_path),
            "--renderer", args.backend,
            "--cols", str(args.cols),
            "--rows", str(args.rows),
            "--cmd", worker_cmd,
            "--exit-on-eof",
        ]

        proc = subprocess.Popen(cmd, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        conn: Optional[socket.socket] = None
        samples: List[Dict[str, float]] = []
        worker_stats: Dict[str, object] = {}
        try:
            conn, _ = lsock.accept()
            conn.settimeout(5.0)
            banner = conn.recv(64)
            if b"READY" not in banner:
                raise RuntimeError(f"unexpected worker banner: {banner!r}")

            t_start = time.monotonic()
            next_sample = t_start
            next_resize = t_start + args.resize_secs
            print(
                f"[soak:{args.backend}] started mode={args.cycle_mode} duration={args.duration_secs}s "
                f"resize_every={args.resize_secs}s float={float_guard.status}",
                flush=True,
            )
            fieldnames = [
                "elapsed_s", "rss_kib", "pss_kib", "uss_kib", "swap_pss_kib",
                "gpu_drm_kib", "fds", "threads", "cpu_ms",
            ]
            with csv_path.open("w", newline="", encoding="utf-8") as f:
                writer = csv.DictWriter(f, fieldnames=fieldnames)
                writer.writeheader()
                f.flush()

                while True:
                    now = time.monotonic()
                    elapsed = now - t_start
                    if proc.poll() is not None:
                        print(f"WARNING: axion-terminal exited early at {elapsed:.1f}s (rc={proc.returncode})")
                        break
                    if now >= next_sample:
                        s: ProcessSample = collect_sample(proc.pid, elapsed_s=elapsed)
                        row = {
                            "elapsed_s": s.elapsed_s,
                            "rss_kib": s.rss_kib,
                            "pss_kib": s.pss_kib,
                            "uss_kib": s.uss_kib,
                            "swap_pss_kib": s.swap_pss_kib,
                            "gpu_drm_kib": s.gpu_drm_kib,
                            "fds": s.fds,
                            "threads": s.threads,
                            "cpu_ms": s.cpu_ms,
                        }
                        samples.append(row)
                        writer.writerow(row)
                        f.flush()
                        next_sample += args.sample_secs

                    if not args.no_resize and now >= next_resize:
                        w, h = resize_cycle[resize_idx % len(resize_cycle)]
                        if _try_hyprctl_resize(proc.pid, w, h):
                            resizes_applied += 1
                        resize_idx += 1
                        next_resize += args.resize_secs

                    if elapsed >= args.duration_secs:
                        break
                    time.sleep(min(0.25, max(0.01, next_sample - time.monotonic())))

            # Gracefully stop worker and collect DSR stats
            try:
                conn.sendall(b"STOP\n")
                conn.settimeout(3.0)
                tail = conn.recv(4096).decode("utf-8", errors="replace").strip()
                if tail:
                    worker_stats = json.loads(tail.splitlines()[-1])
            except (OSError, ValueError):
                pass
        finally:
            if conn is not None:
                try:
                    conn.close()
                except OSError:
                    pass
            lsock.close()
            if proc.poll() is None:
                try:
                    proc.terminate()
                    proc.wait(timeout=3.0)
                except (OSError, subprocess.TimeoutExpired):
                    try:
                        proc.kill()
                        proc.wait(timeout=1.0)
                    except OSError:
                        pass

    plateau = evaluate_plateau(samples)
    checkpoints = _pick_checkpoints(samples, (0.0, 60.0, 180.0, float(args.duration_secs)))
    if worker_stats.get("dsr_failures", 0):
        plateau["verdict"] = "FAIL"
        plateau.setdefault("reasons", []).append(
            f"dsr_failures={worker_stats['dsr_failures']}"
        )
    if not args.no_resize and resizes_applied == 0:
        plateau["verdict"] = "FAIL"
        plateau.setdefault("reasons", []).append("resizes_applied=0")

    summary = {
        "backend": args.backend,
        "cycle_mode": args.cycle_mode,
        "duration_secs": args.duration_secs,
        "sample_secs": args.sample_secs,
        "resize_secs": args.resize_secs,
        "resizes_applied": resizes_applied,
        "worker_stats": worker_stats,
        "checkpoints": checkpoints,
        "metadata": meta,
        "plateau": plateau,
    }
    (args.out_dir / "soak_summary.json").write_text(json.dumps(summary, indent=2), encoding="utf-8")
    print(f"Soak verdict ({args.backend}): {plateau['verdict']} resizes={resizes_applied} -> {csv_path}")
    for cp in checkpoints:
        print(
            f"  t={cp['elapsed_s']:5.1f}s  PSS={cp['pss_kib']/1024:5.1f} MiB  "
            f"USS={cp['uss_kib']/1024:5.1f} MiB  GPU={cp['gpu_drm_kib']/1024:5.1f} MiB  FDs={cp['fds']}"
        )
    print(json.dumps(plateau, indent=2))
    return 0 if plateau["verdict"] == "PASS" else 1


if __name__ == "__main__":
    raise SystemExit(main())
