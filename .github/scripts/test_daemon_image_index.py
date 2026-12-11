# SPDX-FileCopyrightText: 2024-2026 Temps Contributors
# SPDX-License-Identifier: MIT OR Apache-2.0

"""daemon-image-index.sh tags a daemon image only when both architectures passed."""
import hashlib
import os
from pathlib import Path
import subprocess
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[2]
SCRIPT = ROOT / ".github/scripts/daemon-image-index.sh"
REPOSITORY = "ghcr.io/example/temps-sandbox-python"
AMD64 = "sha256:" + "a" * 64
ARM64 = "sha256:" + "b" * 64
INDEX = "sha256:" + "c" * 64


class DaemonImageIndexTests(unittest.TestCase):
    def run_script(self, digests, publish="true", tags=f"{REPOSITORY}:daemon-rev,{REPOSITORY}:0.3.2-beta", inspect=INDEX):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            (root / "digests").mkdir()
            for arch, digest in digests.items():
                (root / "digests" / arch).write_text(digest + "\n")
            calls = root / "calls"
            docker = root / "docker"
            # Records every call; `imagetools create` writes $INSPECT as the
            # created index's digest to its --metadata-file, as buildx does.
            docker.write_text(
                '#!/bin/sh\nprintf "%s\\n" "$*" >> "$CALLS"\n'
                'if [ "$3" = "create" ] && [ "$4" = "--metadata-file" ]; then\n'
                '  printf \'{"containerimage.descriptor": {"digest": "%s"}}\' "$INSPECT" > "$5"\n'
                'fi\n'
            )
            docker.chmod(0o700)
            output = root / "output"
            env = dict(
                os.environ,
                PATH=f"{root}{os.pathsep}{os.environ['PATH']}",
                CALLS=str(calls),
                INSPECT=inspect,
                IMAGE_REPOSITORY=REPOSITORY,
                PUBLISH=publish,
                GITHUB_OUTPUT=str(output),
            )
            # Never inherit TAGS from the developer's environment.
            env.pop("TAGS", None)
            if tags is not None:
                env["TAGS"] = tags
            result = subprocess.run(["bash", str(SCRIPT), str(root / "digests")], env=env, capture_output=True, text=True)
            return (
                result,
                calls.read_text().splitlines() if calls.exists() else [],
                output.read_text() if output.exists() else "",
            )

    def test_publishes_one_index_of_both_architectures_under_every_tag(self):
        result, calls, output = self.run_script({"amd64": AMD64, "arm64": ARM64})
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(len(calls), 1)
        self.assertRegex(calls[0], r"^buildx imagetools create --metadata-file \S+ ")
        self.assertTrue(calls[0].endswith(
            f" --tag {REPOSITORY}:daemon-rev --tag {REPOSITORY}:0.3.2-beta "
            f"{REPOSITORY}@{AMD64} {REPOSITORY}@{ARM64}"
        ))
        self.assertNotIn("inspect", "\n".join(calls))
        self.assertEqual(output, f"digest={INDEX}\n")

    def test_a_missing_architecture_tags_nothing(self):
        for present in ({"amd64": AMD64}, {"arm64": ARM64}, {}):
            with self.subTest(present=sorted(present)):
                result, calls, output = self.run_script(present)
                self.assertNotEqual(result.returncode, 0)
                self.assertIn("No verified linux/", result.stderr)
                self.assertEqual(calls, [])
                self.assertEqual(output, "")

    def test_an_invalid_digest_tags_nothing(self):
        for digest in ("", "sha256:bad", "latest", "sha256:" + "A" * 64):
            with self.subTest(digest=digest):
                result, calls, output = self.run_script({"amd64": AMD64, "arm64": digest})
                self.assertNotEqual(result.returncode, 0)
                self.assertIn("Invalid linux/arm64 digest", result.stderr)
                self.assertEqual(calls, [])
                self.assertEqual(output, "")

    def test_publishing_needs_a_tag(self):
        for tags in (None, "", ","):
            with self.subTest(tags=tags):
                result, calls, output = self.run_script({"amd64": AMD64, "arm64": ARM64}, tags=tags)
                self.assertNotEqual(result.returncode, 0)
                self.assertEqual(calls, [])
                self.assertEqual(output, "")

    def test_an_unresolvable_index_digest_fails(self):
        result, _, output = self.run_script({"amd64": AMD64, "arm64": ARM64}, inspect="not-a-digest")
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("Cannot read the digest of the index just published", result.stderr)
        self.assertEqual(output, "")

    def test_a_dry_run_touches_no_registry_and_records_a_stable_digest(self):
        result, calls, output = self.run_script({"amd64": AMD64, "arm64": ARM64}, publish="false", tags=None)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(calls, [])
        expected = hashlib.sha256(f"{REPOSITORY}@{AMD64}\n{REPOSITORY}@{ARM64}\n".encode()).hexdigest()
        self.assertEqual(output, f"digest=sha256:{expected}\n")

    def test_a_dry_run_still_needs_both_architectures(self):
        result, calls, output = self.run_script({"amd64": AMD64}, publish="false")
        self.assertNotEqual(result.returncode, 0)
        self.assertEqual(calls, [])
        self.assertEqual(output, "")


if __name__ == "__main__":
    unittest.main()
