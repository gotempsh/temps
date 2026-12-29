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
- a path in this repository needs neither, but must be under .github/workflows
  or .github/actions, and no link may lead out of them, so that what it names
  is read here too.

The files are read line by line, without a YAML parser, which the standard
library does not have. A `uses:` written in any other way than `uses: <action>`
on a line of its own (a flow mapping, an anchor, a value on the next line)
therefore fails instead of being passed over. The text of block scalars, such
as the script of a `run: |`, is skipped.
"""

from __future__ import annotations

import re
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent.parent
USES = re.compile(r"^\s*(?:-\s+)?[\"']?uses[\"']?\s*:\s*[\"']?([^\"'\s#]+)[\"']?\s*(?:#\s*(\S.*))?$")
# A `uses` key anywhere else on a line.
OTHER_USES = re.compile(r"""(?:^|[\s{,\[?])["']?uses["']?\s*(?::|$)""")
BLOCK_SCALAR = re.compile(r"^(\s*(?:-\s+)*)[^\s#].*:\s+(?:[&!]\S+\s+)*[|>][-+0-9]*\s*(?:#.*)?$")


def problem_with(reference: str, comment: str | None) -> str | None:
    if reference.startswith("./"):
        inside = re.match(r"\./\.github/(?:workflows|actions)/", reference) and ".." not in reference.split("/")
        return None if inside else "is outside .github/workflows and .github/actions, where it would not be checked"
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
    script_of: int | None = None  # the column of the key whose block scalar this is
    for number, line in enumerate(path.read_text(encoding="utf-8").splitlines(), start=1):
        if script_of is not None:
            if not line.strip() or len(line) - len(line.lstrip(" ")) > script_of:
                continue
            script_of = None
        scalar = BLOCK_SCALAR.match(line)
        if scalar:
            script_of = len(scalar.group(1))
        match = USES.match(line)
        if match:
            problem = problem_with(match.group(1), match.group(2))
            if problem:
                problems.append(f"{path.name}:{number}: {match.group(1)} {problem}")
        elif OTHER_USES.search(re.sub(r"(?:^|\s)#.*", "", line)):
            problems.append(f"{path.name}:{number}: write `uses: <action>` on a line of its own, so it can be checked")
    return problems


def main(root: Path = ROOT) -> int:
    github = root / ".github"
    roots = [github / "workflows", github / "actions"]
    paths = roots + [path for root_dir in roots for path in sorted(root_dir.rglob("*"))]
    files = [path for path in paths if path.suffix in {".yml", ".yaml"}]
    if not files:
        print(f"No workflow or action files under {github}, so nothing was checked.", file=sys.stderr)
        return 1
    problems = [
        f"{path.relative_to(root)} is a link, and what a linked directory holds would not be checked"
        for path in [github, *paths]
        if path.is_symlink()
    ]
    problems += [problem for path in files if not path.is_symlink() for problem in file_problems(path)]
    if problems:
        print("Name every action by a commit, `owner/action@<full SHA> # <version>`:", file=sys.stderr)
        for problem in problems:
            print(f"  {problem}", file=sys.stderr)
        return 1
    print(f"Every action in {len(files)} workflow files is pinned to a commit.")
    return 0


if __name__ == "__main__":
    sys.exit(main())
