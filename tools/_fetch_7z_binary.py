#!/usr/bin/env python3
"""Fetch official 7-Zip standalone binaries for fnOS FPK and local development.

Downloads:
- Linux x86_64: 7zzs (standalone static binary) from 7z2606-linux-x64.tar.xz
  Target: output/rust/7zz (packaged into FPK as bin/7zz)
- Windows x64: 7z.exe + 7z.dll from 7z2606-x64.exe
  Target: .test-cache/tools/7zip-win/ (for local Windows development/tests)
"""
from __future__ import annotations

import argparse
import hashlib
import io
import os
import shutil
import stat
import subprocess
import sys
import tarfile
import urllib.request
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]

LINUX_7Z_URL = "https://github.com/ip7z/7zip/releases/download/26.06/7z2606-linux-x64.tar.xz"
LINUX_7Z_SHA256 = "2b539cf067b2ad48e1baa5093dbaa8818b73542d1222a0ffde9dc5f2922ea62e"
LINUX_7ZZS_SHA256 = "0b58a64e71ebdf53751cd954cad1cc552c6a11ef51336bee6acafbdc54c28c1f"

WIN_7Z_URL = "https://github.com/ip7z/7zip/releases/download/26.06/7z2606-x64.exe"
WIN_7Z_SHA256 = "9b697f65ecc2d9b0152f5ee96d72dde522a7827690349d9307935dacf40f42ec"
WIN_7Z_EXE_SHA256 = "dc0493429fe28136fcb177a0e77c9875cbb3b0bff5f2f8eeba4df302e98cef76"
WIN_7Z_DLL_SHA256 = "500db9eb17f3c21b729ba41dd02ecfe1823da05028c7e4ba129084cc74cc364e"
DEFAULT_DOWNLOAD_TIMEOUT = 60


def _file_sha256(path: Path) -> str:
    digest = hashlib.sha256()
    with path.open("rb") as f:
        for chunk in iter(lambda: f.read(1024 * 1024), b""):
            digest.update(chunk)
    return digest.hexdigest()


def fetch_linux_7zz(dest_dir: Path, timeout: int | float = DEFAULT_DOWNLOAD_TIMEOUT) -> Path:
    dest_dir.mkdir(parents=True, exist_ok=True)
    out_file = dest_dir / "7zz"
    if out_file.is_file() and _file_sha256(out_file) == LINUX_7ZZS_SHA256:
        return out_file

    print(f"Downloading 7-Zip Linux binary from {LINUX_7Z_URL}...")
    req = urllib.request.Request(LINUX_7Z_URL, headers={"User-Agent": "Mozilla/5.0"})
    with urllib.request.urlopen(req, timeout=timeout) as resp:
        data = resp.read()

    digest = hashlib.sha256(data).hexdigest()
    if digest != LINUX_7Z_SHA256:
        raise ValueError(f"SHA-256 mismatch for Linux 7z archive: got {digest}, expected {LINUX_7Z_SHA256}")

    with tarfile.open(fileobj=io.BytesIO(data), mode="r:xz") as tf:
        # 7zzs is the static standalone version
        member = tf.getmember("7zzs")
        extracted = tf.extractfile(member)
        if extracted is None:
            raise RuntimeError("Failed to extract 7zzs from archive")
        payload = extracted.read()
        payload_digest = hashlib.sha256(payload).hexdigest()
        if payload_digest != LINUX_7ZZS_SHA256:
            raise ValueError(
                f"SHA-256 mismatch for extracted 7zzs binary: got {payload_digest}, expected {LINUX_7ZZS_SHA256}"
            )
        with open(out_file, "wb") as f:
            f.write(payload)

    out_file.chmod(out_file.stat().st_mode | stat.S_IXUSR | stat.S_IXGRP | stat.S_IXOTH)
    print(f"Staged Linux 7-Zip binary: {out_file} ({out_file.stat().st_size} bytes)")
    return out_file


def fetch_windows_7z(dest_dir: Path, timeout: int | float = DEFAULT_DOWNLOAD_TIMEOUT) -> Path:
    dest_dir.mkdir(parents=True, exist_ok=True)
    out_exe = dest_dir / "7z.exe"
    out_dll = dest_dir / "7z.dll"
    if (
        out_exe.is_file()
        and out_dll.is_file()
        and _file_sha256(out_exe) == WIN_7Z_EXE_SHA256
        and _file_sha256(out_dll) == WIN_7Z_DLL_SHA256
    ):
        return out_exe

    cache_setup = ROOT / ".test-cache" / "7z-setup.exe"
    if not cache_setup.is_file() or _file_sha256(cache_setup) != WIN_7Z_SHA256:
        print(f"Downloading 7-Zip Windows installer from {WIN_7Z_URL}...")
        req = urllib.request.Request(WIN_7Z_URL, headers={"User-Agent": "Mozilla/5.0"})
        with urllib.request.urlopen(req, timeout=timeout) as resp:
            data = resp.read()
        digest = hashlib.sha256(data).hexdigest()
        if digest != WIN_7Z_SHA256:
            raise ValueError(f"SHA-256 mismatch for Windows 7z installer: got {digest}, expected {WIN_7Z_SHA256}")
        cache_setup.parent.mkdir(parents=True, exist_ok=True)
        with open(cache_setup, "wb") as f:
            f.write(data)

    # Extract 7z.exe and 7z.dll using tar.exe (available on Windows 10+)
    cmd = ["tar.exe", "-xf", str(cache_setup), "-C", str(dest_dir), "7z.exe", "7z.dll", "License.txt"]
    subprocess.run(cmd, check=True)
    if _file_sha256(out_exe) != WIN_7Z_EXE_SHA256 or _file_sha256(out_dll) != WIN_7Z_DLL_SHA256:
        raise ValueError("SHA-256 mismatch for extracted Windows 7z.exe / 7z.dll")
    print(f"Staged Windows 7-Zip binary: {out_exe} and {out_dll}")
    return out_exe


def main() -> int:
    parser = argparse.ArgumentParser(description="Fetch 7-Zip binaries")
    parser.add_argument("--linux", action="store_true", help="Fetch Linux 7zz")
    parser.add_argument("--windows", action="store_true", help="Fetch Windows 7z")
    parser.add_argument("--dest", type=Path, default=None, help="Optional target directory override")
    args = parser.parse_args()

    fetch_both = not args.linux and not args.windows

    if args.linux or fetch_both:
        fetch_linux_7zz(args.dest or (ROOT / "output" / "rust"))

    if args.windows or fetch_both:
        fetch_windows_7z(args.dest or (ROOT / ".test-cache" / "tools" / "7zip-win"))

    return 0


if __name__ == "__main__":
    sys.exit(main())
