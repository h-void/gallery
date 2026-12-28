from __future__ import annotations

import argparse
import io
import json
import os
import re
import shutil
import stat
import subprocess
import tarfile
from pathlib import Path


ROOT = Path(__file__).resolve().parents[1]
SKELETON = ROOT / "fnpack"
DEFAULT_OUTPUT = ROOT / "output" / "fnpack"
PACKAGE_METADATA_FILE = SKELETON / "package.json"
RUST_ACCEL_BINARY = ROOT / "output" / "rust" / "gallery-accel"
SEVEN_Z_BINARY = ROOT / "output" / "rust" / "7zz"
ORT_LIBS_DIR = ROOT / "output" / "rust" / "ort-libs"
RUST_ACCEL_BINARY_ARM64 = ROOT / "output" / "rust" / "arm64" / "gallery-accel"
SEVEN_Z_BINARY_ARM64 = ROOT / "output" / "rust" / "arm64" / "7zz"
ORT_LIBS_DIR_ARM64 = ROOT / "output" / "rust" / "arm64" / "ort-libs"
SUPPORTED_ARCHES = ("x86_64", "arm64")
VALID_WIZARD_ITEM_TYPES = frozenset(
    ("text", "password", "radio", "checkbox", "select", "switch", "tips")
)
ORT_SHIP_AS = {
    # real source name in ort-libs -> dest name(s) in package bin/
    # One copy under SONAME; cmd/main sets ORT_DYLIB_PATH to this file.
    "libonnxruntime.so.1.24.1": ("libonnxruntime.so.1",),
    "libonnxruntime_providers_openvino.so": ("libonnxruntime_providers_openvino.so",),
    "libonnxruntime_providers_shared.so": ("libonnxruntime_providers_shared.so",),
    "libopenvino.so.2025.4.1": ("libopenvino.so.2541",),
    "libopenvino_c.so.2025.4.1": ("libopenvino_c.so.2541",),
    "libopenvino_onnx_frontend.so.2025.4.1": ("libopenvino_onnx_frontend.so.2541",),
    "libopenvino_intel_gpu_plugin.so": ("libopenvino_intel_gpu_plugin.so",),
    "libopenvino_auto_plugin.so": ("libopenvino_auto_plugin.so",),
    "libopenvino_hetero_plugin.so": ("libopenvino_hetero_plugin.so",),
    "libtbb.so.12": ("libtbb.so.12",),
    "libtbbmalloc.so": ("libtbbmalloc.so",),
}
ORT_SHIP_AS_ARM64 = {
    # Official Microsoft ONNX Runtime linux-aarch64 CPU shared libraries.
    "libonnxruntime.so.1.24.1": ("libonnxruntime.so.1",),
    "libonnxruntime_providers_shared.so": ("libonnxruntime_providers_shared.so",),
}
PACKAGE_ROOT_FILES = (
    "package.json",
    "config/privilege",
    "config/resource",
    "ICON.PNG",
    "ICON_256.PNG",
    "cmd/main",
    "app/ui/images/icon_64.png",
    "app/ui/images/icon_256.png",
)
FNPACK_BINARY_ENV = "FNPACK_BINARY"

# Scratch for `fnpack build` lives in output/fnpack/tmp on D:.

# A real fnOS FPK is a gzip stream produced by official `fnpack build`.
# A zip renamed to `.fpk` (or any other payload) is rejected by fnOS and must
# never be staged or published. `MIN_FNPACK_SIZE` rejects trivial/truncated
# payloads that only carry the magic bytes.
GZIP_MAGIC = b"\x1f\x8b"
ZIP_MAGIC = b"PK"
MIN_FNPACK_SIZE = 64
REQUIRED_FPK_FILES = frozenset(("manifest", "cmd/main", "app.tgz"))
REQUIRED_ORT_APP_FILES = frozenset(
    f"bin/{dest_name}"
    for dest_names in ORT_SHIP_AS.values()
    for dest_name in dest_names
)
REQUIRED_APP_FILES = (
    frozenset(("bin/gallery-accel", "bin/7zz", "ui/config")) | REQUIRED_ORT_APP_FILES
)
PACKAGE_COPY_IGNORE_PATTERNS = (
    "__pycache__",
    "*.pyc",
    "*.pyo",
    "*.db",
    "*.db-wal",
    "*.db-shm",
    "*.log",
    "*.tmp",
    "*.bak",
    ".gitignore",
    ".DS_Store",
    "Thumbs.db",
    ".credentials",
    "node_modules",
    ".pytest_cache",
    ".mypy_cache",
    ".ruff_cache",
    ".playwright-cli",
)
FORBIDDEN_FPK_BASENAMES = frozenset(
    (".gitignore", ".DS_Store", "Thumbs.db", ".credentials")
)
FORBIDDEN_FPK_DIR_SEGMENTS = frozenset(
    (
        "__pycache__",
        ".pytest_cache",
        ".mypy_cache",
        ".ruff_cache",
        ".playwright-cli",
        "node_modules",
    )
)
FORBIDDEN_FPK_SUFFIXES = (
    ".db",
    ".db-wal",
    ".db-shm",
    ".log",
    ".bak",
    ".tmp",
    ".pyc",
    ".pyo",
)


def _is_forbidden_packaged_entry(member_name: str) -> bool:
    normalized = member_name.replace("\\", "/")
    while normalized.startswith("./"):
        normalized = normalized[2:]
    normalized = normalized.lstrip("/")
    if not normalized:
        return False
    parts = [part for part in normalized.split("/") if part]
    if not parts:
        return False
    if any(part in FORBIDDEN_FPK_DIR_SEGMENTS for part in parts):
        return True
    basename = parts[-1]
    if basename in FORBIDDEN_FPK_BASENAMES:
        return True
    lowered = basename.lower()
    return any(lowered.endswith(suffix) for suffix in FORBIDDEN_FPK_SUFFIXES)


def _copy_tree(source: Path, target: Path) -> None:
    ignore = shutil.ignore_patterns(*PACKAGE_COPY_IGNORE_PATTERNS)
    shutil.copytree(source, target, ignore=ignore, dirs_exist_ok=True)


def normalize_arch(arch: str) -> str:
    cleaned = (arch or "").strip().lower()
    if cleaned in ("x86_64", "amd64", "x64"):
        return "x86_64"
    if cleaned in ("arm64", "aarch64"):
        return "arm64"
    raise ValueError(f"unsupported FPK architecture: {arch!r} (expected x86_64 or arm64)")


def ort_ship_map_for_arch(arch: str = "x86_64") -> dict[str, tuple[str, ...]]:
    normalized = normalize_arch(arch)
    if normalized == "arm64":
        return ORT_SHIP_AS_ARM64
    return ORT_SHIP_AS


def required_app_files_for_arch(arch: str = "x86_64") -> frozenset[str]:
    normalized = normalize_arch(arch)
    if normalized == "x86_64":
        return REQUIRED_APP_FILES
    ort_files = frozenset(
        f"bin/{dest_name}"
        for dest_names in ort_ship_map_for_arch(normalized).values()
        for dest_name in dest_names
    )
    return frozenset(("bin/gallery-accel", "bin/7zz", "ui/config")) | ort_files


def artifact_inputs_for_arch(arch: str = "x86_64") -> tuple[Path, Path, Path]:
    normalized = normalize_arch(arch)
    if normalized == "arm64":
        return RUST_ACCEL_BINARY_ARM64, SEVEN_Z_BINARY_ARM64, ORT_LIBS_DIR_ARM64
    return RUST_ACCEL_BINARY, SEVEN_Z_BINARY, ORT_LIBS_DIR


def _copy_rust_accel(staging_dir: Path, *, arch: str = "x86_64") -> None:
    normalized = normalize_arch(arch)
    rust_binary, seven_z, ort_dir = artifact_inputs_for_arch(normalized)
    if not rust_binary.is_file():
        arch_hint = "" if normalized == "x86_64" else f" --arch {normalized}"
        raise FileNotFoundError(
            f"missing Rust accel binary ({normalized}): {rust_binary}. "
            f"Run `python tools/build_rust_accel.py{arch_hint}` before building the FPK."
        )

    bin_dir = staging_dir / "app" / "bin"
    bin_dir.mkdir(parents=True, exist_ok=True)
    target = bin_dir / "gallery-accel"
    shutil.copy2(rust_binary, target)
    target.chmod(target.stat().st_mode | stat.S_IXUSR | stat.S_IXGRP | stat.S_IXOTH)

    # Stage 7zz standalone binary
    if not seven_z.is_file():
        try:
            try:
                from tools._fetch_7z_binary import fetch_linux_7zz
            except ImportError:
                from _fetch_7z_binary import fetch_linux_7zz
            seven_z = fetch_linux_7zz(seven_z.parent, arch=normalized)
        except Exception as e:
            print(f"fnpack notice: failed to auto-fetch 7zz ({normalized}) ({e})")
    if seven_z.is_file():
        target_7z = bin_dir / "7zz"
        shutil.copy2(seven_z, target_7z)
        target_7z.chmod(target_7z.stat().st_mode | stat.S_IXUSR | stat.S_IXGRP | stat.S_IXOTH)
        print(f"fnpack staged 7-Zip ({normalized}): {target_7z.name} ({target_7z.stat().st_size} bytes)")

    # Architecture-appropriate ORT libs (x86_64: OpenVINO GPU + ORT; arm64: official aarch64 CPU ORT).
    if not ort_dir.is_dir():
        ort_dir = rust_binary.parent
    if not ort_dir.is_dir():
        raise FileNotFoundError(f"missing ORT libs directory for FPK ({normalized}): {ort_dir}")
    # Windows fnpack.exe cannot open Linux symlinks on DrvFS. Ship one real
    # file per unique payload under the loader SONAME (+ one ORT_DYLIB name).
    # Prefer SONAME names so the dynamic linker resolves plugins correctly.
    ship_as = ort_ship_map_for_arch(normalized)
    missing = []
    for src_name, dest_names in ship_as.items():
        src = ort_dir / src_name
        if not src.is_file():
            # resolve through symlink aliases
            try:
                src = (ort_dir / src_name).resolve(strict=True)
            except OSError:
                missing.append(src_name)
                continue
        if not src.is_file():
            missing.append(src_name)
            continue
        for dest_name in dest_names:
            dest = bin_dir / dest_name
            if dest.exists() or dest.is_symlink():
                try:
                    dest.unlink()
                except OSError:
                    pass
            shutil.copy2(src, dest)
            print(f"fnpack staged ORT lib ({normalized}): {dest.name} ({dest.stat().st_size})")
    # Required core libs: fail closed if any listed provider/runtime lib is absent.
    required = set(ship_as.keys())
    hard_missing = sorted(required.intersection(missing))
    if hard_missing:
        raise FileNotFoundError(
            f"FPK ({normalized}) missing required ORT libs: " + ", ".join(hard_missing)
        )


def _bool_manifest(value: bool) -> str:
    return "true" if value else "false"


def version_icon_token(version: str) -> str:
    """Cache-busting token derived from the package version.

    ``1.0.143`` -> ``v1_0_143``. Bumping ``fnpack/package.json`` version
    automatically refreshes the fnOS desktop icon filename so stale icon
    caches are bypassed without hand-editing the icon field.
    """
    return "v" + version.replace(".", "_")


def _normalize_ui_icon(metadata: dict) -> None:
    """Ensure ``ui.icon`` carries the token for the current version.

    - If the icon already contains the token for the current version, leave it.
    - Else if it contains a stale ``v\\d+_\\d+_\\d+`` token, replace it.
    - Else insert ``-{token}`` before the ``{0}`` size placeholder.

    The icon filename thus tracks the version single-source instead of a
    hand-maintained literal.
    """
    icon = metadata.get("ui", {}).get("icon", "")
    if "{0}" not in icon:
        return
    token = version_icon_token(metadata["version"])
    if token in icon:
        return
    new_icon = re.sub(r"v\d+(?:_\d+)+", token, icon)
    if new_icon != icon:
        metadata["ui"]["icon"] = new_icon
        return
    metadata["ui"]["icon"] = icon.replace("_{0}", f"-{token}_{{0}}")


def load_package_metadata(
    path: Path = PACKAGE_METADATA_FILE,
    *,
    arch: str | None = None,
) -> dict:
    metadata = json.loads(path.read_text(encoding="utf-8"))
    required = {
        "appname",
        "version",
        "display_name",
        "desc",
        "arch",
        "platform",
        "source",
        "maintainer",
        "desktop_uidir",
        "desktop_applaunchname",
        "service_port",
        "checkport",
        "disable_authorization_path",
        "ctl_stop",
        "runtime_dependency",
        "ui",
    }
    missing = sorted(required.difference(metadata))
    if missing:
        raise KeyError("missing fnpack package metadata: " + ", ".join(missing))

    metadata["service_port"] = int(metadata["service_port"])
    for key in ("checkport", "disable_authorization_path", "ctl_stop"):
        metadata[key] = bool(metadata[key])
    if arch is not None:
        metadata["arch"] = normalize_arch(arch)
    else:
        metadata["arch"] = normalize_arch(str(metadata["arch"]))
    _normalize_ui_icon(metadata)
    return metadata


def render_manifest(metadata: dict) -> str:
    fields = [
        ("appname", metadata["appname"]),
        ("version", metadata["version"]),
        ("display_name", metadata["display_name"]),
        ("desc", metadata["desc"]),
        ("arch", metadata["arch"]),
        ("platform", metadata["platform"]),
        ("source", metadata["source"]),
        ("maintainer", metadata["maintainer"]),
    ]
    if metadata.get("maintainer_url"):
        fields.append(("maintainer_url", metadata["maintainer_url"]))
    if metadata.get("distributor"):
        fields.append(("distributor", metadata["distributor"]))
    if metadata.get("distributor_url"):
        fields.append(("distributor_url", metadata["distributor_url"]))
    fields.extend([
        ("desktop_uidir", metadata["desktop_uidir"]),
        ("desktop_applaunchname", metadata["desktop_applaunchname"]),
        ("service_port", metadata["service_port"]),
        ("checkport", _bool_manifest(metadata["checkport"])),
        ("disable_authorization_path", _bool_manifest(metadata["disable_authorization_path"])),
        ("ctl_stop", _bool_manifest(metadata["ctl_stop"])),
        ("install_dep_apps", metadata["runtime_dependency"]),
    ])
    return "".join(f"{key}={value}\n" for key, value in fields)


def render_ui_config(metadata: dict) -> str:
    ui = metadata["ui"]
    config = {
        ".url": {
            metadata["desktop_applaunchname"]: {
                "title": ui["title"],
                "icon": ui["icon"],
                "type": "url",
                "protocol": ui["protocol"],
                "port": str(metadata["service_port"]),
                "url": ui["url"],
                "allUsers": bool(ui["allUsers"]),
            }
        }
    }
    return json.dumps(config, indent=2) + "\n"


def render_cmd_main(metadata: dict, template_path: Path | None = None) -> str:
    template = (template_path or SKELETON / "cmd" / "main").read_text(encoding="utf-8")
    rendered = (
        template.replace("__FNPACK_RUNTIME_DEPENDENCY__", metadata["runtime_dependency"])
        .replace("__FNPACK_SERVICE_PORT__", str(metadata["service_port"]))
    )
    if "__FNPACK_" in rendered:
        raise ValueError("unresolved fnpack command template placeholder")
    return rendered


def normalized_artifact_name(metadata: dict) -> str:
    return f"{metadata['appname']}_{metadata['version']}_{metadata['arch']}.fpk"


def validate_skeleton() -> None:
    missing = [
        relative
        for relative in PACKAGE_ROOT_FILES
        if not (SKELETON / relative).exists()
    ]
    if missing:
        raise FileNotFoundError("missing fnpack files: " + ", ".join(missing))


def verify_index_cache_busting(metadata: dict) -> None:
    """Build-time guard: every ``?v=`` in index.html must equal the package
    version, so a build can never ship mismatched cache-busting params after a
    version bump."""
    index_html = ROOT / "app" / "static" / "index.html"
    source = index_html.read_text(encoding="utf-8")
    # Version-shaped values only: prose in comments may legitimately mention
    # "?v=" without carrying a cache-busting parameter.
    versions = sorted(set(re.findall(r'\?v=(\d+\.\d+\.\d+)', source)))
    expected = metadata["version"]
    stale = [value for value in versions if value != expected]
    if stale or not versions:
        raise ValueError(
            f"index.html cache-busting ?v= mismatch: expected {expected}, found {versions}"
        )


def render_generated_files(staging_dir: Path, metadata: dict) -> None:
    (staging_dir / "manifest").write_text(render_manifest(metadata), encoding="utf-8", newline="\n")
    ui_config = staging_dir / "app" / metadata["desktop_uidir"] / "config"
    ui_config.parent.mkdir(parents=True, exist_ok=True)
    ui_config.write_text(render_ui_config(metadata), encoding="utf-8", newline="\n")
    cmd_main = staging_dir / "cmd" / "main"
    cmd_main.write_text(render_cmd_main(metadata), encoding="utf-8", newline="\n")


def stage_versioned_ui_icons(staging_dir: Path, metadata: dict) -> None:
    icon_template = metadata.get("ui", {}).get("icon", "")
    if "{0}" not in icon_template:
        return

    ui_dir = staging_dir / "app" / metadata["desktop_uidir"]
    source_dir = ui_dir / "images"
    for size in ("64", "256"):
        source = source_dir / f"icon_{size}.png"
        target = ui_dir / icon_template.replace("{0}", size)
        if target == source:
            continue
        target.parent.mkdir(parents=True, exist_ok=True)
        shutil.copy2(source, target)


def validate_wizard_payload(data: object, source_name: str = "wizard") -> None:
    """Validate fnOS wizard JSON conforms to the official step/item schema."""
    if not isinstance(data, list) or not data:
        raise ValueError(f"{source_name}: wizard JSON must be a non-empty list of steps")
    seen_fields: set[str] = set()
    for step_idx, step in enumerate(data):
        if not isinstance(step, dict):
            raise ValueError(f"{source_name}: step[{step_idx}] must be an object")
        title = step.get("stepTitle")
        if not isinstance(title, str) or not title.strip():
            raise ValueError(f"{source_name}: step[{step_idx}] missing non-empty stepTitle")
        items = step.get("items")
        if not isinstance(items, list) or not items:
            raise ValueError(f"{source_name}: step[{step_idx}] missing non-empty items list")
        for item_idx, item in enumerate(items):
            if not isinstance(item, dict):
                raise ValueError(f"{source_name}: step[{step_idx}].items[{item_idx}] must be an object")
            item_type = item.get("type")
            if item_type not in VALID_WIZARD_ITEM_TYPES:
                raise ValueError(
                    f"{source_name}: step[{step_idx}].items[{item_idx}] unsupported type {item_type!r}"
                )
            if item_type == "tips":
                help_text = item.get("helpText")
                if not isinstance(help_text, str) or not help_text.strip():
                    raise ValueError(
                        f"{source_name}: step[{step_idx}].items[{item_idx}] tips item missing helpText"
                    )
                continue
            field = item.get("field")
            if not isinstance(field, str) or not field.strip():
                raise ValueError(
                    f"{source_name}: step[{step_idx}].items[{item_idx}] missing field name"
                )
            if field.startswith("TRIM_"):
                raise ValueError(
                    f"{source_name}: field {field!r} must not use reserved TRIM_ prefix"
                )
            if field in seen_fields:
                raise ValueError(f"{source_name}: duplicate wizard field {field!r}")
            seen_fields.add(field)
            label = item.get("label")
            if not isinstance(label, str) or not label.strip():
                raise ValueError(f"{source_name}: field {field!r} missing non-empty label")
            if "initValue" in item:
                init_val = item["initValue"]
                if not isinstance(init_val, str):
                    raise ValueError(
                        f"{source_name}: field {field!r} initValue must be a string (fnpack rejects non-string initValue)"
                    )
                if item_type == "switch" and init_val not in ("true", "false"):
                    raise ValueError(
                        f"{source_name}: switch field {field!r} initValue must be 'true' or 'false'"
                    )
            if item_type in ("select", "radio"):
                options = item.get("options")
                if not isinstance(options, list) or not options:
                    raise ValueError(f"{source_name}: field {field!r} missing options list")
                for opt in options:
                    if not isinstance(opt, dict) or not isinstance(opt.get("label"), str) or "value" not in opt:
                        raise ValueError(f"{source_name}: field {field!r} has invalid option entry")


def stage_wizards(staging_dir: Path, skeleton_dir: Path | None = None) -> list[Path]:
    """Stage and JSON-validate fnpack/wizard/* into staging_dir/wizard/."""
    wizard_dest = staging_dir / "wizard"
    wizard_dest.mkdir(parents=True, exist_ok=True)
    wizard_src = (skeleton_dir or SKELETON) / "wizard"
    staged: list[Path] = []
    if not wizard_src.is_dir():
        return staged
    for src_file in sorted(wizard_src.iterdir()):
        if not src_file.is_file():
            continue
        if _is_forbidden_packaged_entry(f"wizard/{src_file.name}"):
            continue
        raw_text = src_file.read_text(encoding="utf-8")
        try:
            parsed = json.loads(raw_text)
        except json.JSONDecodeError as exc:
            raise ValueError(f"invalid wizard JSON in {src_file.name}: {exc}") from exc
        validate_wizard_payload(parsed, source_name=f"wizard/{src_file.name}")
        dest_file = wizard_dest / src_file.name
        dest_file.write_text(raw_text.replace("\r\n", "\n"), encoding="utf-8", newline="\n")
        staged.append(dest_file)
    return staged


def stage_package(
    staging_dir: Path,
    metadata: dict | None = None,
    *,
    arch: str | None = None,
) -> Path:
    if metadata is None:
        metadata = load_package_metadata(arch=arch)
    elif arch is not None:
        metadata = {**metadata, "arch": normalize_arch(arch)}
    effective_arch = normalize_arch(str(metadata.get("arch", "x86_64")))
    validate_skeleton()
    verify_index_cache_busting(metadata)
    if staging_dir.exists():
        shutil.rmtree(staging_dir)

    _copy_tree(SKELETON, staging_dir)
    render_generated_files(staging_dir, metadata)
    stage_versioned_ui_icons(staging_dir, metadata)
    stage_wizards(staging_dir, SKELETON)
    # Pure-Rust FPK: stage only the static UI assets, not the whole Python
    # `app/` tree, its requirements, or the legacy runtime tools.
    _copy_tree(ROOT / "app" / "static", staging_dir / "app" / "app" / "static")
    shutil.copy2(ROOT / "LICENSE", staging_dir / "app" / "licenses" / "GPL-3.0.txt")
    _copy_rust_accel(staging_dir, arch=effective_arch)
    return staging_dir


def find_fnpack(explicit_binary: str | None = None) -> str:
    candidate = explicit_binary or os.environ.get(FNPACK_BINARY_ENV) or "fnpack"
    resolved = shutil.which(candidate)
    if resolved:
        return resolved
    path = Path(candidate)
    # A directory named like the CLI (e.g. the repo's fnpack/ source dir)
    # must never resolve as the executable.
    if path.is_file():
        return str(path.resolve())
    bundled = DEFAULT_OUTPUT / "fnpack-1.2.3-windows-amd64.exe"
    if bundled.is_file():
        return str(bundled.resolve())
    raise FileNotFoundError(
        "fnpack CLI was not found. Install/download the official fnpack binary "
        f"or set {FNPACK_BINARY_ENV} to its path. Refusing to create a fake .fpk."
    )


def validate_fnpack_artifact(artifact: Path, metadata: dict) -> None:
    """Fail closed on an invalid FPK artifact.

    Shared by ``build_with_fnpack`` and ``build_release`` so both code paths
    enforce the same rules: correct normalized name, non-trivial size, valid
    gzip/tar structure, required command metadata, and the Rust binary.
    """
    if not artifact.is_file():
        raise FileNotFoundError(f"expected artifact missing: {artifact}")

    expected_name = normalized_artifact_name(metadata)
    if artifact.name != expected_name:
        raise ValueError(
            f"artifact name {artifact.name!r} != normalized name {expected_name!r}"
        )

    size = artifact.stat().st_size
    if size < MIN_FNPACK_SIZE:
        raise ValueError(
            f"{artifact.name} is only {size} bytes; too small to be a valid FPK "
            f"(minimum {MIN_FNPACK_SIZE})"
        )

    with artifact.open("rb") as source:
        head = source.read(2)
    if head == ZIP_MAGIC:
        raise ValueError(
            f"{artifact.name} begins with ZIP magic bytes; fnOS rejects zip-renamed "
            "FPKs. A real fnpack build was not produced."
        )
    if head != GZIP_MAGIC:
        raise ValueError(
            f"{artifact.name} does not begin with gzip magic bytes (1f8b); "
            "unexpected FPK payload."
        )

    app_payload = None
    outer_files = {}
    try:
        with artifact.open("rb") as source, tarfile.open(
            fileobj=source, mode="r|gz"
        ) as archive:
            for member in archive:
                outer_files[member.name] = member
                if member.name == "app.tgz":
                    if not member.isfile():
                        raise ValueError("FPK app.tgz is not a regular file")
                    app_file = archive.extractfile(member)
                    if app_file is None:
                        raise ValueError("FPK app.tgz cannot be read")
                    app_payload = app_file.read()
    except ValueError:
        raise
    except (OSError, tarfile.TarError) as exc:
        raise ValueError(f"{artifact.name} has an invalid gzip/tar payload: {exc}") from exc

    missing = sorted(REQUIRED_FPK_FILES.difference(outer_files))
    if missing:
        raise ValueError(f"{artifact.name} is missing required files: {', '.join(missing)}")
    non_files = sorted(name for name in REQUIRED_FPK_FILES if not outer_files[name].isfile())
    if non_files:
        raise ValueError(f"{artifact.name} has non-file required entries: {', '.join(non_files)}")
    empty_files = sorted(name for name in REQUIRED_FPK_FILES if outer_files[name].size <= 0)
    if empty_files:
        raise ValueError(f"{artifact.name} has empty required files: {', '.join(empty_files)}")

    try:
        inner_files = {}
        with tarfile.open(fileobj=io.BytesIO(app_payload), mode="r|gz") as archive:
            for member in archive:
                inner_files[member.name] = member
    except (OSError, tarfile.TarError) as exc:
        raise ValueError(f"{artifact.name} has an invalid app.tgz payload: {exc}") from exc

    required_app_files = required_app_files_for_arch(str(metadata.get("arch", "x86_64")))
    missing = sorted(required_app_files.difference(inner_files))
    if missing:
        raise ValueError(f"{artifact.name} app.tgz is missing required files: {', '.join(missing)}")
    non_files = sorted(name for name in required_app_files if not inner_files[name].isfile())
    if non_files:
        raise ValueError(
            f"{artifact.name} app.tgz has non-file required entries: {', '.join(non_files)}"
        )
    empty_files = sorted(name for name in required_app_files if inner_files[name].size <= 0)
    if empty_files:
        raise ValueError(
            f"{artifact.name} app.tgz has empty required files: {', '.join(empty_files)}"
        )

    forbidden_outer = sorted(
        name for name in outer_files if _is_forbidden_packaged_entry(name)
    )
    if forbidden_outer:
        raise ValueError(
            f"{artifact.name} contains forbidden entries: {', '.join(forbidden_outer)}"
        )
    forbidden_inner = sorted(
        name for name in inner_files if _is_forbidden_packaged_entry(name)
    )
    if forbidden_inner:
        raise ValueError(
            f"{artifact.name} app.tgz contains forbidden entries: {', '.join(forbidden_inner)}"
        )


def fnpack_temp_dir(output_dir: Path) -> Path:
    """Pick the scratch directory for `fnpack build` directly on D: workspace."""
    if "FNPACK_TEMP" in os.environ:
        scratch = Path(os.environ["FNPACK_TEMP"]).resolve()
    else:
        scratch = (output_dir / "tmp").resolve()
    scratch.mkdir(parents=True, exist_ok=True)
    return scratch


def build_with_fnpack(staging_dir: Path, output_dir: Path, fnpack_binary: str, metadata: dict) -> Path:
    output_dir.mkdir(parents=True, exist_ok=True)
    artifact = staging_dir / f"{metadata['appname']}.fpk"
    if artifact.exists():
        artifact.unlink()

    # Must use official `fnpack build`; a zip renamed to .fpk is rejected by fnOS.
    build_env = os.environ.copy()
    temp_dir = fnpack_temp_dir(output_dir)
    build_env["TEMP"] = str(temp_dir)
    build_env["TMP"] = str(temp_dir)
    subprocess.run(
        [fnpack_binary, "build"],
        check=True,
        cwd=staging_dir,
        env=build_env,
    )

    if not artifact.exists():
        raise FileNotFoundError(f"fnpack did not create expected artifact: {artifact}")

    final_artifact = output_dir / normalized_artifact_name(metadata)
    if final_artifact.exists():
        final_artifact.unlink()
    shutil.move(str(artifact), final_artifact)
    legacy_artifact = output_dir / artifact.name
    if legacy_artifact.exists() and legacy_artifact != final_artifact:
        legacy_artifact.unlink()

    # Reject stale / wrong / zip-renamed artifacts before reporting success —
    # do not stage or publish an invalid FPK. The name check runs against the
    # final normalized artifact, not the {appname}.fpk produced by `fnpack build`.
    try:
        validate_fnpack_artifact(final_artifact, metadata)
    except Exception:
        final_artifact.unlink(missing_ok=True)
        raise
    return final_artifact


def main() -> int:
    parser = argparse.ArgumentParser(description="Build the native fnOS FPK package.")
    parser.add_argument("--output-dir", default=str(DEFAULT_OUTPUT))
    parser.add_argument("--staging-dir", default=None)
    parser.add_argument(
        "--arch",
        default=None,
        choices=("x86_64", "arm64", "amd64", "aarch64"),
        help="Target FPK architecture (default: package.json arch / x86_64).",
    )
    parser.add_argument("--fnpack", default=None, help="Path to the official fnpack CLI.")
    args = parser.parse_args()

    metadata = load_package_metadata(arch=args.arch)
    effective_arch = metadata["arch"]
    default_staging = (
        DEFAULT_OUTPUT / "stage"
        if effective_arch == "x86_64"
        else DEFAULT_OUTPUT / f"stage-{effective_arch}"
    )
    staging_dir = stage_package(
        Path(args.staging_dir) if args.staging_dir else default_staging,
        metadata,
    )
    fnpack_binary = find_fnpack(args.fnpack)
    artifact = build_with_fnpack(staging_dir, Path(args.output_dir), fnpack_binary, metadata)
    print(f"wrote fnpack .fpk: {artifact}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
