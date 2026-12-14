#!/usr/bin/env python3
"""Verify and report the gateway workspace's integration-test classification.

Every integration test target discovered via `cargo metadata` under
`gateway/Cargo.toml` must be classified as either:
  - executed without PostgreSQL by `make gateway-test`, or
  - skipped locally because it requires `TEST_DATABASE_URL` (run by gateway CI).

Fails non-zero if a new unclassified integration target appears or if any
classified target disappears or is renamed.
"""

from __future__ import annotations

import argparse
import json
import os
import shlex
import subprocess
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
DEFAULT_MANIFEST = ROOT / "gateway" / "Cargo.toml"

EXECUTED_DB_FREE: frozenset[tuple[str, str]] = frozenset(
    {
        ("admin", "help_hides_tokens"),
        ("devserver-proxy", "api"),
        ("identity", "wireguard"),
    }
)

SKIPPED_DB_REQUIRED: frozenset[tuple[str, str]] = frozenset(
    {
        ("identity", "admin_tokens"),
        ("identity", "auth"),
        ("identity", "desktop_authorize"),
        ("identity", "desktop_entry"),
        ("identity", "desktop_roster"),
        ("identity", "devserver_enroll"),
        ("identity", "mobile_authorize"),
        ("identity", "oidc"),
        ("identity", "tokens"),
        ("profile", "api"),
    }
)


def fmt_targets(targets: set[tuple[str, str]] | frozenset[tuple[str, str]]) -> str:
    return ", ".join(f"{pkg}/{name}" for pkg, name in sorted(targets))


def parse_cargo_command(cargo: str) -> list[str]:
    try:
        parts = shlex.split(cargo)
    except ValueError as exc:
        sys.stderr.write(f"gateway-test: FAIL: invalid --cargo command {cargo!r}: {exc}\n")
        sys.exit(2)
    if not parts:
        sys.stderr.write("gateway-test: FAIL: --cargo command must not be empty\n")
        sys.exit(2)
    return parts


def discover_integration_targets(cargo_cmd: list[str], manifest_path: Path) -> set[tuple[str, str]]:
    cmd = [
        *cargo_cmd,
        "metadata",
        "--manifest-path",
        str(manifest_path),
        "--locked",
        "--no-deps",
        "--format-version",
        "1",
    ]
    try:
        proc = subprocess.run(cmd, capture_output=True, text=True, check=False)
    except OSError as exc:
        sys.stderr.write(f"gateway-test: FAIL: cannot run `{shlex.join(cmd)}`: {exc}\n")
        sys.exit(1)
    if proc.returncode != 0:
        sys.stderr.write(
            f"gateway-test: FAIL: `{shlex.join(cmd)}` exited {proc.returncode}:\n{proc.stderr}"
        )
        sys.exit(proc.returncode)
    meta = json.loads(proc.stdout)
    discovered: set[tuple[str, str]] = set()
    for pkg in meta.get("packages", ()):
        pkg_name = pkg["name"]
        for target in pkg.get("targets", ()):
            if "test" in target.get("kind", ()):
                discovered.add((pkg_name, target["name"]))
    return discovered


def main(argv: list[str]) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--cargo", default=os.environ.get("CARGO", "cargo"))
    parser.add_argument("--manifest-path", type=Path, default=DEFAULT_MANIFEST)
    args = parser.parse_args(argv)

    overlap = EXECUTED_DB_FREE & SKIPPED_DB_REQUIRED
    if overlap:
        sys.stderr.write(
            f"gateway-test: FAIL: targets classified in both DB-free and DB-required sets: {fmt_targets(overlap)}\n"
        )
        return 1

    cargo_cmd = parse_cargo_command(args.cargo)
    discovered = discover_integration_targets(cargo_cmd, args.manifest_path)
    known = EXECUTED_DB_FREE | SKIPPED_DB_REQUIRED
    unclassified = discovered - known
    missing_executed = EXECUTED_DB_FREE - discovered
    missing_skipped = SKIPPED_DB_REQUIRED - discovered

    errors: list[str] = []
    if unclassified:
        errors.append(
            "unclassified gateway integration test target(s) found: "
            f"{fmt_targets(unclassified)} "
            "(add DB-free targets to Makefile `gateway-test` and EXECUTED_DB_FREE, "
            "or Postgres-backed targets to SKIPPED_DB_REQUIRED in scripts/check-gateway-test-inventory.py)"
        )
    if missing_executed:
        errors.append(
            "classified DB-free gateway integration test target(s) missing from cargo metadata: "
            f"{fmt_targets(missing_executed)}"
        )
    if missing_skipped:
        errors.append(
            "classified DB-backed gateway integration test target(s) missing from cargo metadata: "
            f"{fmt_targets(missing_skipped)}"
        )
    if errors:
        for err in errors:
            sys.stderr.write(f"gateway-test: FAIL: {err}\n")
        return 1

    print("gateway-test: EXECUTE: workspace --exclude devserver-proxy --lib --bins")
    print("gateway-test: EXECUTE: standalone -p devserver-proxy (lib, bin, api integration, doctests)")
    print(
        f"gateway-test: EXECUTE: {len(EXECUTED_DB_FREE)} database-free integration targets: "
        f"{fmt_targets(EXECUTED_DB_FREE)}"
    )
    print(
        f"gateway-test: NOT RUN: {len(SKIPPED_DB_REQUIRED)} database-backed integration targets "
        f"(full suite requires TEST_DATABASE_URL): {fmt_targets(SKIPPED_DB_REQUIRED)}"
    )
    return 0


if __name__ == "__main__":
    raise SystemExit(main(sys.argv[1:]))
