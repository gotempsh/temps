#!/usr/bin/env python3
# SPDX-FileCopyrightText: 2024-2026 Temps Contributors
# SPDX-License-Identifier: MIT OR Apache-2.0

"""Regression tests for check_migration_order.py."""

from __future__ import annotations

import contextlib
import io
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))

import check_migration_order as check  # noqa: E402

BASE = {
    "m20261216_000001_webhook_outbox",
    "m20261218_000001_ai_usage_logs_write_id",
}


class MisorderedTests(unittest.TestCase):
    def test_a_migration_added_after_the_newest_passes(self) -> None:
        current = BASE | {"m20261221_000001_later", "m20261221_000002_later_still"}
        self.assertEqual(check.misordered(BASE, current), [])

    def test_a_migration_added_before_the_newest_is_reported(self) -> None:
        current = BASE | {"m20261217_000001_earlier", "m20261221_000001_later"}
        self.assertEqual(
            check.misordered(BASE, current),
            [("m20261217_000001_earlier", "m20261218_000001_ai_usage_logs_write_id")],
        )

    def test_the_same_stamp_sorts_by_name(self) -> None:
        current = BASE | {"m20261218_000001_access_model"}
        self.assertEqual(
            check.misordered(BASE, current),
            [("m20261218_000001_access_model", "m20261218_000001_ai_usage_logs_write_id")],
        )

    def test_nothing_added_passes(self) -> None:
        self.assertEqual(check.misordered(BASE, set(BASE)), [])

    def test_only_migration_files_count(self) -> None:
        self.assertEqual(
            check.migration_names(
                ["mod.rs", "order_exceptions.txt", "m20261218_000001_ai_usage_logs_write_id.rs"]
            ),
            {"m20261218_000001_ai_usage_logs_write_id"},
        )


class MainTests(unittest.TestCase):
    def git(self, root: Path, *args: str) -> None:
        subprocess.run(["git", *args], cwd=root, check=True, capture_output=True)

    def repo(self, root: Path) -> Path:
        directory = root / check.MIGRATION_DIR
        directory.mkdir(parents=True)
        for name in ["mod.rs", *(f"{name}.rs" for name in BASE)]:
            (directory / name).write_text("// migration\n", encoding="utf-8")
        self.git(root, "init", "-q")
        self.git(root, "add", ".")
        self.git(
            root,
            "-c", "user.name=Test",
            "-c", "user.email=test@example.com",
            "commit", "-q", "-m", "base",
        )
        return directory

    def run_check(self, root: Path) -> tuple[int, str]:
        stderr = io.StringIO()
        with contextlib.redirect_stderr(stderr), contextlib.redirect_stdout(io.StringIO()):
            status = check.main(["--base", "HEAD", "--root", str(root)])
        return status, stderr.getvalue()

    def test_a_branch_whose_migration_sorts_too_early_fails(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            directory = self.repo(root)
            (directory / "m20261217_000001_earlier.rs").write_text("// new\n", encoding="utf-8")
            status, stderr = self.run_check(root)
            self.assertEqual(status, 1)
            self.assertIn("m20261217_000001_earlier sorts before", stderr)

    def test_a_branch_whose_migration_sorts_last_passes(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            directory = self.repo(root)
            (directory / "m20261221_000001_later.rs").write_text("// new\n", encoding="utf-8")
            status, stderr = self.run_check(root)
            self.assertEqual(status, 0, stderr)

    def test_an_unknown_base_is_an_error_not_a_pass(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            self.repo(root)
            stderr = io.StringIO()
            with contextlib.redirect_stderr(stderr):
                status = check.main(["--base", "no-such-ref", "--root", str(root)])
            self.assertEqual(status, 2)
            self.assertIn("cannot list the migrations of no-such-ref", stderr.getvalue())


if __name__ == "__main__":
    unittest.main()
