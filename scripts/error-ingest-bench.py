#!/usr/bin/env python3
# SPDX-FileCopyrightText: 2024-2026 Temps Contributors
# SPDX-License-Identifier: MIT OR Apache-2.0
"""Reproducible burst benchmark for error ingest.

Generates N synthetic error envelopes (distinct event ids, a handful of
distinct messages so grouping is exercised), posts them to a running Temps
instance with bounded concurrency, and samples the server's resident memory
while the burst runs. Reports status counts, latency percentiles, the peak
RSS and how long the digester took to write everything once ingest answered.

Only the standard library is used, so it runs anywhere Python 3.9+ does.

Example, against a local instance limited to 1 vCPU / 2 GB:

    python3 scripts/error-ingest-bench.py \\
        --dsn http://PUBLIC_KEY@localhost:8080/1 \\
        --events 20000 --concurrency 64 --pid "$(pgrep -f 'temps serve')" \\
        --status-url http://localhost:8080/api/error-tracking/ingest-status \\
        --api-token "$TEMPS_TOKEN"

Exit status is non-zero when any request failed for a reason other than a
503 the SDK would retry, or timed out.
"""

from __future__ import annotations

import argparse
import concurrent.futures
import json
import os
import random
import statistics
import subprocess
import sys
import threading
import time
import urllib.error
import urllib.parse
import urllib.request
import uuid

MESSAGES = [
    "Request to upstream timed out after {ms}ms",
    "Cannot read properties of undefined (reading 'id')",
    "Connection reset by peer",
    "Invalid state transition from {a} to {b}",
    "Payment form validation failed",
]


def parse_dsn(dsn: str) -> tuple[str, str]:
    """Return (envelope URL, public key) for a DSN `scheme://key@host/project`."""
    parsed = urllib.parse.urlparse(dsn)
    if not parsed.username or not parsed.path.strip("/"):
        raise SystemExit(f"not a DSN: {dsn!r} (expected scheme://key@host/project)")
    project = parsed.path.strip("/").split("/")[-1]
    host = parsed.hostname or "localhost"
    port = f":{parsed.port}" if parsed.port else ""
    url = f"{parsed.scheme}://{host}{port}/api/{project}/envelope/"
    return url, parsed.username


def envelope(rng: random.Random, release: str) -> bytes:
    event_id = uuid.uuid4().hex
    template = rng.choice(MESSAGES)
    message = template.format(ms=rng.randint(100, 9000), a="draft", b="sent")
    header = {"event_id": event_id, "sent_at": time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime())}
    event = {
        "event_id": event_id,
        "timestamp": time.time(),
        "platform": "javascript",
        "level": "error",
        "release": release,
        "environment": "bench",
        "exception": {
            "values": [
                {
                    "type": "Error",
                    "value": message,
                    "stacktrace": {
                        "frames": [
                            {"filename": "app.js", "function": f"handler{i}", "lineno": 10 + i, "colno": 3}
                            for i in range(rng.randint(3, 20))
                        ]
                    },
                }
            ]
        },
        "breadcrumbs": {"values": [{"category": "ui.click", "message": f"button {i}"} for i in range(10)]},
    }
    lines = [json.dumps(header), json.dumps({"type": "event"}), json.dumps(event)]
    return ("\n".join(lines) + "\n").encode()


class RssSampler(threading.Thread):
    """Samples the RSS of `pid` (KiB, through `ps`) until stopped."""

    def __init__(self, pid: int, interval: float) -> None:
        super().__init__(daemon=True)
        self.pid = pid
        self.interval = interval
        self.samples: list[int] = []
        self.stop_event = threading.Event()

    def run(self) -> None:
        while not self.stop_event.is_set():
            try:
                out = subprocess.run(
                    ["ps", "-o", "rss=", "-p", str(self.pid)],
                    capture_output=True,
                    text=True,
                    check=False,
                ).stdout.strip()
                if out:
                    self.samples.append(int(out))
            except (OSError, ValueError):
                pass
            self.stop_event.wait(self.interval)


def post(url: str, key: str, body: bytes, timeout: float) -> tuple[int, float]:
    request = urllib.request.Request(
        url,
        data=body,
        method="POST",
        headers={
            "Content-Type": "application/x-sentry-envelope",
            "X-Sentry-Auth": f"Sentry sentry_key={key},sentry_version=7,sentry_client=bench/1.0",
        },
    )
    start = time.perf_counter()
    try:
        with urllib.request.urlopen(request, timeout=timeout) as response:
            response.read()
            status = response.status
    except urllib.error.HTTPError as error:
        status = error.code
    except (urllib.error.URLError, TimeoutError, OSError):
        status = 0
    return status, time.perf_counter() - start


def ingest_status(url: str, token: str | None) -> dict | None:
    headers = {"Authorization": f"Bearer {token}"} if token else {}
    try:
        with urllib.request.urlopen(urllib.request.Request(url, headers=headers), timeout=10) as response:
            return json.loads(response.read())
    except (urllib.error.URLError, OSError, ValueError):
        return None


def drain_progress(before: dict, now: dict, accepted: int) -> dict:
    """What the digester did with the burst, from two status snapshots.

    Counters are cumulative, so only their growth since `before` belongs to
    the burst. A dead-lettered event is settled (the digester is done with
    it) but not stored, so it is reported apart and never counts as written.
    """

    def grew(key: str) -> int:
        return max(0, now.get(key, 0) - before.get(key, 0))

    stored = grew("written_events") + grew("duplicate_events")
    dead_lettered = grew("dead_lettered")
    return {
        "stored": stored,
        "dead_lettered": dead_lettered,
        "settled": stored + dead_lettered >= accepted,
    }


def wait_for_drain(status, accepted: int, before: dict, deadline_seconds: float,
                   clock=time.perf_counter, sleep=time.sleep) -> tuple[dict | None, float | None]:
    """Poll `status()` until the burst is settled or the deadline passes.

    Returns the last progress seen (None if the status never answered) and
    the seconds it took, or None when it did not settle in time.
    """
    started = clock()
    progress = None
    while True:
        now = status()
        if now is not None:
            progress = drain_progress(before, now, accepted)
            if progress["settled"]:
                return progress, clock() - started
        if clock() - started >= deadline_seconds:
            return progress, None
        sleep(0.5)


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--dsn", required=True, help="DSN of the project to send to")
    parser.add_argument("--events", type=int, default=20000)
    parser.add_argument("--concurrency", type=int, default=64)
    parser.add_argument("--timeout", type=float, default=30.0, help="per-request timeout, seconds (an SDK's)")
    parser.add_argument("--seed", type=int, default=1, help="generator seed, for reproducible payloads")
    parser.add_argument("--pid", type=int, help="server PID whose RSS is sampled")
    parser.add_argument("--sample-interval", type=float, default=0.2)
    parser.add_argument("--status-url", help="ingest-status endpoint, to wait for the digester")
    parser.add_argument("--api-token", default=os.environ.get("TEMPS_TOKEN"))
    args = parser.parse_args()

    url, key = parse_dsn(args.dsn)
    rng = random.Random(args.seed)
    release = f"bench@{args.seed}.0.0"
    bodies = [envelope(rng, release) for _ in range(args.events)]
    payload_bytes = sum(len(b) for b in bodies)

    sampler = RssSampler(args.pid, args.sample_interval) if args.pid else None
    if sampler:
        sampler.start()
    before = ingest_status(args.status_url, args.api_token) if args.status_url else None

    started = time.perf_counter()
    results: list[tuple[int, float]] = []
    with concurrent.futures.ThreadPoolExecutor(max_workers=args.concurrency) as pool:
        for result in pool.map(lambda body: post(url, key, body, args.timeout), bodies):
            results.append(result)
    burst_seconds = time.perf_counter() - started

    statuses: dict[int, int] = {}
    for status, _ in results:
        statuses[status] = statuses.get(status, 0) + 1
    latencies = sorted(latency for _, latency in results)

    def pct(p: float) -> float:
        return latencies[min(len(latencies) - 1, int(p * len(latencies)))] * 1000

    digest_seconds = None
    drain = None
    drain_problem = None
    if args.status_url:
        if before is None:
            drain_problem = "the ingest status could not be read before the burst"
        else:
            drained_at = time.perf_counter()
            drain, waited = wait_for_drain(
                lambda: ingest_status(args.status_url, args.api_token),
                statuses.get(200, 0),
                before,
                600,
            )
            if drain is None:
                drain_problem = "the ingest status could not be read after the burst"
            elif waited is None:
                drain_problem = "the digester did not settle the accepted events within 600 s"
            elif drain["dead_lettered"]:
                drain_problem = f"{drain['dead_lettered']} accepted event(s) were dead-lettered, not stored"
            if waited is not None:
                digest_seconds = drained_at - started + waited

    if sampler:
        sampler.stop_event.set()
        sampler.join()

    report = {
        "events": args.events,
        "payload_mib": round(payload_bytes / 1048576, 2),
        "concurrency": args.concurrency,
        "burst_seconds": round(burst_seconds, 2),
        "events_per_second": round(args.events / burst_seconds, 1) if burst_seconds else None,
        "statuses": statuses,
        "latency_ms": {"p50": round(pct(0.5), 1), "p99": round(pct(0.99), 1), "max": round(latencies[-1] * 1000, 1)},
        "mean_latency_ms": round(statistics.mean(latencies) * 1000, 1),
        "digested_after_seconds": round(digest_seconds, 2) if digest_seconds else None,
    }
    if drain is not None:
        report["digested"] = {"stored": drain["stored"], "dead_lettered": drain["dead_lettered"]}
    if drain_problem:
        report["digest_problem"] = drain_problem
    if sampler and sampler.samples:
        report["rss_mib"] = {
            "start": round(sampler.samples[0] / 1024, 1),
            "peak": round(max(sampler.samples) / 1024, 1),
            "end": round(sampler.samples[-1] / 1024, 1),
        }
    print(json.dumps(report, indent=2))
    failures = sum(count for status, count in statuses.items() if status not in (200, 503))
    return 1 if failures or drain_problem else 0


if __name__ == "__main__":
    sys.exit(main())
