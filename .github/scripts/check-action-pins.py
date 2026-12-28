#!/usr/bin/env python3
# SPDX-FileCopyrightText: 2024-2026 Temps Contributors
# SPDX-License-Identifier: MIT OR Apache-2.0

"""Fail when a workflow uses an action by a tag or a branch.

A tag can be moved. Whoever takes over an action's repository can point its
tags at other code, which would then run in our CI with the job's token and
secrets. A full commit SHA always names the same code. Dependabot updates the
SHA and the version in the comment beside it.

Rules, for every `uses:` in .github/workflows and .github/actions:
- another repository's action or reusable workflow is named by its full
  commit SHA, with a comment that says which version or branch it is;
- a Docker image is named by its digest;
- a path in this repository (`./`) needs neither.
"""

from __future__ import annotations

import re
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent.parent
USES = re.compile(r"^\s*(?:-\s+)?[\"']?uses[\"']?\s*:\s*[\"']?([^\"'\s#]+)[\"']?\s*(?:#\s*(\S.*))?$")


def problem_with(reference: str, comment: str | None) -> str | None:
    if reference.startswith("./"):
        return None
    if reference.startswith("docker://"):
        if re.search(r"@sha256:[0-9a-f]{64}$", reference):
            return None
        return "is not named by its digest (@sha256:...)"
    if not re.search(r"@[0-9a-f]{40}$", reference):
        return "is not named by its full commit SHA"
    if not comment:
        return "has no comment that says which version the SHA is"
    return None


def file_problems(path: Path) -> list[str]:
    problems = []
    for number, line in enumerate(path.read_text(encoding="utf-8").splitlines(), start=1):
        match = USES.match(line)
        if not match:
            continue
        problem = problem_with(match.group(1), match.group(2))
        if problem:
            problems.append(f"{path.name}:{number}: {match.group(1)} {problem}")
    return problems


def main(root: Path = ROOT) -> int:
    github = root / ".github"
    files = [
        path
        for directory in ("workflows", "actions")
        for path in sorted((github / directory).rglob("*"))
        if path.suffix in {".yml", ".yaml"}
    ]
    problems = [problem for path in files for problem in file_problems(path)]
    if problems:
        print("Name every action by a commit, `owner/action@<full SHA> # <version>`:", file=sys.stderr)
        for problem in problems:
            print(f"  {problem}", file=sys.stderr)
        return 1
    print(f"Every action in {len(files)} workflow files is pinned to a commit.")
    return 0


if __name__ == "__main__":
    sys.exit(main())
