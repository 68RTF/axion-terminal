#!/usr/bin/env python3
"""Unit tests for benchmarks/ (stdlib unittest only, no live Wayland required)."""

from __future__ import annotations

import array
import os
import socket
import struct
import sys
import tempfile
import threading
import time
import unittest
from pathlib import Path

BENCH_DIR = Path(__file__).resolve().parent.parent
if str(BENCH_DIR) not in sys.path:
    sys.path.insert(0, str(BENCH_DIR))

import metrics  # noqa: E402
import run as bench_run  # noqa: E402
import soak  # noqa: E402
import workloads  # noqa: E402
from wayland_proxy import WaylandClientTracker, WaylandProxy  # noqa: E402


def _wl_msg(obj_id: int, opcode: int, payload: bytes) -> bytes:
    size = 8 + len(payload)
    assert size % 4 == 0
    return struct.pack("<II", obj_id, (size << 16) | opcode) + payload


def _wl_str(s: str) -> bytes:
    raw = s.encode("utf-8") + b"\x00"
    pad = (4 - (len(raw) % 4)) % 4
    return struct.pack("<I", len(raw)) + raw + (b"\x00" * pad)


def _make_setup_frames(registry_id=2, comp_id=3, surf_id=4) -> bytes:
    get_reg = _wl_msg(1, 1, struct.pack("<I", registry_id))
    bind_other = _wl_msg(
        registry_id, 0, struct.pack("<I", 1) + _wl_str("wl_shm") + struct.pack("<II", 1, 99)
    )
    bind_comp = _wl_msg(
        registry_id, 0, struct.pack("<I", 2) + _wl_str("wl_compositor") + struct.pack("<II", 6, comp_id)
    )
    create_surf = _wl_msg(comp_id, 0, struct.pack("<I", surf_id))
    return get_reg + bind_other + bind_comp + create_surf


def _wl_attach(surf_id: int, buffer_id: int, x: int = 0, y: int = 0) -> bytes:
    return _wl_msg(surf_id, 1, struct.pack("<Iii", buffer_id, x, y))


class TestWaylandProxy(unittest.TestCase):
    def test_tracker_ignores_empty_commit_before_attach(self) -> None:
        events = []
        tracker = WaylandClientTracker(on_commit=events.append)
        stream = (
            _make_setup_frames(2, 3, 4)
            + _wl_msg(4, 6, b"")          # empty xdg_shell handshake commit -> ignored
            + _wl_attach(4, 42, 0, 0)     # attach real buffer
            + _wl_msg(4, 6, b"")          # real commit -> counted & sets first_commit_ns
            + _wl_attach(4, 0, 0, 0)      # detach/unmap buffer
            + _wl_msg(4, 6, b"")          # bufferless commit -> ignored
        )
        tracker.feed(stream, timestamp_ns=5000)
        self.assertEqual(tracker.commit_count, 1)
        self.assertEqual(tracker.empty_commit_count, 2)
        self.assertEqual(tracker.first_commit_ns, 5000)
        self.assertEqual(len(events), 1)

    def test_tracker_split_frames_and_destroy(self) -> None:
        events = []
        tracker = WaylandClientTracker(on_commit=events.append)
        stream = (
            _make_setup_frames(2, 3, 4)
            + _wl_msg(99, 6, b"")  # non-surface opcode 6 must be ignored
            + _wl_msg(4, 6, b"")   # empty commit before attach -> ignored
            + _wl_attach(4, 10)    # attach buffer
            + _wl_msg(4, 6, b"")   # commit 1
            + _wl_msg(4, 6, b"")   # commit 2
            + _wl_msg(4, 6, b"")   # commit 3
            + _wl_msg(4, 0, b"")   # destroy
            + _wl_msg(4, 6, b"")   # commit after destroy must be ignored
        )
        # Feed 3 bytes at a time to exercise partial header & payload buffering.
        for i in range(0, len(stream), 3):
            tracker.feed(stream[i : i + 3], timestamp_ns=1000 + i)

        self.assertEqual(tracker.commit_count, 3)
        self.assertEqual(tracker.empty_commit_count, 1)
        self.assertEqual(len(events), 3)
        self.assertIsNotNone(tracker.first_commit_ns)
        self.assertEqual(tracker.surface_ids, set())
        self.assertEqual(tracker.surface_has_buffer, {})

    def test_live_proxy_commits_and_scm_rights_fd_forwarding(self) -> None:
        with tempfile.TemporaryDirectory(prefix="axion-wl-test-") as tmp:
            upstream_path = os.path.join(tmp, "upstream-wayland")
            srv = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
            srv.bind(upstream_path)
            srv.listen(1)

            received_bytes = bytearray()
            received_fds = []
            fd_magic = bytearray()
            srv_done = threading.Event()

            def fake_compositor() -> None:
                conn, _ = srv.accept()
                conn.settimeout(2.0)
                try:
                    # Echo greeting and collect client frames + SCM_RIGHTS FDs.
                    while True:
                        try:
                            data, anc, _flags, _ = conn.recvmsg(4096, socket.CMSG_SPACE(16))
                        except (socket.timeout, OSError):
                            break
                        if not data and not anc:
                            break
                        received_bytes.extend(data)
                        for lvl, typ, cdata in anc:
                            if lvl == socket.SOL_SOCKET and typ == socket.SCM_RIGHTS:
                                arr = array.array("i")
                                arr.frombytes(cdata[: len(cdata) - (len(cdata) % arr.itemsize)])
                                received_fds.extend(arr)
                        if received_fds and not fd_magic:
                            # Write magic payload through the forwarded pipe write-end!
                            os.write(received_fds[0], b"OKFD")
                            os.close(received_fds[0])
                            fd_magic.extend(b"SENT")
                            conn.sendall(b"ACK!")
                finally:
                    conn.close()
                    srv_done.set()

            t = threading.Thread(target=fake_compositor, daemon=True)
            t.start()

            with WaylandProxy(upstream_path=upstream_path, socket_dir=tmp, socket_name="proxy-wl") as proxy:
                cli = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
                cli.connect(proxy.socket_path)
                r_fd, w_fd = os.pipe()
                try:
                    payload = (
                        _make_setup_frames(2, 3, 4)
                        + _wl_msg(4, 6, b"")     # empty handshake commit (ignored)
                        + _wl_attach(4, 42)      # attach real buffer
                        + _wl_msg(4, 6, b"")     # commit 1
                        + _wl_msg(4, 6, b"")     # commit 2
                    )
                    cli.sendmsg(
                        [payload],
                        [(socket.SOL_SOCKET, socket.SCM_RIGHTS, array.array("i", [w_fd]).tobytes())],
                    )
                    os.close(w_fd)
                    w_fd = -1

                    # Wait for both commits via proxy condition variable (no guesswork sleep).
                    first_ns = proxy.wait_for_commit(min_count=2, timeout=3.0)
                    self.assertIsNotNone(first_ns)
                    self.assertEqual(proxy.commit_count, 2)

                    # Verify server received the exact wire bytes and forwarded FD works.
                    cli.settimeout(2.0)
                    reply = cli.recv(16)
                    self.assertEqual(reply, b"ACK!")
                    self.assertEqual(os.read(r_fd, 4), b"OKFD")
                    self.assertEqual(bytes(received_bytes), payload)
                    self.assertEqual(proxy.stats()["forwarded_fds"], 1)
                finally:
                    if w_fd != -1:
                        os.close(w_fd)
                    os.close(r_fd)
                    cli.close()

            srv_done.wait(timeout=3.0)
            srv.close()


class TestWorkloads(unittest.TestCase):
    def test_determinism_and_markers(self) -> None:
        a1 = workloads.gen_ascii(4096, seed=123)
        a2 = workloads.gen_ascii(4096, seed=123)
        self.assertEqual(a1, a2)
        self.assertGreaterEqual(len(a1), 4096)

        u = workloads.gen_utf8(4096, seed=123).decode("utf-8")
        self.assertIn("Привет", u)
        self.assertIn("日本語", u)
        self.assertIn("👨‍👩‍👧‍👦", u)
        self.assertIn("e\u0301", u)

        tc = workloads.gen_truecolor(4096, seed=123)
        self.assertIn(b"38;2;", tc)
        self.assertIn(b"48;2;", tc)
        self.assertIn(b"58:2::", tc)
        self.assertTrue(tc.endswith(b"\x1b[0;59m\r\n"))

        # Verify no workload truncates mid-UTF-8 or mid-escape sequence at odd/1MiB boundaries.
        for sz in (4096, 1024 * 1024):
            u_raw = workloads.gen_utf8(sz, cols=120, seed=123)
            u_raw.decode("utf-8")  # raises UnicodeDecodeError if truncated mid-codepoint
            self.assertTrue(u_raw.endswith(b"\r\n"))

            tc_raw = workloads.gen_truecolor(sz, cols=120, seed=123)
            tc_raw.decode("utf-8")
            self.assertTrue(tc_raw.endswith(b"\x1b[0;59m\r\n"))

            ht_raw = workloads.gen_htop(sz, cols=120, rows=36, seed=123)
            self.assertTrue(ht_raw.endswith(b"\x1b[0m\x1b[?25h"))

            cx_raw = workloads.gen_codex(sz, cols=120, rows=36, seed=123)
            self.assertTrue(cx_raw.endswith(b"\x1b[?2026l\x1b[0m"))

            as_raw = workloads.gen_ascii(sz, cols=120, seed=123)
            self.assertTrue(as_raw.endswith(b"\r\n"))

        ht = workloads.gen_htop(8192, cols=120, rows=36, seed=123)
        self.assertIn(b"\x1b[H", ht)

        cx = workloads.gen_codex(8192, cols=120, rows=36, seed=123)
        self.assertIn(b"\x1b[?2026h", cx)
        self.assertIn(b"\x1b[?2026l", cx)

        frames = workloads.gen_sync_frames(num_frames=12, cols=120, rows=36, seed=123)
        self.assertEqual(len(frames), 12)
        for fr in frames:
            self.assertTrue(fr.startswith(b"\x1b[?2026h"))
            self.assertTrue(fr.endswith(b"\x1b[?2026l"))

        sb = workloads.gen_memory_10k(cols=120, lines=25, seed=123)
        self.assertEqual(sb.count(b"\r\n"), 25)

        for step in range(6):
            sf = workloads.gen_soak_frame(step, cols=120, rows=36, seed=123)
            self.assertGreater(len(sf), 100)


class TestMetrics(unittest.TestCase):
    def test_parse_smaps_rollup(self) -> None:
        sample = """
        555555554000-7ffffffff000 ---p 00000000 00:00 0 [rollup]
        Rss:                10240 kB
        Pss:                 6144 kB
        Private_Clean:       1024 kB
        Private_Dirty:       2048 kB
        SwapPss:              256 kB
        """
        parsed = metrics.parse_smaps_rollup(sample)
        self.assertEqual(parsed["rss_kib"], 10240)
        self.assertEqual(parsed["pss_kib"], 6144)
        self.assertEqual(parsed["uss_kib"], 3072)
        self.assertEqual(parsed["swap_pss_kib"], 256)

    def test_fdinfo_dedup_and_mixed_units(self) -> None:
        fd1 = "pos:\t0\ndrm-client-id:\t42\ndrm-resident-system:\t2048 KiB\ndrm-resident-vram:\t1 MiB\n"
        fd2 = "pos:\t0\ndrm-client-id:\t42\ndrm-resident-system:\t2048 KiB\ndrm-resident-vram:\t1 MiB\n"
        fd3 = "pos:\t0\ndrm-client-id:\t99\ndrm-resident-gtt:\t4096 B\n"
        fd4 = "pos:\t0\nflags:\t02\n"  # non-DRM fd
        total, regions = metrics.aggregate_drm_fdinfo([fd1, fd2, fd3, fd4])
        self.assertEqual(regions["drm-resident-system"], 2048)
        self.assertEqual(regions["drm-resident-vram"], 1024)
        self.assertEqual(regions["drm-resident-gtt"], 4)
        self.assertEqual(total, 2048 + 1024 + 4)

    def test_parse_proc_stat_with_parens_in_comm(self) -> None:
        # Format: pid (comm) state ppid pgrp session tty tpgid flags minflt cminflt majflt cmajflt utime stime
        line = "1234 (axion (term)) S 1 1 1 0 -1 0 10 0 0 0 100 50 0 0 20 0 4 0 0 0 0"
        parsed = metrics.parse_proc_stat(line)
        self.assertGreater(parsed["cpu_ms"], 0.0)
        self.assertEqual(parsed["utime_ticks"], 100.0)
        self.assertEqual(parsed["stime_ticks"], 50.0)

    def test_collect_sample_self(self) -> None:
        s = metrics.collect_sample(os.getpid(), elapsed_s=1.5)
        self.assertEqual(s.elapsed_s, 1.5)
        self.assertGreater(s.rss_kib, 0)
        self.assertGreater(s.fds, 0)
        self.assertGreaterEqual(s.threads, 1)


class TestSoakAndReport(unittest.TestCase):
    def test_evaluate_plateau_pass_and_fail(self) -> None:
        flat = [
            {"elapsed_s": i * 30.0, "pss_kib": 20000 + (i % 2) * 16, "rss_kib": 28000, "gpu_drm_kib": 8192, "fds": 12}
            for i in range(20)
        ]
        res_ok = soak.evaluate_plateau(flat)
        self.assertEqual(res_ok["verdict"], "PASS")

        leaking_pss = [
            {"elapsed_s": i * 30.0, "pss_kib": 20000 + i * 2000, "rss_kib": 28000 + i * 2000, "gpu_drm_kib": 8192, "fds": 12}
            for i in range(20)
        ]
        self.assertEqual(soak.evaluate_plateau(leaking_pss)["verdict"], "FAIL")

        leaking_fd = [
            {"elapsed_s": i * 30.0, "pss_kib": 20000, "rss_kib": 28000, "gpu_drm_kib": 8192, "fds": 12 + i}
            for i in range(20)
        ]
        self.assertEqual(soak.evaluate_plateau(leaking_fd)["verdict"], "FAIL")

    def test_native_startup_probe_builds_and_reports_ready(self) -> None:
        import subprocess
        probe_bin, kind = bench_run.ensure_startup_probe()
        self.assertEqual(kind, "native_c")
        self.assertIsNotNone(probe_bin)
        with tempfile.TemporaryDirectory(prefix="axion-sp-test-") as tmp:
            sock_path = os.path.join(tmp, "probe.sock")
            srv = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
            srv.bind(sock_path)
            srv.listen(1)
            srv.settimeout(3.0)
            t0 = time.monotonic_ns()
            proc = subprocess.Popen([str(probe_bin), sock_path])
            try:
                conn, _ = srv.accept()
                conn.settimeout(2.0)
                line = conn.recv(256).decode("utf-8").strip()
                parts = line.split()
                self.assertEqual(parts[0], "READY")
                ready_ns = int(parts[1])
                self.assertGreaterEqual(ready_ns, t0)
                self.assertEqual(len(parts), 4)
                conn.close()
                rc = proc.wait(timeout=2.0)
                self.assertEqual(rc, 0)
            finally:
                if proc.poll() is None:
                    proc.kill()
                    proc.wait(timeout=1.0)
                srv.close()

    def test_launch_cmds_set_matching_float_class(self) -> None:
        import re
        pat = re.compile(bench_run.BENCH_CLASS_REGEX)
        for name in ("foot", "foot-daemon", "kitty-default", "kitty-uncapped", "ghostty", "alacritty"):
            spec = bench_run.TerminalSpec(name, f"/usr/bin/{name}", Path("/tmp/c"), is_daemon_client=(name == "foot-daemon"))
            cmd = bench_run.build_launch_cmd(spec, ["/bin/true"], 120, 36, foot_sock=Path("/tmp/f.sock"))
            joined = " ".join(cmd)
            self.assertTrue(
                any(pat.match(val) for val in ("axion-bench", "axion-bench-alacritty", "org.axion.Bench") if val in joined),
                f"missing bench class in {name}: {cmd}",
            )

    def test_wait_dsr_with_pty(self) -> None:
        import pty
        import tty
        master_fd, slave_fd = pty.openpty()
        tty.setraw(slave_fd)
        stop = threading.Event()

        def fake_term() -> None:
            buf = bytearray()
            while not stop.is_set():
                try:
                    data = os.read(master_fd, 4096)
                except OSError:
                    break
                if not data:
                    break
                buf.extend(data)
                if b"\x1b[6n" in buf:
                    os.write(master_fd, b"\x1b[12;34R")
                    break

        t = threading.Thread(target=fake_term, daemon=True)
        t.start()
        try:
            ok, tail = bench_run._wait_dsr(slave_fd, slave_fd, timeout_s=2.0)
            self.assertTrue(ok, f"DSR failed: {tail}")
        finally:
            stop.set()
            os.close(slave_fd)
            os.close(master_fd)

    def test_hypr_cmd_succeeded_rejects_unknown_request(self) -> None:
        self.assertFalse(bench_run._hypr_cmd_succeeded(0, "unknown request", ""))
        self.assertFalse(bench_run._hypr_cmd_succeeded(0, "Not enough arguments", ""))
        self.assertFalse(bench_run._hypr_cmd_succeeded(1, "ok", ""))
        self.assertTrue(bench_run._hypr_cmd_succeeded(0, "ok", ""))
        labels = [label for label, _cmd in bench_run._hypr_float_cmd_candidates()]
        self.assertEqual(labels[0], "lua_eval")

    def test_report_separates_grid_mismatch_and_axion_backends(self) -> None:
        raw = {
            "mode": "live",
            "target_grid": "120x36",
            "seed": "0x1",
            "skipped_terminals": [("ghostty", "binary not found")],
            "metadata": {
                "git_head": "deadbeef",
                "git_dirty": False,
                "axion_bin": "/bin/axion",
                "axion_bin_bytes": 1234,
                "axion_bin_sha256": "abc",
                "cpu_model": "Test CPU",
                "cpu_governor": "performance",
                "gpu": "Test GPU",
                "kernel": "7.0",
                "arch": "x86_64",
                "compositor": "Hyprland",
            },
            "suites": {
                "startup": [
                    {"terminal": "axion-shm", "grid": "120x36", "status": "OK", "samples_ms": [12.0], "median_ms": 12.0, "p95_ms": 12.0},
                    {"terminal": "axion-gles", "grid": "120x36", "status": "OK", "samples_ms": [18.0], "median_ms": 18.0, "p95_ms": 18.0},
                    {"terminal": "alacritty", "grid": "118x35", "status": "GRID_MISMATCH", "samples_ms": [25.0], "median_ms": 25.0, "p95_ms": 25.0},
                ],
            },
        }
        rows = bench_run._format_summary_rows(raw)
        md = bench_run.render_report(raw, rows)
        aligned_section = md.split("## GRID_MISMATCH")[0]
        mismatch_section = md.split("## GRID_MISMATCH")[1]
        self.assertIn("`axion-shm`", aligned_section)
        self.assertIn("`axion-gles`", aligned_section)
        self.assertNotIn("`alacritty`", aligned_section)
        self.assertIn("`alacritty`", mismatch_section)
        self.assertIn("Methodology & Caveats", md)


if __name__ == "__main__":
    unittest.main()
