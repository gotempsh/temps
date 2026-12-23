# SPDX-FileCopyrightText: 2024-2026 Temps Contributors
# SPDX-License-Identifier: MIT OR Apache-2.0

"""Resolve the published tag once for both container checks."""

import hashlib
import json
import subprocess
import sys


def published_digest(image: str) -> str:
    # A manifest contains the digests of its config and layers. An index
    # contains the digests of its children. Neither contains its own digest.
    # Hash the registry bytes verbatim, preserving whitespace and line endings.
    raw = subprocess.check_output(
        ["docker", "buildx", "imagetools", "inspect", "--raw", image],
        timeout=120,
    )
    document = json.loads(raw)
    if not isinstance(document, dict) or document.get("schemaVersion") != 2:
        raise ValueError(f"Unexpected image schema for {image}")
    manifests = document.get("manifests")
    is_index = isinstance(manifests, list) and bool(manifests)
    is_manifest = isinstance(document.get("config"), dict) and isinstance(document.get("layers"), list)
    if not (is_index or is_manifest):
        raise ValueError(f"Expected a published manifest or index for {image}")
    return "sha256:" + hashlib.sha256(raw).hexdigest()


if __name__ == "__main__":
    print(published_digest(sys.argv[1]))
