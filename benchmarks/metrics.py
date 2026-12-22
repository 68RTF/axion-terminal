#!/usr/bin/env python3
"""Linux /proc metrics and environment metadata collectors (stdlib only)."""

from __future__ import annotations

import hashlib
import os
import platform
import re
import subprocess
from dataclasses import asdict, dataclass
from pathlib import Path
from typing import Dict, List, Optional, Tuple

_CLK_TCK = float(os.sysconf("SC_CLK_TCK"))
_DRM_RESIDENT_RE = re.compile(
    r"^(drm-resident-[A-Za-z0-9_.-]+):\s+(\d+)\s*([KMG]?i?B|B)?\s*$"
)
_DRM_CLIENT_RE = re.compile(r"^drm-client-id:\s+(\S+)\s*$")

_UNIT_TO_KIB = {
    None: 1.0 / 1024.0,
    "": 1.0 / 1024.0,
    "B": 1.0 / 1024.0,
    "KB": 1000.0 / 1024.0,
    "KiB": 1.0,
    "MB": (1000.0 * 1000.0) / 1024.0,
    "MiB": 1024.0,
    "GB": (1000.0 * 1000.0 * 1000.0) / 1024.0,
    "GiB": 1024.0 * 1024.0,
}


@dataclass
class ProcessSample:
    elapsed_s: float
    rss_kib: int
    pss_kib: int
    uss_kib: int
    swap_pss_kib: int
    gpu_drm_kib: int
    fds: int
    threads: int
    cpu_ms: float
    vol_ctxt: int
    invol_ctxt: int
    gpu_regions_kib: Optional[Dict[str, int]] = None

    def to_dict(self) -> Dict[str, object]:
        return asdict(self)


def parse_smaps_rollup(text: str) -> Dict[str, int]:
    """Parse /proc/<pid>/smaps_rollup content into KiB fields."""
    vals: Dict[str, int] = {}
    for line in text.splitlines():
        if ":" not in line:
            continue
        key, rest = line.split(":", 1)
        parts = rest.strip().split()
        if not parts:
            continue
        try:
            vals[key.strip()] = int(parts[0])
        except ValueError:
            continue
    rss = vals.get("Rss", 0)
    pss = vals.get("Pss", 0)
    priv_clean = vals.get("Private_Clean", 0)
    priv_dirty = vals.get("Private_Dirty", 0)
    swap_pss = vals.get("SwapPss", 0)
    return {
        "rss_kib": rss,
        "pss_kib": pss,
        "uss_kib": priv_clean + priv_dirty,
        "swap_pss_kib": swap_pss,
    }


def read_proc_mem(pid: int) -> Dict[str, int]:
    """Read RSS, PSS, USS, SwapPss (KiB) from /proc/<pid>/smaps_rollup."""
    path = f"/proc/{pid}/smaps_rollup"
    try:
        text = Path(path).read_text(encoding="utf-8", errors="replace")
    except OSError:
        return {"rss_kib": 0, "pss_kib": 0, "uss_kib": 0, "swap_pss_kib": 0}
    return parse_smaps_rollup(text)


def parse_fdinfo_text(text: str) -> Tuple[Optional[str], Dict[str, float]]:
    """Parse a single /proc/<pid>/fdinfo/<fd> file for DRM resident memory."""
    client_id: Optional[str] = None
    regions_kib: Dict[str, float] = {}
    for line in text.splitlines():
        m_client = _DRM_CLIENT_RE.match(line.strip())
        if m_client:
            client_id = m_client.group(1)
            continue
        m_res = _DRM_RESIDENT_RE.match(line.strip())
        if m_res:
            name, raw_val, unit = m_res.group(1), int(m_res.group(2)), m_res.group(3)
            factor = _UNIT_TO_KIB.get(unit, 1.0 / 1024.0)
            regions_kib[name] = regions_kib.get(name, 0.0) + raw_val * factor
    return client_id, regions_kib


def aggregate_drm_fdinfo(entries: List[str]) -> Tuple[int, Dict[str, int]]:
    """Deduplicate drm-resident-* across fdinfo entries by drm-client-id."""
    seen_clients: set[str] = set()
    totals: Dict[str, float] = {}
    for text in entries:
        client_id, regions = parse_fdinfo_text(text)
        if not regions:
            continue
        if client_id is not None:
            if client_id in seen_clients:
                continue
            seen_clients.add(client_id)
        for name, kib in regions.items():
            totals[name] = totals.get(name, 0.0) + kib
    rounded = {k: int(round(v)) for k, v in sorted(totals.items())}
    return sum(rounded.values()), rounded


def read_gpu_drm_mem(pid: int) -> Tuple[int, Dict[str, int]]:
    """Read deduplicated drm-resident-* GPU memory (KiB) from /proc/<pid>/fdinfo/*."""
    fdinfo_dir = Path(f"/proc/{pid}/fdinfo")
    entries: List[str] = []
    try:
        for entry in fdinfo_dir.iterdir():
            try:
                entries.append(entry.read_text(encoding="utf-8", errors="replace"))
            except OSError:
                continue
    except OSError:
        return 0, {}
    return aggregate_drm_fdinfo(entries)


def parse_proc_stat(text: str) -> Dict[str, float]:
    """Parse /proc/<pid>/stat safely (handles spaces/parens in comm)."""
    rparen = text.rfind(")")
    if rparen == -1:
        return {"cpu_ms": 0.0, "utime_ticks": 0.0, "stime_ticks": 0.0}
    fields = text[rparen + 1 :].split()
    if len(fields) <= 12:
        return {"cpu_ms": 0.0, "utime_ticks": 0.0, "stime_ticks": 0.0}
    utime = int(fields[11])
    stime = int(fields[12])
    cpu_ms = ((utime + stime) / _CLK_TCK) * 1000.0
    return {
        "cpu_ms": cpu_ms,
        "utime_ticks": float(utime),
        "stime_ticks": float(stime),
    }


def read_proc_stat(pid: int) -> Dict[str, float]:
    try:
        text = Path(f"/proc/{pid}/stat").read_text(encoding="utf-8", errors="replace")
    except OSError:
        return {"cpu_ms": 0.0, "utime_ticks": 0.0, "stime_ticks": 0.0}
    return parse_proc_stat(text)


def parse_proc_status(text: str) -> Dict[str, int]:
    vals: Dict[str, int] = {}
    for line in text.splitlines():
        if ":" not in line:
            continue
        k, v = line.split(":", 1)
        k = k.strip()
        if k in ("Threads", "voluntary_ctxt_switches", "nonvoluntary_ctxt_switches"):
            try:
                vals[k] = int(v.strip().split()[0])
            except (ValueError, IndexError):
                vals[k] = 0
    return {
        "threads": vals.get("Threads", 0),
        "vol_ctxt": vals.get("voluntary_ctxt_switches", 0),
        "invol_ctxt": vals.get("nonvoluntary_ctxt_switches", 0),
    }


def read_proc_status(pid: int) -> Dict[str, int]:
    try:
        text = Path(f"/proc/{pid}/status").read_text(encoding="utf-8", errors="replace")
    except OSError:
        return {"threads": 0, "vol_ctxt": 0, "invol_ctxt": 0}
    return parse_proc_status(text)


def read_fd_count(pid: int) -> int:
    try:
        return len(os.listdir(f"/proc/{pid}/fd"))
    except OSError:
        return 0


def collect_sample(pid: int, elapsed_s: float = 0.0) -> ProcessSample:
    """Collect a single complete Linux resource sample for `pid`."""
    mem = read_proc_mem(pid)
    gpu_kib, gpu_regions = read_gpu_drm_mem(pid)
    st = read_proc_stat(pid)
    status = read_proc_status(pid)
    fds = read_fd_count(pid)
    return ProcessSample(
        elapsed_s=round(elapsed_s, 3),
        rss_kib=mem["rss_kib"],
        pss_kib=mem["pss_kib"],
        uss_kib=mem["uss_kib"],
        swap_pss_kib=mem["swap_pss_kib"],
        gpu_drm_kib=gpu_kib,
        fds=fds,
        threads=status["threads"],
        cpu_ms=round(st["cpu_ms"], 3),
        vol_ctxt=status["vol_ctxt"],
        invol_ctxt=status["invol_ctxt"],
        gpu_regions_kib=gpu_regions or None,
    )


def _run_cmd(cmd: List[str], cwd: Optional[Path] = None, timeout: float = 3.0) -> Optional[str]:
    try:
        res = subprocess.run(
            cmd,
            cwd=str(cwd) if cwd else None,
            capture_output=True,
            text=True,
            timeout=timeout,
            check=False,
        )
        out = (res.stdout or res.stderr or "").strip()
        return out if out else None
    except (OSError, subprocess.TimeoutExpired):
        return None


def sha256_file(path: Path) -> Optional[str]:
    if not path.is_file():
        return None
    h = hashlib.sha256()
    with path.open("rb") as f:
        for chunk in iter(lambda: f.read(1 << 20), b""):
            h.update(chunk)
    return h.hexdigest()


def read_cpu_model() -> str:
    try:
        for line in Path("/proc/cpuinfo").read_text(encoding="utf-8", errors="replace").splitlines():
            if line.startswith("model name"):
                return line.split(":", 1)[1].strip()
    except OSError:
        pass
    return platform.processor() or "unknown"


def read_cpu_governor() -> str:
    govs = set()
    cpufreq = Path("/sys/devices/system/cpu")
    try:
        for p in cpufreq.glob("cpu*/cpufreq/scaling_governor"):
            try:
                govs.add(p.read_text(encoding="utf-8").strip())
            except OSError:
                pass
    except OSError:
        pass
    return ",".join(sorted(govs)) if govs else "unavailable"


def read_gpu_info() -> str:
    out = _run_cmd(["lspci", "-nn"])
    if out:
        gpus = [
            line.strip()
            for line in out.splitlines()
            if any(k in line for k in ("VGA compatible controller", "3D controller", "Display controller"))
        ]
        if gpus:
            return " | ".join(gpus)
    # Fallback to DRM sysfs
    drm_cards = []
    drm = Path("/sys/class/drm")
    try:
        for card in sorted(drm.glob("card[0-9]*")):
            if "-" in card.name:
                continue
            vendor = card / "device" / "vendor"
            device = card / "device" / "device"
            if vendor.exists() and device.exists():
                drm_cards.append(
                    f"{card.name} ({vendor.read_text().strip()}:{device.read_text().strip()})"
                )
    except OSError:
        pass
    return ", ".join(drm_cards) if drm_cards else "unknown"


def collect_env_metadata(
    axion_bin: Path,
    repo_root: Path,
    terminal_bins: Optional[Dict[str, Optional[str]]] = None,
) -> Dict[str, object]:
    """Collect reproducible host, git, binary, and terminal version metadata."""
    git_head = _run_cmd(["git", "rev-parse", "HEAD"], cwd=repo_root) or "unknown"
    git_status = _run_cmd(["git", "status", "--short"], cwd=repo_root) or ""
    hypr_ver = _run_cmd(["hyprctl", "version"])
    if hypr_ver:
        hypr_ver = hypr_ver.splitlines()[0]

    bin_size = axion_bin.stat().st_size if axion_bin.is_file() else None
    bin_sha = sha256_file(axion_bin)

    term_versions: Dict[str, Optional[str]] = {}
    if terminal_bins:
        for name, bpath in terminal_bins.items():
            if not bpath:
                term_versions[name] = None
                continue
            if name.startswith("axion"):
                term_versions[name] = f"git:{git_head[:12]}"
            else:
                ver = _run_cmd([bpath, "--version"])
                term_versions[name] = ver.splitlines()[0] if ver else "unknown"

    return {
        "cpu_model": read_cpu_model(),
        "cpu_governor": read_cpu_governor(),
        "gpu": read_gpu_info(),
        "kernel": platform.release(),
        "arch": platform.machine(),
        "compositor": hypr_ver or os.environ.get("XDG_CURRENT_DESKTOP", "unknown"),
        "wayland_display": os.environ.get("WAYLAND_DISPLAY", ""),
        "xdg_runtime_dir_set": bool(os.environ.get("XDG_RUNTIME_DIR")),
        "git_head": git_head,
        "git_dirty": bool(git_status.strip()),
        "git_status_short": git_status,
        "axion_bin": str(axion_bin),
        "axion_bin_bytes": bin_size,
        "axion_bin_sha256": bin_sha,
        "terminal_versions": term_versions,
    }
