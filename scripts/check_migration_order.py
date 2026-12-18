#!/usr/bin/env python3
# SPDX-FileCopyrightText: 2024-2026 Temps Contributors
# SPDX-License-Identifier: MIT OR Apache-2.0

"""Fail when a migration this change adds sorts before one the base already has.

Sea-ORM runs migrations, and rolls them back, in `Migrator::migrations()`
order, which is file-name order (`crates/temps-migrations/src/migration_order.rs`).
A new migration whose stamp sorts before the base branch's newest one is
applied last on a database upgrading from the base, yet a one-step
`migrate down` reverts the base's newer-named migration instead and drops what
that one added. The shipped-history fixture only pins released migrations, so
two unreleased branches can still interleave; this check compares against the
base itself.

    python3 scripts/check_migration_order.py --base origin/main

CI passes the pull request's base commit, so each run checks against where
the base branch is now.
"""

from __future__ import annotations

import argparse
import re
import subprocess
import sys
from pathlib import Path

MIGRATION_DIR = "crates/temps-migrations/src/migration"
MIGRATION_FILE = re.compile(r"^m\d{8}_\d{6}_[a-z0-9_]+\.rs$")


def migration_names(file_names: list[str]) -> set[str]:
    """The migration names among a directory's file names."""
    return {name[: -len(".rs")] for name in file_names if MIGRATION_FILE.match(name)}


def misordered(base: set[str], current: set[str]) -> list[tuple[str, str]]:
    """Each added migration that does not sort after the base's newest one."""
    if not base:
        return []
    newest = max(base)
    return [(name, newest) for name in sorted(current - base) if name < newest]


def names_at(root: Path, rev: str) -> set[str]:
    listing = subprocess.run(
        ["git", "ls-tree", "--name-only", f"{rev}:{MIGRATION_DIR}"],
        cwd=root,
        check=True,
        capture_output=True,
        text=True,
    )
    return migration_names(listing.stdout.split())


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--base", required=True, help="the base branch's commit or ref")
    parser.add_argument("--root", type=Path, default=Path(__file__).resolve().parent.parent)
    args = parser.parse_args(argv)

    try:
        base = names_at(args.root, args.base)
    except subprocess.CalledProcessError as error:
        print(
            f"error: cannot list the migrations of {args.base}: {error.stderr.strip()}",
            file=sys.stderr,
        )
        return 2
    current = migration_names([path.name for path in (args.root / MIGRATION_DIR).iterdir()])

    problems = misordered(base, current)
    for name, newest in problems:
        print(
            f"error: {name} sorts before {newest}, which {args.base} already has. "
            f"Sea-ORM rolls back in file-name order, so a one-step `migrate down` "
            f"after upgrading from {args.base} would revert {newest} instead of "
            f"{name}. Rename it (file and references) so its stamp sorts after "
            f"{newest}.",
            file=sys.stderr,
        )
    if problems:
        return 1
    added = len(current - base)
    print(f"Migration order OK: {added} added, all after {max(base, default='nothing')}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
