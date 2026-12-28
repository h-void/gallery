from __future__ import annotations

import argparse
import os
import platform
import shlex
import shutil
import stat
import struct
import subprocess
import sys
import uuid
from pathlib import Path, PurePosixPath


ROOT = Path(__file__).resolve().parents[1]
MANIFEST_RELATIVE = "rust/gallery_accel/Cargo.toml"
# Character CCIP needs official ONNX Runtime (tract cannot parse If ops).
# Binary: linux-gnu via bookworm (glibc 2.36). ORT: Microsoft manylinux
# lib (glibc ≤2.27) loaded at runtime with load-dynamic.
GNU_BINARY_TARGETED = (
    ROOT / "rust/gallery_accel/target/x86_64-unknown-linux-gnu/release/gallery_accel"
)
GNU_BINARY_TARGETED_ARM64 = (
    ROOT / "rust/gallery_accel/target/aarch64-unknown-linux-gnu/release/gallery_accel"
)
GNU_BINARY_NATIVE = ROOT / "rust/gallery_accel/target/release/gallery_accel"
OUTPUT_RELATIVE = "output/rust/gallery-accel"
ORT_LIBS_DIR = ROOT / "output" / "rust" / "ort-libs"
ARM64_OUTPUT = ROOT / "output" / "rust" / "arm64" / "gallery-accel"
ARM64_ORT_LIBS_DIR = ROOT / "output" / "rust" / "arm64" / "ort-libs"
MANIFEST = ROOT / MANIFEST_RELATIVE
DEFAULT_OUTPUT = ROOT / OUTPUT_RELATIVE
SUPPORTED_ARCHES = ("x86_64", "arm64")
# Deliberately pinned release builder. To update: resolve the desired `rust:*-bookworm`
# manifest digest, replace this value, then re-run tests/test_rust_binary_validation.py.
PODMAN_IMAGE = "docker.io/library/rust:1-bookworm@sha256:7d0723df719e7f213b69dc7c8c595985c3f4b060cfbee4f7bc0e347a86fe3b6a"
CARGO_PATH_ENV = (
    "PATH=/usr/local/cargo/bin:/usr/local/rustup/bin:"
    "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin"
)
# Persistent crate cache, so a rebuild does not re-download the crates.io index
# and every dependency (a throwaway container layer used to lose them each run).
CARGO_HOME_VOLUME = "gallery-cargo-home"


def _windows_path_as_wsl_path(path: Path) -> str:
    path = path.resolve()
    drive = path.drive.rstrip(":").lower()
    if not drive:
        raise RuntimeError(f"cannot map Windows path to WSL path: {path}")
    parts = [part for part in path.parts[1:] if part not in ("\\", "/")]
    return "/mnt/" + drive + "/" + "/".join(part.replace("\\", "/") for part in parts)


def _windows_root_as_wsl_path() -> str:
    return _windows_path_as_wsl_path(ROOT)


def normalize_arch(arch: str) -> str:
    cleaned = (arch or "").strip().lower()
    if cleaned in ("x86_64", "amd64", "x64"):
        return "x86_64"
    if cleaned in ("arm64", "aarch64"):
        return "arm64"
    raise ValueError(f"unsupported architecture: {arch!r} (expected x86_64 or arm64)")


def arch_config(arch: str = "x86_64") -> dict[str, object]:
    normalized = normalize_arch(arch)
    if normalized == "arm64":
        return {
            "arch": "arm64",
            "rust_target": "aarch64-unknown-linux-gnu",
            "elf_machine": 183,  # EM_AARCH64
            "elf_label": "aarch64",
            "default_output": ARM64_OUTPUT,
            "ort_libs_dir": ARM64_ORT_LIBS_DIR,
            "required_ort_files": ("libonnxruntime.so.1.24.1", "libonnxruntime_providers_shared.so"),
        }
    return {
        "arch": "x86_64",
        "rust_target": "x86_64-unknown-linux-gnu",
        "elf_machine": 62,  # EM_X86_64
        "elf_label": "x86_64",
        "default_output": DEFAULT_OUTPUT,
        "ort_libs_dir": ORT_LIBS_DIR,
        "required_ort_files": ("libonnxruntime.so.1.24.1", "libopenvino_intel_gpu_plugin.so"),
    }


def _assert_linux_elf(path: Path, *, arch: str = "x86_64") -> None:
    """Refuse to stage binaries that are not real 64-bit Linux ELF files for ``arch``.

    Staging a text file, a zip, a 32-bit ELF, or a binary built for the wrong
    architecture would silently produce a broken FPK. Fail closed so a release
    can never ship a stale / wrong-arch / non-ELF artifact.
    """
    cfg = arch_config(arch)
    expected_machine = int(cfg["elf_machine"])
    expected_label = str(cfg["elf_label"])

    if not path.is_file():
        raise FileNotFoundError(f"rust binary missing: {path}")
    data = path.read_bytes()
    if len(data) < 20:
        raise ValueError(
            f"{path.name} is only {len(data)} bytes; too small to be a valid ELF binary"
        )
    if data[0:4] != b"\x7fELF":
        raise ValueError(
            f"{path.name} is not an ELF binary (bad magic {data[0:4]!r}); "
            "refusing to stage a non-ELF artifact"
        )
    ei_class = data[4]
    ei_data = data[5]
    if ei_class != 2:  # ELFCLASS64
        raise ValueError(
            f"{path.name} is not a 64-bit ELF (EI_CLASS={ei_class}); wrong architecture"
        )
    if ei_data != 1:  # ELFDATA2LSB (little-endian)
        raise ValueError(f"{path.name} is not little-endian; unexpected ELF encoding")
    e_machine = struct.unpack_from("<H", data, 18)[0]
    if e_machine != expected_machine:
        raise ValueError(
            f"{path.name} targets e_machine={e_machine}, not {expected_label} ({expected_machine}); "
            f"FPK requires a Linux {expected_label} binary"
        )


def _assert_linux_x86_64_elf(path: Path) -> None:
    """Refuse to stage binaries that are not real x86_64 Linux ELF files."""
    _assert_linux_elf(path, arch="x86_64")


def _resolve_binary(*, used_target: str | None = None) -> Path:
    """Return the exact product binary for the target we just built.

    No silent fallback to another target or the host-native build: shipping a
    binary built for the wrong target produces an invalid FPK. Callers must pass
    the same ``used_target`` returned by the build step.
    """
    if used_target == "x86_64-unknown-linux-gnu":
        candidate = GNU_BINARY_TARGETED
    elif used_target == "aarch64-unknown-linux-gnu":
        candidate = GNU_BINARY_TARGETED_ARM64
    elif used_target == "host":
        candidate = GNU_BINARY_NATIVE
    else:
        raise ValueError(
            f"unknown build target {used_target!r}; refusing to guess a binary"
        )
    if not candidate.is_file():
        raise FileNotFoundError(
            f"cargo did not create the expected binary at {candidate} "
            f"for target {used_target}"
        )
    return candidate


def _ensure_ort_libs(arch: str = "x86_64") -> None:
    """Extract architecture-appropriate ORT shared libraries."""
    cfg = arch_config(arch)
    normalized = str(cfg["arch"])
    ort_dir = Path(cfg["ort_libs_dir"])
    required = tuple(cfg["required_ort_files"])  # type: ignore[arg-type]
    if all((ort_dir / name).is_file() for name in required):
        return
    script = ROOT / "tools" / "_fetch_ort_openvino_libs.py"
    if not script.is_file():
        raise FileNotFoundError(f"missing ORT extract script: {script}")
    cmd = [sys.executable, str(script)]
    if normalized != "x86_64":
        cmd.extend(["--arch", normalized, "--dest", str(ort_dir)])
    subprocess.run(cmd, check=True)
    missing = [name for name in required if not (ort_dir / name).is_file()]
    if missing:
        raise FileNotFoundError(
            f"ORT libs missing after fetch ({normalized}): need {', '.join(missing)} in {ort_dir}"
        )


def _wsl_has_podman() -> bool:
    probe = subprocess.run(
        ["wsl", "bash", "-lc", "command -v podman >/dev/null 2>&1"],
        check=False,
    )
    return probe.returncode == 0


def _build_clean_via_podman_wsl(wsl_root: str, output: Path, *, arch: str = "x86_64") -> Path:
    cfg = arch_config(arch)
    normalized = str(cfg["arch"])
    rust_target = str(cfg["rust_target"])
    output_wsl = _windows_path_as_wsl_path(output)
    output_parent_wsl = str(PurePosixPath(output_wsl).parent)
    session_id = uuid.uuid4().hex[:8]
    build_root = f"/tmp/gallery-rust-build-$$-{session_id}"
    crate_wsl = f"{build_root}/gallery_accel"
    target_cache = "$HOME/.cache/gallery-rust/target"
    image = PODMAN_IMAGE
    # Session ownership cleanup: check stale build trees and only remove ones whose PID is dead.
    clean_stale_cmd = (
        'for stale in /tmp/gallery-rust-build-*; do '
        '[ -d "$stale" ] || continue; '
        'bname="${stale##*/}"; '
        'spid="${bname#gallery-rust-build-}"; '
        'spid="${spid%%-*}"; '
        'if [ -n "$spid" ] && [ "$spid" -ne "$$" ] 2>/dev/null; then '
        'if ! kill -0 "$spid" 2>/dev/null; then rm -rf "$stale" 2>/dev/null || true; fi; '
        'fi; '
        'done'
    )
    if normalized == "arm64":
        podman_extra_env = (
            "-e CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_LINKER=aarch64-linux-gnu-gcc "
            "-e CC_aarch64_unknown_linux_gnu=aarch64-linux-gnu-gcc "
        )
        cargo_cmd = (
            "sh -lc "
            + shlex.quote(
                "set -eu; "
                "rustup target add aarch64-unknown-linux-gnu; "
                "if ! command -v aarch64-linux-gnu-gcc >/dev/null 2>&1; then "
                "apt-get update && apt-get install -y --no-install-recommends gcc-aarch64-linux-gnu libc6-dev-arm64-cross; "
                "fi; "
                f"cargo build --release --locked --target {rust_target}"
            )
        )
    else:
        podman_extra_env = ""
        cargo_cmd = f"cargo build --release --locked --target {rust_target}"
    # DrvFS can preserve a stale Cargo target. Build a temporary WSL copy of
    # the current crate with persistent native target cache, then copy only the verified ELF.
    command = (
        "set -eu; "
        f"{clean_stale_cmd}; "
        f'trap "rm -rf {build_root}" EXIT; '
        f'mkdir -p {shlex.quote(crate_wsl)} "{target_cache}"; '
        f"tar -C {shlex.quote(f'{wsl_root}/rust/gallery_accel')} --exclude=target --exclude=data -cf - . "
        f"| tar -xf - -C {shlex.quote(crate_wsl)}; "
        f"podman image exists {shlex.quote(image)} || podman pull {shlex.quote(image)}; "
        f"podman volume create {shlex.quote(CARGO_HOME_VOLUME)} >/dev/null 2>&1 || true; "
        "podman run --rm "
        f"-v {shlex.quote(f'{crate_wsl}:/src')} "
        f"-v {shlex.quote(f'{CARGO_HOME_VOLUME}:/cargo-home')} "
        f'-v "{target_cache}:/cargo-target" '
        "-w /src "
        f"-e {shlex.quote(CARGO_PATH_ENV)} "
        "-e CARGO_HOME=/cargo-home "
        "-e CARGO_TARGET_DIR=/cargo-target "
        # The router/organize type graph grew past rustc's default 8 MiB main
        # thread stack in the build container (stable SIGSEGV compiling
        # main.rs, rustc suggesting RUST_MIN_STACK=33554432 / 67108864).
        "-e RUST_MIN_STACK=67108864 "
        f"{podman_extra_env}"
        f"{shlex.quote(image)} "
        f"{cargo_cmd}; "
        f"mkdir -p {shlex.quote(output_parent_wsl)}; "
        f'cp "{target_cache}/{rust_target}/release/gallery_accel" {shlex.quote(output_wsl)}'
    )
    subprocess.run(["wsl", "bash", "-lc", command], check=True)
    return output


def _run_via_host_wsl(wsl_root: str, *, arch: str = "x86_64") -> str:
    cfg = arch_config(arch)
    normalized = str(cfg["arch"])
    rust_target = str(cfg["rust_target"])
    if normalized == "arm64":
        command = "\n".join(
            (
                "set -eu",
                f"cd {shlex.quote(wsl_root)}",
                "export PATH=\"/root/.cargo/bin:$PATH\"",
                "export CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_LINKER=aarch64-linux-gnu-gcc",
                "export CC_aarch64_unknown_linux_gnu=aarch64-linux-gnu-gcc",
                f"cargo build --release --locked -p gallery_server --bin gallery_accel --manifest-path rust/gallery_accel/Cargo.toml --target {rust_target}",
            )
        )
        subprocess.run(["wsl", "bash", "-lc", command], check=True)
        return rust_target
    command = "\n".join(
        (
            "set -eu",
            f"cd {shlex.quote(wsl_root)}",
            "export PATH=\"/root/.cargo/bin:$PATH\"",
            "cargo build --release --locked -p gallery_server --bin gallery_accel --manifest-path rust/gallery_accel/Cargo.toml",
        )
    )
    subprocess.run(["wsl", "bash", "-lc", command], check=True)
    return "host"


def _run_cargo_release_build(arch: str = "x86_64") -> str:
    cfg = arch_config(arch)
    normalized = str(cfg["arch"])
    rust_target = str(cfg["rust_target"])
    force_host = os.environ.get("GALLERY_RUST_BUILD_HOST", "").strip().lower() in (
        "1",
        "true",
        "yes",
    )

    if platform.system().lower() == "windows":
        wsl_root = _windows_root_as_wsl_path()
        if force_host:
            # Explicit override only — host WSL may produce high-GLIBC binaries.
            if normalized == "x86_64":
                return _run_via_host_wsl(wsl_root)
            return _run_via_host_wsl(wsl_root, arch=normalized)
        raise RuntimeError(
            "refusing host WSL rust build (high GLIBC risk). "
            "Install podman in WSL, or set GALLERY_RUST_BUILD_HOST=1 to override."
        )

    if not force_host and shutil.which("podman"):
        src = ROOT / "rust" / "gallery_accel"
        image = PODMAN_IMAGE
        if subprocess.run(["podman", "image", "exists", image], check=False).returncode != 0:
            subprocess.run(["podman", "pull", image], check=True)
        podman_cmd = [
            "podman",
            "run",
            "--rm",
            "-v",
            f"{src}:/src",
            "-w",
            "/src",
            "-e",
            CARGO_PATH_ENV,
            "-e",
            "RUST_MIN_STACK=67108864",
        ]
        if normalized == "arm64":
            podman_cmd.extend(
                [
                    "-e",
                    "CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_LINKER=aarch64-linux-gnu-gcc",
                    "-e",
                    "CC_aarch64_unknown_linux_gnu=aarch64-linux-gnu-gcc",
                    image,
                    "sh",
                    "-lc",
                    (
                        "set -eu; "
                        "rustup target add aarch64-unknown-linux-gnu; "
                        "if ! command -v aarch64-linux-gnu-gcc >/dev/null 2>&1; then "
                        "apt-get update && apt-get install -y --no-install-recommends gcc-aarch64-linux-gnu libc6-dev-arm64-cross; "
                        "fi; "
                        f"cargo build --release --locked --target {rust_target}"
                    ),
                ]
            )
        else:
            podman_cmd.extend(
                [
                    image,
                    "cargo",
                    "build",
                    "--release",
                    "--locked",
                    "--target",
                    rust_target,
                ]
            )
        subprocess.run(podman_cmd, check=True)
        return rust_target

    if force_host:
        cargo = os.environ.get("CARGO") or shutil.which("cargo") or "cargo"
        cmd = [cargo, "build", "--release", "--locked", "-p", "gallery_server", "--bin", "gallery_accel", "--manifest-path", MANIFEST_RELATIVE]
        if normalized == "arm64":
            cmd.extend(["--target", rust_target])
        subprocess.run(cmd, check=True, cwd=ROOT)
        return rust_target if normalized == "arm64" else "host"

    raise RuntimeError(
        "refusing host cargo build for product binary (use bookworm podman). "
        "Set GALLERY_RUST_BUILD_HOST=1 only for local non-FPK experiments."
    )


def _stage_ort_libs(output: Path, *, arch: str = "x86_64") -> None:
    """Copy Microsoft ORT shared libs next to the staged binary. Fail if missing."""
    ort_dir = Path(arch_config(arch)["ort_libs_dir"])
    if not ort_dir.is_dir():
        raise FileNotFoundError(f"no ORT libs dir at {ort_dir}")
    staged = 0
    for lib in sorted(ort_dir.iterdir()):
        if not lib.name.startswith("libonnxruntime"):
            continue
        # Copy files and preserve symlink structure when possible.
        dest = output.parent / lib.name
        if dest.exists() or dest.is_symlink():
            dest.unlink()
        if lib.is_symlink():
            # Resolve and copy real file + recreate simple name links.
            target = os.readlink(lib)
            try:
                dest.symlink_to(target)
            except OSError:
                shutil.copy2(lib.resolve(), dest)
        elif lib.is_file():
            shutil.copy2(lib, dest)
        staged += 1
        print(f"staged ORT lib: {dest}")
    if staged == 0:
        raise FileNotFoundError(f"no libonnxruntime* files found under {ort_dir}")


def build_rust_accel(output: Path | None = None, *, arch: str = "x86_64") -> Path:
    normalized = normalize_arch(arch)
    cfg = arch_config(normalized)
    output = output or Path(cfg["default_output"])
    if not MANIFEST.is_file():
        raise FileNotFoundError(f"missing Rust accel manifest: {MANIFEST}")

    if normalized == "x86_64":
        _ensure_ort_libs()
    else:
        _ensure_ort_libs(arch=normalized)
    staged_output: Path | None = None
    try:
        if (
            platform.system().lower() == "windows"
            and os.environ.get("GALLERY_RUST_BUILD_HOST", "").strip().lower()
            not in ("1", "true", "yes")
            and _wsl_has_podman()
        ):
            # Stage to a temporary sibling file so ELF validation runs before
            # replacing any previously verified output artifact.
            staged_output = output.parent / f".{output.name}.staging-{os.getpid()}-{uuid.uuid4().hex[:8]}"
            if normalized == "x86_64":
                binary = _build_clean_via_podman_wsl(_windows_root_as_wsl_path(), staged_output)
            else:
                binary = _build_clean_via_podman_wsl(
                    _windows_root_as_wsl_path(), staged_output, arch=normalized
                )
            build_target = f"{cfg['rust_target']} (clean WSL)"
        else:
            if normalized == "x86_64":
                used_target = _run_cargo_release_build()
            else:
                used_target = _run_cargo_release_build(arch=normalized)
            binary = _resolve_binary(used_target=used_target)
            build_target = used_target
        # Fail closed before copying/staging anything that is not the exact, valid
        # Linux ELF we intended to build for the target architecture.
        if normalized == "x86_64":
            _assert_linux_x86_64_elf(binary)
        else:
            _assert_linux_elf(binary, arch=normalized)

        if binary != output:
            output.parent.mkdir(parents=True, exist_ok=True)
            if staged_output is not None and binary == staged_output:
                os.replace(binary, output)
            else:
                shutil.copy2(binary, output)
        output.chmod(output.stat().st_mode | stat.S_IXUSR | stat.S_IXGRP | stat.S_IXOTH)
        if normalized == "x86_64":
            _stage_ort_libs(output)
        else:
            _stage_ort_libs(output, arch=normalized)
        print(f"built artifact: {binary} (target={build_target}) -> {output}")
        return output
    finally:
        if staged_output is not None and staged_output.exists():
            staged_output.unlink()


def main() -> int:
    parser = argparse.ArgumentParser(
        description="Build Linux gallery-accel for fnOS FPK (gnu + Microsoft ORT for CCIP)."
    )
    parser.add_argument(
        "--arch",
        default="x86_64",
        choices=("x86_64", "arm64", "amd64", "aarch64"),
        help="Target Linux architecture (default: x86_64)",
    )
    parser.add_argument("--output", default=None)
    args = parser.parse_args()

    arch = normalize_arch(args.arch)
    target_output = Path(args.output) if args.output else Path(arch_config(arch)["default_output"])
    output = build_rust_accel(target_output, arch=arch)
    print(f"wrote Rust accel binary ({arch}): {output}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
