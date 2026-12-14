#!/usr/bin/env python3
"""Hermetic crates.io OIDC Trusted Publishing and CHANGELOG release helper for gridloom.

Subcommands:
  verify-metadata --version X.Y.Z   Verify workspace Cargo.toml, crate versions, and CHANGELOG.md.
  changelog --version X.Y.Z         Extract exact release notes for X.Y.Z from CHANGELOG.md.
  publish --version X.Y.Z           Publish gridloom-core -> gridloom using GitHub OIDC Trusted Publishing.
"""

from __future__ import annotations

import argparse
from contextlib import contextmanager
import json
import os
from pathlib import Path
import re
import subprocess
import sys
import time
import tomllib
import urllib.error
import urllib.parse
import urllib.request


ROOT = Path(__file__).resolve().parent.parent
CRATES_IN_ORDER = ("gridloom-core", "gridloom")
TOKENS_URL = "https://crates.io/api/v1/trusted_publishing/tokens"
CRATES_API_BASE = "https://crates.io/api/v1/crates"
USER_AGENT = "gridloom-release (+https://github.com/Latias94/gridloom)"


def _http_request(request: urllib.request.Request, operation: str) -> bytes:
    try:
        with urllib.request.urlopen(request, timeout=30) as response:
            return response.read()
    except urllib.error.HTTPError as err:
        raise RuntimeError(f"{operation} failed with HTTP {err.code}") from None
    except OSError as err:
        raise RuntimeError(f"{operation} failed: {err}") from None


def _extract_secret(payload: bytes, key: str) -> str:
    try:
        value = json.loads(payload)[key]
    except (ValueError, KeyError, TypeError):
        raise RuntimeError("Authentication service returned an invalid token payload") from None
    if not isinstance(value, str) or not value or any(ch.isspace() for ch in value):
        raise RuntimeError("Authentication service returned an empty or malformed token")
    print(f"::add-mask::{value}", flush=True)
    return value


@contextmanager
def trusted_publishing_token():
    request_url = os.environ.get("ACTIONS_ID_TOKEN_REQUEST_URL")
    request_token = os.environ.get("ACTIONS_ID_TOKEN_REQUEST_TOKEN")
    if not request_url or not request_token:
        raise RuntimeError("Trusted Publishing requires GitHub Actions `id-token: write`")
    parsed = urllib.parse.urlsplit(request_url)
    if parsed.scheme != "https":
        raise RuntimeError("GitHub OIDC request URL must use HTTPS")
    query = [
        (k, v)
        for k, v in urllib.parse.parse_qsl(parsed.query, keep_blank_values=True)
        if k != "audience"
    ]
    query.append(("audience", "crates.io"))
    oidc_url = urllib.parse.urlunsplit(parsed._replace(query=urllib.parse.urlencode(query)))

    jwt_bytes = _http_request(
        urllib.request.Request(
            oidc_url,
            headers={"Authorization": f"Bearer {request_token}"},
        ),
        "GitHub OIDC JWT request",
    )
    jwt = _extract_secret(jwt_bytes, "value")

    token_bytes = _http_request(
        urllib.request.Request(
            TOKENS_URL,
            data=json.dumps({"jwt": jwt}).encode("utf-8"),
            headers={"Content-Type": "application/json", "User-Agent": USER_AGENT},
            method="POST",
        ),
        "crates.io OIDC token exchange",
    )
    token = _extract_secret(token_bytes, "token")
    try:
        yield token
    finally:
        try:
            _http_request(
                urllib.request.Request(
                    TOKENS_URL,
                    headers={"Authorization": f"Bearer {token}", "User-Agent": USER_AGENT},
                    method="DELETE",
                ),
                "crates.io temporary token revocation",
            )
        except RuntimeError as err:
            print(f"::warning::{err}; token expires automatically in 30 minutes", file=sys.stderr)


def crate_version_exists(crate: str, version: str) -> bool:
    url = f"{CRATES_API_BASE}/{urllib.parse.quote(crate)}/{urllib.parse.quote(version)}"
    req = urllib.request.Request(url, headers={"User-Agent": USER_AGENT})
    try:
        with urllib.request.urlopen(req, timeout=30) as resp:
            return resp.status == 200
    except urllib.error.HTTPError as err:
        if err.code == 404:
            return False
        raise RuntimeError(f"crates.io version probe for {crate} {version} returned HTTP {err.code}") from None


def wait_for_version(crate: str, version: str, timeout_s: int = 180) -> None:
    deadline = time.monotonic() + timeout_s
    while time.monotonic() < deadline:
        if crate_version_exists(crate, version):
            print(f"[release] Verified {crate} {version} visible on crates.io.", flush=True)
            return
        time.sleep(5)
    raise RuntimeError(f"Timed out waiting for {crate} {version} to appear on crates.io")


def extract_changelog_section(version: str) -> str:
    changelog = (ROOT / "CHANGELOG.md").read_text(encoding="utf-8")
    header_re = re.compile(rf"^## \[{re.escape(version)}\](?:\s*-\s*.*)?$", re.MULTILINE)
    match = header_re.search(changelog)
    if not match:
        raise RuntimeError(f"CHANGELOG.md does not contain a `## [{version}]` section")
    start = match.end()
    next_header = re.search(r"^## \[", changelog[start:], re.MULTILINE)
    body = changelog[start : start + next_header.start()] if next_header else changelog[start:]
    body = re.sub(r"(?m)^\[[^\]]+\]:\s+https?://\S+\s*$", "", body).strip()
    if not body:
        raise RuntimeError(f"CHANGELOG.md section `## [{version}]` is empty")
    return body + "\n"


def cmd_verify_metadata(version: str) -> int:
    root_manifest = tomllib.loads((ROOT / "Cargo.toml").read_text(encoding="utf-8"))
    ws_version = root_manifest["workspace"]["package"]["version"]
    if ws_version != version:
        raise RuntimeError(f"Workspace version ({ws_version}) does not match release tag ({version})")
    core_dep = root_manifest["workspace"]["dependencies"]["gridloom-core"]["version"]
    if core_dep != version:
        raise RuntimeError(f"workspace.dependencies.gridloom-core ({core_dep}) != {version}")
    facade_dep = root_manifest["workspace"]["dependencies"]["gridloom"]["version"]
    if facade_dep != version:
        raise RuntimeError(f"workspace.dependencies.gridloom ({facade_dep}) != {version}")
    _ = extract_changelog_section(version)
    print(f"[release] Verified Cargo.toml workspace version & CHANGELOG.md for {version}.")
    return 0


def cmd_changelog(version: str) -> int:
    sys.stdout.write(extract_changelog_section(version))
    return 0


def cmd_publish(version: str) -> int:
    cmd_verify_metadata(version)
    for idx, crate in enumerate(CRATES_IN_ORDER):
        if crate_version_exists(crate, version):
            print(f"[release] {crate} {version} is already published on crates.io; skipping.", flush=True)
            continue
        print(f"[release] Publishing {crate} {version} via OIDC Trusted Publishing...", flush=True)
        with trusted_publishing_token() as token:
            env = os.environ.copy()
            env["CARGO_REGISTRY_TOKEN"] = token
            proc = subprocess.run(
                ["cargo", "publish", "--locked", "-p", crate],
                cwd=ROOT,
                env=env,
                check=False,
            )
            if proc.returncode != 0:
                raise RuntimeError(f"`cargo publish --locked -p {crate}` exited with {proc.returncode}")
        if idx + 1 < len(CRATES_IN_ORDER):
            wait_for_version(crate, version)
    print(f"[release] All workspace crates published for {version}.", flush=True)
    return 0


def main() -> int:
    parser = argparse.ArgumentParser(description="Gridloom crates.io OIDC release helper")
    sub = parser.add_subparsers(dest="cmd", required=True)
    for name in ("verify-metadata", "changelog", "publish"):
        p = sub.add_parser(name)
        p.add_argument("--version", required=True)
    args = parser.parse_args()
    try:
        if args.cmd == "verify-metadata":
            return cmd_verify_metadata(args.version)
        if args.cmd == "changelog":
            return cmd_changelog(args.version)
        if args.cmd == "publish":
            return cmd_publish(args.version)
        raise RuntimeError(f"Unknown command: {args.cmd}")
    except RuntimeError as err:
        print(f"::error::{err}", file=sys.stderr)
        return 1


if __name__ == "__main__":
    raise SystemExit(main())
