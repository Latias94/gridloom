#!/usr/bin/env python3
"""Mechanical boundary gate for the gridloom workspace.

Enforced invariants:
1. crates/gridloom-core has zero third-party runtime dependencies in Cargo.toml.
2. gridloom-core and gridloom declare #![no_std] and #![forbid(unsafe_code)] as real
   crate attributes and contain no production `unsafe` or `std::` references.
3. Each source file contains fewer than 1,500 lines of production Rust code.
4. CI runs every gridloom example.
5. No private host paths, LAN/Tailscale IPs, or personal scratch paths leak into git-tracked files.
"""

from __future__ import annotations

import pathlib
import re
import subprocess
import sys
import tomllib


ROOT = pathlib.Path(__file__).resolve().parent.parent
CORE_DIR = ROOT / "crates" / "gridloom-core"
NO_STD_CRATES = {"gridloom-core", "gridloom"}
PROD_LOC_LIMIT = 1500


def fail(msg: str) -> None:
    print(f"[check_boundaries] FAIL: {msg}", file=sys.stderr)


def sanitize_rust_code(src: str) -> str:
    """Replace Rust comments, string literals, raw strings, and char/byte literals with
    spaces (preserving newlines) so brace matching, crate attributes, and token checks
    operate strictly on real Rust syntax (fixes P2-K)."""
    n = len(src)
    i = 0
    out: list[str] = []
    while i < n:
        ch = src[i]
        # 1. Line comment: // ... \n
        if ch == "/" and i + 1 < n and src[i + 1] == "/":
            i += 2
            while i < n and src[i] != "\n":
                i += 1
            continue
        # 2. Nested block comment: /* ... /* ... */ ... */
        if ch == "/" and i + 1 < n and src[i + 1] == "*":
            depth = 1
            i += 2
            while i < n and depth > 0:
                if src[i] == "/" and i + 1 < n and src[i + 1] == "*":
                    depth += 1
                    i += 2
                elif src[i] == "*" and i + 1 < n and src[i + 1] == "/":
                    depth -= 1
                    i += 2
                else:
                    if src[i] == "\n":
                        out.append("\n")
                    i += 1
            out.append(" ")
            continue
        # 3. Raw string literal: r#"..."#, br#"..."#, cr#"..."#
        raw_prefix = 0
        if ch == "r" and (i == 0 or not (src[i - 1].isalnum() or src[i - 1] == "_")):
            raw_prefix = 1
        elif (
            ch in ("b", "c")
            and i + 1 < n
            and src[i + 1] == "r"
            and (i == 0 or not (src[i - 1].isalnum() or src[i - 1] == "_"))
        ):
            raw_prefix = 2
        if raw_prefix:
            j = i + raw_prefix
            hashes = 0
            while j < n and src[j] == "#":
                hashes += 1
                j += 1
            if j < n and src[j] == '"':
                j += 1
                closing = '"' + ("#" * hashes)
                end_idx = src.find(closing, j)
                if end_idx == -1:
                    end_idx = n
                else:
                    end_idx += len(closing)
                out.append("\n" * src[i:end_idx].count("\n") + " ")
                i = end_idx
                continue
        # 4. Byte/C string prefix before `"` (e.g. b"...", c"...")
        if (
            ch in ("b", "c")
            and i + 1 < n
            and src[i + 1] == '"'
            and (i == 0 or not (src[i - 1].isalnum() or src[i - 1] == "_"))
        ):
            i += 1
            ch = '"'
        # 5. Normal quoted string: "..."
        if ch == '"':
            i += 1
            while i < n:
                if src[i] == "\\":
                    if i + 1 < n and src[i + 1] == "\n":
                        out.append("\n")
                    i += 2
                    continue
                if src[i] == '"':
                    i += 1
                    break
                if src[i] == "\n":
                    out.append("\n")
                i += 1
            out.append(" ")
            continue
        # 6. Byte char prefix before `'` (e.g. b'{')
        if (
            ch == "b"
            and i + 1 < n
            and src[i + 1] == "'"
            and (i == 0 or not (src[i - 1].isalnum() or src[i - 1] == "_"))
        ):
            i += 1
            ch = "'"
        # 7. Character literal vs lifetime ('a / 'static / '_)
        if ch == "'":
            if i + 1 < n and src[i + 1] == "\\":
                # Escaped char literal: '\'', '\n', '\x7b', '\u{7b}'
                j = i + 2
                if j < n:
                    j += 1
                while j < n and src[j] != "'" and src[j] != "\n":
                    j += 1
                if j < n and src[j] == "'":
                    i = j + 1
                    out.append(" ")
                    continue
            elif i + 2 < n and src[i + 1] != "\n" and src[i + 2] == "'":
                # Single-char literal: '{', '}', 'a'
                i += 3
                out.append(" ")
                continue
        out.append(ch)
        i += 1
    return "".join(out)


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
    """Strip `#[cfg(test)] mod <name> { ... }` blocks by brace matching on lexically
    sanitized Rust syntax so trailing production items after a test module are still checked
    and braces inside strings/chars/comments never miscount (fixes P2-19, P2-K)."""
    cleaned = sanitize_rust_code(src)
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


def check_sources() -> list[str]:
    errors: list[str] = []
    for name in sorted(NO_STD_CRATES):
        lib_rs = ROOT / "crates" / name / "src" / "lib.rs"
        if not lib_rs.is_file():
            errors.append(f"Missing {lib_rs.relative_to(ROOT)}")
            continue
        lib_clean = sanitize_rust_code(lib_rs.read_text(encoding="utf-8"))
        for attr in ("#![no_std]", "#![forbid(unsafe_code)]"):
            if not re.search(rf"(?m)^\s*{re.escape(attr)}\s*$", lib_clean):
                errors.append(f"{lib_rs.relative_to(ROOT)} must declare {attr}")

    std_re = re.compile(r"\bstd::")
    unsafe_re = re.compile(r"\bunsafe\s*(?:\{|fn\b|impl\b|trait\b)")
    for src in sorted((ROOT / "crates").glob("*/src")):
        for rs in sorted(src.rglob("*.rs")):
            rel = rs.relative_to(ROOT)
            prod, parse_errs = split_production_and_test(rs.read_text(encoding="utf-8"))
            errors.extend(f"{rel}: {err}" for err in parse_errs)
            loc = sum(bool(line.strip()) for line in prod.splitlines())
            if loc >= PROD_LOC_LIMIT:
                errors.append(f"{rel} has {loc} production LOC, limit is < {PROD_LOC_LIMIT}")
            if src.parent.name in NO_STD_CRATES:
                if std_re.search(prod):
                    errors.append(f"Production code in {rel} references `std::`")
                if unsafe_re.search(prod):
                    errors.append(f"Production code in {rel} contains `unsafe`")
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


def check_ci_examples() -> list[str]:
    workflow = (ROOT / ".github/workflows/ci.yml").read_text(encoding="utf-8")
    step = workflow.partition("- name: Run examples")[2].partition("\n      - ")[0]
    scheduled = set(re.findall(r"^ +cargo run --locked -p gridloom .*--example (\w+)\b", step, re.M))
    examples = {path.stem for path in (ROOT / "crates/gridloom/examples").glob("*.rs")}
    return [f"CI Run examples is missing {name}" for name in sorted(examples - scheduled)]


def main() -> int:
    errors: list[str] = []
    errors.extend(check_core_cargo())
    errors.extend(check_sources())
    errors.extend(check_ci_examples())
    errors.extend(check_privacy())
    if errors:
        for err in errors:
            fail(err)
        return 1
    print(
        "[check_boundaries] OK: core purity, no_std, unsafe_code=forbid, production LOC, and privacy verified."
    )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
