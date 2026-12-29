# SPDX-FileCopyrightText: 2024-2026 Temps Contributors
# SPDX-License-Identifier: MIT OR Apache-2.0

"""Tests for release_retry.py: which releases are retried, and which never.

fixtures/release_retry.json holds GitHub API answers for real Release runs,
cut down to the fields a person or the script reads. Its run lost both macOS
builds to missing runners. How the workflows call the script is checked in
test-nightly-release-workflows.sh.
"""

import contextlib
import copy
import io
import json
import os
from datetime import datetime, timedelta, timezone
from pathlib import Path
import unittest
from unittest import mock
import urllib.error

import release_retry as rr

SAVED = json.loads((Path(__file__).parent / "fixtures" / "release_retry.json").read_text())
REPOSITORY = "gotempsh/temps"
RUN_ID = SAVED["run"]["id"]
NOW = datetime(2026, 12, 28, 11, 45, tzinfo=timezone.utc)
REQUEST = {"id": 1, "name": rr.REQUEST_JOB, "status": "completed", "conclusion": "success",
           "runner_id": 5, "runner_name": "GitHub Actions 5", "steps": [{}]}


class FakeApi:
    """The saved answers as they were when the run had just failed, open to change."""

    def __init__(self):
        saved = copy.deepcopy(SAVED)
        self.run = saved["run"]
        self.jobs = saved["passed_jobs"] + saved["no_runner_jobs"] + [REQUEST]
        self.annotations = saved["annotations"]
        self.artifacts = {item["name"]: [item] for item in saved["artifacts"]}
        self.runs = [run for run in saved["release_runs"] if rr.parse_time(run["created_at"]) < NOW]
        self.newer = [run for run in saved["release_runs"] if rr.parse_time(run["created_at"]) >= NOW]
        self.unlisted = 0
        self.posts = []

    def releases(self):
        return {"total_count": len(self.runs) + self.unlisted, "workflow_runs": self.runs}

    def __call__(self, method, path):
        if method == "POST":
            self.posts.append(path)
            return {}
        if path == f"actions/runs/{RUN_ID}":
            return dict(self.run)
        if path == f"actions/runs/{RUN_ID}/jobs?filter=latest&per_page=100":
            return {"total_count": len(self.jobs), "jobs": self.jobs}
        if path.startswith(f"actions/runs/{RUN_ID}/artifacts?name="):
            return {"artifacts": self.artifacts.get(path.partition("=")[2], [])}
        if path.startswith("check-runs/"):
            return self.annotations[path.split("/")[1]]
        if path == "actions/workflows/release.yml/runs?per_page=100":
            return self.releases()
        raise AssertionError(f"unexpected call: {method} {path}")


class RetryTests(unittest.TestCase):
    def setUp(self):
        self.api = FakeApi()
        self.clock = NOW
        self.slept = []
        self.said = ""

    def retry(self, attempt=1, dry_run=False, while_waiting=lambda: None):
        def sleep(seconds):
            self.slept.append(seconds)
            self.clock += timedelta(seconds=seconds)
            if seconds == rr.WAIT.total_seconds():
                while_waiting()

        def say(text):
            self.said = text

        with contextlib.redirect_stdout(io.StringIO()):
            return rr.retry(self.api, REPOSITORY, RUN_ID, attempt, say, dry_run, sleep, lambda: self.clock)

    def assert_refused(self, reason, **call):
        self.assertFalse(self.retry(**call))
        self.assertEqual(self.api.posts, [])
        self.assertIn(reason, self.said)

    def test_macos_builds_without_a_runner_are_retried_after_the_wait(self):
        self.assertTrue(self.retry())
        self.assertEqual(self.slept, [30 * 60])
        self.assertEqual(self.api.posts, [f"actions/runs/{RUN_ID}/rerun-failed-jobs"])
        self.assertIn("Attempt 2 of at most 6", self.said)

    def test_a_dry_run_changes_nothing_and_does_not_wait(self):
        self.assertTrue(self.retry(dry_run=True))
        self.assertEqual((self.api.posts, self.slept), ([], []))
        self.assertIn("Would retry", self.said)

    def test_a_real_failure_is_not_retried(self):
        self.api.jobs = SAVED["passed_jobs"] + [SAVED["failed_job"], REQUEST]
        self.assert_refused("'Require passing Rust Tests' ended as failure for another reason")
        self.assertEqual(self.slept, [])

    def test_one_real_failure_next_to_missing_runners_is_not_retried(self):
        self.api.jobs.append(SAVED["failed_job"])
        self.assert_refused("'Require passing Rust Tests' ended as failure for another reason")

    def test_a_run_a_person_cancelled_is_not_retried(self):
        self.api.run["conclusion"] = "cancelled"
        self.api.jobs = SAVED["passed_jobs"] + SAVED["cancelled_by_person_jobs"] + [REQUEST]
        self.assert_refused("conclusion cancelled, not failed")
        for job in SAVED["cancelled_by_person_jobs"]:
            self.assertIn(f"'{job['name']}' ended as cancelled for another reason", self.said)

    def test_every_sign_of_a_missing_runner_is_required(self):
        job, notes = SAVED["no_runner_jobs"][0], SAVED["annotations"][str(SAVED["no_runner_jobs"][0]["id"])]
        self.assertTrue(rr.never_got_a_runner(job, notes))
        self.assertFalse(rr.never_got_a_runner(job, []))
        self.assertFalse(rr.never_got_a_runner(job, notes[1:]))
        self.assertFalse(rr.never_got_a_runner(job, notes + [{"message": "The run was canceled by @maintainer."}]))
        for changed in ({"runner_id": 7}, {"runner_name": "GitHub Actions 7"}, {"steps": [{"name": "Set up job"}]},
                        {"conclusion": "timed_out"}, {"conclusion": None}):
            with self.subTest(changed=changed):
                self.assertFalse(rr.never_got_a_runner({**job, **changed}, notes))

    def test_the_sixth_attempt_is_the_last(self):
        self.api.run["run_attempt"] = 5
        self.assertTrue(self.retry(attempt=5))
        self.api.posts.clear()
        self.api.run["run_attempt"] = 6
        self.assert_refused("attempt 6 was the last of 6; the release stays failed", attempt=6)

    def test_an_attempt_someone_else_started_is_left_alone(self):
        self.assert_refused("attempt 2 already followed attempt 1",
                            while_waiting=lambda: self.api.run.update(run_attempt=2, status="in_progress"))

    def test_artifacts_must_outlive_the_retry(self):
        # web-dist expires at 10:17:40 on the 30th: 30 minutes of waiting and 3 hours of retry before that.
        self.clock = datetime(2026, 12, 30, 6, 47, 40, tzinfo=timezone.utc)
        self.assertTrue(self.retry())
        self.api.posts.clear()
        self.clock = datetime(2026, 12, 30, 6, 47, 41, tzinfo=timezone.utc)
        self.assert_refused("the artifact web-dist expires too soon (2026-12-30 10:17 UTC)")

    def test_a_missing_or_expired_artifact_is_not_retried(self):
        self.api.artifacts["web-dist"][0]["expired"] = True
        del self.api.artifacts["runtime-image-manifest"]
        self.assert_refused("the artifact web-dist is gone")
        self.assertIn("the artifact runtime-image-manifest is gone", self.said)

    def test_a_release_that_starts_during_the_wait_stops_the_retry(self):
        self.assert_refused("a newer release run exists: v0.1.0-nightly.20261229.d2d787d19",
                            while_waiting=lambda: self.api.runs.extend(self.api.newer))
        self.assertEqual(self.slept, [30 * 60])

    def test_a_release_without_the_publish_check_is_not_retried(self):
        self.api.jobs.remove(REQUEST)
        self.assert_refused("its commit has no check that keeps a late retry")

    def test_only_server_releases_of_this_repository(self):
        for change in ({"head_repository": {"full_name": "someone/temps"}}, {"head_repository": None},
                       {"repository": {"full_name": "someone/temps"}}, {"event": "pull_request"},
                       {"path": ".github/workflows/other.yml"}, {"head_branch": "main"},
                       {"head_branch": "libraries/v0.1.0-beta.66"}):
            with self.subTest(change=change):
                self.api = FakeApi()
                self.api.run.update(change)
                self.assert_refused("it is not a server release of gotempsh/temps")

    def test_a_run_that_does_not_finish_is_not_retried(self):
        self.api.run["status"] = "in_progress"
        self.assert_refused("the run is in_progress")
        self.assertEqual(sum(self.slept), rr.COMPLETION_DEADLINE.total_seconds())

    def test_an_incomplete_job_list_is_an_error(self):
        api = self.api
        self.api = lambda method, path: (
            {**api(method, path), "total_count": 101} if "/jobs?" in path else api(method, path))
        with self.assertRaisesRegex(ValueError, "lists 101 jobs"):
            self.retry()
        self.assertEqual(api.posts, [])


class NewerReleaseTests(unittest.TestCase):
    def setUp(self):
        self.api = FakeApi()

    def other(self, **changes):
        return {**copy.deepcopy(self.api.runs[1]), "id": 9, **changes}

    def newer(self, other):
        self.api.runs.append(other)
        found = [run["id"] for run in rr.newer_releases(self.api.run, self.api.releases())]
        self.api.runs.remove(other)
        return found

    def test_a_later_run_counts_whatever_its_channel_and_result(self):
        for ref in ("v0.1.0-nightly.20261228.31610208c", "v0.1.0-beta.70", "v0.1.0"):
            for conclusion in ("success", "failure", None):
                with self.subTest(ref=ref, conclusion=conclusion):
                    self.assertEqual(self.newer(self.other(
                        head_branch=ref, conclusion=conclusion, created_at="2026-12-28T10:34:58Z")), [9])

    def test_an_earlier_run_of_a_later_commit_counts(self):
        self.assertEqual(self.newer(self.other(head_commit={"timestamp": "2026-12-28T08:25:19Z"})), [9])
        self.assertEqual(self.newer(self.other(head_commit={"timestamp": "2026-12-28T08:25:18Z"})), [])

    def test_runs_that_publish_no_server_do_not_count(self):
        for ref in ("main", "ci/faster-release", "libraries/v0.1.0-beta.70", None):
            with self.subTest(ref=ref):
                self.assertEqual(self.newer(self.other(head_branch=ref, created_at="2026-12-28T12:00:00Z")), [])

    def test_a_run_too_old_to_be_listed_is_an_error(self):
        with self.assertRaisesRegex(ValueError, "not among the latest"):
            rr.newer_releases(self.api.run, {"total_count": 1, "workflow_runs": self.api.newer})

    def test_an_old_commit_is_an_error_when_a_newer_release_may_not_be_listed(self):
        oldest = min(run["created_at"] for run in self.api.runs)
        self.api.unlisted = 141
        for committed, refused in ((oldest, False), ("2026-12-26T09:14:07Z", True)):
            self.api.run["head_commit"]["timestamp"] = committed
            with self.subTest(committed=committed):
                if refused:
                    with self.assertRaisesRegex(ValueError, "a newer release may not be listed"):
                        rr.newer_releases(self.api.run, self.api.releases())
                else:
                    rr.newer_releases(self.api.run, self.api.releases())
        self.api.unlisted = 0
        rr.newer_releases(self.api.run, self.api.releases())

    def test_the_guard_lets_only_the_newest_release_publish(self):
        with contextlib.redirect_stdout(io.StringIO()):
            rr.guard(self.api, RUN_ID)
            self.api.runs = self.api.newer + self.api.runs
            with self.assertRaisesRegex(RuntimeError, "v0.1.0-nightly.20261229.d2d787d19 .* is newer"):
                rr.guard(self.api, RUN_ID)


class CommandTests(unittest.TestCase):
    ENVIRONMENT = {"GH_TOKEN": "token", "GITHUB_REPOSITORY": REPOSITORY}

    def main(self, *arguments, api):
        out = io.StringIO()
        with mock.patch.dict(os.environ, self.ENVIRONMENT, clear=True), \
                mock.patch.object(rr, "github_api", return_value=api), contextlib.redirect_stdout(out):
            return rr.main([*arguments, "--run-id", str(RUN_ID)]), out.getvalue()

    def test_a_refused_guard_fails_the_step(self):
        api = FakeApi()
        self.assertEqual(self.main("guard", api=api)[0], 0)
        api.runs = api.newer + api.runs
        status, output = self.main("guard", api=api)
        self.assertEqual(status, 1)
        self.assertIn("::error::Not publishing", output)

    def test_an_api_failure_retries_nothing_and_publishes_nothing(self):
        for command in (["retry", "--run-attempt", "1", "--dry-run"], ["guard"]):
            for failure in (RuntimeError("GET answered 502"), KeyError("head_commit")):
                with self.subTest(command=command, failure=failure):
                    self.assertEqual(self.main(*command, api=mock.Mock(side_effect=failure))[0], 1)

    def test_reads_are_tried_again_and_the_rerun_is_not(self):
        def answer(code):
            return urllib.error.HTTPError("url", code, "", {}, io.BytesIO())

        for method, code, calls in (("GET", 502, 3), ("GET", 404, 1), ("POST", 502, 1)):
            with self.subTest(method=method, code=code), \
                    mock.patch("urllib.request.urlopen", side_effect=answer(code)) as opened:
                with self.assertRaisesRegex(RuntimeError, f"answered {code}"):
                    rr.github_api(REPOSITORY, "token", sleep=lambda _seconds: None)(method, "x")
                self.assertEqual(opened.call_count, calls)


if __name__ == "__main__":
    unittest.main()
