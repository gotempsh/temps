#!/usr/bin/env python3
# SPDX-FileCopyrightText: 2024-2026 Temps Contributors
# SPDX-License-Identifier: MIT OR Apache-2.0

"""Fail when the source names an internet host nobody declared.

``crates/temps-core/src/outbound/addresses.json`` is the list of every address
Temps contacts, which operators use as a firewall allow-list. This check keeps
it honest. For production Rust code it requires that:

* every internet host in a string literal is declared, either as a
  ``destinations`` host or as a ``references`` host (one that also or only
  appears in a link or an identifier);
* a declared destination is only named by the crates its entry lists, so a new
  crate contacting a known host is a reviewed change too. An image name is
  different: whichever crate holds it, the Docker daemon asks the registry, so
  any crate may name an image from a declared registry;
* every host and every crate in the list is still in use, so the list does not
  tell operators to allow addresses Temps no longer needs;
* everything Temps does on its own is stopped by the private server setting:
  the entry says so, has an ``OutboundCall``, and some code asks
  ``permit(OutboundCall::X)``.

What it cannot see: a host built at run time, one read from the database, and
what a container Temps starts contacts by itself. Those are described in the
list by hand.

Usage::

    python3 scripts/outbound_addresses.py          # check
    python3 scripts/outbound_addresses.py --hosts  # print each host and where it is
"""

from __future__ import annotations

import argparse
import json
import re
import sys
from collections import defaultdict
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))

from rule_drift import discover_files, line_of, strip_test_items  # noqa: E402

ADDRESSES = Path("crates/temps-core/src/outbound/addresses.json")
CALLS = Path("crates/temps-core/src/outbound/mod.rs")

# Comments and string literals, whichever starts first. Raw strings before
# plain ones; a char literal so that '"' does not open a string.
_TOKEN = re.compile(
    r"""(?P<comment>//[^\n]*|/\*.*?\*/)
      | b?r(?P<hashes>\#*)"(?P<raw>.*?)"(?P=hashes)
      | b?"(?P<plain>(?:\\.|[^"\\])*)"
      | '(?:\\.[^']*|[^'\\\n])'""",
    re.S | re.X,
)
_LABEL = r"[a-z0-9](?:[a-z0-9-]*[a-z0-9])?"
_HOST = rf"(?:{_LABEL}\.)+[a-z]{{2,}}"
_URL = re.compile(rf"\b(?:https?|wss?)://(?:[^/\s\"'@]*@)?({_HOST})(?![a-z0-9.-]*[a-z0-9])", re.I)
# Container images are named without a scheme, so registries are found by name.
_IMAGE = re.compile(
    rf"^((?:{_LABEL}\.)*(?:docker\.io|ghcr\.io|gcr\.io|quay\.io|cgr\.dev|ecr\.aws|registry\.k8s\.io"
    r"|mcr\.microsoft\.com|registry\.gitlab\.com|nvcr\.io))/[a-z0-9]",
    re.I,
)
_PERMIT = re.compile(r"\bpermit\(\s*(?:\w+::)*OutboundCall::(\w+)")
# A file without one of these cannot name a host, and most files do not.
_CANDIDATE = re.compile(r"(?:https?|wss?)://|\.(?:io|dev|aws|com)/")
# Hosts that cannot be on the internet, or that belong to whoever runs Temps.
_LOCAL = re.compile(
    r"(?:^|\.)(?:example(?:\.(?:com|org|net))?|test|invalid|localhost|local|internal|lan|home|corp"
    r"|sslip\.io|nip\.io|localho\.st)$"
)


def literals(text: str):
    """Yield (offset, content) for each string literal outside comments."""
    for match in _TOKEN.finditer(text):
        content = match.group("raw")
        if content is None:
            content = match.group("plain")
        if content is not None:
            yield match.start(), content


def code_only(text: str) -> str:
    """`text` with comments and literals blanked, so a call in one is not a call."""
    return _TOKEN.sub(" ", text)


def url_hosts(content: str) -> set[str]:
    """The internet hosts a string literal has the URL of."""
    found = {match.group(1).lower() for match in _URL.finditer(content)}
    return {host for host in found if not _LOCAL.search(host)}


def hosts_in(content: str) -> set[str]:
    """The internet hosts a string literal names, in a URL or as the registry
    of a container image."""
    image = _IMAGE.match(content.strip())
    return url_hosts(content) | ({image.group(1).lower()} if image else set())


def scan(root: Path) -> tuple[dict[str, dict[str, list[str]]], dict[str, set[str]], set[str]]:
    """What production code names: host -> crate -> places, host -> the crates
    that have a URL of it, and the `OutboundCall` variants it asks `permit`
    for."""
    found: dict[str, dict[str, list[str]]] = defaultdict(lambda: defaultdict(list))
    contacted: dict[str, set[str]] = defaultdict(set)
    permitted: set[str] = set()
    for source in discover_files(root):
        if not source.production:
            continue
        text = source.path.read_text(encoding="utf-8")
        if not _CANDIDATE.search(text) and "OutboundCall::" not in text:
            continue
        text, _ = strip_test_items(text)
        for offset, content in literals(text):
            for host in hosts_in(content):
                found[host][source.crate].append(f"{source.rel}:{line_of(text, offset)}")
            for host in url_hosts(content):
                contacted[host].add(source.crate)
        if source.rel != CALLS.as_posix():
            permitted.update(_PERMIT.findall(code_only(text)))
    return found, contacted, permitted


def declared_calls(source: str) -> dict[str, str]:
    """`OutboundCall` variant -> name, read from `as_str`."""
    body = source.split("pub const fn as_str", 1)[-1].split("\n    }\n", 1)[0]
    return dict(re.findall(r"Self::(\w+)\s*=>\s*\"([a-z_]+)\"", body))


def problems(
    declaration: dict,
    found: dict[str, dict[str, list[str]]],
    contacted: dict[str, set[str]],
    calls: dict[str, str],
    permitted: set[str],
) -> list[str]:
    """Everything wrong with the list, as messages that say how to fix it."""
    out: list[str] = []
    allowed: dict[str, set[str]] = defaultdict(set)
    ids: set[str] = set()
    stoppable: set[str] = set()
    for entry in declaration["destinations"]:
        name = entry["id"]
        if name in ids:
            out.append(f"{name}: declared twice; every id names one destination")
        ids.add(name)
        if entry["stopped_by_private_server"]:
            stoppable.add(name)
        elif entry["trigger"] == "automatic":
            out.append(f"{name}: Temps does this on its own, so the private server setting must stop it")
        for host in entry["hosts"]:
            allowed[host].update(entry.get("crates", []))
        for crate in entry.get("crates", []):
            if not any(crate in found.get(host, {}) for host in entry["hosts"]):
                out.append(f"{name}: {crate} no longer names any of its hosts; remove the crate")
    references = declaration["references"]

    for host in sorted(found):
        if host in references:
            continue
        for crate in sorted(set(found[host]) - allowed.get(host, set())):
            place = found[host][crate][0]
            if host in allowed and crate not in contacted.get(host, set()):
                continue
            if host in allowed:
                out.append(f"{place}: {crate} contacts {host}, which is declared for other crates only")
            else:
                out.append(f"{place}: {host} is not declared")
    for host in sorted(references):
        if host not in found:
            out.append(f"{host}: listed under references but no longer in the source; remove it")

    for variant, name in sorted(calls.items()):
        if name not in stoppable:
            out.append(f"OutboundCall::{variant}: no destination it stops has the id '{name}'")
        if variant not in permitted:
            out.append(f"OutboundCall::{variant}: nothing calls permit(OutboundCall::{variant})")
    for name in sorted(stoppable - set(calls.values())):
        out.append(f"{name}: is said to stop but has no OutboundCall, so nothing stops it")
    return out


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__.split("\n", 1)[0])
    parser.add_argument("--root", type=Path, default=Path(__file__).resolve().parent.parent)
    parser.add_argument("--hosts", action="store_true", help="print every host found and where")
    args = parser.parse_args()

    found, contacted, permitted = scan(args.root)
    if args.hosts:
        for host in sorted(found):
            for crate, places in sorted(found[host].items()):
                print(f"{host}\t{crate}\t{places[0]}")
        return 0

    declaration = json.loads((args.root / ADDRESSES).read_text(encoding="utf-8"))
    calls = declared_calls((args.root / CALLS).read_text(encoding="utf-8"))
    wrong = problems(declaration, found, contacted, calls, permitted)
    if wrong:
        print(f"Outgoing addresses: {len(wrong)} problem(s) with {ADDRESSES}\n", file=sys.stderr)
        for message in wrong:
            print(f"  {message}", file=sys.stderr)
        print(
            "\nOperators use this list as a firewall allow-list. Declare a host Temps contacts\n"
            "under `destinations` (with what it is for and what stops it) and one that only\n"
            "appears in links or identifiers under `references`. A call Temps makes on its own\n"
            "also needs an OutboundCall and a `permit` check right before the request.",
            file=sys.stderr,
        )
        return 1
    print(f"Outgoing addresses: OK ({len(found)} hosts, {len(declaration['destinations'])} destinations)")
    return 0


if __name__ == "__main__":
    sys.exit(main())
