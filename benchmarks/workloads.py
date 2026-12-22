#!/usr/bin/env python3
"""Deterministic fixed-seed workload generators for Axion Term benchmarks."""

from __future__ import annotations

import random
from typing import List

DEFAULT_SEED = 0xA710_2026

_ASCII_LINE_TEMPLATES = (
    "INFO  [axion::pty] read_chunk bytes=4096 queue_depth=2 elapsed_us=142 status=ok",
    "WARN  [sched::loop] frame_budget=8333us prep_us=1940 render_us=3120 commit=sync",
    "DEBUG [grid::row] wrap=decawm cols=120 rows=36 dirty_spans=4 scroll_region=0..35",
    "TRACE [input::kb] keycode=36 sym=Return mods=0x00 emitted=\\r repeat=false",
    "0123456789abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ !@#$%^&*()-_=+[]{}",
)

_UTF8_SEGMENTS = (
    "Привет, мир! Тест кириллицы ",
    "日本語テスト・漢字・仮名 ",
    "中文宽字符对齐测试 ",
    "한국어 테스트 ",
    "ZWJ: 👨‍👩‍👧‍👦 👩🏽‍💻 🏳️‍🌈 ",
    "Comb: e\u0301 a\u0308\u0304 o\u0302\u0323 n\u0303 ",
    "Box: ┌──────┬──────┐ │✓│✗│ ",
)


def gen_ascii(target_bytes: int, cols: int = 120, seed: int = DEFAULT_SEED) -> bytes:
    """Dense printable ASCII stream."""
    rng = random.Random(seed ^ 0x1001)
    out = bytearray()
    line_idx = 0
    width = max(40, cols)
    while len(out) < target_bytes:
        tmpl = _ASCII_LINE_TEMPLATES[rng.randrange(len(_ASCII_LINE_TEMPLATES))]
        line = f"[{line_idx:07d}] {tmpl}"
        if len(line) < width:
            pad_len = width - len(line)
            line = line + ("." * pad_len)
        else:
            line = line[:width]
        out.extend(line.encode("ascii"))
        out.extend(b"\r\n")
        line_idx += 1
    return bytes(out)


def gen_utf8(target_bytes: int, cols: int = 120, seed: int = DEFAULT_SEED) -> bytes:
    """Mixed UTF-8: Cyrillic, CJK, ZWJ emoji, combining marks."""
    rng = random.Random(seed ^ 0x2002)
    out = bytearray()
    line_idx = 0
    while len(out) < target_bytes:
        parts = [f"[{line_idx:06d}] "]
        for _ in range(3):
            parts.append(_UTF8_SEGMENTS[rng.randrange(len(_UTF8_SEGMENTS))])
        out.extend("".join(parts).encode("utf-8"))
        out.extend(b"\r\n")
        line_idx += 1
    return bytes(out)


def gen_truecolor(target_bytes: int, cols: int = 120, seed: int = DEFAULT_SEED) -> bytes:
    """24-bit SGR 38;2 (fg) + 48;2 (bg) + canonical 58:2:: (underline color)."""
    rng = random.Random(seed ^ 0x3003)
    out = bytearray()
    line_idx = 0
    cell_chunks = max(4, cols // 12)
    while len(out) < target_bytes:
        out.extend(f"{line_idx:06d} ".encode("ascii"))
        for j in range(cell_chunks):
            r = (rng.randrange(256) + line_idx * 7 + j * 19) & 0xFF
            g = (rng.randrange(256) + line_idx * 3 + j * 31) & 0xFF
            b = (rng.randrange(256) + line_idx * 11 + j * 13) & 0xFF
            br = (r ^ 0x30) & 0xFF
            bg = (g ^ 0x28) & 0xFF
            bb = (b ^ 0x38) & 0xFF
            ur = (255 - r) & 0xFF
            ug = (g + 64) & 0xFF
            ub = (255 - b) & 0xFF
            seg = (
                f"\x1b[4;38;2;{r};{g};{b};48;2;{br};{bg};{bb};58:2::{ur}:{ug}:{ub}m"
                f"Tx{j:02d}≈{r:02X}{g:02X}{b:02X}"
            )
            out.extend(seg.encode("utf-8"))
        out.extend(b"\x1b[0;59m\r\n")
        line_idx += 1
    return bytes(out)


def gen_htop(
    target_bytes: int, cols: int = 120, rows: int = 36, seed: int = DEFAULT_SEED
) -> bytes:
    """Frequent positioned full-screen redraws with CSI H and bars/colors."""
    rng = random.Random(seed ^ 0x4004)
    out = bytearray()
    out.extend(b"\x1b[2J\x1b[?25l")
    frame = 0
    cols = max(60, cols)
    rows = max(12, rows)
    bar_w = max(10, min(30, cols // 4))
    while len(out) < target_bytes:
        out.extend(b"\x1b[H")
        # CPU bars (rows 1..4)
        for cpu in range(4):
            pct = (rng.randrange(100) + frame * (cpu + 3)) % 101
            filled = (pct * bar_w) // 100
            bar = "|" * filled + " " * (bar_w - filled)
            color = 32 if pct < 50 else (33 if pct < 80 else 31)
            out.extend(
                f"\x1b[{cpu + 1};1H\x1b[1;36mCPU{cpu}\x1b[0m"
                f"[\x1b[{color}m{bar}\x1b[0m{pct:3d}%]\x1b[K"
                .encode("ascii")
            )
        # Header row
        out.extend(
            f"\x1b[6;1H\x1b[30;42m  PID USER      PRI  NI  VIRT   RES   SHR S CPU% MEM%     TIME+ Command\x1b[K\x1b[0m"
            .encode("ascii")
        )
        # Process rows
        body_rows = rows - 7
        for idx in range(body_rows):
            pid = 1000 + ((idx * 37 + frame) % 4000)
            cpu_pct = ((rng.randrange(950) + frame * 11) % 990) / 10.0
            mem_pct = ((rng.randrange(200) + idx * 7) % 350) / 10.0
            state = "R" if (idx + frame) % 5 == 0 else "S"
            fg = 37 if state == "S" else 93
            row_txt = (
                f"{pid:5d} egoisto    20   0  512M   48M   12M {state} {cpu_pct:4.1f} {mem_pct:4.1f} "
                f" 0:{frame % 60:02d}.{idx % 10} axion-bench-worker-{idx:02d} --mode=load"
            )[: cols - 1]
            out.extend(f"\x1b[{7 + idx};1H\x1b[{fg}m{row_txt}\x1b[K\x1b[0m".encode("ascii"))
        frame += 1
    out.extend(b"\x1b[0m\x1b[?25h")
    return bytes(out)


def gen_codex(
    target_bytes: int, cols: int = 120, rows: int = 36, seed: int = DEFAULT_SEED
) -> bytes:
    """Realistic TUI stream with partial updates and DEC ?2026 BSU/ESU."""
    rng = random.Random(seed ^ 0x5005)
    out = bytearray()
    out.extend(b"\x1b[2J\x1b[H")
    rows = max(12, rows)
    cols = max(60, cols)
    tokens = (
        "fn", "let", "pub", "impl", "match", "async", "await", "Result", "Ok",
        "Grid", "Cell8", "GpuStyle", "Wayland", "commit", "offset", "buffer",
    )
    step = 0
    while len(out) < target_bytes:
        out.extend(b"\x1b[?2026h")
        # Update status line
        spin = "|/-\\"[step % 4]
        out.extend(
            f"\x1b[1;1H\x1b[38;2;205;214;244;48;2;49;50;68m"
            f" {spin} Codex TUI step={step:05d} • streaming patch • tokens={step * 17} \x1b[K\x1b[0m"
            .encode("utf-8")
        )
        # Partial body update (3-6 lines per synchronized frame)
        updates = 3 + (step % 4)
        for _ in range(updates):
            r = 3 + rng.randrange(max(1, rows - 5))
            tok1 = tokens[rng.randrange(len(tokens))]
            tok2 = tokens[rng.randrange(len(tokens))]
            is_add = rng.randrange(2) == 0
            bg = "48;2;28;58;42" if is_add else "48;2;64;30;38"
            fg = "38;2;166;227;161" if is_add else "38;2;243;139;168"
            sign = "+" if is_add else "-"
            line = f" {sign} {step:05d}: {tok1} {tok2}(grid, {r}) -> {r * 7 + step}; // обновление ✓"
            if len(line) > cols - 2:
                line = line[: cols - 2]
            out.extend(f"\x1b[{r};1H\x1b[{fg};{bg}m{line}\x1b[K\x1b[0m".encode("utf-8"))
        # Footer
        out.extend(
            f"\x1b[{rows};1H\x1b[38;2;137;180;250;48;2;24;24;37m"
            f" [ESC c: reset] [?2026 sync] [frame {step:05d}] \x1b[K\x1b[0m"
            .encode("ascii")
        )
        out.extend(b"\x1b[?2026l")
        step += 1
    out.extend(b"\x1b[0m")
    return bytes(out)


def gen_sync_frames(
    num_frames: int = 500, cols: int = 120, rows: int = 36, seed: int = DEFAULT_SEED
) -> List[bytes]:
    """Return N frames each wrapped in DEC synchronized output (?2026h ... ?2026l)."""
    rng = random.Random(seed ^ 0x6006)
    cols = max(60, cols)
    rows = max(12, rows)
    frames: List[bytes] = []
    bar_w = max(20, min(60, cols - 24))
    for i in range(num_frames):
        buf = bytearray()
        buf.extend(b"\x1b[?2026h")
        buf.extend(
            f"\x1b[1;1H\x1b[1;38;2;137;180;250;48;2;30;30;46m"
            f"SYNC FRAME {i + 1:05d}/{num_frames:05d} seed={seed:#x}\x1b[K\x1b[0m"
            .encode("ascii")
        )
        # Update 6 distinct animated bars per frame so pixels genuinely change.
        for row_off in range(6):
            r = 3 + row_off
            phase = (i * (row_off + 2) + rng.randrange(7)) % (bar_w + 1)
            cr = (60 + i * 3 + row_off * 31) & 0xFF
            cg = (90 + i * 5 + row_off * 17) & 0xFF
            cb = (150 + i * 7 + row_off * 13) & 0xFF
            filled = "█" * phase
            empty = "░" * (bar_w - phase)
            buf.extend(
                f"\x1b[{r};1H\x1b[38;2;{cr};{cg};{cb}m"
                f"CH{row_off} [{filled}{empty}] {phase:3d}\x1b[K\x1b[0m"
                .encode("utf-8")
            )
        # One positioned UTF-8/TrueColor status badge near bottom.
        badge_col = 1 + (i % max(1, cols - 30))
        badge_row = max(10, rows - 2)
        buf.extend(
            f"\x1b[{badge_row};1H\x1b[K\x1b[{badge_row};{badge_col}H"
            f"\x1b[4;38;2;249;226;175;58:2::243:139:168m◆ sync-{i:04d} ✓\x1b[0;59m"
            .encode("utf-8")
        )
        buf.extend(b"\x1b[?2026l")
        frames.append(bytes(buf))
    return frames


def gen_memory_10k(
    cols: int = 120, lines: int = 10_000, seed: int = DEFAULT_SEED
) -> bytes:
    """Exactly `lines` lines of mixed TrueColor + UTF-8/ZWJ/CJK for scrollback tests."""
    rng = random.Random(seed ^ 0x7007)
    out = bytearray()
    for i in range(lines):
        r = (i * 5 + rng.randrange(32)) & 0xFF
        g = (i * 11 + rng.randrange(32)) & 0xFF
        b = (i * 17 + rng.randrange(32)) & 0xFF
        seg = _UTF8_SEGMENTS[i % len(_UTF8_SEGMENTS)]
        ur = (255 - r) & 0xFF
        line = (
            f"\x1b[4;38;2;{r};{g};{b};48;2;{(r // 4)};{(g // 4)};{(b // 4)};"
            f"58:2::{ur}:{g}:{b}m"
            f"SB-{i:05d} | {seg} | #{r:02X}{g:02X}{b:02X}\x1b[0;59m\r\n"
        )
        out.extend(line.encode("utf-8"))
    return bytes(out)


def gen_soak_frame(
    step: int, cols: int = 120, rows: int = 36, seed: int = DEFAULT_SEED
) -> bytes:
    """Mixed soak workload frame cycling through all terminal code paths."""
    rng = random.Random(seed ^ (step * 0x9E37_79B1 & 0xFFFF_FFFF))
    mode = step % 6
    if mode == 0:
        # TrueColor + colored underline + UTF-8/ZWJ
        return gen_truecolor(2048, cols=cols, seed=seed + step) + gen_utf8(
            1024, cols=cols, seed=seed + step
        )
    if mode == 1:
        # Synced Codex partial update
        return gen_codex(3072, cols=cols, rows=rows, seed=seed + step)
    if mode == 2:
        # htop-like redraw
        return gen_htop(3072, cols=cols, rows=rows, seed=seed + step)
    if mode == 3:
        # Alternate screen enter -> draw -> exit
        return (
            b"\x1b[?1049h\x1b[2J\x1b[?2026h"
            + f"\x1b[1;1H\x1b[38;2;166;227;161mALT SCREEN step={step} 👨‍👩‍👧‍👦 日本語\x1b[0m".encode("utf-8")
            + gen_truecolor(1536, cols=cols, seed=seed + step)
            + b"\x1b[?2026l\x1b[?1049l"
        )
    if mode == 4:
        # Synced single frame with title update and OSC 8 hyperlink
        title = f"axion-soak-{step:06d}"
        link = f"\x1b]8;;https://example.invalid/{step}\x1b\\link-{step}\x1b]8;;\x1b\\"
        return (
            f"\x1b]0;{title}\x07\x1b[?2026h\x1b[2;1H".encode("ascii")
            + link.encode("ascii")
            + b" "
            + _UTF8_SEGMENTS[rng.randrange(len(_UTF8_SEGMENTS))].encode("utf-8")
            + b"\x1b[?2026l"
        )
    # mode == 5: periodic scrollback clear (every 30th step) + dense UTF-8/TrueColor burst
    prefix = b"\x1b[3J\x1b[2J\x1b[H" if (step % 30 == 5) else b""
    return prefix + gen_utf8(1024, cols=cols, seed=seed + step) + gen_truecolor(1024, cols=cols, seed=seed + step)


WORKLOAD_GENERATORS = {
    "ascii": gen_ascii,
    "utf8": gen_utf8,
    "truecolor": gen_truecolor,
    "htop": gen_htop,
    "codex": gen_codex,
}
