<!--
SPDX-FileCopyrightText: 2024-2026 Temps Contributors
SPDX-License-Identifier: MIT OR Apache-2.0
-->

# ADR-143: A push can wait for its CI checks before it deploys

**Status:** Proposed
**Date:** 2026-12-30
**Related:** [issue #2776](https://github.com/gotempsh/temps/issues/2776), [ADR-010](./010-provider-boundary-traits.md) (provider boundary traits), [ADR-071](./071-git-provider-expansion.md) (Git providers), [ADR-140](./140-pull-based-image-deployments.md) (image sources, whose claim and attempt rules this reuses)

## Context

With `automatic_deploy` on, every push to a tracked branch deploys, also when CI
fails on that commit. The only way to wait for CI is to turn automatic deploys
off and let CI call `trigger-pipeline`. That works, but each repository needs a
workflow, a stored API key and the project and environment IDs.

What exists and is reused:

- the automatic deploy decision in `process_git_push_event`, made per
  environment, with the environment's value winning over the project's;
- the generation fence, which creates deployments under the environment lock;
- the claim, attempt and resend rules of image sources (ADR-140 D5, D10);
- one `GitProviderService` implementation per Git platform.

What does not exist: anything that reads a commit's checks, and a place to keep
a commit that is not deployed yet.

## Alternatives considered

### A. Wait, then build (chosen)

Nothing is built until the checks pass. Render works this way
([docs](https://render.com/docs/deploys)), and so does Railway's "Wait for CI"
([docs](https://docs.railway.com/deployments/github-autodeploys)).

It costs time: the build starts only after CI ends. It saves the build of every
commit that fails, which matters most on the small servers Temps targets, where
a build competes with the running apps for CPU and memory.

### B. Build at once, go live after the checks

Vercel's Deployment Checks build each production deployment and hold back only
the production domains until the required checks pass
([docs](https://vercel.com/docs/deployment-checks)). It is faster, and CI can
test the real build. Every failing commit costs a build, and the finished
deployment uses resources while it waits. It could be a second mode later;
nothing here prevents it.

### C. CI triggers the deployment

Today's approach, and still the right one for a pipeline that builds its own
image or has its own order of steps. It stays documented. It is not enough on
its own because of the setup it needs in every repository.

### D. Hold the deployment with `DeploymentGate`

The gate is asked after a deployment is created. Creating a deployment cancels
the ones in progress in its environment, so a commit that then fails its checks
could stop a good build and leave the environment with neither. There is also
one gate slot, meant for plugins, and the reason a gate gives is only logged.

## Decision

### D1. The setting

Four optional fields in `deployment_config`, next to `automatic_deploy` and
inherited the same way (environment, then project, then default):

| Field | Default | Meaning |
|---|---|---|
| `wait_for_checks` | `false` | Hold automatic pushes until their checks pass |
| `required_checks` | none | Names of the checks that count. None means all of them |
| `checks_time_limit_minutes` | 60 | How long to wait (5 to 1440) |
| `deploy_without_checks` | `false` | Deploy a commit that has no checks at all |

With `wait_for_checks` off, a push takes the same path as today. The
environment form offers "same as project", "on" and "off", so that saving
another setting does not turn an inherited value into an override.

### D2. Only automatic pushes wait

A push waits when it would otherwise deploy by itself: it comes from the
provider, or from an agent run that opened a pull request, and the environment
deploys automatically. Manual deployments,
redeploys, rollbacks, promotions, failover recoveries and moves to another node
never wait, although some of them use the same `GitPushEventJob`.

The check happens per environment, before a deployment number is allocated or a
deployment is created. A deployment in progress keeps going while a newer commit
waits.

### D3. One held commit per environment

`environment_held_commits` has at most one row per environment. It holds the
commit, its branch or tag, message and author, the state, a reason, the deadline,
when to look next, the deployment it became, and whether that deployment was
planned completely (D8). A newer push replaces it.

| State | Meaning |
|---|---|
| `waiting` | The checks have not finished |
| `failed` | A check that counts failed. A re-run can still pass (D7) |
| `stopped` | Not deployed. The reason says why: time limit, no checks, replaced by a person, setting turned off |
| `released` | The checks passed, or somebody chose to deploy anyway |

Each replacement and each stop takes the next `hold_seq`, and each read takes the
next `claim_seq`. A result is stored only while both are still current and the
row is `waiting` or `failed`. So a slow read of an older commit, or of one that
was stopped meanwhile, changes nothing and releases nothing.

The row is removed when the environment is deleted, as an image source is
(ADR-140 D12).

### D4. Which push wins

Webhooks can arrive twice, late or in the wrong order.

1. A push of the commit the row already holds is ignored, whatever its state.
2. Otherwise the provider is asked which commit the branch points at. A push of
   any other commit is old and is ignored.
3. The provider is asked before the environment is locked. If the row changed
   meanwhile, the question is asked again.

If the provider does not answer, the push is held, and D8 looks at the branch
again before anything deploys. Going back to an earlier commit on purpose works,
because the branch then points at it. A tag has no branch to compare with: the
last tag that arrives wins.

Rule 1 also covers a branch that moved away and came back while the push in
between was lost. Nothing else was held or deployed for that push, so what the
row says about the commit still stands. If it was stopped, "Check again" and
"Deploy anyway" are there.

### D5. One interface for every platform

`GitProviderService` gets one method, with "not implemented" as its default:

```rust
async fn list_commit_checks(
    &self,
    access_token: &str,
    owner: &str,
    repo: &str,
    commit_sha: &str,
) -> Result<CommitChecks, GitProviderError>;

pub struct CommitChecks {
    pub checks: Vec<CommitCheck>,
    /// The platform says more checks will come, for example because a
    /// workflow is between two jobs.
    pub more_expected: bool,
}

pub struct CommitCheck {
    pub name: String,
    pub result: CheckResult, // Pending, Passed, or Failed with the platform's word for it
    pub url: Option<String>,
}
```

Everything after this method is the same for every platform. Reads are bounded,
and a list that could not be read completely never counts as passed.

| Platform | Reads |
|---|---|
| GitHub | Check runs and check suites (Checks API), and commit statuses |
| GitLab | `GET /projects/:id/repository/commits/:sha/statuses` |
| Bitbucket Cloud | `GET /repositories/{workspace}/{repo}/commit/{commit}/statuses` |
| Gitea, Forgejo | `GET /repos/{owner}/{repo}/commits/{ref}/status` |
| Plain Git remote | Nothing: it has no checks, and the setting says so |

GitHub comes first. How each other platform's results map to `CheckResult` is
decided in the PR that adds it. Until then the setting cannot be turned on there,
and says "not supported yet". A project that moves to such a platform with the
setting on has its pushes stopped with that reason: they never deploy as if the
checks had passed.

On GitHub:

- `success`, `neutral` and `skipped` pass, the same results GitHub accepts for
  a required check. `failure`, `cancelled`, `timed_out`, `action_required`,
  `startup_failure` and `stale` do not.
- `more_expected` is true while a check suite is unfinished. A suite without
  checks counts only if it belongs to GitHub Actions: GitHub creates suites for
  other apps that may never report anything.
- The combined commit status is `pending` when a commit has no statuses at all,
  so the statuses are counted instead of trusting that word.

Platforms keep the older results of a check that ran again. `checks` holds only
the newest result of each check, so a failure that a re-run fixed no longer
counts. On GitHub those are the latest check runs of each suite and, for commit
statuses, the latest one of each context.

### D6. When the checks have passed

| Situation | Result |
|---|---|
| A check that counts failed | `failed`, at once |
| Names are given, and one is missing or pending | Keep waiting |
| Names are given, and each one is there and passed, twice in a row | Passed |
| No names, and a check is pending or more are expected | Keep waiting |
| No names, at least one check, all passed, nothing more expected, twice in a row | Passed |
| No names, no checks, nothing more expected, two minutes after the push | `stopped` ("no checks"), or passed if `deploy_without_checks` is on |
| The deadline is reached | `stopped`, naming the checks it was still waiting for |

An empty list is never "all passed". While the platform expects more checks, for
example because GitHub Actions has opened a suite but not listed its jobs yet, the
two minutes decide nothing, also with `deploy_without_checks` on. Only the
deadline ends that wait.

The second look and the two minutes exist because checks appear some time after
the push, and a later one can appear after the first has finished. Twice in a row
means that two looks found the same checks, all passed. Not deploying a commit
without checks is also what Render does.

Naming the checks says exactly what to wait for. It is the only choice when one
of the checks tests the deployed site, which would otherwise wait for itself.
Two workflows can have a check with the same name. The newest result of each of
them has to pass, and the second look is there for the one that appears later.
Unique names are the safer choice, and the documentation says so.

### D7. Temps asks; a webhook only says when

A reconciler claims due rows with `FOR UPDATE SKIP LOCKED` and moves their next
look ahead in the same statement (ADR-140 D5). Restarts need no special case: a
row becomes due again by itself.

| State | Asks every |
|---|---|
| `waiting`, first 10 minutes | 30 seconds |
| `waiting`, after that | 60 seconds |
| `failed`, for 24 hours | 5 minutes |

A failed commit is still read because a re-run can pass. When a failed check runs
again, the row goes back to `waiting` with a new time limit, since the first one
may be over by then. If the re-run passes, and the commit is still the newest one,
it deploys. The 24 hours count from the push. After that, "Check again" starts a new
wait (D10).

One look at GitHub is about three requests, so an hour of waiting is about 210
requests, against a limit of at least 5,000 an hour. Environments that hold the
same commit of the same repository share one look. When the provider says to slow
down, every row of that connection waits.

A `check_suite` or `status` webhook, verified like every other one, only makes the
matching row due now. What it says about the result is not used. A lost webhook
therefore costs a minute at most, and an existing GitHub App works without
subscribing to new events.

### D8. A commit is released once

When the checks pass, Temps looks at the branch once more. If it has moved on
(the push that moved it was lost), the row takes the new commit and waits for
that one instead.

Otherwise the row becomes `released`, and the ordinary `GitPushEventJob` is
queued for that environment and commit with one new optional field, the row's
`hold_seq`. The consumer locks the row in the transaction that creates the
deployment, under the environment lock, and creates nothing when:

- the row is not `released` any more, or its `hold_seq` is another one: a newer
  push replaced it, or a person or a setting stopped it (D9);
- this release already has a deployment, unless a restart cut that one short
  (below);
- the environment is now protected, no longer deploys automatically, or no
  longer tracks the branch. The row then says so.

A restart can lose the request, or stop the server after the deployment is created
but before all its jobs are. Such a deployment stays `pending` and nothing runs
it. So the release is settled only when the jobs are planned, or when planning
failed and the deployment says so. One that is not settled after ten minutes is
sent again, once. If its deployment was cut short, a new one replaces it, and the
usual check for a duplicate commit does not count the one left behind. These are
the rules of ADR-140 D10.

A restart after the jobs are planned, but before the deployment starts, still
leaves it `pending`. Every push has that gap today. It is not closed here, because
a deployment that a `DeploymentGate` holds on purpose looks the same.

From there on the deployment is like that of any other push, and it cancels
deployments in progress as a push does today.

### D9. A person goes first

A manual deployment or a rollback stops the held commit, with that as the reason.
Otherwise a rollback could be undone minutes later by a commit from before it.

The commit is stopped in the transaction that creates the person's deployment,
under the environment lock. That also covers a commit that is `released` but has no
deployment yet: the consumer takes the same lock, finds the row stopped and
creates nothing (D8). If the consumer was first, the person's deployment cancels
the new one, as it does today.

A push that arrives after the rollback is held like any other and can deploy, also
when its webhook was only late: Temps cannot tell it from a new push, which is
often the fix. That is how pushes behave today.

Turning automatic deploys off stops the held commit. Turning `wait_for_checks`
off does not release it: a commit pushed under the setting is decided under it.

### D10. What people see

The environment and the project's deployment list show the held commit: its state
and reason, how long it has waited, and each check with its result and link.

- **Deploy anyway** starts an ordinary manual deployment of that commit, with the
  approval rules that go with one (ADR-136).
- **Check again** reads the checks now. A failed or stopped commit first goes back to
  `waiting` with a new time limit, so the second look that D6 asks for follows.

Reading needs `deployments:read`, both actions need `deployments:create`, and
both are audited. An action names the `hold_seq` it was made for. If the row has
changed since, it is a `409` and nothing happens, so nobody deploys a commit they
did not see. The CLI offers the same.

### D11. Permissions

| Connection | Needs |
|---|---|
| GitHub App | *Checks: read* and *Commit statuses: read* |
| Classic token, OAuth | `repo`, for private repositories |
| Fine-grained token | See the open questions |

New GitHub Apps ask for both in their manifest. An existing app has to be changed
on GitHub, and each account that installed it has to approve that. Until then it
keeps its old permissions.

Temps reads the checks of the branch's newest commit when the setting is turned
on, and says there and then if it cannot, which permission is missing and where to
grant it. The setting is still saved.

When a permission is missing for a held commit, the row says so at once and stays
`waiting`. It is read again as usual, so granting the permission is enough.

## Consequences

- A deployment starts later: after CI, plus up to about a minute.
- Commits that fail CI cost no build.
- A repository whose CI runs only on pull requests may have no checks on the
  commit a merge creates. With the setting on, such merges do not deploy until CI
  also runs on pushes, or `deploy_without_checks` is on. The reason shown says
  this. The same goes for `[skip ci]` commits.
- Anyone who can report a check on the commit can influence whether it deploys.
  They cannot deploy something that was not pushed to the tracked branch.
- Additive: one new table, four optional JSON fields and one optional job field.
  An older binary ignores them and deploys every push at once.

## Steps

1. Holding commits with GitHub: the interface, the setting, the table, the
   reconciler, the release and the API.
2. The console and the CLI, with the documentation.
3. One PR per platform: GitLab, Bitbucket, Gitea and Forgejo.

The webhook hint (D7) can come with step 1 or after it, since nothing depends
on it.

## Open questions

1. **Does the time limit apply when a permission is missing?** Proposed: yes. The
   problem is shown at once, and the commit is stopped at the deadline with
   "Deploy anyway", so nothing waits forever.
2. **Can fine-grained tokens read checks?** GitHub's published permission list for
   them has *Commit statuses* but no *Checks*. If a test confirms it, Temps says so
   when the setting is turned on, and points to the GitHub App.
3. **Do preview environments wait too?** Proposed: yes when they inherit the
   setting, like any environment. But some teams use the preview to test a
   branch, and would want it before CI ends.
4. **Is 24 hours right for watching a failed commit?**

Still to be confirmed on a real repository before step 1 is merged: that the
first check appears within two minutes, and that GitHub keeps a workflow's suite
unfinished between jobs that depend on each other.

## Not in this change

- Building before the checks finish (alternative B).
- Notifications about held or failed commits. The Git platform already sends
  its own when CI fails.
- Holding images that an environment follows in a registry (ADR-140).
