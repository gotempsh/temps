# SPDX-FileCopyrightText: 2024-2026 Temps Contributors
# SPDX-License-Identifier: MIT OR Apache-2.0

"""Published runtime digests must fail closed before keyless signing."""
import os
from pathlib import Path
import re
import subprocess
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[2]
WORKFLOWS = ["release.yml", "daemon-images.yml", "sandbox-images-beta.yml", "mariadb-walg-image.yml", "database-images.yml"]
STEP = re.compile(r"      - name: Sign published (?:runtime )?image digest\n(.*?)(?=\n      - name:|\n  [a-z]|\Z)", re.S)
DIGEST = "sha256:" + "a" * 64
# A fake cosign that answers each call with the next "<exit code>|<output>" line of $RESPONSES.
FAKE_COSIGN = """#!/bin/sh
printf "%s\\n" "$*" >> "$CALLS"
count=$(wc -l < "$CALLS")
response=$(sed -n "${count}p" "$RESPONSES")
printf "%s\\n" "${response#*|}" >&2
exit "${response%%|*}"
"""


def signing_steps():
    for workflow in WORKFLOWS:
        source = (ROOT / ".github/workflows" / workflow).read_text()
        for step in STEP.findall(source):
            script = step.split("        run: |\n", 1)[1]
            script = "\n".join(line[10:] for line in script.splitlines() if line.startswith("          "))
            yield workflow, step, script


class RuntimeImageSigningTests(unittest.TestCase):
    def sign(self, script, digest, responses):
        """Runs one signing step; returns its result and the cosign calls it made."""
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            calls = root / "calls"
            (root / "responses").write_text("".join(f"{line}\n" for line in responses))
            cosign = root / "cosign"
            cosign.write_text(FAKE_COSIGN)
            cosign.chmod(0o700)
            env = dict(
                os.environ,
                PATH=directory + os.pathsep + os.environ["PATH"],
                CALLS=str(calls),
                RESPONSES=str(root / "responses"),
                IMAGE_REPOSITORY="ghcr.io/example/runtime",
                IMAGE_TAG="15",
                IMAGE_DIGEST=digest,
                GITHUB_STEP_SUMMARY=str(root / "summary"),
                COSIGN_RETRY_SECONDS="0",
            )
            result = subprocess.run(["bash", "-euc", script], env=env, capture_output=True, text=True)
            return result, calls.read_text().splitlines() if calls.exists() else []

    def test_every_signing_step_is_covered(self):
        self.assertEqual(len(list(signing_steps())), 7)

    def test_published_digest_steps_reject_invalid_inputs_and_sign_immutable_refs(self):
        for workflow, step, script in signing_steps():
            with self.subTest(workflow=workflow):
                self.assertIn("        if:", step)
                self.assertIn("IMAGE_DIGEST: ${{ steps.", step)
                for digest in ["", "sha256:bad", "tag:latest"]:
                    result, calls = self.sign(script, digest, ["0|signed"])
                    self.assertNotEqual(result.returncode, 0)
                    self.assertEqual(calls, [])
                result, calls = self.sign(script, DIGEST, ["0|signed"])
                self.assertEqual(result.returncode, 0, result.stderr)
                self.assertEqual(calls, ["sign --yes ghcr.io/example/runtime@" + DIGEST])

    def test_a_sigstore_outage_is_retried_until_signing_succeeds(self):
        outage = '1|error signing bundle: Post "https://rekor.sigstore.dev/api/v1/log/entries": giving up after 2 attempt(s): status 500: {"code":500,"message":"unexpected result from transparency log"}'
        for workflow, _, script in signing_steps():
            # Fulcio's client gives up after two 503s with this error instead of the status.
            fulcio = "1|getting signer: getting key from Fulcio: retrieving cert: http: read on closed response body"
            for responses in ([outage, "0|signed"], [outage, "1|net/http: TLS handshake timeout", outage, "0|signed"], [fulcio, "0|signed"]):
                with self.subTest(workflow=workflow, attempts=len(responses)):
                    result, calls = self.sign(script, DIGEST, responses)
                    self.assertEqual(result.returncode, 0, result.stderr)
                    self.assertEqual(len(calls), len(responses))
                    self.assertIn("Sigstore was unavailable", result.stderr)

    def test_a_lasting_outage_fails_after_four_attempts(self):
        for workflow, _, script in signing_steps():
            with self.subTest(workflow=workflow):
                result, calls = self.sign(script, DIGEST, ["1|status 503: service unavailable"] * 6)
                self.assertNotEqual(result.returncode, 0)
                self.assertEqual(len(calls), 4)

    def test_authentication_and_other_errors_are_not_retried(self):
        for workflow, _, script in signing_steps():
            for response in ("1|getting OIDC token: 401 Unauthorized", "1|signing: image not found: MANIFEST_UNKNOWN", "1|"):
                with self.subTest(workflow=workflow, response=response):
                    result, calls = self.sign(script, DIGEST, [response, "0|signed"])
                    self.assertNotEqual(result.returncode, 0)
                    self.assertEqual(len(calls), 1)


if __name__ == "__main__":
    unittest.main()
