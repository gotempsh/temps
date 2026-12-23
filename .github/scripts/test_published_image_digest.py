# SPDX-FileCopyrightText: 2024-2026 Temps Contributors
# SPDX-License-Identifier: MIT OR Apache-2.0

import hashlib
import json
import subprocess
import unittest
from unittest.mock import patch

from published_image_digest import published_digest


IMAGE = "registry.example.invalid/app:latest"


class PublishedImageDigestTests(unittest.TestCase):
    def check_document(self, document):
        # Formatting is part of the digest. Re-serializing the parsed JSON or
        # stripping the final newline would resolve a different reference.
        raw = json.dumps(document, indent=2).encode() + b"\n"
        with patch("subprocess.check_output", return_value=raw) as inspect:
            self.assertEqual(published_digest(IMAGE), "sha256:" + hashlib.sha256(raw).hexdigest())
        inspect.assert_called_once_with(
            ["docker", "buildx", "imagetools", "inspect", "--raw", IMAGE], timeout=120
        )

    def test_single_platform_uses_the_manifest_not_the_config(self):
        self.check_document({
            "schemaVersion": 2,
            "mediaType": "application/vnd.oci.image.manifest.v1+json",
            "config": {"digest": "sha256:" + "c" * 64},
            "layers": [{"digest": "sha256:" + "d" * 64}],
        })

    def test_multi_platform_uses_the_whole_index(self):
        self.check_document({
            "schemaVersion": 2,
            "mediaType": "application/vnd.oci.image.index.v1+json",
            "manifests": [
                {"digest": "sha256:" + "a" * 64, "platform": {"architecture": "amd64"}},
                {"digest": "sha256:" + "b" * 64, "platform": {"architecture": "arm64"}},
            ],
        })

    def test_invalid_or_missing_documents_do_not_produce_a_digest(self):
        for raw in (b"", b"{}", b'{"schemaVersion": 2, "manifests": []}'):
            with self.subTest(raw=raw), patch("subprocess.check_output", return_value=raw):
                with self.assertRaises(ValueError):
                    published_digest(IMAGE)

    def test_failed_lookup_stops_the_workflow(self):
        failure = subprocess.CalledProcessError(1, "docker")
        with patch("subprocess.check_output", side_effect=failure):
            with self.assertRaises(subprocess.CalledProcessError):
                published_digest(IMAGE)


if __name__ == "__main__":
    unittest.main()
