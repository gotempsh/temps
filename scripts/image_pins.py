#!/usr/bin/env python3
# SPDX-FileCopyrightText: 2024-2026 Temps Contributors
# SPDX-License-Identifier: MIT OR Apache-2.0
"""Keep the digests of the images Temps runs current and correct.

The table is `crates/temps-image-pins/src/images.rs`, one image per line.

  --check    offline: the table is well formed, and every other file that has
             to repeat a digest repeats the same one
  --verify   ask each registry: the digest exists, without a login, and covers
             linux/amd64 and linux/arm64
  --update   resolve every tag again and write the digests that changed
  --changed-since REF
             with --verify: do nothing unless the table differs from REF

An image without a tag is published for use by digest only. --update leaves it
alone: put the new digest in by hand, as its release workflow prints it.
"""

from __future__ import annotations

import argparse
import json
import re
import subprocess
import sys
import time
import urllib.error
import urllib.parse
import urllib.request
from pathlib import Path
from typing import NamedTuple

ROOT = Path(__file__).resolve().parent.parent
TABLE = "crates/temps-image-pins/src/images.rs"
# Files outside the Rust workspace that repeat a pinned digest.
COPIES = {
    "web/src/components/forms/ServiceTypePresets-shared.tsx": "ghcr.io/gotempsh/mariadb-walg",
}
REQUIRED_PLATFORMS = {"linux/amd64", "linux/arm64"}
ENTRY = re.compile(
    r'^    (?P<name>[A-Z][A-Z0-9_]*) = (?P<use>Service|Helper) "(?P<repo>[^"]+)"'
    r'(?:: "(?P<tag>[^"]+)")? @ "(?P<digest>[^"]*)", "(?P<purpose>[^"]+)";$'
)
DIGEST = re.compile(r"sha256:[0-9a-f]{64}")
MANIFEST_TYPES = ", ".join(
    (
        "application/vnd.oci.image.index.v1+json",
        "application/vnd.docker.distribution.manifest.list.v2+json",
        "application/vnd.oci.image.manifest.v1+json",
        "application/vnd.docker.distribution.manifest.v2+json",
    )
)
ATTEMPTS = 4


class PinError(Exception):
    """A problem to report without a stack trace."""


class Pin(NamedTuple):
    name: str
    repo: str
    tag: str | None
    digest: str

    @property
    def label(self) -> str:
        return f"{self.repo}:{self.tag}" if self.tag else self.repo


def parse(source: str) -> list[Pin]:
    """Every pin in the table. A line that looks like one but is not written
    the way this script reads them is an error, not a line to skip."""
    pins: list[Pin] = []
    body = source.split("\npins! {\n", 1)
    if len(body) != 2 or "\n}" not in body[1]:
        raise PinError(f"{TABLE}: no `pins! {{ ... }}` table found")
    for line in body[1].split("\n}", 1)[0].splitlines():
        if not line.strip() or line.strip().startswith("//"):
            continue
        match = ENTRY.match(line)
        if not match:
            raise PinError(f"{TABLE}: cannot read this line:\n{line}")
        if not DIGEST.fullmatch(match["digest"]):
            raise PinError(f"{TABLE}: {match['name']} has no full sha256 digest")
        pins.append(Pin(match["name"], match["repo"], match["tag"], match["digest"]))
    if not pins:
        raise PinError(f"{TABLE}: the table is empty")
    return pins


def check_copies(pins: list[Pin], root: Path) -> list[str]:
    problems = []
    for path, repo in COPIES.items():
        wanted = {pin.digest for pin in pins if pin.repo == repo}
        found = set(re.findall(re.escape(repo) + r"@(sha256:[0-9a-f]+)", (root / path).read_text()))
        if not found:
            problems.append(f"{path}: expected a digest of {repo}, found none")
        elif found != wanted:
            problems.append(
                f"{path}: names {repo} at {', '.join(sorted(found))}, "
                f"but {TABLE} pins {', '.join(sorted(wanted)) or 'nothing'}"
            )
    return problems


def registry_of(repo: str) -> tuple[str, str]:
    """The registry host to ask and the repository there, as Docker resolves it."""
    first, _, rest = repo.partition("/")
    if rest and ("." in first or ":" in first or first == "localhost"):
        return first, rest
    return "registry-1.docker.io", repo if "/" in repo else f"library/{repo}"


def anonymous_token(challenge: str, path: str) -> str:
    fields = dict(re.findall(r'(\w+)="([^"]*)"', challenge))
    if not fields.get("realm", "").startswith("https://"):
        raise PinError(f"{path}: the registry asks for a login this script cannot do anonymously")
    query = urllib.parse.urlencode(
        {"service": fields.get("service", ""), "scope": f"repository:{path}:pull"}
    )
    with urllib.request.urlopen(f"{fields['realm']}?{query}", timeout=30) as response:
        body = json.load(response)
    return body.get("token") or body["access_token"]


def fetch_manifest(repo: str, reference: str) -> tuple[str, dict]:
    """The digest and the document the registry serves, asked without a login."""
    host, path = registry_of(repo)
    token = None
    for attempt in range(1, ATTEMPTS + 1):
        request = urllib.request.Request(
            f"https://{host}/v2/{path}/manifests/{reference}", headers={"Accept": MANIFEST_TYPES}
        )
        if token:
            request.add_header("Authorization", f"Bearer {token}")
        try:
            with urllib.request.urlopen(request, timeout=30) as response:
                raw = response.read()
                return response.headers.get("Docker-Content-Digest", ""), json.loads(raw)
        except urllib.error.HTTPError as error:
            if error.code == 401 and token is None:
                token = anonymous_token(error.headers.get("WWW-Authenticate", ""), path)
                continue
            if error.code not in (429, 500, 502, 503, 504) or attempt == ATTEMPTS:
                raise PinError(f"{repo} at {reference}: the registry answered {error.code}") from error
        except (urllib.error.URLError, TimeoutError) as error:
            if attempt == ATTEMPTS:
                raise PinError(f"{repo} at {reference}: {error}") from error
        time.sleep(5 * attempt)
    raise PinError(f"{repo} at {reference}: no answer after {ATTEMPTS} attempts")


def platforms(manifest: dict) -> dict[str, str]:
    """The digest an index names for each platform. A single-platform manifest
    has none here."""
    return {
        f"{entry['platform'].get('os')}/{entry['platform'].get('architecture')}": entry["digest"]
        for entry in manifest.get("manifests", [])
        if "platform" in entry
    }


def platform_problem(repo: str, manifest: dict, fetch) -> str | None:
    """Why a host of a required architecture could not pull this index."""
    served = platforms(manifest)
    if missing := REQUIRED_PLATFORMS - served.keys():
        return f"does not cover {', '.join(sorted(missing))}"
    for platform in sorted(REQUIRED_PLATFORMS):
        try:
            fetch(repo, served[platform])
        except PinError as error:
            return f"lists {platform}, but not its image: {error}"
    return None


def verify(pins: list[Pin], fetch=fetch_manifest) -> list[str]:
    problems = []
    for pin in pins:
        try:
            served, manifest = fetch(pin.repo, pin.digest)
        except PinError as error:
            problems.append(f"{pin.name}: {error}")
            continue
        if served and served != pin.digest:
            problems.append(f"{pin.name}: asked for {pin.digest}, the registry served {served}")
        elif problem := platform_problem(pin.repo, manifest, fetch):
            problems.append(f"{pin.name}: {pin.label} at {pin.digest} {problem}")
        else:
            print(f"ok  {pin.label}@{pin.digest}")
    return problems


def update(source: str, fetch=fetch_manifest) -> tuple[str, list[str]]:
    """The table with every tag resolved again, and what changed."""
    changes = []
    for pin in parse(source):
        if pin.tag is None:
            print(f"--  {pin.label}: published by digest only, left as it is")
            continue
        digest, manifest = fetch(pin.repo, pin.tag)
        if not DIGEST.fullmatch(digest):
            raise PinError(f"{pin.name}: the registry named no digest for {pin.label}")
        if problem := platform_problem(pin.repo, manifest, fetch):
            raise PinError(f"{pin.name}: {pin.label} is now {digest}, which {problem}")
        if digest != pin.digest:
            line = next(row for row in source.splitlines() if row.startswith(f"    {pin.name} = "))
            source = source.replace(line, line.replace(pin.digest, digest))
            changes.append(f"{pin.label}: {pin.digest} -> {digest}")
    return source, changes


def table_changed(reference: str) -> bool:
    result = subprocess.run(
        ["git", "diff", "--quiet", reference, "--", TABLE], cwd=ROOT, check=False
    )
    if result.returncode not in (0, 1):
        raise PinError(f"cannot compare {TABLE} with {reference}")
    return result.returncode == 1


def main() -> int:
    parser = argparse.ArgumentParser(
        description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter
    )
    mode = parser.add_mutually_exclusive_group(required=True)
    for name in ("check", "verify", "update"):
        mode.add_argument(f"--{name}", action="store_true")
    parser.add_argument("--changed-since", metavar="REF")
    arguments = parser.parse_args()

    path = ROOT / TABLE
    source = path.read_text()
    try:
        pins = parse(source)
        if arguments.check:
            problems = check_copies(pins, ROOT)
        elif arguments.verify:
            if arguments.changed_since and not table_changed(arguments.changed_since):
                print(f"{TABLE} is unchanged since {arguments.changed_since}: nothing to verify")
                return 0
            problems = verify(pins)
        else:
            updated, changes = update(source)
            path.write_text(updated)
            print("\n".join(changes) or "Every pin is current.")
            return 0
    except PinError as error:
        problems = [str(error)]
    if problems:
        print("\n".join(problems), file=sys.stderr)
        return 1
    print(f"{len(pins)} pinned images OK")
    return 0


if __name__ == "__main__":
    sys.exit(main())
