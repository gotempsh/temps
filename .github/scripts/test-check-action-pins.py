#!/usr/bin/env python3
# SPDX-FileCopyrightText: 2024-2026 Temps Contributors
# SPDX-License-Identifier: MIT OR Apache-2.0

"""Tests for check-action-pins.py."""

from __future__ import annotations

import contextlib
import importlib.util
import io
import tempfile
import unittest
from pathlib import Path

SPEC = importlib.util.spec_from_file_location("check_action_pins", Path(__file__).with_name("check-action-pins.py"))
assert SPEC and SPEC.loader
pins = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(pins)

SHA = "0123456789abcdef0123456789abcdef01234567"


class ActionPinTests(unittest.TestCase):
    def check(self, *uses: str, path: str = ".github/workflows/ci.yml") -> tuple[int, str]:
        with tempfile.TemporaryDirectory() as tmp:
            file = Path(tmp) / path
            file.parent.mkdir(parents=True)
            file.write_text("steps:\n" + "".join(f"{line}\n" for line in uses), encoding="utf-8")
            errors = io.StringIO()
            with contextlib.redirect_stdout(io.StringIO()), contextlib.redirect_stderr(errors):
                return pins.main(Path(tmp)), errors.getvalue()

    def test_a_commit_with_its_version_passes(self) -> None:
        code, errors = self.check(
            f"  - uses: owner/action@{SHA} # v2.1.0",
            f"    uses: owner/repo/sub/path@{SHA} # v6",
            f"    uses: 'owner/action@{SHA}' # v2",
        )
        self.assertEqual((code, errors), (0, ""))

    def test_tags_branches_and_short_commits_fail(self) -> None:
        for reference in ("v2", "v2.1.0", "main", "release/v1", SHA[:12], f"{SHA}0", SHA.upper()):
            for line in (f"  - uses: owner/action@{reference} # v2", f"    uses: 'owner/action@{reference}'"):
                with self.subTest(line=line):
                    code, errors = self.check(line)
                    self.assertEqual(code, 1)
                    self.assertIn("ci.yml:2: owner/action@", errors)

    def test_an_action_without_a_reference_fails(self) -> None:
        self.assertEqual(self.check("  - uses: owner/action")[0], 1)

    def test_a_commit_without_its_version_fails(self) -> None:
        code, errors = self.check(f"  - uses: owner/action@{SHA}")
        self.assertEqual(code, 1)
        self.assertIn("which version", errors)

    def test_paths_in_this_repository_pass(self) -> None:
        self.assertEqual(self.check("    uses: ./.github/workflows/other.yml")[0], 0)
        self.assertEqual(self.check("  - uses: ./.github/actions/setup")[0], 0)

    def test_paths_that_are_not_read_fail(self) -> None:
        for path in ("./tools/setup", "./.github/actions/../../tools/setup", "./"):
            with self.subTest(path=path):
                code, errors = self.check(f"  - uses: {path}")
                self.assertEqual(code, 1)
                self.assertIn("would not be checked", errors)

    def test_links_fail(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            (root / "tools").mkdir()
            (root / "tools/action.yml").write_text("steps:\n  - uses: owner/action@v1\n", encoding="utf-8")
            (root / ".github/workflows").mkdir(parents=True)
            (root / ".github/workflows/ci.yml").write_text("  - uses: ./.github/actions/setup\n", encoding="utf-8")
            for link, target in ((".github/actions", "../tools"), (".github/actions/setup", "../../tools")):
                with self.subTest(link=link):
                    (root / link).parent.mkdir(exist_ok=True)
                    (root / link).symlink_to(target, target_is_directory=True)
                    errors = io.StringIO()
                    with contextlib.redirect_stdout(io.StringIO()), contextlib.redirect_stderr(errors):
                        self.assertEqual(pins.main(root), 1)
                    self.assertIn(f"{link} is a link", errors.getvalue())
                    (root / link).unlink()

    def test_images_need_a_digest(self) -> None:
        self.assertEqual(self.check("  - uses: docker://alpine:3")[0], 1)
        self.assertEqual(self.check(f"  - uses: docker://alpine@sha256:{'a' * 64}")[0], 0)

    def test_composite_actions_are_read_too(self) -> None:
        self.assertEqual(self.check("    - uses: owner/action@v1", path=".github/actions/setup/action.yaml")[0], 1)

    def test_other_ways_to_write_a_step_are_not_passed_over(self) -> None:
        for lines in (
            ("  - {uses: owner/action@v1}",),
            (f"  - {{name: x, uses: owner/action@{SHA}}}",),
            ("  - {name: x, 'uses': owner/action@v1}",),
            ("  - uses: &step owner/action@v1",),
            ("  - uses: *step",),
            ("  - uses:", "      owner/action@v1"),
            ("  - uses: >-", "      owner/action@v1"),
            ("  - ? uses", "    : owner/action@v1"),
        ):
            with self.subTest(lines=lines):
                code, errors = self.check(*lines)
                self.assertEqual(code, 1)
                self.assertIn("ci.yml:2:", errors)

    def test_comments_and_scripts_are_ignored(self) -> None:
        code, errors = self.check(
            "  # - uses: owner/action@v1",
            "  - name: Setup # uses: owner/action@v1",
            "    run: |",
            "      cat <<EOF",
            "",
            "      - uses: owner/action@v1",
            "      EOF",
            "  - run: >- # folded",
            "      echo uses: owner/action@v1",
            f"  - uses: owner/action@{SHA} # v1",
        )
        self.assertEqual((code, errors), (0, ""))

    def test_finding_no_workflow_files_fails(self) -> None:
        code, errors = self.check("  - uses: owner/action@v1", path="elsewhere/ci.yml")
        self.assertEqual(code, 1)
        self.assertIn("nothing was checked", errors)

    def test_a_step_after_a_script_is_read_again(self) -> None:
        for step in ("  - uses: owner/action@v1", "    uses: owner/action@v1"):
            with self.subTest(step=step):
                code, errors = self.check("  - run: |", "      echo hello", "", step)
                self.assertEqual(code, 1)
                self.assertIn("ci.yml:5:", errors)


if __name__ == "__main__":
    unittest.main()
