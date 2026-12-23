#!/usr/bin/env python3
# SPDX-FileCopyrightText: 2024-2026 Temps Contributors
# SPDX-License-Identifier: MIT OR Apache-2.0

"""Tests for ci-label-rerun.py and the workflow that runs it.

Adding a suite label has to end with a Rust Tests run that read it, without
restarting a run that already did, and without ever touching the run of
another pull request. The last group pins ci-labels.yml and rust-tests.yml to
what the script and the classifier assume about them.
"""

from __future__ import annotations

import contextlib
import importlib.util
import io
import json
import os
import subprocess
import sys
import unittest
from datetime import datetime, timedelta, timezone
from pathlib import Path
from typing import Any

SCRIPTS = Path(__file__).resolve().parent
REPO_ROOT = SCRIPTS.parent.parent


def load(name: str, file: str):
    spec = importlib.util.spec_from_file_location(name, SCRIPTS / file)
    assert spec is not None and spec.loader is not None
    module = importlib.util.module_from_spec(spec)
    # Dataclasses look their module up by name while the class is created.
    sys.modules[name] = module
    spec.loader.exec_module(module)
    return module


rerun = load("ci_label_rerun", "ci-label-rerun.py")
classify = load("classify_ci_changes", "classify-ci-changes.py")

ASKED = datetime(2026, 1, 5, 12, 0, 0, tzinfo=timezone.utc)
HEAD = "a" * 40


def stamp(moment: datetime) -> str:
    return moment.strftime("%Y-%m-%dT%H:%M:%SZ")


def run(status: str = "completed", attempt: int = 1, **fields: Any) -> dict[str, Any]:
    return {
        "id": 7,
        "status": status,
        "run_attempt": attempt,
        "created_at": stamp(ASKED - timedelta(minutes=30)),
        "head_branch": "feature",
        "head_repository": {"full_name": "example/project"},
        **fields,
    }


def changes_job(read_at: datetime | None, status: str = "completed", attempt: int = 1, **step: Any) -> dict[str, Any]:
    return {
        "name": rerun.CHANGES_JOB,
        "status": status,
        "run_attempt": attempt,
        "steps": [
            {"name": "Checkout code", "status": "completed", "started_at": stamp(ASKED - timedelta(hours=1))},
            {
                "name": rerun.LABEL_STEP,
                "status": "completed" if read_at else "queued",
                "started_at": stamp(read_at) if read_at else None,
                **step,
            },
        ],
    }


PULL = {
    "number": 12,
    "state": "open",
    "base": {"ref": "main"},
    "head": {"sha": HEAD, "ref": "feature", "repo": {"full_name": "example/project"}},
}


class DecisionTests(unittest.TestCase):
    def test_a_head_without_a_run_is_left_to_read_the_label_itself(self) -> None:
        self.assertEqual(rerun.decide(None, [], ASKED).action, rerun.NOTHING)

    def test_a_finished_run_that_read_the_labels_earlier_is_rerun(self) -> None:
        jobs = [changes_job(ASKED - timedelta(minutes=20))]
        self.assertEqual(rerun.decide(run(), jobs, ASKED).action, rerun.RERUN)

    def test_a_run_in_progress_that_read_the_labels_earlier_is_cancelled_first(self) -> None:
        jobs = [changes_job(ASKED - timedelta(minutes=5))]
        self.assertEqual(rerun.decide(run("in_progress"), jobs, ASKED).action, rerun.CANCEL_THEN_RERUN)

    def test_a_run_whose_change_detection_is_still_queued_is_left_alone(self) -> None:
        for jobs in ([], [changes_job(None, status="queued")], [changes_job(None, status="in_progress")]):
            for status in ("queued", "in_progress"):
                with self.subTest(jobs=len(jobs), status=status):
                    self.assertEqual(rerun.decide(run(status), jobs, ASKED).action, rerun.NOTHING)

    def test_a_run_that_read_the_labels_after_this_one_is_left_alone(self) -> None:
        # Two labels added together: the restart for the first already reads
        # the second, and must not be restarted again.
        jobs = [changes_job(ASKED + timedelta(minutes=1), status="in_progress")]
        for status in ("in_progress", "completed"):
            with self.subTest(status=status):
                self.assertEqual(rerun.decide(run(status), jobs, ASKED).action, rerun.NOTHING)

    def test_a_read_too_close_to_the_label_is_repeated(self) -> None:
        # The two times come from different clocks.
        for seconds in (-1, 0, 1, 29):
            jobs = [changes_job(ASKED + timedelta(seconds=seconds))]
            with self.subTest(seconds=seconds):
                self.assertEqual(rerun.decide(run(), jobs, ASKED).action, rerun.RERUN)
        jobs = [changes_job(ASKED + rerun.CLOCK_MARGIN)]
        self.assertEqual(rerun.decide(run(), jobs, ASKED).action, rerun.NOTHING)

    def test_a_partial_rerun_that_reuses_change_detection_is_restarted(self) -> None:
        # "Re-run failed jobs": attempt 2 runs the failed jobs and reuses
        # attempt 1's change detection, which read the labels before this one.
        reused = [
            changes_job(ASKED - timedelta(minutes=20), attempt=1),
            {"name": "Unit Tests (unit-a)", "status": "in_progress", "run_attempt": 2, "steps": []},
        ]
        self.assertEqual(
            rerun.decide(run("in_progress", attempt=2), reused, ASKED).action, rerun.CANCEL_THEN_RERUN
        )
        self.assertEqual(rerun.decide(run("completed", attempt=2), reused, ASKED).action, rerun.RERUN)

    def test_a_full_rerun_is_judged_by_its_own_change_detection(self) -> None:
        # Both attempts are listed: the current one's job decides.
        earlier = changes_job(ASKED - timedelta(minutes=20), attempt=1)
        for current, expected in (
            (changes_job(None, status="queued", attempt=2), rerun.NOTHING),
            (changes_job(ASKED + timedelta(minutes=1), status="in_progress", attempt=2), rerun.NOTHING),
            (changes_job(ASKED - timedelta(minutes=1), attempt=2), rerun.CANCEL_THEN_RERUN),
        ):
            for jobs in ([earlier, current], [current, earlier]):
                with self.subTest(current=current["status"], first=jobs[0]["run_attempt"]):
                    self.assertEqual(rerun.decide(run("in_progress", attempt=2), jobs, ASKED).action, expected)

    def test_a_reused_change_detection_that_read_the_label_is_left_alone(self) -> None:
        # The label was added, the run restarted and read it, then failed
        # jobs were re-run: nothing is missing.
        reused = [changes_job(ASKED + timedelta(minutes=2), attempt=2)]
        self.assertEqual(rerun.decide(run("in_progress", attempt=3), reused, ASKED).action, rerun.NOTHING)

    def test_a_finished_run_that_never_read_the_labels_is_rerun(self) -> None:
        for jobs in (
            [],
            [changes_job(None)],
            [changes_job(ASKED + timedelta(minutes=1), conclusion="skipped")],
            [{"name": rerun.CHANGES_JOB, "status": "completed", "run_attempt": 1, "steps": []}],
        ):
            with self.subTest(jobs=jobs):
                self.assertEqual(rerun.decide(run(), jobs, ASKED).action, rerun.RERUN)

    def test_every_decision_says_why(self) -> None:
        for decision in (
            rerun.decide(None, [], ASKED),
            rerun.decide(run(), [changes_job(ASKED - timedelta(minutes=20))], ASKED),
            rerun.decide(run("in_progress"), [changes_job(ASKED - timedelta(minutes=20))], ASKED),
        ):
            self.assertTrue(decision.reason)


class RunSelectionTests(unittest.TestCase):
    def test_the_newest_run_of_this_pull_request_is_chosen(self) -> None:
        older = run(id=1, created_at=stamp(ASKED - timedelta(hours=2)))
        newer = run(id=2, created_at=stamp(ASKED - timedelta(hours=1)))
        self.assertEqual(rerun.latest_run([older, newer], PULL)["id"], 2)
        self.assertEqual(rerun.latest_run([newer, older], PULL)["id"], 2)

    def test_another_pull_request_on_the_same_commit_is_never_chosen(self) -> None:
        other_branch = run(id=3, head_branch="other")
        fork = run(id=4, head_repository={"full_name": "someone/project"})
        deleted_fork = run(id=5, head_repository=None)
        self.assertIsNone(rerun.latest_run([other_branch, fork, deleted_fork], PULL))

    def test_no_runs_is_no_run(self) -> None:
        self.assertIsNone(rerun.latest_run([], PULL))

    def test_a_run_that_names_another_pull_request_is_never_chosen(self) -> None:
        # Same commit, branch and repository: only the number tells them apart.
        theirs = run(id=6, pull_requests=[{"number": 13}])
        self.assertIsNone(rerun.latest_run([theirs], PULL))
        ours = run(id=7, pull_requests=[{"number": 13}, {"number": 12}])
        self.assertEqual(rerun.latest_run([theirs, ours], PULL)["id"], 7)

    def test_a_run_that_names_no_pull_request_is_matched_on_its_head(self) -> None:
        # What a run for a pull request from a fork looks like.
        for listed in ([], None):
            with self.subTest(pull_requests=listed):
                self.assertEqual(rerun.latest_run([run(id=8, pull_requests=listed)], PULL)["id"], 8)
        self.assertEqual(rerun.latest_run([run(id=9)], PULL)["id"], 9)


class FakeApi:
    """Answers the calls `handle` makes and records the ones that change a run."""

    def __init__(
        self,
        runs: list[dict[str, Any]],
        jobs: list[dict[str, Any]],
        *,
        pull: dict[str, Any] = PULL,
        stops_after: int = 0,
        refuse: str | None = None,
    ) -> None:
        self.runs = runs
        self.jobs = jobs
        self.pull = pull
        self.stops_after = stops_after
        self.refuse = refuse
        self.polls = 0
        self.calls: list[str] = []
        self.listed: list[str] = []

    def __call__(self, method: str, path: str) -> dict[str, Any]:
        if method == "POST":
            if self.refuse and path.endswith(self.refuse):
                raise RuntimeError(f"POST {path} answered 403: Resource not accessible by integration")
            self.calls.append(path)
            return {}
        if path == "pulls/12":
            return self.pull
        if path == "actions/runs/99":
            return {"created_at": stamp(ASKED)}
        if path.startswith(f"actions/workflows/{rerun.WORKFLOW_FILE}/runs?"):
            self.listed.append(path)
            return {"workflow_runs": self.runs}
        if path.endswith("/jobs?filter=latest&per_page=100"):
            return {"jobs": self.jobs}
        if path == "actions/runs/7":
            self.polls += 1
            return {"status": "completed" if self.polls > self.stops_after else "in_progress"}
        raise AssertionError(f"unexpected call: {method} {path}")


class Clock:
    def __init__(self) -> None:
        self.time = 0.0
        self.slept: list[float] = []

    def now(self) -> float:
        return self.time

    def sleep(self, seconds: float) -> None:
        self.slept.append(seconds)
        self.time += seconds


class HandleTests(unittest.TestCase):
    def handle(self, api: FakeApi, clock: Clock | None = None):
        clock = clock or Clock()
        return rerun.handle(api, 12, 99, lambda _line: None, sleep=clock.sleep, now=clock.now)

    def test_a_finished_run_is_rerun_and_nothing_else(self) -> None:
        api = FakeApi([run()], [changes_job(ASKED - timedelta(minutes=20))])
        self.assertEqual(self.handle(api).action, rerun.RERUN)
        self.assertEqual(api.calls, ["actions/runs/7/rerun"])

    def test_the_run_is_looked_up_for_the_current_head_of_the_pull_request(self) -> None:
        api = FakeApi([run()], [changes_job(ASKED - timedelta(minutes=20))])
        self.handle(api)
        (listed,) = api.listed
        self.assertIn(f"head_sha={HEAD}", listed)
        self.assertIn("event=pull_request", listed)

    def test_a_run_in_progress_is_rerun_only_once_it_has_stopped(self) -> None:
        api = FakeApi([run("in_progress")], [changes_job(ASKED - timedelta(minutes=5))], stops_after=3)
        clock = Clock()
        self.assertEqual(self.handle(api, clock).action, rerun.CANCEL_THEN_RERUN)
        self.assertEqual(api.calls, ["actions/runs/7/cancel", "actions/runs/7/rerun"])
        self.assertEqual(clock.slept, [rerun.POLL_SECONDS] * 3)

    def test_a_run_that_never_stops_is_reported_and_not_rerun(self) -> None:
        api = FakeApi([run("in_progress")], [changes_job(ASKED - timedelta(minutes=5))], stops_after=10**6)
        with self.assertRaisesRegex(TimeoutError, "run 7 was cancelled but had not stopped"):
            self.handle(api)
        self.assertEqual(api.calls, ["actions/runs/7/cancel"])

    def test_nothing_is_changed_when_the_run_will_read_the_label(self) -> None:
        for runs, jobs in (
            ([], []),
            ([run("queued")], []),
            ([run("in_progress")], [changes_job(ASKED + timedelta(minutes=2))]),
        ):
            api = FakeApi(runs, jobs)
            with self.subTest(runs=len(runs), jobs=len(jobs)):
                self.assertEqual(self.handle(api).action, rerun.NOTHING)
                self.assertEqual(api.calls, [])

    def test_a_closed_pull_request_is_left_alone(self) -> None:
        api = FakeApi([run()], [changes_job(ASKED - timedelta(minutes=20))], pull={**PULL, "state": "closed"})
        self.assertEqual(self.handle(api).action, rerun.NOTHING)
        self.assertEqual(api.calls, [])
        self.assertEqual(api.listed, [])

    def test_a_second_pull_request_on_the_same_head_with_another_base_touches_nothing(self) -> None:
        # `feature` into `main` has a Rust Tests run; `feature` into `release`
        # has none, and a label on it must not restart the other one's run,
        # finished or in progress.
        other = {**PULL, "number": 13, "base": {"ref": "release"}}
        for status in ("completed", "in_progress"):
            api = FakeApi(
                [run(status, pull_requests=[{"number": 12}])],
                [changes_job(ASKED - timedelta(minutes=20))],
                pull=other,
            )
            with self.subTest(status=status):
                decision = self.handle(api)
                self.assertEqual(decision.action, rerun.NOTHING)
                self.assertIn("targets release", decision.reason)
                self.assertEqual(api.calls, [])
                # Not even looked up.
                self.assertEqual(api.listed, [])

    def test_a_run_of_another_pull_request_into_the_same_base_is_not_restarted(self) -> None:
        # The base is right, but the only run on this head names another
        # pull request: there is nothing of this one's to restart.
        api = FakeApi([run(pull_requests=[{"number": 13}])], [changes_job(ASKED - timedelta(minutes=20))])
        self.assertEqual(self.handle(api).action, rerun.NOTHING)
        self.assertEqual(api.calls, [])

    def test_a_refused_rerun_fails_with_the_manual_route(self) -> None:
        # What a pull request from a fork gets: a token that may only read.
        api = FakeApi([run()], [changes_job(ASKED - timedelta(minutes=20))], refuse="/rerun")
        original = rerun.github_api
        rerun.github_api = lambda _repository, _token: api
        environment = {"GITHUB_REPOSITORY": "example/project", "GH_TOKEN": "t", "GITHUB_RUN_ID": "99"}
        previous = {key: os.environ.get(key) for key in environment}
        os.environ.update(environment)
        stderr = io.StringIO()
        try:
            with contextlib.redirect_stdout(io.StringIO()), contextlib.redirect_stderr(stderr):
                status = rerun.main(["--pull-request", "12", "--label", "ci-full"])
        finally:
            rerun.github_api = original
            for key, value in previous.items():
                if value is None:
                    del os.environ[key]
                else:
                    os.environ[key] = value
        self.assertEqual(status, 1)
        self.assertIn("::error::Could not restart Rust Tests for the label ci-full", stderr.getvalue())
        self.assertIn("answered 403", stderr.getvalue())
        self.assertIn('"Re-run all jobs"', stderr.getvalue())


class WorkflowTests(unittest.TestCase):
    """ci-labels.yml and rust-tests.yml agree with the scripts."""

    @classmethod
    def setUpClass(cls) -> None:
        cls.labels = cls.parse("ci-labels.yml")
        cls.rust_tests = cls.parse("rust-tests.yml")

    @staticmethod
    def parse(name: str) -> dict[str, Any]:
        # Ruby's YAML ships on every runner; Python has none in the stdlib.
        dumped = subprocess.run(
            [
                "ruby",
                "-ryaml",
                "-rjson",
                "-e",
                "puts JSON.generate(YAML.safe_load(File.read(ARGV[0]), aliases: true))",
                str(REPO_ROOT / ".github" / "workflows" / name),
            ],
            check=True,
            capture_output=True,
            text=True,
        ).stdout
        workflow = json.loads(dumped)
        # YAML 1.1 reads the key `on` as a boolean.
        workflow["on"] = workflow.get("on", workflow.get("true"))
        return workflow

    def test_the_job_runs_for_exactly_the_suite_labels(self) -> None:
        condition = self.labels["jobs"]["rerun"]["if"]
        prefix, suffix = "contains(fromJSON('", "'), github.event.label.name)"
        self.assertTrue(condition.startswith(prefix) and condition.endswith(suffix), condition)
        listed = json.loads(condition[len(prefix) : -len(suffix)])
        self.assertEqual(sorted(listed), sorted(classify.SUITE_LABELS))

    def test_only_an_added_label_starts_it(self) -> None:
        # Removing a label must not restart, and so cancel, anything.
        self.assertEqual(list(self.labels["on"]), ["pull_request"])
        self.assertEqual(self.labels["on"]["pull_request"]["types"], ["labeled"])

    def test_it_runs_for_the_pull_requests_rust_tests_runs_for(self) -> None:
        # One branch can be the head of two pull requests with different
        # bases. The run is found by its head, so a label on a pull request
        # Rust Tests does not run for would restart the other one's run.
        branches = self.rust_tests["on"]["pull_request"]["branches"]
        self.assertEqual(self.labels["on"]["pull_request"]["branches"], branches)
        # The script refuses any other base itself, whatever started it.
        self.assertEqual(list(rerun.RUST_TESTS_BASES), branches)
        # With one base, a head has at most one open pull request here. A
        # second base needs the run chosen by more than its head.
        self.assertEqual(len(branches), 1)
        self.assertNotIn("branches-ignore", self.labels["on"]["pull_request"])
        self.assertNotIn("branches-ignore", self.rust_tests["on"]["pull_request"])

    def test_rust_tests_does_not_listen_for_labels(self) -> None:
        # A run started by a label event cancels the run in progress and
        # reports every required check again.
        pull_request = self.rust_tests["on"]["pull_request"] or {}
        self.assertNotIn("types", pull_request)
        self.assertNotIn("pull_request_target", self.rust_tests["on"])
        self.assertNotIn("pull_request_target", self.labels["on"])

    def test_only_the_rerun_job_may_change_runs(self) -> None:
        self.assertEqual(self.labels["permissions"], {})
        self.assertEqual(
            self.labels["jobs"]["rerun"]["permissions"],
            {"actions": "write", "contents": "read", "pull-requests": "read"},
        )
        self.assertEqual(list(self.labels["jobs"]), ["rerun"])

    def test_label_events_for_one_pull_request_run_one_at_a_time(self) -> None:
        self.assertEqual(
            self.labels["concurrency"],
            {"group": "ci-labels-${{ github.event.pull_request.number }}", "cancel-in-progress": False},
        )

    def test_the_label_and_the_number_reach_the_script_through_the_environment(self) -> None:
        # Never interpolated into the shell: a label name is free text.
        step = self.labels["jobs"]["rerun"]["steps"][-1]
        self.assertNotIn("${{", step["run"])
        self.assertEqual(step["env"]["LABEL"], "${{ github.event.label.name }}")
        self.assertIn("ci-label-rerun.py", step["run"])

    def test_the_step_that_reads_the_labels_is_where_the_script_looks(self) -> None:
        changes = self.rust_tests["jobs"]["changes"]
        self.assertEqual(changes["name"], rerun.CHANGES_JOB)
        names = [step.get("name") for step in changes["steps"]]
        self.assertIn(rerun.LABEL_STEP, names)
        # Read before they are used.
        self.assertLess(names.index(rerun.LABEL_STEP), names.index("Classify changed files"))
        self.assertEqual(self.rust_tests["name"], "Rust Tests")
        self.assertTrue((REPO_ROOT / ".github" / "workflows" / rerun.WORKFLOW_FILE).is_file())


if __name__ == "__main__":
    unittest.main()
