#!/usr/bin/env python3
# SPDX-FileCopyrightText: 2024-2026 Temps Contributors
# SPDX-License-Identifier: MIT OR Apache-2.0

"""Regression tests for error-ingest-bench.py: the drain check, pacing to a DSN's limit and how 429s are reported. They never send a request."""

from __future__ import annotations

import importlib.util
import unittest
from pathlib import Path

_SPEC = importlib.util.spec_from_file_location(
    "error_ingest_bench", Path(__file__).resolve().parent / "error-ingest-bench.py"
)
bench = importlib.util.module_from_spec(_SPEC)
_SPEC.loader.exec_module(bench)


def status(written=0, duplicates=0, dead=0, accepted=0, waiting=0) -> dict:
    return {
        "written_events": written,
        "duplicate_events": duplicates,
        "dead_lettered": dead,
        "accepted_events": accepted,
        "spool_bytes": waiting,
    }


class FakeClock:
    def __init__(self) -> None:
        self.now = 0.0

    def __call__(self) -> float:
        return self.now

    def sleep(self, seconds: float) -> None:
        self.now += seconds


class DrainTest(unittest.TestCase):
    def test_dead_letters_from_before_the_burst_do_not_settle_it(self) -> None:
        progress = bench.drain_progress(status(dead=100), status(dead=100), 100)
        self.assertFalse(progress["settled"])
        self.assertEqual(progress["stored"], 0)

    def test_dead_lettered_events_settle_the_burst_but_are_not_stored(self) -> None:
        progress = bench.drain_progress(status(), status(dead=100), 100)
        self.assertTrue(progress["settled"])
        self.assertEqual(progress["stored"], 0)
        self.assertEqual(progress["dead_lettered"], 100)

    def test_stored_and_duplicate_events_settle_the_burst(self) -> None:
        progress = bench.drain_progress(status(written=10), status(written=100, duplicates=10), 100)
        self.assertTrue(progress["settled"])
        self.assertEqual(progress["stored"], 100)

    def test_a_burst_that_never_settles_times_out(self) -> None:
        clock = FakeClock()
        progress, waited = bench.wait_for_drain(
            lambda: status(), 100, status(), 600, clock=clock, sleep=clock.sleep
        )
        self.assertIsNone(waited)
        self.assertFalse(progress["settled"])

    def test_an_unreadable_status_is_reported_as_none(self) -> None:
        clock = FakeClock()
        progress, waited = bench.wait_for_drain(
            lambda: None, 100, status(), 5, clock=clock, sleep=clock.sleep
        )
        self.assertIsNone(progress)
        self.assertIsNone(waited)

    def test_a_burst_settles_once_its_events_are_written(self) -> None:
        clock = FakeClock()
        snapshots = iter([status(written=40), status(written=100)])
        progress, waited = bench.wait_for_drain(
            lambda: next(snapshots), 100, status(), 600, clock=clock, sleep=clock.sleep
        )
        self.assertTrue(progress["settled"])
        self.assertEqual(waited, 0.5)


    def test_an_earlier_backlog_draining_does_not_settle_the_burst(self) -> None:
        # 100 earlier events are written while the burst's 100 still wait in
        # the spool: the server-wide counter grew by 100, the burst is not done.
        progress = bench.drain_progress(
            status(written=500, waiting=4096),
            status(written=600, accepted=100, waiting=2048),
            100,
        )
        self.assertFalse(progress["settled"])

    def test_a_burst_sharing_the_server_settles_once_the_spool_is_empty_and_says_so(self) -> None:
        progress = bench.drain_progress(
            status(written=500, waiting=4096),
            status(written=650, accepted=150),
            100,
        )
        self.assertTrue(progress["settled"])
        problem = bench.shared_server_problem(progress)
        self.assertIn("50 event(s) not sent by this run", problem)
        self.assertIn("4096 byte(s) of earlier events", problem)

    def test_a_burst_alone_on_the_server_reports_no_sharing(self) -> None:
        progress = bench.drain_progress(status(), status(written=100, accepted=100), 100)
        self.assertTrue(progress["settled"])
        self.assertIsNone(bench.shared_server_problem(progress))

    def test_the_documented_command_keeps_the_token_out_of_argv(self) -> None:
        self.assertNotIn('--api-token "', bench.__doc__)
        self.assertNotIn('"$TEMPS_TOKEN"', bench.__doc__)


class PacingTest(unittest.TestCase):
    def test_a_paced_burst_never_starts_more_than_the_limit_in_a_minute(self) -> None:
        clock = FakeClock()
        pacer = bench.Pacer(1000, clock=clock, sleep=clock.sleep)
        starts = []
        for _ in range(2500):
            pacer.wait()
            starts.append(clock.now)
        for i, start in enumerate(starts):
            in_window = sum(1 for other in starts[i:] if other < start + 60)
            self.assertLessEqual(in_window, 1000, f"window starting at {start}")
        # Spread over the minutes it needs, not much more.
        self.assertLess(starts[-1], 2.6 * 60 * bench.Pacer.MARGIN)

    def test_a_non_positive_limit_is_refused(self) -> None:
        with self.assertRaises(ValueError):
            bench.Pacer(0)


class RateLimitReportTest(unittest.TestCase):
    def test_no_429_is_no_problem(self) -> None:
        self.assertIsNone(bench.rate_limit_problem({200: 10, 503: 2}, None))

    def test_an_unpaced_429_names_the_default_limit_and_the_flag(self) -> None:
        problem = bench.rate_limit_problem({200: 1000, 429: 500}, None)
        self.assertIn("500 request(s) were refused 429", problem)
        self.assertIn("1,000 a minute", problem)
        self.assertIn("--rate-limit-per-minute", problem)

    def test_a_paced_429_says_the_limit_is_lower_than_the_pace(self) -> None:
        problem = bench.rate_limit_problem({429: 3}, 2000)
        self.assertIn("paced to 2000 a minute", problem)


if __name__ == "__main__":
    unittest.main()
