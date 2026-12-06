#!/usr/bin/env python3
"""Extract OpenVINO-capable ORT + GPU plugin libs for FPK packaging.

Uses the manylinux onnxruntime-openvino 1.24.1 wheel (same major stack as
Python requirements.txt). Skips the large OpenVINO CPU plugin (~67MB) and
the Python pybind .so. Creates SONAME symlinks via WSL so the FPK only
stores one copy of each real shared object.
"""
from __future__ import annotations

import argparse
import hashlib
import os
import platform
import shlex
import shutil
import subprocess
import urllib.request
import zipfile
from pathlib import Path

DEFAULT_DOWNLOAD_TIMEOUT = 60

WHEEL_URL = (
    "https://files.pythonhosted.org/packages/50/cf/17ba72de2df0fcba349937d2788f154397bbc2d1a2d67772a97e26f6bc5f/"
    "onnxruntime_openvino-1.24.1-cp312-cp312-manylinux_2_28_x86_64.whl"
)
WHEEL_NAME = "onnxruntime_openvino-1.24.1-cp312-cp312-manylinux_2_28_x86_64.whl"
WHEEL_SHA256 = "d617fac2f59a6ab5ea59a788c3e1592240a129642519aaeaa774761dfe35150e"

# One real file per library (SONAME links created afterward).
KEEP_EXACT = {
    "libonnxruntime.so.1.24.1",
    "libonnxruntime_providers_openvino.so",
    "libonnxruntime_providers_shared.so",
    "libopenvino.so.2025.4.1",
    "libopenvino_c.so.2025.4.1",
    "libopenvino_onnx_frontend.so.2025.4.1",
    "libopenvino_intel_gpu_plugin.so",
    "libopenvino_auto_plugin.so",
    "libopenvino_hetero_plugin.so",
    "libtbb.so.12",
    "libtbbmalloc.so",
}
SKIP_SUBSTRINGS = (
    "intel_cpu_plugin",
    "intel_npu_plugin",
    "pybind11",
    "cpython",
)

# (real_name, soname_or_alias)
SONAME_LINKS = (
    ("libonnxruntime.so.1.24.1", "libonnxruntime.so.1"),
    ("libonnxruntime.so.1", "libonnxruntime.so"),
    ("libopenvino.so.2025.4.1", "libopenvino.so.2541"),
    ("libopenvino.so.2541", "libopenvino.so"),
    ("libopenvino_c.so.2025.4.1", "libopenvino_c.so.2541"),
    ("libopenvino_c.so.2541", "libopenvino_c.so"),
    ("libopenvino_onnx_frontend.so.2025.4.1", "libopenvino_onnx_frontend.so.2541"),
    ("libopenvino_onnx_frontend.so.2541", "libopenvino_onnx_frontend.so"),
)


def _should_keep(name: str) -> bool:
    base = Path(name).name
    low = base.lower()
    if any(s in low for s in SKIP_SUBSTRINGS):
        return False
    return base in KEEP_EXACT


def _valid_wheel(path: Path) -> bool:
    if not path.is_file() or path.stat().st_size < 1_000_000:
        return False
    digest = hashlib.sha256()
    with path.open("rb") as source:
        for chunk in iter(lambda: source.read(1024 * 1024), b""):
            digest.update(chunk)
    return digest.hexdigest() == WHEEL_SHA256


def _windows_path_as_wsl(path: Path) -> str:
    resolved = path.resolve()
    drive = resolved.drive.rstrip(":").lower()
    parts = [p for p in resolved.parts[1:] if p not in ("\\", "/")]
    return "/mnt/" + drive + "/" + "/".join(p.replace("\\", "/") for p in parts)


def _make_soname_links(dest: Path) -> None:
    """Create SONAME symlinks with WSL (real Linux links for FPK)."""
    if platform.system().lower() == "windows":
        wsl_dest = _windows_path_as_wsl(dest)
        # Avoid `echo a -> b` which bash treats as redirect and truncates libs!
        script_lines = ["set -eu", f"cd {shlex.quote(wsl_dest)}"]
        for real, link in SONAME_LINKS:
            q_real = shlex.quote(real)
            q_link = shlex.quote(link)
            script_lines.append(
                f"if [ -e {q_real} ] || [ -L {q_real} ]; then "
                f"ln -sfn {q_real} {q_link}; "
                f"printf 'linked %s to %s\\n' {q_link} {q_real}; fi"
            )
        subprocess.run(["wsl", "bash", "-lc", "\n".join(script_lines)], check=True)
        return

    for real, link in SONAME_LINKS:
        src = dest / real
        dst = dest / link
        if not (src.exists() or src.is_symlink()):
            continue
        if dst.exists() or dst.is_symlink():
            dst.unlink()
        dst.symlink_to(real)
        print(f"linked {link} to {real}")


def _download_file(url: str, dest: Path, timeout: int | float = DEFAULT_DOWNLOAD_TIMEOUT) -> None:
    temp_dest = dest.with_name(f".{dest.name}.part-{os.getpid()}")
    req = urllib.request.Request(url, headers={"User-Agent": "Mozilla/5.0"})
    try:
        with urllib.request.urlopen(req, timeout=timeout) as src, open(temp_dest, "wb") as dst:
            shutil.copyfileobj(src, dst, length=1024 * 1024)
        os.replace(temp_dest, dest)
    except BaseException:
        temp_dest.unlink(missing_ok=True)
        raise


def extract(dest: Path, cache_dir: Path, timeout: int | float = DEFAULT_DOWNLOAD_TIMEOUT) -> list[Path]:
    if dest.exists():
        shutil.rmtree(dest)
    dest.mkdir(parents=True, exist_ok=True)
    cache_dir.mkdir(parents=True, exist_ok=True)
    whl = cache_dir / WHEEL_NAME
    if not _valid_wheel(whl):
        whl.unlink(missing_ok=True)
        print(f"downloading {WHEEL_URL}")
        _download_file(WHEEL_URL, whl, timeout=timeout)
    if not _valid_wheel(whl):
        whl.unlink(missing_ok=True)
        raise RuntimeError(f"downloaded wheel sha256 mismatch: {whl}")
    print(f"wheel {whl} ({whl.stat().st_size} bytes)")

    written: list[Path] = []
    with zipfile.ZipFile(whl) as zf:
        members = [
            n
            for n in zf.namelist()
            if n.startswith("onnxruntime/capi/") and _should_keep(n)
        ]
        for member in members:
            base = Path(member).name
            out = dest / base
            with zf.open(member) as src, open(out, "wb") as dst:
                shutil.copyfileobj(src, dst)
            out.chmod(out.stat().st_mode | 0o755)
            written.append(out)
            print(f"extracted {out.name} ({out.stat().st_size})")

    _make_soname_links(dest)

    (dest / "VERSION.txt").write_text(
        "source=onnxruntime-openvino==1.24.1 manylinux_2_28\n"
        "gpu=libopenvino_intel_gpu_plugin.so\n"
        "skipped=intel_cpu_plugin,intel_npu_plugin,pybind\n",
        encoding="utf-8",
    )
    return written


def main() -> int:
    root = Path(__file__).resolve().parents[1]
    parser = argparse.ArgumentParser()
    parser.add_argument("--dest", default=str(root / "output" / "rust" / "ort-libs"))
    parser.add_argument("--cache", default=str(root / "output" / "rust" / "ortov-wheel"))
    args = parser.parse_args()
    files = extract(Path(args.dest), Path(args.cache))
    total = sum(p.stat().st_size for p in Path(args.dest).iterdir() if p.is_file() and not p.is_symlink())
    print(f"done: {len(files)} real libs, unique payload ~{total // (1024 * 1024)} MB")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
