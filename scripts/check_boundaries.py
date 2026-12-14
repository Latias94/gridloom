#!/usr/bin/env python3
"""Mechanical boundary gate for the gridloom workspace.

Enforced invariants:
1. crates/gridloom-core has zero third-party runtime dependencies in Cargo.toml.
2. crates/gridloom-core/src/lib.rs declares #![no_std] and #![forbid(unsafe_code)].
3. crates/gridloom-core/src/ contains no `unsafe` blocks/fns/impls or `std::` outside #[cfg(test)].
4. crates/gridloom-core does not depend on gridloom, gridloom-testkit, or gridloom-bench.
5. No private host paths, LAN IPs, or personal scratch paths leak into tracked files.
"""

from __future__ import annotations

import pathlib
import re
import sys
import tomllib


ROOT = pathlib.Path(__file__).resolve().parent.parent
CORE_DIR = ROOT / "crates" / "gridloom-core"


def fail(msg: str) -> None:
    print(f"[check_boundaries] FAIL: {msg}", file=sys.stderr)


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


def strip_cfg_test_tail(src: str) -> str:
    """Return source lines prior to any `#[cfg(test)] mod tests` section."""
    m = re.search(r"(?m)^\s*#\[cfg\(test\)\]\s*(?:pub\s+)?mod\s+\w+", src)
    return src[: m.start()] if m else src


def check_core_sources() -> list[str]:
    errors: list[str] = []
    lib_rs = CORE_DIR / "src" / "lib.rs"
    if not lib_rs.is_file():
        return [f"Missing {lib_rs}"]
    lib_text = lib_rs.read_text(encoding="utf-8")
    if "#![no_std]" not in lib_text:
        errors.append("crates/gridloom-core/src/lib.rs must declare #![no_std]")
    if "#![forbid(unsafe_code)]" not in lib_text:
        errors.append("crates/gridloom-core/src/lib.rs must declare #![forbid(unsafe_code)]")

    std_re = re.compile(r"\bstd::")
    unsafe_re = re.compile(r"\bunsafe\s*(\{|fn\b|impl\b|trait\b)")
    for rs in sorted((CORE_DIR / "src").rglob("*.rs")):
        raw = rs.read_text(encoding="utf-8")
        prod = strip_cfg_test_tail(raw)
        # Strip line comments for accurate token scanning
        prod_nc = re.sub(r"//.*", "", prod)
        if std_re.search(prod_nc):
            errors.append(f"Production code in {rs.relative_to(ROOT)} references `std::`")
        if unsafe_re.search(prod_nc):
            errors.append(f"Production code in {rs.relative_to(ROOT)} contains `unsafe`")
    return errors


def check_privacy() -> list[str]:
    errors: list[str] = []
    forbidden = [
        re.compile(r"\b100\.(?:6[4-9]|[7-9]\d|1[01]\d|12[0-7])\.\d+\.\d+\b"),
        re.compile(r"_agent-scratch", re.IGNORECASE),
        re.compile(r"[A-Za-z]:\\(?:Users|SourceCodes|Rust|Projects|_repo-ref)", re.IGNORECASE),
    ]
    scan_exts = {".rs", ".toml", ".md", ".yml", ".yaml", ".py"}
    for path in ROOT.rglob("*"):
        if not path.is_file():
            continue
        rel = path.relative_to(ROOT)
        if any(part in {".git", "target", "repo-ref"} for part in rel.parts):
            continue
        if path.suffix.lower() not in scan_exts:
            continue
        if rel.as_posix() == "scripts/check_boundaries.py":
            continue
        text = path.read_text(encoding="utf-8", errors="ignore")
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
    print("[check_boundaries] OK: gridloom-core purity, no_std, unsafe_code=forbid, and privacy verified.")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
