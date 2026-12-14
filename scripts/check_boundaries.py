#!/usr/bin/env python3
"""Mechanical boundary gate for the gridloom workspace.

Enforced invariants:
1. crates/gridloom-core has zero third-party runtime dependencies in Cargo.toml.
2. crates/gridloom-core/src/lib.rs declares #![no_std] and #![forbid(unsafe_code)] as real
   crate attributes (outside comments/strings).
3. crates/gridloom-core/src/ contains no `unsafe` blocks/fns/impls or `std::` in production code,
   and every `#[cfg(test)] mod ...` block is cleanly isolated (no trailing production items).
4. No private host paths, LAN/Tailscale IPs, or personal scratch paths leak into git-tracked files.
"""

from __future__ import annotations

import pathlib
import re
import subprocess
import sys
import tomllib


ROOT = pathlib.Path(__file__).resolve().parent.parent
CORE_DIR = ROOT / "crates" / "gridloom-core"


def fail(msg: str) -> None:
    print(f"[check_boundaries] FAIL: {msg}", file=sys.stderr)


def strip_comments(src: str) -> str:
    """Strip Rust `//` line comments and non-nested `/* ... */` block comments."""
    no_block = re.sub(r"/\*.*?\*/", "", src, flags=re.DOTALL)
    return re.sub(r"//.*", "", no_block)


def check_core_cargo() -> list[str]:
    errors: list[str] = []
    cargo_path = CORE_DIR / "Cargo.toml"
    if not cargo_path.is_file():
        return [f"Missing {cargo_path}"]
    data = tomllib.loads(cargo_path.read_text(encoding="utf-8"))
    deps = data.get("dependencies", {})
    if deps:
        errors.append(
            f"gridloom-core must have zero runtime dependencies, found: {sorted(deps.keys())}"
        )
    for target_key, target_cfg in data.get("target", {}).items():
        t_deps = target_cfg.get("dependencies", {}) if isinstance(target_cfg, dict) else {}
        if t_deps:
            errors.append(
                f"gridloom-core target `{target_key}` must have zero runtime dependencies, found: {sorted(t_deps.keys())}"
            )
    return errors


def split_production_and_test(src: str) -> tuple[str, list[str]]:
    """Strip `#[cfg(test)] mod <name> { ... }` blocks by brace matching so trailing
    production items after a test module are still checked (fixes P2-19)."""
    cleaned = strip_comments(src)
    errors: list[str] = []
    out: list[str] = []
    pos = 0
    pattern = re.compile(r"#\[cfg\(test\)\]\s*(?:pub(?:\([^)]*\))?\s+)?mod\s+\w+\s*\{")
    while True:
        m = pattern.search(cleaned, pos)
        if not m:
            out.append(cleaned[pos:])
            break
        out.append(cleaned[pos : m.start()])
        depth = 1
        idx = m.end()
        while idx < len(cleaned) and depth > 0:
            ch = cleaned[idx]
            if ch == "{":
                depth += 1
            elif ch == "}":
                depth -= 1
            idx += 1
        if depth != 0:
            errors.append("Unbalanced braces inside #[cfg(test)] module")
            break
        pos = idx
    return "".join(out), errors


def check_core_sources() -> list[str]:
    errors: list[str] = []
    lib_rs = CORE_DIR / "src" / "lib.rs"
    if not lib_rs.is_file():
        return [f"Missing {lib_rs}"]
    lib_nc = strip_comments(lib_rs.read_text(encoding="utf-8"))
    if not re.search(r"(?m)^\s*#!\[no_std\]\s*$", lib_nc):
        errors.append("crates/gridloom-core/src/lib.rs must declare crate attribute #![no_std]")
    if not re.search(r"(?m)^\s*#!\[forbid\(unsafe_code\)\]\s*$", lib_nc):
        errors.append(
            "crates/gridloom-core/src/lib.rs must declare crate attribute #![forbid(unsafe_code)]"
        )

    std_re = re.compile(r"\bstd::")
    unsafe_re = re.compile(r"\bunsafe\s*(?:\{|fn\b|impl\b|trait\b)")
    for rs in sorted((CORE_DIR / "src").rglob("*.rs")):
        raw = rs.read_text(encoding="utf-8")
        prod, parse_errs = split_production_and_test(raw)
        for err in parse_errs:
            errors.append(f"{rs.relative_to(ROOT)}: {err}")
        if std_re.search(prod):
            errors.append(f"Production code in {rs.relative_to(ROOT)} references `std::`")
        if unsafe_re.search(prod):
            errors.append(f"Production code in {rs.relative_to(ROOT)} contains `unsafe`")
    return errors


def list_tracked_files() -> list[pathlib.Path]:
    try:
        proc = subprocess.run(
            ["git", "ls-files", "-z"],
            cwd=ROOT,
            check=True,
            capture_output=True,
        )
        return [
            ROOT / entry
            for entry in proc.stdout.decode("utf-8", errors="ignore").split("\0")
            if entry
        ]
    except Exception:
        return [p for p in ROOT.rglob("*") if p.is_file()]


def check_privacy() -> list[str]:
    errors: list[str] = []
    forbidden = [
        # Tailscale CGNAT 100.64.0.0/10
        re.compile(r"\b100\.(?:6[4-9]|[7-9]\d|1[01]\d|12[0-7])\.\d+\.\d+\b"),
        # Private RFC1918 LAN IPs (10.x, 172.16-31.x, 192.168.x)
        re.compile(r"\b(?:10\.\d+\.\d+\.\d+|172\.(?:1[6-9]|2\d|3[01])\.\d+\.\d+|192\.168\.\d+\.\d+)\b"),
        re.compile(r"_agent-scratch", re.IGNORECASE),
        # Windows personal absolute paths with either backslash or forward slash
        re.compile(r"[A-Za-z]:[\\/](?:Users|SourceCodes|Rust|Projects|_repo-ref)", re.IGNORECASE),
    ]
    for path in list_tracked_files():
        if not path.is_file():
            continue
        rel = path.relative_to(ROOT)
        if any(part in {".git", "target", "repo-ref"} for part in rel.parts):
            continue
        if rel.as_posix() == "scripts/check_boundaries.py":
            continue
        raw_bytes = path.read_bytes()
        if b"\x00" in raw_bytes[:4096]:
            continue
        text = raw_bytes.decode("utf-8", errors="ignore")
        for pat in forbidden:
            if pat.search(text):
                errors.append(f"Potential private path/IP leak matching {pat.pattern!r} in {rel}")
    return errors


def main() -> int:
    errors: list[str] = []
    errors.extend(check_core_cargo())
    errors.extend(check_core_sources())
    errors.extend(check_privacy())
    if errors:
        for err in errors:
            fail(err)
        return 1
    print(
        "[check_boundaries] OK: gridloom-core purity, no_std, unsafe_code=forbid, and privacy verified."
    )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
