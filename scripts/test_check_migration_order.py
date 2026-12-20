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


def order(names: set[str], exceptions: str = "") -> list[str]:
    return check.registry(names, check.parse_exceptions(exceptions))


class MisorderedTests(unittest.TestCase):
    def test_a_migration_added_after_the_newest_passes(self) -> None:
        current = BASE | {"m20261221_000001_later", "m20261221_000002_later_still"}
        self.assertEqual(check.misordered(order(BASE), order(current)), [])

    def test_a_migration_added_before_the_newest_is_reported(self) -> None:
        current = BASE | {"m20261217_000001_earlier", "m20261221_000001_later"}
        self.assertEqual(
            check.misordered(order(BASE), order(current)),
            [("m20261217_000001_earlier", "m20261218_000001_ai_usage_logs_write_id")],
        )

    def test_the_same_stamp_sorts_by_name(self) -> None:
        current = BASE | {"m20261218_000001_access_model"}
        self.assertEqual(
            check.misordered(order(BASE), order(current)),
            [("m20261218_000001_access_model", "m20261218_000001_ai_usage_logs_write_id")],
        )

    def test_nothing_added_passes(self) -> None:
        self.assertEqual(check.misordered(order(BASE), order(set(BASE))), [])

    def test_only_migration_files_count(self) -> None:
        self.assertEqual(
            check.migration_names(
                ["mod.rs", "order_exceptions.txt", "m20261218_000001_ai_usage_logs_write_id.rs"]
            ),
            {"m20261218_000001_ai_usage_logs_write_id"},
        )

    def test_the_exceptions_order_the_registry_as_the_rust_build_does(self) -> None:
        names = BASE | {"m20261217_000001_moved"}
        exceptions = (
            "# shipped history\n"
            "after m20261218_000001_ai_usage_logs_write_id:\n"
            "    m20261217_000001_moved\n"
        )
        self.assertEqual(
            order(names, exceptions),
            [
                "m20261216_000001_webhook_outbox",
                "m20261218_000001_ai_usage_logs_write_id",
                "m20261217_000001_moved",
            ],
        )

    def test_a_migration_an_exception_places_early_is_reported(self) -> None:
        # It sorts last by name, but an exception runs it before a base one.
        current = BASE | {"m20261221_000001_later"}
        exceptions = "after m20261216_000001_webhook_outbox:\n    m20261221_000001_later\n"
        self.assertEqual(
            check.misordered(order(BASE), order(current, exceptions)),
            [("m20261221_000001_later", "m20261218_000001_ai_usage_logs_write_id")],
        )

    def test_a_base_migration_an_exception_runs_last_is_not_overtaken(self) -> None:
        # The base runs an older-stamped migration last; a new one stamped
        # between them still runs after it, as the registry has it.
        base = BASE | {"m20261217_000001_moved"}
        base_exceptions = (
            "after m20261218_000001_ai_usage_logs_write_id:\n    m20261217_000001_moved\n"
        )
        current = base | {"m20261219_000001_new"}
        self.assertEqual(
            check.misordered(order(base, base_exceptions), order(current, base_exceptions)),
            [],
        )
        early = base | {"m20261217_000000_new"}
        self.assertEqual(
            check.misordered(order(base, base_exceptions), order(early, base_exceptions)),
            [("m20261217_000000_new", "m20261217_000001_moved")],
        )

    def test_a_moved_base_migration_is_reported(self) -> None:
        moved = "after m20261218_000001_ai_usage_logs_write_id:\n    m20261216_000001_webhook_outbox\n"
        problems = check.misordered(order(BASE), order(BASE, moved))
        self.assertEqual(
            problems,
            [("m20261216_000001_webhook_outbox", "m20261218_000001_ai_usage_logs_write_id")],
        )

    def test_a_branch_behind_the_base_is_not_reported(self) -> None:
        older = {"m20261216_000001_webhook_outbox"}
        self.assertEqual(check.misordered(order(BASE), order(older)), [])
        self.assertEqual(
            check.misordered(order(BASE), order(older | {"m20261221_000001_later"})), []
        )

    def test_a_gap_in_the_base_order_is_reported(self) -> None:
        base = BASE | {"m20261219_000001_newest"}
        current = {"m20261216_000001_webhook_outbox", "m20261219_000001_newest"}
        self.assertEqual(
            check.misordered(order(base), order(current)),
            [("m20261218_000001_ai_usage_logs_write_id", "m20261219_000001_newest")],
        )

    def test_a_malformed_exceptions_file_is_an_error(self) -> None:
        with self.assertRaises(ValueError):
            check.parse_exceptions("before m20261216_000001_webhook_outbox:\n")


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
            self.assertIn("m20261217_000001_earlier runs before", stderr)

    def test_a_branch_whose_migration_sorts_last_passes(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            directory = self.repo(root)
            (directory / "m20261221_000001_later.rs").write_text("// new\n", encoding="utf-8")
            status, stderr = self.run_check(root)
            self.assertEqual(status, 0, stderr)

    def test_the_base_exceptions_file_is_read_from_the_base(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            directory = self.repo(root)
            (directory / "m20261221_000001_later.rs").write_text("// new\n", encoding="utf-8")
            (directory / check.EXCEPTIONS_FILE).write_text(
                "after m20261216_000001_webhook_outbox:\n    m20261221_000001_later\n",
                encoding="utf-8",
            )
            status, stderr = self.run_check(root)
            self.assertEqual(status, 1)
            self.assertIn(
                "m20261221_000001_later runs before m20261218_000001_ai_usage_logs_write_id",
                stderr,
            )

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
