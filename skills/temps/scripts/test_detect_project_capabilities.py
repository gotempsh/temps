#!/usr/bin/env python3
# SPDX-FileCopyrightText: 2024-2026 Temps Contributors
# SPDX-License-Identifier: MIT OR Apache-2.0

"""Regression tests for the read-only capability detector."""

from __future__ import annotations

import json
import os
import shlex
import shutil
import subprocess
import sys
import tempfile
import threading
import unittest
from pathlib import Path
from typing import Any, cast

from detect_project_capabilities import detect


class CapabilityDetectorTests(unittest.TestCase):
    def test_skill_uses_installed_detector_from_an_unrelated_project(self) -> None:
        skill = Path(__file__).resolve().parents[1]
        template = "/absolute/path/to/temps"
        script = "scripts/detect_project_capabilities.py"
        instructions = (skill / "SKILL.md").read_text(encoding="utf-8")
        commands = [
            line for line in instructions.splitlines()
            if "detect_project_capabilities.py" in line
        ]
        self.assertEqual(len(commands), 1)

        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory).resolve()
            installed = root / "installed skills" / "temps"
            (installed / "scripts").mkdir(parents=True)
            shutil.copyfile(skill / script, installed / script)
            project = root / "unrelated app"
            project.mkdir()
            (project / "Example.csproj").write_text("<Project />", encoding="utf-8")

            # The documented argument must remain one absolute path even
            # when the installation directory contains spaces.
            words = shlex.split(commands[0].replace(template, str(installed)))
            self.assertEqual(words, ["python3", "-I", str(installed / script), "--root", "."])
            result = subprocess.run(
                [sys.executable, *words[1:]],
                cwd=project,
                capture_output=True,
                text=True,
                check=True,
                timeout=10,
            )
            report = json.loads(result.stdout)
            self.assertEqual(report["root"], str(project))
            self.assertIn("dotnet", [item["name"] for item in report["frameworks"]])

    def test_dependency_without_initialization_is_partial(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            (root / "package.json").write_text(
                '{"dependencies":{"@sentry/nextjs":"1.0.0"}}', encoding="utf-8"
            )

            result = detect(root)

            self.assertEqual(result["capabilities"]["error_tracking"]["status"], "partial")

    def test_source_initialization_is_configured(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            (root / "package.json").write_text(
                '{"dependencies":{"@opentelemetry/sdk-node":"1.0.0"}}', encoding="utf-8"
            )
            (root / "instrumentation.ts").write_text(
                "const sdk = new NodeSDK({}); sdk.start();", encoding="utf-8"
            )

            result = detect(root)

            self.assertEqual(result["capabilities"]["tracing"]["status"], "configured")

    def test_environment_placeholder_is_not_configuration(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            (root / "compose.yaml").write_text(
                "environment:\n  SENTRY_DSN: ${SENTRY_DSN}\n  OTEL_EXPORTER_OTLP_ENDPOINT: ${OTEL_ENDPOINT}\n",
                encoding="utf-8",
            )

            result = detect(root)

            self.assertEqual(result["capabilities"]["error_tracking"]["status"], "missing")
            self.assertEqual(result["capabilities"]["tracing"]["status"], "missing")

    def test_dotnet_project_is_detected_by_suffix(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            (root / "Example.csproj").write_text("<Project />", encoding="utf-8")

            result = detect(root)

            self.assertIn("dotnet", [item["name"] for item in result["frameworks"]])

    def test_symlinked_file_outside_root_is_not_read(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            workspace = Path(directory)
            root = workspace / "project"
            root.mkdir()
            outside = workspace / "outside.ts"
            outside.write_text("Sentry.init({});", encoding="utf-8")
            (root / "instrumentation.ts").symlink_to(outside)

            result = detect(root)

            self.assertEqual(result["capabilities"]["error_tracking"]["status"], "missing")
            self.assertEqual(
                result["capabilities"]["error_tracking"]["initialization_evidence"],
                [],
            )

    def test_symlinked_directory_outside_root_is_not_read(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            workspace = Path(directory)
            root = workspace / "project"
            root.mkdir()
            outside = workspace / "outside"
            outside.mkdir()
            (outside / "package.json").write_text(
                '{"dependencies":{"@sentry/nextjs":"1.0.0"}}', encoding="utf-8"
            )
            (root / "linked").symlink_to(outside, target_is_directory=True)

            result = detect(root)

            self.assertEqual(result["capabilities"]["error_tracking"]["status"], "missing")

    @unittest.skipUnless(hasattr(os, "mkfifo"), "FIFO files are not supported")
    def test_named_pipe_is_ignored_without_blocking(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            os.mkfifo(root / "package.json")
            outcome: dict[str, object] = {}

            def run_detection() -> None:
                outcome["result"] = detect(root)

            detector = threading.Thread(target=run_detection, daemon=True)
            detector.start()
            detector.join(timeout=1)

            self.assertFalse(detector.is_alive(), "capability detection blocked on a FIFO")
            result = cast(dict[str, Any], outcome["result"])
            self.assertIsInstance(result, dict)
            self.assertEqual(
                result["capabilities"]["error_tracking"]["status"],
                "missing",
            )


if __name__ == "__main__":
    unittest.main()
