#!/usr/bin/env python3
# SPDX-FileCopyrightText: 2024-2026 Temps Contributors
# SPDX-License-Identifier: MIT OR Apache-2.0

"""Make a cached cargo target dir reusable for the workspace's own crates.

Why this exists: Build Test Binaries restored every third-party crate from
cache and still spent 21 minutes compiling, because all 116 workspace crates
and their 234 test binaries were rebuilt on every run. Caching `target/` is
not enough by itself. Cargo decides a path crate is stale when one of its
source files is newer than its last build, and a fresh checkout stamps every
file with the checkout time, which is always newer. sccache does not help
much either: it never caches test binaries or other bin targets, which are
most of this build.

So the cache records which commit it was built from (`record`). Before the
next build (`prepare`), every tracked file is stamped with a fixed old time,
except files that differ from that commit, which get the current time. Cargo
then rebuilds exactly the crates whose sources changed, plus their
dependents, which it tracks itself.

Directories are stamped the same way. A build script that watches a directory
(`cargo:rerun-if-changed=proto/`) is stale when anything under it is newer
than its last run, and cargo counts the directories themselves: a checkout
creates every one of them at checkout time. With only files restamped, the
crates watching a directory (the migrations, the OTLP protobufs, the eBPF
sources, the console) re-ran their build scripts on every run and took every
crate that depends on them along: more than half the workspace, whatever the
change was. A directory keeps the current time when a file under it was
changed, added or deleted, so a build script still re-runs for those.

A new workspace version is the exception to "rebuilds in place". Cargo names
every output after a hash that includes the version, so after a release bump it
writes a second copy of all workspace crates and their test binaries next to
the restored ones, which nothing can use again. That filled the runner's disk
on the build of a release commit, before `main` could save a build of the new
version, so every later build started from the same old copy and failed too.
`prepare` therefore removes the workspace's own outputs when the version
differs. They would all be rebuilt anyway; third-party crates stay.

The hash also covers the crates a crate depends on, all the way down. A new
dependency of a crate that most others use has the effect of a new version, and
filled the disk the same way. `prepare` compares both lock files and removes
the outputs of the workspace crates whose dependencies differ. The lock file
does not tell a dev-dependency from others, so some of them could have been
reused; they are rebuilt.

`verify` checks the dangerous direction afterwards: a crate whose `.rs`
sources changed, but which cargo reported as fresh, means stale code would be
tested. It fails the job instead.

Fail closed. If the recorded commit is missing, malformed or cannot be
fetched, nothing is restamped. Every file keeps its checkout time and every
workspace crate rebuilds, which is what happened before this cache existed.
"""

from __future__ import annotations

import argparse
import importlib.util
import json
import os
import re
import subprocess
import sys
import time
import tomllib
from collections.abc import Iterable
from pathlib import Path

HERE = Path(__file__).resolve().parent
REPO_ROOT = HERE.parent.parent

# Where the cache records the commit it was built from.
STAMP = ".ci-source-commit"
# 2000-01-01T00:00:00Z: older than anything a build could have written.
OLD = 946684800
# https://bford.info/cachedir/
CACHEDIR_TAG = "Signature: 8a477f597d28d172789f06886806bc55\n"
SHA = re.compile(r"^[0-9a-f]{40}$")
# Where cargo's targets live inside a package.
COMPILED_DIRS = frozenset({"src", "tests", "benches", "examples"})


def _load(name: str, filename: str):
    spec = importlib.util.spec_from_file_location(name, HERE / filename)
    if spec is None or spec.loader is None:
        raise RuntimeError(f"cannot load {filename}")
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


def git(*args: str, root: Path = REPO_ROOT, check: bool = True) -> subprocess.CompletedProcess:
    return subprocess.run(["git", *args], cwd=root, capture_output=True, check=check)


def recorded_commit(target: Path) -> str | None:
    try:
        sha = (target / STAMP).read_text(encoding="utf-8").strip()
    except OSError:
        return None
    return sha if SHA.fullmatch(sha) else None


def have_commit(sha: str, root: Path) -> bool:
    if git("cat-file", "-e", f"{sha}^{{commit}}", root=root, check=False).returncode == 0:
        return True
    git("fetch", "--no-tags", "--depth=1", "origin", sha, root=root, check=False)
    return git("cat-file", "-e", f"{sha}^{{commit}}", root=root, check=False).returncode == 0


def changed_since(sha: str, root: Path) -> list[str]:
    out = git("diff", "--name-only", "--no-renames", "-z", sha, "HEAD", root=root).stdout
    return [path for path in out.decode("utf-8").split("\0") if path]


def tracked_files(root: Path) -> list[str]:
    out = git("ls-files", "-z", root=root).stdout
    return [path for path in out.decode("utf-8").split("\0") if path]


def parent_directories(paths: Iterable[str]) -> set[str]:
    """Every directory above the given repository-relative paths, root excluded."""
    directories: set[str] = set()
    for path in paths:
        parent = os.path.dirname(path)
        while parent and parent not in directories:
            directories.add(parent)
            parent = os.path.dirname(parent)
    return directories


def workspace_version(sha: str, root: Path) -> str | None:
    """The `[workspace.package]` version at a commit, or None without one."""
    manifest = git("show", f"{sha}:Cargo.toml", root=root, check=False)
    if manifest.returncode != 0:
        return None
    try:
        parsed = tomllib.loads(manifest.stdout.decode("utf-8"))
    except (UnicodeDecodeError, tomllib.TOMLDecodeError):
        return None
    return parsed.get("workspace", {}).get("package", {}).get("version")


def locked_dependencies(sha: str, root: Path) -> dict[str, dict] | None:
    """What each workspace crate depends on at a commit, directly or not.

    By crate name: every package below it, with that package's own
    dependencies. None when the commit has no lock file that can be read.
    """
    lock = git("show", f"{sha}:Cargo.lock", root=root, check=False)
    if lock.returncode != 0:
        return None
    try:
        packages = tomllib.loads(lock.stdout.decode("utf-8")).get("package", [])
        # A dependency is written as `name`, `name version` or
        # `name version (source)`, as short as is still unambiguous.
        by_reference: dict[str, dict] = {}
        for package in packages:
            name, version, source = package["name"], package["version"], package.get("source")
            for reference in (name, f"{name} {version}", f"{name} {version} ({source})"):
                by_reference[reference] = package
        crates = {}
        for crate in packages:
            if "source" in crate:
                continue
            below: dict[tuple, list[str]] = {}
            pending = [crate]
            while pending:
                package = pending.pop()
                key = (package["name"], package["version"], package.get("source"), package.get("checksum"))
                if key in below:
                    continue
                below[key] = package.get("dependencies", [])
                pending += [by_reference[reference] for reference in below[key]]
            crates[crate["name"]] = below
        return crates
    except (UnicodeDecodeError, tomllib.TOMLDecodeError, KeyError):
        return None


def crates_with_other_dependencies(sha: str, root: Path) -> list[str]:
    """The workspace crates cargo names differently than at a commit."""
    before, now = locked_dependencies(sha, root), locked_dependencies("HEAD", root)
    if before is None or now is None:
        return []
    return sorted(crate for crate in before.keys() & now.keys() if before[crate] != now[crate])


def drop_superseded_outputs(sha: str, target: Path, root: Path) -> bool:
    """Remove the workspace's outputs that cargo would write under a new name."""
    before, now = workspace_version(sha, root), workspace_version("HEAD", root)
    if before != now:
        print(f"The cached build is of version {before}, this one is {now}: removing the workspace's own outputs.")
        selection = ["--workspace"]
    else:
        crates = crates_with_other_dependencies(sha, root)
        if not crates:
            return False
        print(f"{len(crates)} workspace crate(s) have other dependencies than the cached build: removing their outputs.")
        selection = [argument for crate in crates for argument in ("--package", crate)]
    # Cargo refuses to clean a directory without its marker, which it writes only
    # when it creates the directory itself. The recorded commit proves that this
    # one is a build directory.
    # Resolved, because cargo runs from the root and would read a relative path
    # from there.
    target = target.resolve()
    marker = target / "CACHEDIR.TAG"
    try:
        if not marker.exists():
            marker.write_text(CACHEDIR_TAG, encoding="utf-8")
        failure = subprocess.run(
            ["cargo", "clean", *selection, "--locked", "--target-dir", str(target)], cwd=root, check=False
        ).returncode
    except OSError as error:
        failure = error
    if failure:
        # Only space is at stake: cargo never reuses these outputs.
        print(
            "::warning title=Old build output kept::cargo clean failed "
            f"({failure}), so this build needs about twice the space."
        )
        return False
    return True


def prepare(target: Path, root: Path = REPO_ROOT) -> str | None:
    """Restamp sources against the cached build; return its commit, or None."""
    sha = recorded_commit(target)
    if sha is None:
        print("No cached build to reuse; every workspace crate builds from scratch.")
        return None
    if not have_commit(sha, root):
        print(f"::warning title=Rebuilding every workspace crate::The cached build's commit {sha} is not fetchable.")
        return None
    try:
        changed = set(changed_since(sha, root))
    except subprocess.CalledProcessError as error:
        print(f"::warning title=Rebuilding every workspace crate::git diff {sha}..HEAD failed: {error.stderr!r}")
        return None
    drop_superseded_outputs(sha, target, root)
    now = time.time()
    tracked = tracked_files(root)
    for path in tracked:
        stamp = now if path in changed else OLD
        try:
            os.utime(root / path, (stamp, stamp), follow_symlinks=False)
        except (FileNotFoundError, NotImplementedError):
            continue
    # After the files: on some filesystems writing a file's times is not
    # guaranteed to leave its directory's alone.
    touched = parent_directories(changed)
    for directory in sorted(parent_directories(tracked) | touched):
        stamp = now if directory in touched else OLD
        try:
            os.utime(root / directory, (stamp, stamp), follow_symlinks=False)
        except (FileNotFoundError, NotADirectoryError, NotImplementedError):
            continue
    print(f"Reusing the build of {sha}: {len(changed)} file(s) changed since, stamped as new.")
    return sha


def record(target: Path, root: Path = REPO_ROOT) -> str:
    sha = git("rev-parse", "HEAD", root=root).stdout.decode().strip()
    target.mkdir(parents=True, exist_ok=True)
    (target / STAMP).write_text(sha + "\n", encoding="utf-8")
    return sha


def rebuilt_packages(messages: Iterable[Path]) -> tuple[set[str], set[str]]:
    """Return (packages with a rebuilt unit, packages that were all fresh)."""
    rebuilt: set[str] = set()
    seen: set[str] = set()
    for path in messages:
        for line in path.read_text(encoding="utf-8").splitlines():
            if not line.startswith("{"):
                continue
            message = json.loads(line)
            if message.get("reason") != "compiler-artifact":
                continue
            package_id = message.get("package_id", "")
            if not package_id.startswith("path+"):
                continue
            # path+file:///.../crates/temps-core#temps-core@0.1.0, or
            # path+file:///.../crates/temps-core#0.1.0 when the name matches
            # the directory.
            location, _, fragment = package_id.partition("#")
            name = fragment.split("@")[0] if "@" in fragment else location.rstrip("/").rsplit("/", 1)[-1]
            seen.add(name)
            if message.get("fresh") is False:
                rebuilt.add(name)
    return rebuilt, seen - rebuilt


def verify(base: str, messages: list[Path], root: Path = REPO_ROOT) -> int:
    """Fail when a crate with changed Rust sources was not rebuilt."""
    affected = _load("ci_affected_crates", "ci-affected-crates.py")
    workspace = affected.load_workspace(root)
    expected = set()
    for path in changed_since(base, root):
        crate = workspace.crate_of(path)
        if crate is None or not path.endswith(".rs") or not (root / path).exists():
            continue
        # Only files cargo compiles; a changed fixture that happens to end in
        # `.rs` rebuilds nothing, legitimately.
        inside = Path(path).relative_to(workspace.dirs[crate]).parts
        if inside[0] in COMPILED_DIRS or inside == ("build.rs",):
            expected.add(crate)
    rebuilt, fresh = rebuilt_packages(messages)
    stale = sorted(expected & fresh)
    if stale:
        print(
            "::error title=Stale build from cache::"
            f"{', '.join(stale)} changed since {base} but cargo reused the cached build. "
            "Delete the test-target cache and re-run."
        )
        return 1
    print(f"{len(expected)} changed crate(s) rebuilt as expected; {len(rebuilt)} package(s) compiled in total.")
    return 0


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    commands = parser.add_subparsers(dest="command", required=True)
    for name in ("prepare", "record"):
        command = commands.add_parser(name)
        command.add_argument("--target", type=Path, default=REPO_ROOT / "target")
    verify_cmd = commands.add_parser("verify")
    verify_cmd.add_argument("--base", required=True)
    verify_cmd.add_argument("messages", nargs="+", type=Path)
    args = parser.parse_args(argv)

    if args.command == "prepare":
        sha = prepare(args.target)
        output = os.environ.get("GITHUB_OUTPUT")
        if output:
            with open(output, "a", encoding="utf-8") as handle:
                handle.write(f"base={sha or ''}\n")
        return 0
    if args.command == "record":
        print(f"Recorded {record(args.target)} as this build's source commit.")
        return 0
    if not SHA.fullmatch(args.base):
        print("No cached build was reused; nothing to verify.")
        return 0
    return verify(args.base, args.messages)


if __name__ == "__main__":
    sys.exit(main())
