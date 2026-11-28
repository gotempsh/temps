#!/usr/bin/env python3
# SPDX-FileCopyrightText: 2024-2026 Temps Contributors
# SPDX-License-Identifier: MIT OR Apache-2.0

"""Tests of measure.sh against a local server standing in for the three
targets. Needs bash, awk and curl 7.83 or newer:

    python3 tools/edge-bench/real/test_measure.py
"""

import http.server
import os
import pathlib
import subprocess
import tempfile
import threading
import time
import unittest

SCRIPT = pathlib.Path(__file__).with_name("measure.sh")
ASSETS = ["/assets/a.js", "/assets/b.js", "/assets/c.js"]
DYNAMIC = "/api/health"
SLOW = 0.05


def healthy(target, path, seen):
    """What each target answers when everything is as the rows assume:
    (status, cache header value or None, seconds to wait first). A fourth
    value, True, cuts the body short after the headers."""
    if target == "origin":
        return 200, None, SLOW
    if path == DYNAMIC:
        return 200, "MISS" if target == "edge" else "DYNAMIC", SLOW
    if target == "edge":
        return 200, "HIT", SLOW
    return 200, "MISS" if seen == 0 else "HIT", SLOW


class Targets:
    """One server; the first path segment says which target was asked."""

    def __init__(self, answer):
        self.answer = answer
        self.requests = []
        lock = threading.Lock()
        targets = self

        class Handler(http.server.BaseHTTPRequestHandler):
            protocol_version = "HTTP/1.1"

            def do_GET(self):
                _, target, rest = self.path.split("/", 2)
                path = "/" + rest
                with lock:
                    seen = targets.requests.count((target, path))
                    targets.requests.append((target, path))
                status, cache, wait, *cut = targets.answer(target, path, seen)
                time.sleep(wait)
                self.send_response(status)
                if cache is not None:
                    header = "x-temps-cache" if target == "edge" else "cf-cache-status"
                    self.send_header(header, cache)
                # Cut short: more is promised than is sent before closing.
                self.send_header("Content-Length", "64" if cut and cut[0] else "2")
                self.send_header("Connection", "close")
                self.end_headers()
                self.wfile.write(b"ok")

            def log_message(self, *_):
                pass

        self.server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        self.base = f"http://127.0.0.1:{self.server.server_address[1]}"
        threading.Thread(target=self.server.serve_forever, daemon=True).start()

    def close(self):
        self.server.shutdown()
        self.server.server_close()


class MeasureTest(unittest.TestCase):
    def run_script(self, answer, origin=True):
        targets = Targets(answer)
        self.addCleanup(targets.close)
        work = tempfile.TemporaryDirectory()
        self.addCleanup(work.cleanup)
        paths = pathlib.Path(work.name, "assets.txt")
        paths.write_text("\n".join(ASSETS) + "\n")
        raw = pathlib.Path(work.name, "raw.tsv")
        # Every setting the script reads is set here, so nothing exported
        # in the caller's shell changes what is tested, or sends a request
        # anywhere but the local server.
        env = dict(
            os.environ,
            EDGE_URL=f"{targets.base}/edge",
            CDN_URL=f"{targets.base}/cdn/",
            ORIGIN_URL=f"{targets.base}/origin" if origin else "",
            CDN_CACHE_HEADER="cf-cache-status",
            STATIC_PATHS_FILE=str(paths),
            DYNAMIC_PATH=DYNAMIC,
            RUNS="3",
            IDLE_SECONDS="0",
            RAW_FILE=str(raw),
        )
        done = subprocess.run(
            ["bash", str(SCRIPT)], env=env, capture_output=True, text=True, timeout=120
        )
        rows = {}
        for line in done.stdout.splitlines():
            cells = [cell.strip() for cell in line.strip().strip("|").split("|")]
            if len(cells) == 11 and cells[1] in ("edge", "cdn", "origin"):
                rows[(cells[0], cells[1])] = cells
        samples = [line.split("\t") for line in raw.read_text().splitlines()[1:]]
        return done, rows, samples, targets

    def test_a_clean_run_counts_every_sample_and_exits_zero(self):
        done, rows, samples, _ = self.run_script(healthy)
        self.assertEqual(done.returncode, 0, done.stderr)
        self.assertEqual(len(rows), 12)
        for (label, target), cells in rows.items():
            self.assertEqual(cells[2], "3 of 3", (label, target))
            # Also the origin: with no cache in front there is no state
            # to verify.
            self.assertEqual(cells[10], "ok", (label, target))
        self.assertEqual(len(samples), 4 * 3 * 3)

    def test_the_target_that_goes_first_changes_every_round(self):
        _, _, samples, targets = self.run_script(healthy)
        for phase in ("first", "repeat", "busy", "idle"):
            first = [row[3] for row in samples if row[0] == phase and row[2] == "0"]
            self.assertEqual(first, ["edge", "cdn", "origin"], phase)
        # The raw file is in the order the requests were made.
        self.assertEqual([row[3] for row in samples], [target for target, _ in targets.requests])
        # Each target's first visit of an asset comes before its repeat.
        phases = [row[0] for row in samples]
        self.assertLess(
            max(i for i, phase in enumerate(phases) if phase == "first"),
            min(i for i, phase in enumerate(phases) if phase == "repeat"),
        )

    def test_a_first_visit_the_cdn_answered_from_its_cache_is_not_counted(self):
        def answer(target, path, seen):
            if target == "cdn" and path in ASSETS:
                return 200, "HIT", SLOW
            return healthy(target, path, seen)

        done, rows, _, _ = self.run_script(answer)
        self.assertEqual(done.returncode, 2)
        cells = rows[("Static, first visit after deploy", "cdn")]
        self.assertEqual(cells[2], "0 of 3")
        self.assertEqual(cells[3], "n/a")
        self.assertEqual(cells[9], "3")
        self.assertEqual(cells[10], "invalid")
        # The rows about other states are untouched.
        self.assertEqual(rows[("Static, repeat", "cdn")][10], "ok")
        self.assertEqual(rows[("Static, first visit after deploy", "edge")][10], "ok")
        self.assertIn("invalid", done.stderr)

    def test_an_edge_that_was_not_warmed_is_not_a_first_visit_either(self):
        def answer(target, path, seen):
            if target == "edge" and path == ASSETS[0] and seen == 0:
                return 200, "MISS", SLOW
            return healthy(target, path, seen)

        done, rows, _, _ = self.run_script(answer)
        self.assertEqual(done.returncode, 2)
        cells = rows[("Static, first visit after deploy", "edge")]
        self.assertEqual((cells[2], cells[9], cells[10]), ("2 of 3", "1", "invalid"))

    def test_a_fast_error_is_counted_and_kept_out_of_the_timings(self):
        def answer(target, path, seen):
            if target == "edge" and path in ASSETS[:2]:
                return 404, "MISS", 0
            return healthy(target, path, seen)

        done, rows, _, _ = self.run_script(answer)
        self.assertEqual(done.returncode, 2)
        cells = rows[("Static, first visit after deploy", "edge")]
        self.assertEqual((cells[2], cells[8], cells[10]), ("1 of 3", "2", "invalid"))
        # Two instant 404s of three samples would be the median; the one
        # real response took SLOW.
        p50, p95 = (float(value) for value in cells[5].split(" / "))
        self.assertGreaterEqual(p50, SLOW * 1000 * 0.8)
        self.assertEqual(p50, p95)

    def test_a_target_that_does_not_answer_is_a_failed_sample_not_the_end(self):
        def answer(target, path, seen):
            if target == "cdn" and path == DYNAMIC and seen == 0:
                return 503, "DYNAMIC", 0
            return healthy(target, path, seen)

        done, rows, samples, _ = self.run_script(answer)
        self.assertEqual(done.returncode, 2)
        self.assertEqual(len(samples), 4 * 3 * 3)
        self.assertEqual(rows[("Dynamic, busy", "cdn")][8], "1")

    def test_a_cdn_without_a_cache_header_is_unverified_not_confirmed(self):
        def answer(target, path, seen):
            status, cache, wait = healthy(target, path, seen)
            return status, (None if target == "cdn" else cache), wait

        done, rows, _, _ = self.run_script(answer, origin=False)
        self.assertEqual(done.returncode, 0, done.stderr)
        self.assertEqual(rows[("Static, first visit after deploy", "cdn")][10], "unverified")
        self.assertEqual(rows[("Static, repeat", "cdn")][10], "unverified")
        self.assertEqual(rows[("Static, repeat", "cdn")][2], "3 of 3")
        self.assertEqual(rows[("Static, repeat", "edge")][10], "ok")
        # A dynamic response has no cache state to confirm.
        self.assertEqual(rows[("Dynamic, busy", "cdn")][10], "ok")

    def test_a_cache_hit_on_the_dynamic_path_is_not_a_dynamic_request(self):
        def answer(target, path, seen):
            if target == "cdn" and path == DYNAMIC:
                return 200, "HIT", SLOW
            return healthy(target, path, seen)

        done, rows, _, _ = self.run_script(answer)
        self.assertEqual(done.returncode, 2)
        self.assertEqual(rows[("Dynamic, busy", "cdn")][10], "invalid")
        self.assertEqual(rows[("Dynamic, busy", "edge")][10], "ok")

    def test_a_stale_copy_on_the_dynamic_path_did_not_reach_the_app(self):
        for state in ("STALE", "STALE-ERROR", "UPDATING", "REVALIDATED"):
            with self.subTest(state=state):

                def answer(target, path, seen):
                    if target == "edge" and path == DYNAMIC and seen == 0:
                        return 200, state, 0
                    return healthy(target, path, seen)

                done, rows, _, _ = self.run_script(answer)
                self.assertEqual(done.returncode, 2)
                cells = rows[("Dynamic, busy", "edge")]
                self.assertEqual((cells[2], cells[9], cells[10]), ("2 of 3", "1", "invalid"))
                # What the app itself answered still counts.
                self.assertEqual(rows[("Dynamic, busy", "cdn")][10], "ok")

    def test_a_stale_copy_is_not_a_hit_on_a_repeat_visit(self):
        def answer(target, path, seen):
            if target == "edge" and path == ASSETS[1] and seen == 1:
                return 200, "STALE", SLOW
            return healthy(target, path, seen)

        done, rows, _, _ = self.run_script(answer)
        self.assertEqual(done.returncode, 2)
        cells = rows[("Static, repeat", "edge")]
        self.assertEqual((cells[2], cells[9], cells[10]), ("2 of 3", "1", "invalid"))

    def test_a_body_cut_short_after_200_is_a_failed_sample(self):
        def answer(target, path, seen):
            if target == "cdn" and path == DYNAMIC and seen == 0:
                return 200, "DYNAMIC", 0, True
            return healthy(target, path, seen)

        done, rows, samples, _ = self.run_script(answer)
        self.assertEqual(done.returncode, 2)
        cells = rows[("Dynamic, busy", "cdn")]
        self.assertEqual((cells[2], cells[8], cells[10]), ("2 of 3", "1", "invalid"))
        # The status line said 200; curl's exit status says what happened.
        cut = [row for row in samples if row[10] != "0"]
        self.assertEqual(len(cut), 1)
        self.assertEqual((cut[0][3], cut[0][8]), ("cdn", "200"))
        self.assertEqual(rows[("Dynamic, busy", "edge")][10], "ok")

    def test_settings_exported_by_the_caller_do_not_reach_the_script(self):
        inherited = {"CDN_CACHE_HEADER": "x-cache", "ORIGIN_URL": "http://127.0.0.1:9"}
        saved = {name: os.environ.get(name) for name in inherited}
        os.environ.update(inherited)

        def restore():
            for name, value in saved.items():
                if value is None:
                    os.environ.pop(name, None)
                else:
                    os.environ[name] = value

        self.addCleanup(restore)
        done, rows, samples, _ = self.run_script(healthy, origin=False)
        self.assertEqual(done.returncode, 0, done.stderr)
        self.assertEqual(rows[("Static, repeat", "cdn")][10], "ok")
        self.assertEqual({row[3] for row in samples}, {"edge", "cdn"})


if __name__ == "__main__":
    unittest.main()
