#!/usr/bin/env python3
# SPDX-FileCopyrightText: 2024-2026 Temps Contributors
# SPDX-License-Identifier: MIT OR Apache-2.0

"""Fail when a migration this change adds runs before one the base already has.

Sea-ORM runs migrations, and rolls them back, in `Migrator::migrations()`
order: file-name order, with the blocks of `order_exceptions.txt` applied
(`crates/temps-migrations/src/migration_order.rs`). A new migration placed
before one of the base's is applied last on a database upgrading from the
base, yet `migrate down` reverts the base's later-placed migration first and
drops what that one added. So the base's whole order, worked out the same way
from its own files and exceptions, must be a prefix of this change's. The
shipped-history fixture only pins released migrations, so two unreleased
branches can still interleave; this check compares against the base itself.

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
MIGRATION_NAME = re.compile(r"^m\d{8}_\d{6}_[a-z0-9_]+$")
EXCEPTIONS_FILE = "order_exceptions.txt"


def migration_names(file_names: list[str]) -> set[str]:
    """The migration names among a directory's file names."""
    return {name[: -len(".rs")] for name in file_names if MIGRATION_FILE.match(name)}


def parse_exceptions(text: str) -> list[tuple[str, list[str]]]:
    """The `after <anchor>:` blocks of an exceptions file, in file order."""
    blocks: list[tuple[str, list[str]]] = []
    for number, raw in enumerate(text.splitlines(), start=1):
        line = raw.strip()
        if not line or line.startswith("#"):
            continue
        if line.startswith("after ") and not raw[0].isspace() and line.endswith(":"):
            anchor = line[len("after ") : -1].strip()
            if MIGRATION_NAME.match(anchor):
                blocks.append((anchor, []))
                continue
        elif raw[0].isspace() and MIGRATION_NAME.match(line) and blocks:
            blocks[-1][1].append(line)
            continue
        raise ValueError(f"{EXCEPTIONS_FILE}:{number}: unexpected line {line!r}")
    return blocks


def registry(names: set[str], exceptions: list[tuple[str, list[str]]]) -> list[str]:
    """The order migrations run in: sorted, then every exception block
    applied top to bottom, each placing its migrations right after its anchor."""
    placed = {name for _, block in exceptions for name in block}
    ordered = [name for name in sorted(names) if name not in placed]
    for anchor, block in exceptions:
        if anchor not in ordered:
            raise ValueError(f"{EXCEPTIONS_FILE}: anchor {anchor} is not placed yet")
        position = ordered.index(anchor) + 1
        ordered[position:position] = block
    return ordered


def misordered(base: list[str], current: list[str]) -> list[tuple[str, str]]:
    """Where `current` breaks the base's order, as (migration, what runs in its
    place) pairs: a migration the base lacks that runs before the last of the
    base's, or a base migration that no longer runs where it did. The base
    migrations `current` has must be the base's first ones, in its order, and
    run before every migration it adds. A branch behind the base lacks the
    base's newest migrations; that alone is not reported (CI checks the
    merge, which has them)."""
    known = set(base)
    shared = sum(1 for name in current if name in known)
    if current[:shared] == base[:shared]:
        return []
    last_base = max(i for i, name in enumerate(current) if name in known)
    problems = [
        (name, current[last_base])
        for name in current[:last_base]
        if name not in known
    ]
    if not problems:
        problems = [
            (expected, current[i])
            for i, expected in enumerate(base[:shared])
            if current[i] != expected
        ][:1]
    return problems


def names_at(root: Path, rev: str) -> tuple[set[str], str]:
    """The migration names at `rev`, and its exceptions file (empty if none)."""
    listing = subprocess.run(
        ["git", "ls-tree", "--name-only", f"{rev}:{MIGRATION_DIR}"],
        cwd=root,
        check=True,
        capture_output=True,
        text=True,
    )
    files = listing.stdout.split()
    exceptions = ""
    if EXCEPTIONS_FILE in files:
        exceptions = subprocess.run(
            ["git", "show", f"{rev}:{MIGRATION_DIR}/{EXCEPTIONS_FILE}"],
            cwd=root,
            check=True,
            capture_output=True,
            text=True,
        ).stdout
    return migration_names(files), exceptions


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--base", required=True, help="the base branch's commit or ref")
    parser.add_argument("--root", type=Path, default=Path(__file__).resolve().parent.parent)
    args = parser.parse_args(argv)

    try:
        base_names, base_exceptions = names_at(args.root, args.base)
    except subprocess.CalledProcessError as error:
        print(
            f"error: cannot list the migrations of {args.base}: {error.stderr.strip()}",
            file=sys.stderr,
        )
        return 2
    directory = args.root / MIGRATION_DIR
    current_names = migration_names([path.name for path in directory.iterdir()])
    exceptions_path = directory / EXCEPTIONS_FILE
    current_exceptions = (
        exceptions_path.read_text(encoding="utf-8") if exceptions_path.exists() else ""
    )
    try:
        base = registry(base_names, parse_exceptions(base_exceptions))
        current = registry(current_names, parse_exceptions(current_exceptions))
    except ValueError as error:
        print(f"error: cannot work out the migration order: {error}", file=sys.stderr)
        return 2

    problems = misordered(base, current)
    for name, later in problems:
        if name in base_names:
            print(
                f"error: {name}, which {args.base} already has, no longer runs where it "
                f"did ({later} runs there now). Existing databases applied the base's "
                f"order; never move a shipped migration.",
                file=sys.stderr,
            )
            continue
        print(
            f"error: {name} runs before {later}, which {args.base} already has. "
            f"Sea-ORM rolls back in registry order, so `migrate down` after upgrading "
            f"from {args.base} would revert {later} before {name}. Rename it (file and "
            f"references) so its stamp sorts after every migration of {args.base}, and "
            f"place no new migration with {EXCEPTIONS_FILE}.",
            file=sys.stderr,
        )
    if problems:
        return 1
    added = len(current_names - base_names)
    print(
        f"Migration order OK: {added} added, all after {base[-1] if base else 'nothing'}"
    )
    return 0


if __name__ == "__main__":
    sys.exit(main())
