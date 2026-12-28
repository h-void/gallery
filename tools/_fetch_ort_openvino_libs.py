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
import tarfile
import urllib.request
import zipfile
from pathlib import Path

DEFAULT_DOWNLOAD_TIMEOUT = 60
SUPPORTED_ARCHES = ("x86_64", "arm64")

WHEEL_URL = (
    "https://files.pythonhosted.org/packages/50/cf/17ba72de2df0fcba349937d2788f154397bbc2d1a2d67772a97e26f6bc5f/"
    "onnxruntime_openvino-1.24.1-cp312-cp312-manylinux_2_28_x86_64.whl"
)
WHEEL_NAME = "onnxruntime_openvino-1.24.1-cp312-cp312-manylinux_2_28_x86_64.whl"
WHEEL_SHA256 = "d617fac2f59a6ab5ea59a788c3e1592240a129642519aaeaa774761dfe35150e"

ARM64_ORT_URL = (
    "https://github.com/microsoft/onnxruntime/releases/download/v1.24.1/"
    "onnxruntime-linux-aarch64-1.24.1.tgz"
)
ARM64_ORT_ARCHIVE_NAME = "onnxruntime-linux-aarch64-1.24.1.tgz"
ARM64_ORT_SHA256 = "0f56edd68f7602df790b68b874a46b115add037e88385c6c842bb763b39b9f89"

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

ARM64_KEEP_EXACT = {
    "libonnxruntime.so.1.24.1",
    "libonnxruntime_providers_shared.so",
}

ARM64_SONAME_LINKS = (
    ("libonnxruntime.so.1.24.1", "libonnxruntime.so.1"),
    ("libonnxruntime.so.1", "libonnxruntime.so"),
)


def normalize_arch(arch: str) -> str:
    cleaned = (arch or "").strip().lower()
    if cleaned in ("x86_64", "amd64", "x64"):
        return "x86_64"
    if cleaned in ("arm64", "aarch64"):
        return "arm64"
    raise ValueError(f"unsupported architecture: {arch!r} (expected x86_64 or arm64)")


def ort_spec(arch: str = "x86_64") -> dict[str, object]:
    normalized = normalize_arch(arch)
    if normalized == "arm64":
        return {
            "arch": "arm64",
            "package_tag": "linux-aarch64",
            "format": "tgz",
            "url": ARM64_ORT_URL,
            "archive_name": ARM64_ORT_ARCHIVE_NAME,
            "sha256": ARM64_ORT_SHA256,
            "keep_exact": ARM64_KEEP_EXACT,
            "soname_links": ARM64_SONAME_LINKS,
            "version_text": (
                "source=onnxruntime-linux-aarch64==1.24.1 (official cpu)\n"
                "gpu=none\n"
            ),
        }
    return {
        "arch": "x86_64",
        "package_tag": "linux-x86_64",
        "format": "wheel",
        "url": WHEEL_URL,
        "archive_name": WHEEL_NAME,
        "sha256": WHEEL_SHA256,
        "keep_exact": KEEP_EXACT,
        "soname_links": SONAME_LINKS,
        "version_text": (
            "source=onnxruntime-openvino==1.24.1 manylinux_2_28\n"
            "gpu=libopenvino_intel_gpu_plugin.so\n"
            "skipped=intel_cpu_plugin,intel_npu_plugin,pybind\n"
        ),
    }


def default_paths_for_arch(root: Path, arch: str = "x86_64") -> tuple[Path, Path]:
    normalized = normalize_arch(arch)
    if normalized == "arm64":
        return (
            root / "output" / "rust" / "arm64" / "ort-libs",
            root / "output" / "rust" / "arm64" / "ort-cache",
        )
    return (
        root / "output" / "rust" / "ort-libs",
        root / "output" / "rust" / "ortov-wheel",
    )


def _should_keep(name: str, keep_exact: set[str] | None = None) -> bool:
    base = Path(name).name
    low = base.lower()
    if any(s in low for s in SKIP_SUBSTRINGS):
        return False
    return base in (KEEP_EXACT if keep_exact is None else keep_exact)


def _valid_archive(path: Path, expected_sha256: str, *, min_size: int = 1_000_000) -> bool:
    if not path.is_file() or path.stat().st_size < min_size:
        return False
    digest = hashlib.sha256()
    with path.open("rb") as source:
        for chunk in iter(lambda: source.read(1024 * 1024), b""):
            digest.update(chunk)
    return digest.hexdigest() == expected_sha256


def _valid_wheel(path: Path) -> bool:
    return _valid_archive(path, WHEEL_SHA256)


def _windows_path_as_wsl(path: Path) -> str:
    resolved = path.resolve()
    drive = resolved.drive.rstrip(":").lower()
    parts = [p for p in resolved.parts[1:] if p not in ("\\", "/")]
    return "/mnt/" + drive + "/" + "/".join(p.replace("\\", "/") for p in parts)


def _make_soname_links(
    dest: Path,
    links: tuple[tuple[str, str], ...] = SONAME_LINKS,
) -> None:
    """Create SONAME symlinks with WSL (real Linux links for FPK)."""
    if platform.system().lower() == "windows":
        wsl_dest = _windows_path_as_wsl(dest)
        # Avoid `echo a -> b` which bash treats as redirect and truncates libs!
        script_lines = ["set -eu", f"cd {shlex.quote(wsl_dest)}"]
        for real, link in links:
            q_real = shlex.quote(real)
            q_link = shlex.quote(link)
            script_lines.append(
                f"if [ -e {q_real} ] || [ -L {q_real} ]; then "
                f"ln -sfn {q_real} {q_link}; "
                f"printf 'linked %s to %s\\n' {q_link} {q_real}; fi"
            )
        subprocess.run(["wsl", "bash", "-lc", "\n".join(script_lines)], check=True)
        return

    for real, link in links:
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


def extract(
    dest: Path,
    cache_dir: Path,
    timeout: int | float = DEFAULT_DOWNLOAD_TIMEOUT,
    *,
    arch: str = "x86_64",
) -> list[Path]:
    spec = ort_spec(arch)
    archive_url = str(spec["url"])
    archive_name = str(spec["archive_name"])
    expected_sha256 = str(spec["sha256"])
    keep_exact = set(spec["keep_exact"])  # type: ignore[arg-type]
    soname_links = tuple(spec["soname_links"])  # type: ignore[arg-type]
    fmt = str(spec["format"])

    if dest.exists():
        shutil.rmtree(dest)
    dest.mkdir(parents=True, exist_ok=True)
    cache_dir.mkdir(parents=True, exist_ok=True)
    archive_path = cache_dir / archive_name
    if not _valid_archive(archive_path, expected_sha256):
        archive_path.unlink(missing_ok=True)
        print(f"downloading {archive_url}")
        _download_file(archive_url, archive_path, timeout=timeout)
    if not _valid_archive(archive_path, expected_sha256):
        archive_path.unlink(missing_ok=True)
        raise RuntimeError(f"downloaded archive sha256 mismatch: {archive_path}")
    print(f"archive {archive_path} ({archive_path.stat().st_size} bytes)")

    written: list[Path] = []
    if fmt == "wheel":
        with zipfile.ZipFile(archive_path) as zf:
            members = [
                n
                for n in zf.namelist()
                if n.startswith("onnxruntime/capi/") and _should_keep(n, keep_exact)
            ]
            for member in members:
                base = Path(member).name
                out = dest / base
                with zf.open(member) as src, open(out, "wb") as dst:
                    shutil.copyfileobj(src, dst)
                out.chmod(out.stat().st_mode | 0o755)
                written.append(out)
                print(f"extracted {out.name} ({out.stat().st_size})")
    elif fmt == "tgz":
        with tarfile.open(archive_path, mode="r:gz") as tf:
            for member in tf.getmembers():
                if not member.isfile():
                    continue
                normalized_name = member.name.replace("\\", "/")
                if "/lib/" not in normalized_name:
                    continue
                if not _should_keep(normalized_name, keep_exact):
                    continue
                base = Path(normalized_name).name
                extracted = tf.extractfile(member)
                if extracted is None:
                    continue
                out = dest / base
                with extracted as src, open(out, "wb") as dst:
                    shutil.copyfileobj(src, dst)
                out.chmod(out.stat().st_mode | 0o755)
                written.append(out)
                print(f"extracted {out.name} ({out.stat().st_size})")
    else:
        raise ValueError(f"unsupported ORT archive format: {fmt!r}")

    if not written:
        raise RuntimeError(f"no expected ORT libraries extracted from {archive_path}")

    _make_soname_links(dest, soname_links)
    (dest / "VERSION.txt").write_text(str(spec["version_text"]), encoding="utf-8")
    return written


def main() -> int:
    root = Path(__file__).resolve().parents[1]
    parser = argparse.ArgumentParser()
    parser.add_argument(
        "--arch",
        default="x86_64",
        choices=("x86_64", "arm64", "amd64", "aarch64"),
        help="Target Linux architecture (default: x86_64; arm64 uses official linux-aarch64 CPU ORT)",
    )
    parser.add_argument("--dest", default=None)
    parser.add_argument("--cache", default=None)
    args = parser.parse_args()
    arch = normalize_arch(args.arch)
    default_dest, default_cache = default_paths_for_arch(root, arch)
    dest = Path(args.dest) if args.dest else default_dest
    cache = Path(args.cache) if args.cache else default_cache
    files = extract(dest, cache, arch=arch)
    total = sum(p.stat().st_size for p in dest.iterdir() if p.is_file() and not p.is_symlink())
    print(f"done ({arch}): {len(files)} real libs, unique payload ~{total // (1024 * 1024)} MB")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
