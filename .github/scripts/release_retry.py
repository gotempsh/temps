# SPDX-FileCopyrightText: 2024-2026 Temps Contributors
# SPDX-License-Identifier: MIT OR Apache-2.0

"""Retry a release whose jobs never got a runner, and never over a newer one.

GitHub cancels a job no hosted runner picked up after about 15 minutes. That
happens to the macOS builds of release.yml, and `create-release` needs all
four binaries, so the release publishes nothing although nothing is broken.

  retry  run by release-retry.yml, which release.yml starts as its last job.
         Decides, waits, decides again, then re-runs the failed jobs only: the
         finished builds are kept, and their artifacts are read from the
         earlier attempt.
  guard  run by release.yml, in an automatic retry, right before each step
         that moves something shared (the GitHub Release, an image alias).
         The rebuilt binaries arrive an hour or more after `retry` decided, so
         that decision alone cannot rule out a newer release in between.

Fail closed: whatever is not positively known to be a missing runner is not
retried, and an unanswered API call ends in an error, never in a re-run.
"""

import argparse
import http.client
import json
import os
import re
import sys
import time
import urllib.error
import urllib.request
from datetime import datetime, timedelta, timezone

RELEASE_WORKFLOW = "release.yml"
# The job of release.yml that starts the retry. A run without it was built from
# a commit that has no `guard` either, so it must not be retried.
REQUEST_JOB = "Ask for a retry if a job got no runner"
NO_RUNNER = "The job was not acquired by Runner of type hosted"
# What the macOS builds and the jobs after them download, kept for one day
# from the upload. A re-run does not extend that.
NEEDED_ARTIFACTS = ("web-dist", "runtime-image-manifest")
# How long a retry may still need them: 20 minutes without a runner, a macOS
# build of up to 85, then publication, with room to spare.
ARTIFACT_MARGIN = timedelta(hours=3)
MAX_ATTEMPTS = 6
WAIT = timedelta(minutes=30)
# `retry` is started by a job of the run it retries, which must finish first.
COMPLETION_DEADLINE = timedelta(minutes=10)
POLL = timedelta(seconds=10)
PASSED = ("success", "skipped", "neutral")
# The tags validate-release-ref.sh publishes a server release for. Branch runs
# are dry runs, and libraries-only releases share nothing with these.
SERVER_TAG = re.compile(r"v[0-9]+\.[0-9]+\.[0-9]+(-[0-9A-Za-z][0-9A-Za-z.-]*)?")


def parse_time(value):
    return datetime.fromisoformat(value.replace("Z", "+00:00"))


def is_server_tag(ref):
    return bool(SERVER_TAG.fullmatch(ref or ""))


def newer_releases(run, answer):
    """The runs in `answer` for a release newer than `run`, whatever their result.

    Newer means started later, or built from a later commit: a maintainer can
    release an older tag again after a newer one. `answer` holds the latest 100
    runs. A run starts after its commit, so one that is not listed can only be
    newer when this commit is older than the oldest listed run; refuse then.
    """
    listed = answer["workflow_runs"]
    if run["id"] not in [other["id"] for other in listed]:
        raise ValueError(f"run {run['id']} is not among the latest {RELEASE_WORKFLOW} runs")
    if answer["total_count"] > len(listed) and (
            parse_time(run["head_commit"]["timestamp"]) < min(parse_time(other["created_at"]) for other in listed)):
        raise ValueError(f"the commit of run {run['id']} is older than the latest {len(listed)} {RELEASE_WORKFLOW} runs, "
                         "so a newer release may not be listed")
    return [
        other for other in listed
        if other["id"] != run["id"] and is_server_tag(other["head_branch"]) and (
            parse_time(other["created_at"]) >= parse_time(run["created_at"])
            or parse_time(other["head_commit"]["timestamp"]) > parse_time(run["head_commit"]["timestamp"]))
    ]


def never_got_a_runner(job, annotations):
    return (
        job["conclusion"] in ("cancelled", "failure")
        and not job["runner_id"] and not job["runner_name"] and not job["steps"]
        and any(NO_RUNNER in note["message"] for note in annotations)
        and not any("was canceled" in note["message"] for note in annotations)
    )


def blockers(repository, run, attempt, jobs, annotations, artifacts, releases, start):
    """Why attempt `attempt` of `run` must not be retried at `start`; empty if it may."""
    found = []
    if (run["path"] != f".github/workflows/{RELEASE_WORKFLOW}"
            or run["repository"]["full_name"] != repository
            or (run["head_repository"] or {}).get("full_name") != repository
            or run["event"] not in ("push", "workflow_dispatch")
            or not is_server_tag(run["head_branch"])):
        # Nothing else about a run that is not ours is worth looking at.
        return [f"it is not a server release of {repository}"]
    if run["run_attempt"] != attempt:
        found.append(f"attempt {run['run_attempt']} already followed attempt {attempt}")
    if run["status"] != "completed" or run["conclusion"] != "failure":
        found.append(f"the run is {run['status']} with conclusion {run['conclusion']}, not failed")
    if run["run_attempt"] >= MAX_ATTEMPTS:
        found.append(f"attempt {run['run_attempt']} was the last of {MAX_ATTEMPTS}; the release stays failed "
                     "until someone re-runs its failed jobs by hand")

    failed = [job for job in jobs if job["conclusion"] not in PASSED]
    if not failed:
        found.append("no job failed")
    for job in failed:
        if not never_got_a_runner(job, annotations.get(job["id"], [])):
            found.append(f"'{job['name']}' ended as {job['conclusion']} for another reason than a missing runner")
    if REQUEST_JOB not in [job["name"] for job in jobs]:
        found.append("its commit has no check that keeps a late retry from replacing a newer release")

    for name in NEEDED_ARTIFACTS:
        expiries = [parse_time(item["expires_at"]) for item in artifacts.get(name, []) if not item["expired"]]
        if not expiries:
            found.append(f"the artifact {name} is gone")
        elif max(expiries) < start + ARTIFACT_MARGIN:
            found.append(f"the artifact {name} expires too soon ({max(expiries):%Y-%m-%d %H:%M} UTC)")

    newer = newer_releases(run, releases)
    if newer:
        found.append(f"a newer release run exists: {newer[0]['head_branch']} ({newer[0]['id']})")
    return found


def release_runs(api):
    return api("GET", f"actions/workflows/{RELEASE_WORKFLOW}/runs?per_page=100")


def assess(api, repository, run_id, attempt, start):
    """`(run, blockers)` from what the API says now."""
    run = api("GET", f"actions/runs/{run_id}")
    answer = api("GET", f"actions/runs/{run_id}/jobs?filter=latest&per_page=100")
    jobs = answer["jobs"]
    if answer["total_count"] != len(jobs):
        raise ValueError(f"run {run_id} lists {answer['total_count']} jobs but returned {len(jobs)}")
    annotations = {
        job["id"]: api("GET", f"check-runs/{job['id']}/annotations")
        for job in jobs if job["conclusion"] not in PASSED and not job["runner_id"]
    }
    artifacts = {
        name: api("GET", f"actions/runs/{run_id}/artifacts?name={name}")["artifacts"]
        for name in NEEDED_ARTIFACTS
    }
    return run, blockers(repository, run, attempt, jobs, annotations, artifacts, release_runs(api), start)


def report(text, summary_path=None):
    print(text)
    if summary_path:
        with open(summary_path, "a", encoding="utf-8") as summary:
            summary.write(text + "\n")


def refusal(run, found):
    lines = [f"### No automatic retry of {run['head_branch']}", "",
             f"Run {run['id']}, attempt {run['run_attempt']} of at most {MAX_ATTEMPTS}, is left as it is:", ""]
    return "\n".join(lines + [f"- {reason}" for reason in found])


def retry(api, repository, run_id, attempt, say, dry_run=False,
          sleep=time.sleep, now=lambda: datetime.now(timezone.utc)):
    """Re-run the failed jobs of the run if it may be retried. True when it did (or would)."""
    if not dry_run:
        deadline = now() + COMPLETION_DEADLINE
        while api("GET", f"actions/runs/{run_id}")["status"] != "completed" and now() < deadline:
            sleep(POLL.total_seconds())
    run, found = assess(api, repository, run_id, attempt, now() + WAIT)
    if not found and not dry_run:
        print(f"No job of {run['head_branch']} failed for another reason than a missing runner; "
              f"waiting {WAIT} before attempt {attempt + 1}.", flush=True)
        sleep(WAIT.total_seconds())
        run, found = assess(api, repository, run_id, attempt, now())
    if found:
        say(refusal(run, found))
        return False
    if not dry_run:
        api("POST", f"actions/runs/{run_id}/rerun-failed-jobs")
    say(f"### {'Would retry' if dry_run else 'Retrying'} {run['head_branch']}\n\n"
        f"Every failed job of run {run_id} never got a runner. "
        f"Attempt {attempt + 1} of at most {MAX_ATTEMPTS} runs only those jobs and the ones after them.")
    return True


def guard(api, run_id):
    """Raise unless `run_id` is still the newest release."""
    run = api("GET", f"actions/runs/{run_id}")
    newer = newer_releases(run, release_runs(api))
    if newer:
        raise RuntimeError(
            f"{run['head_branch']} is an automatic retry and {newer[0]['head_branch']} "
            f"(run {newer[0]['id']}) is newer; publishing now could replace it")
    print(f"{run['head_branch']} is still the newest release.")


def github_api(repository, token, sleep=time.sleep):
    def call(method, path):
        request = urllib.request.Request(
            f"https://api.github.com/repos/{repository}/{path}", method=method, headers={
                "Accept": "application/vnd.github+json",
                "Authorization": f"Bearer {token}",
                "X-GitHub-Api-Version": "2022-11-28",
                "User-Agent": "temps-release-retry",
            })
        # Reads survive a brief outage. A re-run is requested once: its answer
        # can be lost after it was accepted.
        for tries_left in ((2, 1, 0) if method == "GET" else (0,)):
            try:
                with urllib.request.urlopen(request, timeout=30) as response:
                    return json.loads(response.read() or b"{}")
            except urllib.error.HTTPError as error:
                if error.code < 500 or not tries_left:
                    raise RuntimeError(f"{method} {path} answered {error.code}") from error
            except (OSError, http.client.HTTPException, ValueError) as error:
                if not tries_left:
                    raise RuntimeError(f"{method} {path} failed: {error}") from error
            sleep(10)
    return call


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    commands = parser.add_subparsers(dest="command", required=True)
    retry_parser = commands.add_parser("retry")
    retry_parser.add_argument("--run-id", type=int, required=True)
    retry_parser.add_argument("--run-attempt", type=int, required=True)
    retry_parser.add_argument("--dry-run", action="store_true", help="only read, and say what would happen now")
    commands.add_parser("guard").add_argument("--run-id", type=int, required=True)
    args = parser.parse_args(argv)

    repository = os.environ.get("GITHUB_REPOSITORY", "")
    token = os.environ.get("GH_TOKEN", "")
    if not token or not re.fullmatch(r"[\w.-]+/[\w.-]+", repository, re.ASCII):
        print("GH_TOKEN and GITHUB_REPOSITORY (owner/name) are required", file=sys.stderr)
        return 2
    api = github_api(repository, token)
    try:
        if args.command == "guard":
            guard(api, args.run_id)
        else:
            retry(api, repository, args.run_id, args.run_attempt,
                  lambda text: report(text, os.environ.get("GITHUB_STEP_SUMMARY")), args.dry_run)
    except (KeyError, TypeError, ValueError, RuntimeError) as error:
        what = "Not publishing" if args.command == "guard" else "The release was not retried"
        print(f"::error::{what}: {type(error).__name__}: {error}")
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
