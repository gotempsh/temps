# SPDX-FileCopyrightText: 2024-2026 Temps Contributors
# SPDX-License-Identifier: MIT OR Apache-2.0

import argparse
import http.client
import os
import unittest
import urllib.error
from unittest.mock import Mock, patch

import io
from contextlib import redirect_stderr, redirect_stdout

from release_test_gate import (
    classify,
    fetch_passing_shas,
    fetch_runs,
    guidance,
    newest_passing,
    print_newest_passing,
    print_state,
    wait,
)

SHA = "a" * 40


def run(event="push", status="completed", conclusion="success"):
    return {
        "event": event,
        "status": status,
        "conclusion": conclusion,
        "head_branch": "main",
        "html_url": "https://example.invalid/run",
    }


def args(**overrides):
    values = {
        "repository": "owner/repo",
        "sha": SHA,
        "workflow": "rust-tests.yml",
        "ref_name": "v1.2.3",
        "timeout_minutes": 10,
        "missing_grace_minutes": 2,
        "poll_seconds": 60,
    }
    values.update(overrides)
    return argparse.Namespace(**values)


class FakeClock:
    def __init__(self):
        self.now = 0.0

    def __call__(self):
        return self.now

    def sleep(self, seconds):
        self.now += seconds


# Every way a query can fail: while connecting, while reading the body, and
# with a body that is not JSON.
API_ERRORS = (
    urllib.error.URLError("boom"),
    TimeoutError("timed out"),
    ConnectionResetError("reset by peer"),
    http.client.IncompleteRead(b'{"workflow_runs": ['),
    ValueError("not JSON"),
)


class CutOffResponse(io.BytesIO):
    """A response whose headers arrived and whose body did not."""

    def __init__(self, error):
        super().__init__()
        self.error = error

    def read(self, *_):
        raise self.error


class FetchTests(unittest.TestCase):
    def test_success_on_second_page_is_not_lost(self):
        import json
        responses = [io.BytesIO(json.dumps({"workflow_runs": [run(conclusion="failure")] * 100}).encode()),
                     io.BytesIO(json.dumps({"workflow_runs": [run()]}).encode())]
        with patch("urllib.request.urlopen", side_effect=responses) as fetch:
            runs = fetch_runs("owner/repo", "rust-tests.yml", SHA, "test-token")
        self.assertEqual(classify(runs), "success")
        self.assertEqual(fetch.call_count, 2)
        self.assertIn("page=2", fetch.call_args.args[0].full_url)


class ClassifyTests(unittest.TestCase):
    def test_successful_push_run_passes(self):
        self.assertEqual(classify([run()]), "success")

    def test_successful_dispatch_run_passes(self):
        self.assertEqual(classify([run(event="workflow_dispatch")]), "success")

    def test_any_success_wins_over_an_earlier_failure(self):
        self.assertEqual(
            classify([run(conclusion="failure"), run(conclusion="success")]), "success"
        )

    def test_pull_request_success_does_not_count(self):
        # A docs-only PR run skips every job and still concludes success.
        self.assertEqual(classify([run(event="pull_request")]), "missing")

    def test_in_progress_run_is_pending(self):
        self.assertEqual(
            classify([run(status="in_progress", conclusion=None)]), "pending"
        )
        self.assertEqual(classify([run(status="queued", conclusion=None)]), "pending")

    def test_failed_and_cancelled_runs_block(self):
        self.assertEqual(classify([run(conclusion="failure")]), "failed")
        self.assertEqual(classify([run(conclusion="cancelled")]), "failed")
        self.assertEqual(classify([run(conclusion="timed_out")]), "failed")

    def test_failure_with_a_rerun_in_progress_is_pending(self):
        self.assertEqual(
            classify(
                [run(conclusion="failure"), run(status="in_progress", conclusion=None)]
            ),
            "pending",
        )

    def test_no_runs_is_missing(self):
        self.assertEqual(classify([]), "missing")


class WaitTests(unittest.TestCase):
    def setUp(self):
        patcher = patch.dict(os.environ, {"GH_TOKEN": "token", "GITHUB_STEP_SUMMARY": ""})
        patcher.start()
        self.addCleanup(patcher.stop)

    def drive(self, responses, **overrides):
        clock = FakeClock()
        calls = []

        def fetch(repository, workflow, sha, token):
            calls.append((repository, workflow, sha, token))
            response = responses[min(len(calls) - 1, len(responses) - 1)]
            if isinstance(response, Exception):
                raise response
            return response

        with patch("builtins.print"):
            code = wait(args(**overrides), fetch=fetch, sleep=clock.sleep, clock=clock)
        return code, calls, clock

    def test_success_returns_zero_immediately(self):
        code, calls, _ = self.drive([[run()]])
        self.assertEqual(code, 0)
        self.assertEqual(calls, [("owner/repo", "rust-tests.yml", SHA, "token")])

    def test_waits_for_a_pending_run_to_succeed(self):
        pending = [run(status="in_progress", conclusion=None)]
        code, calls, clock = self.drive([pending, pending, [run()]])
        self.assertEqual(code, 0)
        self.assertEqual(len(calls), 3)
        self.assertEqual(clock.now, 120)

    def test_failed_run_blocks_without_waiting(self):
        code, calls, _ = self.drive([[run(conclusion="failure")]])
        self.assertEqual(code, 1)
        self.assertEqual(len(calls), 1)

    def test_missing_run_is_retried_for_the_grace_period_then_blocks(self):
        code, calls, clock = self.drive([[]])
        self.assertEqual(code, 1)
        self.assertEqual(clock.now, 120)
        self.assertEqual(len(calls), 3)

    def test_run_registered_during_grace_period_is_waited_for(self):
        pending = [run(status="queued", conclusion=None)]
        code, _, _ = self.drive([[], pending, [run()]])
        self.assertEqual(code, 0)

    def test_run_dropping_out_of_the_listing_is_still_waited_for(self):
        # The head_sha listing intermittently omits a queued run it returned
        # on the previous poll. That must not end the gate as "missing".
        pending = [run(status="queued", conclusion=None)]
        responses = [pending, [], [], [], pending, [], [run()]]
        code, calls, clock = self.drive(responses)
        self.assertEqual(code, 0)
        self.assertEqual(len(calls), 7)
        self.assertGreater(clock.now, 120)

    def test_dropped_run_is_annotated_once(self):
        pending = [run(status="queued", conclusion=None)]
        clock = FakeClock()
        with patch("builtins.print") as printed:
            wait(args(), fetch=lambda *a: [] if printed.call_count else pending,
                 sleep=clock.sleep, clock=clock)
        lines = [str(call.args[0]) for call in printed.call_args_list]
        self.assertEqual(
            sum(line.startswith("::warning::") and "absent" in line for line in lines), 1
        )
        self.assertGreater(sum("absent" in line for line in lines), 1)

    def test_flapping_run_still_times_out_as_pending(self):
        pending = [run(status="queued", conclusion=None)]
        with patch("release_test_gate.guidance", wraps=guidance) as described:
            code, _, clock = self.drive([pending, []])
        self.assertEqual(code, 1)
        self.assertEqual(clock.now, 600)
        self.assertEqual(described.call_args.args[0], "pending")

    def test_pending_run_times_out(self):
        code, _, clock = self.drive([[run(status="in_progress", conclusion=None)]])
        self.assertEqual(code, 1)
        self.assertEqual(clock.now, 600)

    def test_api_errors_are_retried_not_treated_as_success(self):
        for error in API_ERRORS:
            with self.subTest(error=repr(error)):
                code, _, _ = self.drive([error, [run()]])
                self.assertEqual(code, 0)
                code, _, _ = self.drive([error])
                self.assertEqual(code, 1)

    def test_missing_token_is_an_error(self):
        with patch.dict(os.environ, {"GH_TOKEN": "", "GITHUB_TOKEN": ""}), patch(
            "builtins.print"
        ):
            self.assertEqual(wait(args(), fetch=lambda *a: [run()]), 2)


class PrintStateTests(unittest.TestCase):
    def query(self, fetch):
        out = io.StringIO()
        with patch.dict(os.environ, {"GH_TOKEN": "token"}), redirect_stdout(
            out
        ), redirect_stderr(io.StringIO()):
            code = print_state(args(), fetch=fetch)
        return code, out.getvalue().strip()

    def test_prints_the_classified_state_once(self):
        self.assertEqual(self.query(lambda *a: [run()]), (0, "tests_state=success"))
        self.assertEqual(
            self.query(lambda *a: [run(conclusion="failure")]),
            (0, "tests_state=failed"),
        )

    def test_api_error_is_unknown_not_failed(self):
        for error in API_ERRORS:
            with self.subTest(error=repr(error)):
                self.assertEqual(
                    self.query(Mock(side_effect=error)), (0, "tests_state=unknown")
                )


class NewestPassingTests(unittest.TestCase):
    def pick(self, shas, fetch):
        out = io.StringIO()
        with patch.dict(os.environ, {"GH_TOKEN": "token"}), redirect_stdout(
            out
        ), redirect_stderr(io.StringIO()):
            code = print_newest_passing(
                args(newest_passing_on="main"), shas, fetch=fetch
            )
        return code, out.getvalue().strip()

    def test_the_first_passing_commit_wins(self):
        self.assertEqual(newest_passing(["c", "b", "a"], {"a", "b"}), "b")
        self.assertIsNone(newest_passing(["c", "b"], {"a"}))
        self.assertIsNone(newest_passing([], {"a"}))

    def test_prints_the_commit_or_nothing(self):
        self.assertEqual(self.pick(["c", "b"], lambda *a: {"b"}), (0, "b"))
        self.assertEqual(self.pick(["c"], lambda *a: {"b"}), (0, ""))

    def test_api_error_prints_nothing(self):
        for error in API_ERRORS:
            with self.subTest(error=repr(error)):
                self.assertEqual(self.pick(["c"], Mock(side_effect=error)), (0, ""))

    def test_a_response_cut_off_while_it_is_read_prints_nothing(self):
        for error in API_ERRORS:
            with self.subTest(error=repr(error)), patch(
                "urllib.request.urlopen", side_effect=[CutOffResponse(error)]
            ):
                self.assertEqual(self.pick(["c"], fetch_passing_shas), (0, ""))

    def test_missing_token_is_an_error(self):
        with patch.dict(os.environ, {}, clear=True), redirect_stderr(
            io.StringIO()
        ), redirect_stdout(io.StringIO()):
            self.assertEqual(
                print_newest_passing(args(newest_passing_on="main"), ["c"]), 2
            )

    def test_only_qualifying_successes_on_the_branch_count(self):
        import json

        runs = [
            dict(run(), head_sha="pushed"),
            dict(run(event="pull_request"), head_sha="pull-request"),
            dict(run(conclusion="failure"), head_sha="failed"),
        ]
        response = io.BytesIO(json.dumps({"workflow_runs": runs}).encode())
        with patch("urllib.request.urlopen", side_effect=[response]) as fetch:
            passing = fetch_passing_shas("owner/repo", "rust-tests.yml", "main", "t")
        self.assertEqual(passing, {"pushed"})
        url = fetch.call_args.args[0].full_url
        self.assertIn("branch=main", url)
        self.assertIn("status=success", url)


class GuidanceTests(unittest.TestCase):
    def test_guidance_names_the_rerun_command_and_the_bypass(self):
        for state in ("failed", "missing", "pending"):
            text = guidance(state, "rust-tests.yml", SHA, "v1.2.3")
            self.assertIn("gh workflow run rust-tests.yml --ref v1.2.3", text)
            self.assertIn("skip_test_gate=true", text)
            self.assertIn(SHA, text)


if __name__ == "__main__":
    unittest.main()
