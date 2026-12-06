#!/usr/bin/env python3
# SPDX-FileCopyrightText: 2024-2026 Temps Contributors
# SPDX-License-Identifier: MIT OR Apache-2.0

"""Regression tests for error-ingest-bench.py's drain check. They feed status snapshots and never send a request."""

from __future__ import annotations

import importlib.util
import unittest
from pathlib import Path

_SPEC = importlib.util.spec_from_file_location(
    "error_ingest_bench", Path(__file__).resolve().parent / "error-ingest-bench.py"
)
bench = importlib.util.module_from_spec(_SPEC)
_SPEC.loader.exec_module(bench)


def status(written=0, duplicates=0, dead=0) -> dict:
    return {"written_events": written, "duplicate_events": duplicates, "dead_lettered": dead}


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


if __name__ == "__main__":
    unittest.main()
