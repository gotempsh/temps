#!/usr/bin/env python3
# SPDX-FileCopyrightText: 2024-2026 Temps Contributors
# SPDX-License-Identifier: MIT OR Apache-2.0

"""Start the suites a label asks for on a pull request, without a new push.

Why this exists: rust-tests.yml runs the integration, E2E and scenario suites
on a pull request only when it carries a label that asks for them
(SUITE_LABELS in classify-ci-changes.py), and it reads the labels when its
`changes` job runs. A label added after that would wait for the next push.
ci-labels.yml runs this script when such a label is added, and the script
re-runs the pull request's Rust Tests run so that `changes` reads the labels
again.

Re-running is the whole mechanism, on purpose. Were rust-tests.yml to listen
for label events itself, any label would start a run that cancels the one in
progress, and that run's skipped jobs would report the required checks as
passing over the results of the run that tested the commit.

Which run. A branch can be the head of two pull requests with different
bases, and Rust Tests runs for one base only (RUST_TESTS_BASES), so a pull
request into any other base has no run and is left alone before one is looked
up; ci-labels.yml does not even start for it. The run is then found by the
head commit, branch and repository, and where it lists its pull requests this
one must be among them (a run from a fork lists none).

What happens to the latest Rust Tests run of the pull request's current head:

  no run yet, or `changes` has not read the labels yet   nothing: it will
  `changes` read the labels after this one was added     nothing: it has
  the run has finished                                   it is re-run
  the run is in progress                                 it is cancelled,
                                                         then re-run

A re-run reports every check of the run again, the required ones included:
they are pending until the new attempt finishes. Removing a label does nothing
here; the next push simply runs without it.

Fail loud. This is the only thing that acts on the label, so an error exits 1
and says how to do it by hand ("Re-run all jobs" on the Rust Tests run reads
the label too). The usual cause is a pull request from a fork, whose token may
not re-run anything.
"""

from __future__ import annotations

import argparse
import json
import os
import re
import sys
import time
import urllib.error
import urllib.request
from collections.abc import Callable
from dataclasses import dataclass
from datetime import datetime, timedelta
from typing import Any

WORKFLOW_FILE = "rust-tests.yml"
# The base branches Rust Tests runs pull requests for. A test pins this, and
# the trigger of ci-labels.yml, to that workflow's own filter.
RUST_TESTS_BASES = ("main",)
# The job and step of rust-tests.yml that read the labels. A test pins both
# names against the workflow.
CHANGES_JOB = "Detect code changes"
LABEL_STEP = "Read the labels that ask for more suites"
# Step times come from the runner's clock and the label's from GitHub's. A
# read counts as "after the label" only when it is later by this much; a read
# closer than that is repeated, which costs a restart and never a suite.
CLOCK_MARGIN = timedelta(seconds=30)
# How long a cancelled run may take to stop before this gives up.
CANCEL_DEADLINE = timedelta(minutes=5)
POLL_SECONDS = 5

NOTHING = "nothing"
RERUN = "rerun"
CANCEL_THEN_RERUN = "cancel-then-rerun"

# (method, path under repos/<repository>/) -> the decoded JSON object, or {}.
Api = Callable[[str, str], dict[str, Any]]


@dataclass(frozen=True)
class Decision:
    action: str
    reason: str


def parse_time(value: str) -> datetime:
    return datetime.fromisoformat(value.replace("Z", "+00:00"))


def latest_run(runs: list[dict[str, Any]], pull: dict[str, Any]) -> dict[str, Any] | None:
    """The newest Rust Tests run for this pull request's head, if any.

    The runs were already narrowed to the head commit; two pull requests can
    share one, so the branch and the repository it lives in must match too,
    and a run that says which pull requests it belongs to must name this one.
    A run from a fork names none, and is matched on the rest.
    """
    head = pull["head"]
    repository = (head.get("repo") or {}).get("full_name")
    number = pull.get("number")

    def names_this_pull_request(run: dict[str, Any]) -> bool:
        listed = [entry.get("number") for entry in run.get("pull_requests") or []]
        return not listed or number in listed

    mine = [
        run
        for run in runs
        if run.get("head_branch") == head["ref"]
        and (run.get("head_repository") or {}).get("full_name") == repository
        and names_this_pull_request(run)
    ]
    return max(mine, key=lambda run: parse_time(run["created_at"]), default=None)


def labels_read_at(run: dict[str, Any], jobs: list[dict[str, Any]]) -> tuple[str, datetime | None]:
    """When this attempt of the run read the labels.

    Returns ("pending", None) while it has not, ("read", time) once the step
    has started, and ("unknown", None) when the attempt went by without it.

    "Re-run failed jobs" starts an attempt that reuses the earlier attempt's
    change detection instead of running it again, so that attempt decided on
    the labels the earlier one read. The job of this attempt counts when there
    is one; otherwise the newest earlier one does, and its read time says
    whether it saw the label. Should that be a full re-run whose own jobs are
    not listed yet, the cost is one more restart, never a missed label.
    """
    attempt = run.get("run_attempt")
    candidates = [job for job in jobs if job.get("name") == CHANGES_JOB]
    job = next(
        (job for job in candidates if job.get("run_attempt") == attempt),
        max(candidates, key=lambda job: job.get("run_attempt") or 0, default=None),
    )
    finished = run.get("status") == "completed"
    if job is None:
        return ("unknown" if finished else "pending"), None
    step = next((step for step in job.get("steps") or [] if step.get("name") == LABEL_STEP), None)
    if step is None or not step.get("started_at") or step.get("conclusion") == "skipped":
        done = finished or job.get("status") == "completed"
        return ("unknown" if done else "pending"), None
    return "read", parse_time(step["started_at"])


def decide(run: dict[str, Any] | None, jobs: list[dict[str, Any]], asked_at: datetime) -> Decision:
    """What adding a suite label at `asked_at` does to `run`."""
    if run is None:
        return Decision(NOTHING, "this head has no Rust Tests run yet; it reads the labels when it starts")
    state, read_at = labels_read_at(run, jobs)
    if state == "pending":
        return Decision(NOTHING, "the run has not read the labels yet; it will see this one")
    if read_at is not None and read_at >= asked_at + CLOCK_MARGIN:
        return Decision(NOTHING, "the run read the labels after this one was added")
    if run.get("status") == "completed":
        return Decision(RERUN, "the run finished without this label")
    return Decision(CANCEL_THEN_RERUN, "the run is in progress without this label")


def act(
    api: Api,
    run_id: int,
    decision: Decision,
    *,
    sleep: Callable[[float], None] = time.sleep,
    now: Callable[[], float] = time.monotonic,
) -> None:
    if decision.action == NOTHING:
        return
    if decision.action == CANCEL_THEN_RERUN:
        api("POST", f"actions/runs/{run_id}/cancel")
        deadline = now() + CANCEL_DEADLINE.total_seconds()
        while api("GET", f"actions/runs/{run_id}").get("status") != "completed":
            if now() >= deadline:
                raise TimeoutError(
                    f"run {run_id} was cancelled but had not stopped after "
                    f"{int(CANCEL_DEADLINE.total_seconds())} seconds"
                )
            sleep(POLL_SECONDS)
    api("POST", f"actions/runs/{run_id}/rerun")


def handle(api: Api, pull_number: int, own_run_id: int, log: Callable[[str], None], **waits: Any) -> Decision:
    pull = api("GET", f"pulls/{pull_number}")
    if pull.get("state") != "open":
        return Decision(NOTHING, f"pull request {pull_number} is {pull.get('state')}")
    base = (pull.get("base") or {}).get("ref")
    if base not in RUST_TESTS_BASES:
        # Another pull request may share this head; its run is not this one's.
        return Decision(
            NOTHING,
            f"pull request {pull_number} targets {base}, and Rust Tests only runs for pull requests "
            f"into {', '.join(RUST_TESTS_BASES)}",
        )
    # This run was created by the label event, so the label is older than it.
    asked_at = parse_time(api("GET", f"actions/runs/{own_run_id}")["created_at"])
    head_sha = pull["head"]["sha"]
    listed = api(
        "GET",
        f"actions/workflows/{WORKFLOW_FILE}/runs?event=pull_request&head_sha={head_sha}&per_page=30",
    )
    run = latest_run(listed.get("workflow_runs") or [], pull)
    jobs: list[dict[str, Any]] = []
    if run is not None:
        jobs = api("GET", f"actions/runs/{run['id']}/jobs?filter=latest&per_page=100").get("jobs") or []
    decision = decide(run, jobs, asked_at)
    if run is not None:
        log(f"Rust Tests run {run['id']} for {head_sha[:12]}: {decision.reason}.")
        act(api, run["id"], decision, **waits)
    return decision


def github_api(repository: str, token: str) -> Api:
    def call(method: str, path: str) -> dict[str, Any]:
        request = urllib.request.Request(
            f"https://api.github.com/repos/{repository}/{path}",
            method=method,
            headers={
                "Accept": "application/vnd.github+json",
                "Authorization": f"Bearer {token}",
                "X-GitHub-Api-Version": "2022-11-28",
                "User-Agent": "temps-ci-label-rerun",
            },
        )
        try:
            with urllib.request.urlopen(request, timeout=30) as response:
                body = response.read()
        except urllib.error.HTTPError as error:
            detail = error.read().decode("utf-8", "replace").strip()[:300]
            raise RuntimeError(f"{method} {path} answered {error.code}: {detail}") from error
        payload = json.loads(body) if body.strip() else {}
        if not isinstance(payload, dict):
            raise ValueError(f"GitHub API response for {path} was not an object")
        return payload

    return call


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--pull-request", type=int, required=True, help="the labelled pull request's number")
    parser.add_argument("--label", required=True, help="the label that was added")
    args = parser.parse_args(argv)

    repository = os.environ.get("GITHUB_REPOSITORY", "")
    token = os.environ.get("GH_TOKEN", "")
    own_run = os.environ.get("GITHUB_RUN_ID", "")
    if not token or not own_run.isdigit():
        print("GITHUB_REPOSITORY, GH_TOKEN and GITHUB_RUN_ID are required", file=sys.stderr)
        return 2
    if not re.fullmatch(r"[A-Za-z0-9_.-]+/[A-Za-z0-9_.-]+", repository):
        print(f"GITHUB_REPOSITORY {repository!r} is not an owner/repository pair", file=sys.stderr)
        return 2

    try:
        decision = handle(github_api(repository, token), args.pull_request, int(own_run), print)
    except (OSError, ValueError, KeyError, RuntimeError, TimeoutError) as error:
        print(
            f"::error::Could not restart Rust Tests for the label {args.label}: {error}. "
            'Open the pull request\'s latest "Rust Tests" run and press "Re-run all jobs": '
            "a re-run reads the label. A pull request from a fork always needs this, "
            "because its token may not re-run a workflow.",
            file=sys.stderr,
        )
        return 1

    if decision.action == NOTHING:
        print(f"Nothing to restart for the label {args.label}: {decision.reason}.")
    else:
        print(f"Rust Tests restarted for the label {args.label}; it runs the suites the labels ask for.")
    return 0


if __name__ == "__main__":
    sys.exit(main())
