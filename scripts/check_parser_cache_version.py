#!/usr/bin/env python3
"""Pre-push guard: require PARSER_CACHE_VERSION bump when parser semantics change.

Checks commits between @{u}..HEAD (or origin/main..HEAD). If any runtime parser
source under crates/seshkit-core/src/parsers/ (excluding cache.rs and test-only
files) is modified, verifies that PARSER_CACHE_VERSION in
crates/seshkit-core/src/parsers/cache.rs was also updated in the same push range.

Set SKIP_PARSER_CACHE_CHECK=1 explicitly for pure comments/formatting refactors
that do not alter parsed SessionInfo / status / completion semantics.
"""

from __future__ import annotations

import os
import re
import subprocess
import sys


CACHE_FILE = "crates/seshkit-core/src/parsers/cache.rs"
PARSER_PREFIX = "crates/seshkit-core/src/parsers/"
VERSION_RE = re.compile(r'PARSER_CACHE_VERSION\s*:\s*&str\s*=\s*"([^"]+)"')


def run(cmd: list[str]) -> tuple[int, str]:
    proc = subprocess.run(cmd, capture_output=True, text=True)
    return proc.returncode, proc.stdout.strip()


def resolve_base_ref() -> str | None:
    for ref in ("@{u}", "origin/main", "HEAD~1"):
        rc, _ = run(["git", "rev-parse", "--verify", ref])
        if rc == 0:
            return ref
    return None


def main() -> int:
    if os.environ.get("SKIP_PARSER_CACHE_CHECK") == "1":
        return 0

    base = resolve_base_ref()
    if not base:
        return 0

    rc, out = run(["git", "diff", "--name-only", f"{base}..HEAD"])
    if rc != 0 or not out:
        return 0

    changed = [line.strip() for line in out.splitlines() if line.strip()]
    parser_changes = [
        path
        for path in changed
        if path.startswith(PARSER_PREFIX)
        and path.endswith(".rs")
        and path != CACHE_FILE
        and "/tests/" not in path
        and not path.endswith("_tests.rs")
    ]
    if not parser_changes:
        return 0

    rc_old, old_cache = run(["git", "show", f"{base}:{CACHE_FILE}"])
    rc_new, new_cache = run(["git", "show", f"HEAD:{CACHE_FILE}"])
    old_match = VERSION_RE.search(old_cache) if rc_old == 0 else None
    new_match = VERSION_RE.search(new_cache) if rc_new == 0 else None
    old_ver = old_match.group(1) if old_match else None
    new_ver = new_match.group(1) if new_match else None

    if old_ver and new_ver and old_ver != new_ver:
        return 0

    print(
        "[pre-push] ERROR: Parser source(s) changed without bumping PARSER_CACHE_VERSION:\n"
        + "\n".join(f"  - {p}" for p in parser_changes)
        + f"\nCurrent PARSER_CACHE_VERSION in {CACHE_FILE}: {new_ver!r} (was {old_ver!r}).\n"
        + "Bump PARSER_CACHE_VERSION so stale session-list-v1.sqlite rows auto-invalidate,\n"
        + "or set SKIP_PARSER_CACHE_CHECK=1 if this change is strictly non-semantic.",
        file=sys.stderr,
    )
    return 1


if __name__ == "__main__":
    raise SystemExit(main())
