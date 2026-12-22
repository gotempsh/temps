---
name: temps-land-pr
description: Take a Temps pull request from open to merged - sort every review finding into "fix here" or "follow-up", fix all bugs and security issues that belong to the PR, move the rest and any open decision out of it, get CI and the review bots green on one head, then squash-merge. Use when asked to land, finish, get ready or merge a PR, when answering review findings, or when a PR keeps growing.
---
<!--
SPDX-FileCopyrightText: 2024-2026 Temps Contributors
SPDX-License-Identifier: MIT OR Apache-2.0
-->

# Land a pull request

Every PR has the same goal:

1. **Fix every bug and security issue that belongs to the PR.**
2. **Move everything else out of it:** issues that do not belong to it, and
   anything that needs a decision, become follow-ups.
3. **Pass CI and merge it.**

A PR that waits for unrelated work helps nobody, and neither does one merged with
its own bugs. [`REVIEW.md`](../../../REVIEW.md) lists what reviewers usually find;
check your change against it before the first push.

## 1. Collect every finding

Read all of these on the current head, not only the open threads:

- review threads, including the ones marked outdated;
- **review bodies**: CodeRabbit puts architecture findings there, and they have no
  thread (`gh api --paginate repos/gotempsh/temps/pulls/<n>/reviews`);
- PR comments, failed checks, and any separate review you ran or were given.

Check each finding against the current code before you act on it. Reviewers are
sometimes wrong, and later commits may have fixed it already.

## 2. Sort each finding

| The finding | What to do |
|---|---|
| The PR introduces the bug, makes it worse, or makes it reachable | **Fix here**, with a test that fails without the fix |
| The PR's own promise is untrue because of it (UI text, docs, ADR, description) | **Fix here** if the fix is part of the feature. Otherwise correct the promise here, name the limit plainly, and open a follow-up |
| It is already on `main` and the PR does not change it | **Follow-up**, even if it is in a file the PR touches |
| It is an improvement, a new feature or a wider refactor | **Follow-up** |
| It needs a product or design decision | **Follow-up** with the decision written out. Ship the safest behaviour that can be changed later. Hold the PR only if no safe behaviour exists without the decision |
| It is wrong or already fixed | **Answer it** with the code line, test or commit that shows so |

- **A security flaw that is already on `main` or in a release, and not yet public,
  goes the private way in step 3 whichever row it matches.** A flaw that exists only
  in this PR is fixed here like any other bug.
- Never call a bug the PR introduces a follow-up to get it merged sooner.
- Never fix an unrelated bug here because it is quick. It makes the PR harder to
  review and delays the fix, which could merge on its own.
- Reply to every finding: the commit that fixes it, the follow-up, or the reason it
  does not apply. One PR comment can answer everything that has no thread. The
  exception is a flaw that goes the private way: answer it in the private report.

## 3. Move the follow-ups out

- **An ordinary bug or improvement:** open an issue with what happens, where, and
  why it is not in this PR. Link it from the PR under "Not in this PR".
- **A decision:** open an issue labelled `needs-decision` with the options, a
  recommendation, and what the PR does until someone decides.
- **A security flaw that is already on `main` or in a release, and not yet public:**
  report it privately as [`SECURITY.md`](../../../SECURITY.md) says, and fix it in
  the private fork of the maintainer's security advisory. Until the maintainer
  releases the fix, do not describe it in anything public: no PR, issue, comment,
  branch name or commit, and no entry under "Not in this PR". Leaving out the steps to
  exploit it does not make it private. Do not make the report wait for this PR. If
  this PR makes the flaw worse or reachable, say so in the report and hold the PR
  until the maintainer answers.
- **Work that needs this PR's code:** stack a branch on it, and retarget it to
  `main` once this PR has merged.

## 4. Reach the bar

All of it on **one head commit**:

- [ ] Every finding that belongs to the PR is fixed and tested; every other one has
      an answer or a follow-up.
- [ ] CI is green. Add the `ci-integration` label when the change touches a crate that
      `python3 scripts/ci_test_coverage.py --on-request` lists: its tests do not run
      on a PR otherwise, and a green result would not cover them.
- [ ] Greptile gives 5/5 on this head, and no CodeRabbit thread or review-body
      finding is left unanswered. A rate-limited bot neither blocks nor approves.
- [ ] The branch merges cleanly with `main`. Regenerate the API clients and CLI docs,
      never hand-merge them, and run
      `python3 scripts/check_migration_order.py --base origin/main`.
- [ ] The title and description say what the PR does now, including "Not in this PR".

Collect the fixes and push once: each push restarts CI and the bots. A new review
round holds the PR only for bugs that belong to it; sort the rest as in step 2.

## 5. Merge it

Landing a PR means merging it. [`AGENTS.md`](../../../AGENTS.md) ("Agents may
auto-merge their own PRs") says which PRs an agent may merge alone:

- **Allowed there:** merge as soon as the bar holds, without asking again.
- **Not allowed there** (authentication, permissions, secrets, migrations that change
  data, CI, releases and the rest of that list): once the bar holds, ask the
  maintainer to approve merging this PR by number. Say what was checked, what is not
  covered, and which follow-ups are open. Do not ask before the bar holds.

```bash
gh pr merge <n> --auto --squash --match-head-commit <sha you checked>
```

`--match-head-commit` refuses the merge if someone pushed after your checks.

If several PRs are waiting, merge the smallest independent fixes first. After each
merge, update the next PR and check it again: green against an older `main` does not
count when the two overlap.

Afterwards, confirm that the merge is on `main`, retarget the stacked branches, and
report the merged commit and the follow-ups with their links.
