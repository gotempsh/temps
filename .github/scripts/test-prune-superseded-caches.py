#!/usr/bin/env python3
# SPDX-FileCopyrightText: 2024-2026 Temps Contributors
# SPDX-License-Identifier: MIT OR Apache-2.0

"""Tests for the Actions cache pruner and the musl cache keys it relies on.

Deleting the wrong entry costs a musl build from scratch on `main`, hours
after the change that caused it, so what is deleted is pinned here. So is the
part of rust-tests.yml that keeps such a build from repeating: it must fail
rather than be cancelled, and what it compiled must be saved where the next
run looks for it.
"""

from __future__ import annotations

import importlib.util
import re
import unittest
from pathlib import Path

SCRIPTS = Path(__file__).resolve().parent
RUST_TESTS = SCRIPTS.parent / "workflows" / "rust-tests.yml"

spec = importlib.util.spec_from_file_location(
    "prune_superseded_caches", SCRIPTS / "prune-superseded-caches.py"
)
pruner = importlib.util.module_from_spec(spec)
spec.loader.exec_module(pruner)

MAIN = "refs/heads/main"
OLD_LOCK, NEW_LOCK = "a" * 64, "b" * 64


def full(lock: str, hour: int, ref: str = MAIN) -> dict:
    return entry(f"temps-musl-fast-{lock}", hour, ref)


def partial(lock: str, hour: int, run: int = 1, ref: str = MAIN) -> dict:
    return entry(f"temps-musl-partial-{lock}-{run}-1", hour, ref)


def entry(key: str, hour: int, ref: str = MAIN) -> dict:
    return {"key": key, "ref": ref, "created_at": f"2026-12-03T{hour:02}:00:00Z"}


def deleted(*caches: dict) -> set[str]:
    return {cache["key"] for cache, _reason in pruner.superseded(list(caches))}


class SupersededTests(unittest.TestCase):
    def test_only_the_newest_of_a_family_stays(self) -> None:
        old, new = full(OLD_LOCK, 1), full(NEW_LOCK, 2)
        self.assertEqual(deleted(new, old), {old["key"]})

    def test_a_partial_build_goes_once_a_complete_one_was_saved(self) -> None:
        left, done = partial(NEW_LOCK, 1), full(NEW_LOCK, 2)
        self.assertEqual(deleted(left, done), {left["key"]})

    def test_a_partial_build_never_replaces_a_complete_one(self) -> None:
        self.assertEqual(deleted(full(OLD_LOCK, 1), partial(NEW_LOCK, 2)), set())
        # Not even of the same lockfile: the restore that missed it may have
        # failed for a reason of its own.
        self.assertEqual(deleted(full(NEW_LOCK, 1), partial(NEW_LOCK, 2)), set())

    def test_only_the_newest_partial_build_stays(self) -> None:
        first, second = partial(NEW_LOCK, 1, run=1), partial(NEW_LOCK, 2, run=2)
        self.assertEqual(deleted(first, second), {first["key"]})

    def test_refs_do_not_replace_each_other(self) -> None:
        self.assertEqual(deleted(full(OLD_LOCK, 1), full(NEW_LOCK, 2, "refs/heads/x")), set())
        self.assertEqual(deleted(partial(OLD_LOCK, 1), full(NEW_LOCK, 2, "refs/heads/x")), set())

    def test_tag_refs_go_and_unknown_families_stay(self) -> None:
        tagged = full(OLD_LOCK, 3, "refs/tags/v1.0.0")
        blobs = [entry(f"buildkit-blob-1-sha256:{i}", i) for i in range(3)]
        self.assertEqual(deleted(tagged, *blobs), {tagged["key"]})


class MuslJobTests(unittest.TestCase):
    def setUp(self) -> None:
        text = RUST_TESTS.read_text()
        start = text.index("    name: Build temps Binary (musl)\n")
        following = re.search(r"^  [a-z][a-z0-9-]*:$", text[start:], re.MULTILINE)
        self.job = text[start : start + following.start()] if following else text[start:]

    def step(self, name: str) -> str:
        match = re.search(rf"      - name: {re.escape(name)}\n(.*?)(?=\n      - |\Z)", self.job, re.DOTALL)
        self.assertIsNotNone(match, name)
        return match.group(1)

    def test_the_build_stops_before_github_cancels_the_job(self) -> None:
        job = int(re.search(r"^    timeout-minutes: (\d+)$", self.job, re.MULTILINE).group(1))
        build = self.step("Build temps binary in toolchain container")
        step = int(re.search(r"^        timeout-minutes: (\d+)$", build, re.MULTILINE).group(1))
        # Setup before the build took up to 14 minutes, a save up to 7.
        self.assertGreaterEqual(job - step, 40)
        self.assertLess(job, 360, "the hosted runner's own limit")

    def test_an_unfinished_build_is_saved_where_the_next_run_looks(self) -> None:
        restore = self.step("Restore cargo target dir (musl, fast profile)")
        keys = re.findall(r"^            (temps-musl-\S.*)$", restore, re.MULTILINE)
        save = self.step("Save the unfinished build for the next run")
        saved = re.search(r"^          key: (.*)$", save, re.MULTILINE).group(1)
        self.assertEqual(len(keys), 2)
        self.assertTrue(saved.startswith(keys[0]), (saved, keys))
        # A complete entry is the fallback, and no partial one matches it.
        self.assertEqual(keys[1], "temps-musl-fast-")
        rendered = saved.replace("${{ hashFiles('Cargo.lock', 'Dockerfile') }}", NEW_LOCK)
        rendered = re.sub(r"\$\{\{ github\.run_(id|attempt) \}\}", "1", rendered)
        self.assertRegex(rendered, pruner.PARTIAL)

    def test_only_a_failed_build_on_main_is_saved(self) -> None:
        stop = self.step("Stop the unfinished build")
        for condition in (
            "failure()",
            "steps.musl-build.outcome == 'failure'",
            "github.ref == 'refs/heads/main'",
            "steps.musl-cache.outputs.cache-hit != 'true'",
        ):
            self.assertIn(condition, stop)
        # The container has to be the one the build started.
        self.assertIn("--name temps-musl-build", self.step("Build temps binary in toolchain container"))
        self.assertIn("docker rm --force temps-musl-build", stop)


if __name__ == "__main__":
    unittest.main()
