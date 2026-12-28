"""Stage the small, pure-Rust source tree published to GitHub."""

from __future__ import annotations

import argparse
import shutil
import subprocess
from pathlib import Path
from typing import Iterable


ROOT = Path(__file__).resolve().parents[1]
ROOT_FILES = frozenset(
    (
        ".dockerignore",
        ".env",
        ".gitattributes",
        ".gitignore",
        "Dockerfile",
        "Dockerfile.cuda",
        "docker-entrypoint.sh",
        "LICENSE",
        "README.md",
        "README.en.md",
        "docker-compose.yml",
        "docker-compose.gpu.yml",
        "docker-compose.cuda.yml",
        "docker-compose.launcher.yml",
        "gallery.yml",
        "start.cmd",
        "start.sh",
    )
)
TOOL_FILES = frozenset(
    (
        "tools/__init__.py",
        "tools/_fetch_7z_binary.py",
        "tools/_fetch_ort_openvino_libs.py",
        "tools/build_fnpack.py",
        "tools/build_release.py",
        "tools/build_rust_accel.py",
        "tools/build_public_release.py",
        "tools/start_gallery.py",
    )
)
REQUIRED_FILES = frozenset(
    (
        ".env",
        ".gitattributes",
        "Dockerfile",
        "Dockerfile.cuda",
        "docker-entrypoint.sh",
        "README.md",
        "docker-compose.yml",
        "docker-compose.gpu.yml",
        "docker-compose.cuda.yml",
        "docker-compose.launcher.yml",
        "gallery.yml",
        "start.cmd",
        "start.sh",
        "tools/start_gallery.py",
        "rust/gallery_accel/Cargo.toml",
        "rust/gallery_accel/Cargo.lock",
        "rust/gallery_accel/crates/gallery-core/Cargo.toml",
        "rust/gallery_accel/crates/gallery-server/Cargo.toml",
        "rust/gallery_accel/crates/gallery-server/src/main.rs",
        "app/static/index.html",
        "fnpack/package.json",
        "tools/build_public_release.py",
    )
)


def _normalize(path: str | Path) -> str:
    return str(path).replace("\\", "/").removeprefix("./")


# The private tree ships Rust unit tests (src/tests.rs, src/test_support.rs,
# src/tests/) that are stripped from the public snapshot. Their `mod`
# declarations must be stripped too, or the public tree fails `cargo test` —
# and so must every inline `#[cfg(test)] mod … { … }` block, because they
# reference `crate::test_support` as well (see strip_inline_test_modules).
_TEST_MOD_FILES = {
    "rust/gallery_accel/src/lib.rs",
    "rust/gallery_accel/src/main.rs",
    "rust/gallery_accel/crates/gallery-core/src/lib.rs",
    "rust/gallery_accel/crates/gallery-server/src/lib.rs",
    "rust/gallery_accel/crates/gallery-server/src/main.rs",
}


def strip_test_mod_declarations(relative: str, text: str) -> str:
    """Remove test-module declarations (and their cfg attribute lines)."""
    if relative not in _TEST_MOD_FILES:
        return text
    kept: list[str] = []
    pending_cfg = False
    for line in text.splitlines(keepends=True):
        stripped = line.strip()
        if stripped in {"#[cfg(test)]", '#[cfg(any(test, feature = "test-support"))]'}:
            # Attribute may belong to something else; remember and re-emit
            # unless the next meaningful line declares a test module.
            pending_cfg = True
            kept.append(line)
            continue
        is_test_mod = (
            stripped.startswith("mod tests;")
            or stripped.startswith("mod test_support;")
            or stripped.startswith("pub(crate) mod test_support;")
            or stripped.startswith("pub mod test_support;")
            or stripped.startswith("mod test_app;")
            or stripped.startswith("pub(crate) mod test_app;")
            or stripped.startswith("pub mod test_app;")
        )
        if is_test_mod:
            if pending_cfg:
                kept.pop()
            pending_cfg = False
            continue
        kept.append(line)
        pending_cfg = False
    return "".join(kept)


def _rust_raw_string_end(text: str, start: int) -> int | None:
    """Index just past a raw string literal starting at ``start`` ('r'), or None."""
    i = start + 1
    n = len(text)
    hashes = 0
    while i < n and text[i] == "#":
        hashes += 1
        i += 1
    if i >= n or text[i] != '"':
        return None
    closer = '"' + "#" * hashes
    end = text.find(closer, i + 1)
    return n if end == -1 else end + len(closer)


def _rust_string_end(text: str, start: int) -> int:
    """Index just past a regular string literal whose opening quote is ``start``."""
    i = start + 1
    n = len(text)
    while i < n:
        if text[i] == "\\":
            i += 2
            continue
        if text[i] == '"':
            return i + 1
        i += 1
    return n


def _rust_char_or_lifetime_end(text: str, start: int) -> int:
    """Index just past the quote-delimited token at ``start`` ('x' or 'static)."""
    n = len(text)
    if start + 1 >= n:
        return start + 1
    if text[start + 1] == "\\":
        # Escape-aware scan from the opening quote: '\'' and '\\' must not
        # terminate the literal at the escaped quote.
        i = start + 1
        while i < n:
            if text[i] == "\\":
                i += 2
                continue
            if text[i] == "'":
                return i + 1
            i += 1
        return n
    if start + 2 < n and text[start + 2] == "'":
        return start + 3
    # A lifetime or loop label: 'a, 'static — no closing quote.
    i = start + 1
    while i < n and (text[i].isalnum() or text[i] == "_"):
        i += 1
    return i


def _skip_balanced_braces(text: str, open_index: int) -> int:
    """Index just past the brace-balanced block whose '{' sits at ``open_index``."""
    depth = 0
    i = open_index
    n = len(text)
    while i < n:
        c = text[i]
        if c == "/" and text.startswith("//", i):
            j = text.find("\n", i)
            i = n if j == -1 else j + 1
        elif c == "/" and text.startswith("/*", i):
            inner, i = 1, i + 2
            while i < n and inner:
                if text.startswith("/*", i):
                    inner += 1
                    i += 2
                elif text.startswith("*/", i):
                    inner -= 1
                    i += 2
                else:
                    i += 1
        elif c == '"':
            i = _rust_string_end(text, i)
        elif c == "r" and (j := _rust_raw_string_end(text, i)) is not None:
            i = j
        elif c == "'":
            i = _rust_char_or_lifetime_end(text, i)
        elif c == "{":
            depth += 1
            i += 1
        elif c == "}":
            depth -= 1
            i += 1
            if depth == 0:
                return i
        else:
            i += 1
    return n


def _skip_trivia(text: str, i: int) -> int:
    """Index just past the whitespace and comments following ``i``."""
    n = len(text)
    while i < n:
        if text[i].isspace():
            i += 1
        elif text.startswith("//", i):
            j = text.find("\n", i)
            i = n if j == -1 else j + 1
        elif text.startswith("/*", i):
            inner, i = 1, i + 2
            while i < n and inner:
                if text.startswith("/*", i):
                    inner += 1
                    i += 2
                elif text.startswith("*/", i):
                    inner -= 1
                    i += 2
                else:
                    i += 1
        else:
            break
    return i


def _prune_preceding_outer_doc_comments(out: list[str]) -> None:
    """Drop outer doc comments and test-item trivia attached to the upcoming test item."""
    s = "".join(out)
    lines = s.splitlines(keepends=True)
    popped = False
    while lines:
        stripped = lines[-1].strip()
        if not stripped:
            lines.pop()
            popped = True
        elif (
            stripped.startswith("///")
            or (stripped.startswith("//") and not stripped.startswith("//!"))
            or (stripped.startswith("#[") and not stripped.startswith("#!["))
        ):
            lines.pop()
            popped = True
        elif stripped.startswith("/*") and stripped.endswith("*/") and not stripped.startswith("/*!"):
            lines.pop()
            popped = True
        else:
            break
    if popped:
        res = "".join(lines)
        if res and not res.endswith("\n"):
            res += "\n"
        out.clear()
        out.append(res)


def _skip_balanced_brackets(text: str, open_index: int, open_ch: str, close_ch: str) -> int:
    """Index just past the balanced ``open_ch``..``close_ch`` delimiter pair."""
    depth = 0
    i = open_index
    n = len(text)
    while i < n:
        c = text[i]
        if c == '"':
            i = _rust_string_end(text, i)
        elif c == "r" and (m := _rust_raw_string_end(text, i)) is not None:
            i = m
        elif c == "'":
            i = _rust_char_or_lifetime_end(text, i)
        elif c == open_ch:
            depth += 1
            i += 1
        elif c == close_ch:
            depth -= 1
            i += 1
            if depth == 0:
                return i
        else:
            i += 1
    return n


def _read_ident(text: str, start: int) -> tuple[str, int]:
    k = start
    n = len(text)
    while k < n and (text[k].isalnum() or text[k] == "_"):
        k += 1
    return text[start:k], k


_RUST_ITEM_KEYWORDS = {
    "fn",
    "struct",
    "enum",
    "trait",
    "impl",
    "mod",
    "use",
    "let",
    "static",
    "type",
    "const",
    "unsafe",
    "async",
    "extern",
    "macro_rules",
    "union",
    "where",
    "match",
    "if",
    "for",
    "while",
    "loop",
    "return",
}


def _cfg_item_is_struct_field(text: str, start: int) -> bool:
    """Return True for a `#[cfg(test)]` struct/initializer field (`[pub] name: Type[,]`)."""
    n = len(text)
    k = _skip_trivia(text, start)
    while k < n and text.startswith("#[", k):
        k = _skip_balanced_brackets(text, k + 1, "[", "]")
        k = _skip_trivia(text, k)
    ident, after = _read_ident(text, k)
    if ident == "pub":
        k = _skip_trivia(text, after)
        if k < n and text[k] == "(":
            k = _skip_balanced_brackets(text, k, "(", ")")
            k = _skip_trivia(text, k)
        ident, after = _read_ident(text, k)
    if not ident or ident in _RUST_ITEM_KEYWORDS:
        return False
    k = _skip_trivia(text, after)
    return k < n and text[k] == ":" and not text.startswith("::", k)


def _cfg_item_is_semicolon_terminated(text: str, start: int) -> bool:
    """Return True for #[cfg(test)] items that terminate with ';' even if they contain '{...}'."""
    n = len(text)
    k = _skip_trivia(text, start)
    while k < n and text.startswith("#[", k):
        k = _skip_balanced_brackets(text, k + 1, "[", "]")
        k = _skip_trivia(text, k)
    ident, after = _read_ident(text, k)
    if ident == "pub":
        k = _skip_trivia(text, after)
        if k < n and text[k] == "(":
            k = _skip_balanced_brackets(text, k, "(", ")")
            k = _skip_trivia(text, k)
        ident, after = _read_ident(text, k)
    if ident in {"use", "let", "static", "type"}:
        return True
    if ident == "const":
        nxt, _ = _read_ident(text, _skip_trivia(text, after))
        return nxt not in {"fn", "unsafe", "extern"}
    return False


def _match_cfg_test_attr(text: str, start: int) -> int | None:
    """Return index just past a test/test-support cfg attr, else None."""
    if text.startswith("#[cfg(test)]", start):
        return start + len("#[cfg(test)]")
    if text.startswith('#[cfg(feature = "test-support")]', start):
        return start + len('#[cfg(feature = "test-support")]')
    if text.startswith("#[cfg(any(", start):
        end = _skip_balanced_brackets(text, start + 1, "[", "]")
        if end < start + len("#[cfg(any())]"):
            return None
        inner = text[start + len("#[cfg(any(") : end - 3]
        parts: list[str] = []
        depth = 0
        part_start = 0
        for idx, ch in enumerate(inner):
            if ch == "(":
                depth += 1
            elif ch == ")":
                depth -= 1
            elif ch == "," and depth == 0:
                part = inner[part_start:idx].strip()
                if part:
                    parts.append(part)
                part_start = idx + 1
        tail = inner[part_start:].strip()
        if tail:
            parts.append(tail)
        if parts and all(p in {"test", 'feature = "test-support"'} for p in parts):
            return end
        return None
    if not text.startswith("#[cfg(all(", start):
        return None
    end = _skip_balanced_brackets(text, start + 1, "[", "]")
    if end < start + len("#[cfg(all())]"):
        return None
    inner = text[start + len("#[cfg(all(") : end - 3]
    # Split top-level comma-separated predicates inside `all(...)`.
    depth = 0
    part_start = 0
    for idx, ch in enumerate(inner):
        if ch == "(":
            depth += 1
        elif ch == ")":
            depth -= 1
        elif ch == "," and depth == 0:
            if inner[part_start:idx].strip() == "test":
                return end
            part_start = idx + 1
    if inner[part_start:].strip() == "test":
        return end
    return None


def _drop_trailing_horizontal_ws(out: list[str]) -> None:
    """Trim spaces/tabs written on the current line when removing a standalone attribute line."""
    while out and out[-1] in (" ", "\t"):
        out.pop()


def strip_inline_test_modules(text: str) -> str:
    """Remove ``#[cfg(test)]`` items and un-gate ``#[cfg(not(test))]`` in Rust source.

    The public snapshot ships production sources only: cfg(test) code — inline
    test modules, test-only helpers, gated `use`/`static` items — references
    ``crate::test_support``, which is not published, so leaving any of it
    behind breaks `cargo test` in the public tree. Paired ``#[cfg(not(test))]``
    attributes must also be unwrapped so production branches stay active when
    users run `cargo test` against the public snapshot (and
    ``#[cfg_attr(not(test), ...)]`` unwraps to ``#[...]``). A ``mod`` item is
    removed with its balanced block; any other item or statement is removed up
    to and including its first top-level ``;`` or brace-balanced ``{…}`` group,
    which mirrors how rustc drops the cfg'd code from non-test builds. The
    scanner skips comments and string/char/raw-string literals so braces inside
    them cannot derail the extent search.
    """
    not_test_attr = "#[cfg(not(test))]"
    cfg_attr_not_test = "#[cfg_attr(not(test),"
    out: list[str] = []
    i = 0
    n = len(text)
    while i < n:
        c = text[i]
        if c == "/" and text.startswith("//", i):
            j = text.find("\n", i)
            j = n if j == -1 else j + 1
            out.append(text[i:j])
            i = j
        elif c == "/" and text.startswith("/*", i):
            inner, j = 1, i + 2
            while j < n and inner:
                if text.startswith("/*", j):
                    inner += 1
                    j += 2
                elif text.startswith("*/", j):
                    inner -= 1
                    j += 2
                else:
                    j += 1
            out.append(text[i:j])
            i = j
        elif c == '"':
            j = _rust_string_end(text, i)
            out.append(text[i:j])
            i = j
        elif c == "r" and (j := _rust_raw_string_end(text, i)) is not None:
            out.append(text[i:j])
            i = j
        elif c == "'":
            j = _rust_char_or_lifetime_end(text, i)
            out.append(text[i:j])
            i = j
        elif text.startswith(not_test_attr, i):
            k = i + len(not_test_attr)
            while k < n and text[k] in " \t":
                k += 1
            if text.startswith("\r\n", k):
                _drop_trailing_horizontal_ws(out)
                k += 2
            elif k < n and text[k] == "\n":
                _drop_trailing_horizontal_ws(out)
                k += 1
            i = k
            continue
        elif text.startswith(cfg_attr_not_test, i):
            end = _skip_balanced_brackets(text, i + 1, "[", "]")
            inner = text[i + len(cfg_attr_not_test) : end - 2].strip()
            out.append(f"#[{inner}]")
            i = end
            continue
        elif (attr_end := _match_cfg_test_attr(text, i)) is not None:
            _prune_preceding_outer_doc_comments(out)
            j = _skip_trivia(text, attr_end)
            if (
                text.startswith("mod", j)
                and (j + 3 >= n or not (text[j + 3].isalnum() or text[j + 3] == "_"))
            ):
                k = _skip_trivia(text, j + 3)
                while k < n and (text[k].isalnum() or text[k] == "_"):
                    k += 1
                k = _skip_trivia(text, k)
                if k < n and text[k] == "{":
                    k = _skip_balanced_braces(text, k)
                    while k < n and text[k] in " \t":
                        k += 1
                    if text.startswith("\r\n", k):
                        k += 2
                    elif k < n and text[k] == "\n":
                        k += 1
                    i = k
                    continue
            # Non-mod item or statement: drop the extent rustc would drop.
            semi_only = _cfg_item_is_semicolon_terminated(text, j)
            field_item = not semi_only and _cfg_item_is_struct_field(text, j)
            paren_depth = 0
            bracket_depth = 0
            angle_depth = 0
            k = j
            while k < n:
                c2 = text[k]
                if c2 == "/" and text.startswith("//", k):
                    m = text.find("\n", k)
                    k = n if m == -1 else m + 1
                elif c2 == "/" and text.startswith("/*", k):
                    inner, k = 1, k + 2
                    while k < n and inner:
                        if text.startswith("/*", k):
                            inner += 1
                            k += 2
                        elif text.startswith("*/", k):
                            inner -= 1
                            k += 2
                        else:
                            k += 1
                elif c2 == '"':
                    k = _rust_string_end(text, k)
                elif c2 == "r" and (m := _rust_raw_string_end(text, k)) is not None:
                    k = m
                elif c2 == "'":
                    k = _rust_char_or_lifetime_end(text, k)
                elif c2 == "(":
                    paren_depth += 1
                    k += 1
                elif c2 == ")":
                    if paren_depth > 0:
                        paren_depth -= 1
                    k += 1
                elif c2 == "[":
                    bracket_depth += 1
                    k += 1
                elif c2 == "]":
                    if bracket_depth > 0:
                        bracket_depth -= 1
                    k += 1
                elif field_item and c2 == "<" and paren_depth == 0 and bracket_depth == 0:
                    angle_depth += 1
                    k += 1
                elif field_item and c2 == ">" and paren_depth == 0 and bracket_depth == 0:
                    if angle_depth > 0:
                        angle_depth -= 1
                    k += 1
                elif (
                    field_item
                    and c2 == ","
                    and paren_depth == 0
                    and bracket_depth == 0
                    and angle_depth == 0
                ):
                    k += 1
                    break
                elif c2 == ";" and paren_depth == 0 and bracket_depth == 0:
                    k += 1
                    break
                elif c2 == "{":
                    k = _skip_balanced_braces(text, k)
                    if not semi_only and not field_item and paren_depth == 0 and bracket_depth == 0:
                        break
                elif c2 == "}" and paren_depth == 0 and bracket_depth == 0:
                    # Never swallow an enclosing block's closing brace (e.g. a
                    # trailing #[cfg(test)] struct field without a comma).
                    break
                else:
                    k += 1
            while k < n and text[k] in " \t":
                k += 1
            if text.startswith("\r\n", k):
                k += 2
            elif k < n and text[k] == "\n":
                k += 1
            i = k
            continue
        else:
            out.append(c)
            i += 1
    return "".join(out)


def sanitize_public_env(text: str) -> str:
    """Keep the release profile while dropping local active overrides."""
    return "".join(
        line
        for line in text.splitlines(keepends=True)
        if "=" not in line
        or line.lstrip().startswith("#")
        or line.strip().startswith("COMPOSE_PROFILES=")
    )


_PRIVATE_IGNORE_EXACT = frozenset(
    (
        "1.txt",
        "D/",
        "/D/",
        ".credentials",
        "/.credentials",
        "%SystemDrive%/",
        "/%SystemDrive%/",
        "verify-scratch-tmp/",
        "/verify-scratch-tmp/",
        "docs/superpowers/plans/",
    )
)
_PRIVATE_IGNORE_SUBSTRINGS = (
    ".codegraph",
    ".workbuddy",
    ".playwright-cli",
    "fnnas-docs",
    ".commandcode",
    ".git-damaged",
    ".git-destroyed",
    "recovered-448-history",
    "character_art",
)


def _is_private_ignore_rule(stripped: str) -> bool:
    if stripped in _PRIVATE_IGNORE_EXACT:
        return True
    return any(token in stripped for token in _PRIVATE_IGNORE_SUBSTRINGS)


def sanitize_public_ignore_file(text: str) -> str:
    """Strip internal/forensic/machine-specific entries (and their headers) for public releases."""
    kept: list[str] = []
    pending_comments: list[str] = []
    block_had_private = False

    def flush_comments(*, keep: bool) -> None:
        nonlocal pending_comments
        if keep and pending_comments:
            kept.extend(pending_comments)
        pending_comments = []

    for line in text.splitlines():
        stripped = line.strip()
        if not stripped:
            flush_comments(keep=not block_had_private)
            if kept and kept[-1] != "":
                kept.append("")
            block_had_private = False
            continue
        if stripped.startswith("#"):
            pending_comments.append(line)
            continue
        if _is_private_ignore_rule(stripped):
            block_had_private = True
            pending_comments = []
            continue
        flush_comments(keep=True)
        kept.append(line)
        block_had_private = False

    flush_comments(keep=not block_had_private)
    while kept and kept[-1] == "":
        kept.pop()
    return ("\n".join(kept) + "\n") if kept else ""


def is_public_file(path: str | Path) -> bool:
    """Return whether a tracked path belongs in the public source snapshot."""
    path = _normalize(path)
    if path in ROOT_FILES or path in TOOL_FILES or path == "docs/API_USAGE.md":
        return True
    if path.startswith("app/static/") or path.startswith("extensions/web-clipper/"):
        return True
    if (
        path.startswith("fnpack/cmd/")
        or path.startswith("fnpack/config/")
        or path.startswith("fnpack/wizard/")
    ):
        return True
    if path.startswith("fnpack/app/ui/images/") and path.lower().endswith(".png"):
        return True
    if path.startswith("fnpack/app/licenses/"):
        return True
    if path in {"fnpack/package.json", "fnpack/ICON.PNG", "fnpack/ICON_256.PNG"}:
        return True
    if path in {
        "rust/gallery_accel/Cargo.toml",
        "rust/gallery_accel/Cargo.lock",
    }:
        return True
    if path.startswith("rust/gallery_accel/src/"):
        relative = path.removeprefix("rust/gallery_accel/src/")
        if relative in {"test_support.rs", "tests.rs"} or relative.startswith("tests/"):
            return False
        # Non-Rust files under src/ can be production sources (the template
        # pulled in through include_str! must ship or the public tree cannot
        # compile), but the markdown recovery notes parked next to the sources
        # they document stay internal.
        return not relative.endswith(".md")
    if path.startswith("rust/gallery_accel/crates/"):
        parts = path.removeprefix("rust/gallery_accel/crates/").split("/")
        if len(parts) == 2 and parts[1] == "Cargo.toml":
            return True
        if len(parts) >= 3 and parts[1] == "src":
            relative = "/".join(parts[2:])
            if relative in {"test_support.rs", "test_app.rs", "tests.rs"} or relative.startswith("tests/"):
                return False
            return not relative.endswith(".md")
        return False
    return False


def select_public_files(paths: Iterable[str | Path]) -> list[str]:
    """Filter tracked paths through the explicit public-release boundary."""
    return sorted({_normalize(path) for path in paths if is_public_file(path)})


def _tracked_files() -> list[str]:
    result = subprocess.run(
        ["git", "-C", str(ROOT), "ls-files", "-z"],
        check=True,
        capture_output=True,
    )
    return [item.decode("utf-8") for item in result.stdout.split(b"\0") if item]


def _dirty_tracked_files() -> set[str]:
    """Tracked paths whose worktree content differs from the index/HEAD.

    `git status --porcelain -z` marks them ` M`, `M ` or `MM`; untracked (`??`)
    and ignored entries are not listed at all, which is the distinction that
    matters here: an untracked file is not in the selection either, so it cannot
    be published, but the *tracked* file that references it can.

    A staging root that is not itself a git repository answers "nothing dirty".
    That case is not hypothetical: `git -C <dir>` walks *up* to the enclosing
    repository, so asking about a scratch directory inside a checkout would
    otherwise report the checkout's own modifications. The gate exists for this
    repository's worktree, and no other tree needs it.
    """
    if not (ROOT / ".git").exists():
        return set()
    try:
        result = subprocess.run(
            ["git", "-C", str(ROOT), "status", "--porcelain", "-z", "--untracked-files=no"],
            check=True,
            capture_output=True,
        )
    except (subprocess.CalledProcessError, FileNotFoundError):
        return set()
    dirty: set[str] = set()
    for entry in result.stdout.split(b"\0"):
        if len(entry) < 4:
            continue
        status = entry[:2]
        path = entry[3:].decode("utf-8", errors="replace")
        if status != b"  ":
            dirty.add(path)
    return dirty


def stage_public_release(
    output: Path,
    tracked_files: Iterable[str | Path] | None = None,
    allow_dirty: bool = False,
) -> list[str]:
    """Copy selected tracked files into an empty destination directory.

    The file *list* comes from the index and the file *content* from the
    worktree, so a dirty public file would be published in a form that exists in
    no commit — and a module whose source file is still untracked makes the
    published tree uncompilable while this function reports success. The gate
    below refuses that, naming the files; `allow_dirty` is the deliberate
    override for previewing a release tree while iterating.

    `tracked_files` is an explicit selection (used by tests): it is trusted as
    given, so the gate applies to the files actually being copied.
    """
    output = Path(output).resolve()
    if output.exists() and any(output.iterdir()):
        raise FileExistsError(f"public release destination is not empty: {output}")
    output.mkdir(parents=True, exist_ok=True)

    selected = select_public_files(_tracked_files() if tracked_files is None else tracked_files)
    missing = sorted(REQUIRED_FILES.difference(selected))
    if missing:
        raise RuntimeError(f"public release is missing required files: {', '.join(missing)}")

    if not allow_dirty:
        # Only a file that is both dirty *and* part of the tree being staged can
        # be published in a state no commit contains. Without the second half
        # the gate would also refuse while the staging tool itself is being
        # edited, and would fire for callers that stage an explicit file list
        # from somewhere other than this worktree (the test suite does).
        dirty = sorted(
            path
            for path in _dirty_tracked_files().intersection(selected)
            if ROOT.joinpath(*path.split("/")).is_file()
        )
        if dirty:
            raise RuntimeError(
                "refusing to stage a public release from a dirty worktree; these "
                "files would be published in a state no commit contains: "
                + ", ".join(dirty)
                + " (commit them, or pass --allow-dirty to stage a preview)"
            )

    for relative in selected:
        source = ROOT.joinpath(*relative.split("/"))
        if not source.is_file():
            raise FileNotFoundError(f"tracked public file is missing: {source}")
        destination = output.joinpath(*relative.split("/"))
        destination.parent.mkdir(parents=True, exist_ok=True)
        if relative == ".env":
            destination.write_text(
                sanitize_public_env(source.read_text(encoding="utf-8")),
                encoding="utf-8",
                newline="",
            )
        elif relative in {".gitignore", ".dockerignore"}:
            destination.write_text(
                sanitize_public_ignore_file(source.read_text(encoding="utf-8")),
                encoding="utf-8",
                newline="\n",
            )
        elif relative == "gallery.yml":
            # Never publish user-entered local media paths or the selected mode.
            destination.write_text(
                "# ==============================================================================\n"
                "# 运行模式：cpu（通用兼容）、gpu（Linux Intel 核显）、cuda（NVIDIA 显卡）\n"
                "# ==============================================================================\n"
                "模式: cpu\n\n"
                "# ==============================================================================\n"
                "# 媒体目录：一行一个完整绝对路径（支持多个目录，不支持网络映射盘和 UNC 共享）\n"
                "# 目录结构：每个目录下的第一层子文件夹会自动识别为一个画师。\n"
                "#\n"
                "# 格式示例：\n"
                "# Windows：\n"
                "#   - D:/Pictures\n"
                "#   - E:/Art/Collections\n"
                "# Linux：\n"
                "#   - /home/user/pictures\n"
                "#   - /mnt/storage/art\n"
                "# ==============================================================================\n"
                "目录:\n"
                "  - D:/Pictures\n",
                encoding="utf-8",
            )
        elif relative in _TEST_MOD_FILES:
            # Strip the declarations of the removed test modules, and every
            # inline test block, so the public tree compiles (and `cargo test`
            # passes) out of the box.
            text = source.read_text(encoding="utf-8")
            text = strip_inline_test_modules(strip_test_mod_declarations(relative, text))
            destination.write_text(text, encoding="utf-8", newline="")
        elif (
            relative.startswith("rust/gallery_accel/src/")
            or relative.startswith("rust/gallery_accel/crates/")
        ) and relative.endswith(".rs"):
            text = strip_inline_test_modules(source.read_text(encoding="utf-8"))
            destination.write_text(text, encoding="utf-8", newline="")
        else:
            shutil.copy2(source, destination)
    return selected


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--output", type=Path, required=True, help="empty directory to populate")
    parser.add_argument(
        "--allow-dirty",
        action="store_true",
        help=(
            "stage even when public files have uncommitted changes. The result is a "
            "preview: it may contain code no commit has, and it may not compile."
        ),
    )
    args = parser.parse_args()
    selected = stage_public_release(args.output, allow_dirty=args.allow_dirty)
    if args.allow_dirty:
        print("[build_public_release] WARNING: staged with changes that are not committed")
    print(f"staged {len(selected)} public files in {args.output.resolve()}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
