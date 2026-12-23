# SPDX-FileCopyrightText: 2024-2026 Temps Contributors
# SPDX-License-Identifier: MIT OR Apache-2.0

"""Exercise the skill workflow's selection and gate without installing a scanner."""

import os
from pathlib import Path
import subprocess
import tempfile
from textwrap import dedent
import unittest

WORKFLOW = (Path(__file__).resolve().parents[1] / "workflows/skill-security.yml").read_text()
SELECT, REST = WORKFLOW.split("\n  skill-security:\n", 1)
SCAN, REST = REST.split("\n  skill-validation:\n", 1)
VALIDATE, GATE = REST.split("\n  skill-security-gate:\n", 1)


class SkillSecurityWorkflowTests(unittest.TestCase):
    def test_scanner_uses_base_dependencies_and_separate_candidate_tree(self):
        self.assertIn("github.event.pull_request.base.sha", SCAN)
        self.assertIn("github.event.merge_group.base_sha", SCAN)
        self.assertIn("--requirement scanner-inputs/.github/skill-scanner-requirements.txt", SCAN)
        self.assertLess(SCAN.index("--require-hashes"), SCAN.index("path: candidate"))
        self.assertIn('skill-scanner scan "candidate/$SKILL_PATH"', SCAN)
        self.assertIn("--fail-on-severity high", SCAN)
        for script in ("validate_skill.py", "generate_command_references.py", "test_platform_setup_skill.py"):
            self.assertNotIn(script, SCAN)
            self.assertIn(script, VALIDATE)
        self.assertIn("      - skill-security\n", VALIDATE)
        self.assertIn("      - skill-validation\n", GATE)

    def test_selection_requests_extra_checks_only_for_tested_skills(self):
        script = dedent(SELECT.split("        run: |\n", 1)[1])
        for skill, expected in (("other", "false"), ("temps", "true"), ("temps-platform-setup", "true")):
            with self.subTest(skill=skill), tempfile.TemporaryDirectory() as root:
                directory = Path(root) / "skills" / skill
                directory.mkdir(parents=True)
                (directory / "SKILL.md").write_text("fixture")
                output = Path(root) / "output"
                subprocess.run(["bash", "-c", script], check=True, cwd=root, env={
                    **os.environ, "EVENT_NAME": "schedule", "GITHUB_OUTPUT": str(output),
                })
                self.assertIn(f"validation-required={expected}", output.read_text().splitlines())

    def test_gate_requires_scan_and_any_selected_validation(self):
        script = dedent(GATE.split("        run: |\n", 1)[1])
        for paths, scan, required, validation, passed in (
            ("[]", "skipped", "false", "skipped", True),
            ('["skills/other"]', "success", "false", "skipped", True),
            ('["skills/temps"]', "failure", "true", "skipped", False),
            ('["skills/temps"]', "success", "true", "skipped", False),
            ('["skills/temps"]', "success", "true", "failure", False),
            ('["skills/temps"]', "success", "true", "success", True),
        ):
            with self.subTest(paths=paths, scan=scan, validation=validation):
                result = subprocess.run(["bash", "-c", script], capture_output=True, env={
                    **os.environ, "DISCOVERY_RESULT": "success", "SCAN_MODE": "changed",
                    "SKILL_PATHS": paths, "SCAN_RESULT": scan,
                    "VALIDATION_REQUIRED": required, "VALIDATION_RESULT": validation,
                })
                self.assertEqual(result.returncode, 0 if passed else 1, result.stderr)


if __name__ == "__main__":
    unittest.main()
