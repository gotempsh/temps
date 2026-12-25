<!--
SPDX-FileCopyrightText: 2024-2026 Temps Contributors
SPDX-License-Identifier: MIT OR Apache-2.0
-->

# ADR-140: An environment can follow an image in a registry

**Status:** Proposed
**Date:** 2026-12-23

## Context

A project that runs a prebuilt image is deployed by a push: a CI job, or a
person, calls `POST /projects/{id}/environments/{id}/deploy/image` (or
`temps deploy image`) with an API key that holds `deployments:create`. Nothing
in Temps looks at a registry on its own.

That has two costs.

- **A deploy credential lives outside Temps.** The CI system holds a long-lived
  key that can deploy. Whoever reads the CI secrets can deploy anything the key
  reaches, and the instance has to accept inbound calls from the CI network.
- **The deployed artifact is named by a tag.** `deployments.image_name` records
  the reference the caller sent, normally `repo:tag`. A tag can be moved, so two
  nodes pulling at different times, or a failover pulling later, can run
  different content under one deployment. The registry digest a pull resolved to
  is computed but stored nowhere a later deployment reads.

The control-plane-only profile already tells operators to "build the image in
CI, push it to a registry, then deploy the prebuilt image". The last step is the
one that still needs the inbound credential.

What exists and is reused: the `DeployImageRequested` queue job with its
duplicate detection, generation fence and deployment gate; the registry login
the pull path attaches for the project and the registry an image names;
`resolve_and_validate_domain` for pinned outbound calls; the
`FOR UPDATE SKIP LOCKED` claim pattern of other reconcilers. What does not
exist: a registry client that lists tags or reads a digest without pulling, a
per-environment record of which image an environment should run, and anything
that polls.

## Decision

### D1. One optional image source per environment

`environment_image_sources` holds at most one row per environment: the registry
host, the repository, a policy, a scan interval and the scan state. An
environment without a row behaves exactly as before. The row is configuration
(`AGENTS.md`, "Configuration is a column"), written through the API and
audit-logged with the user who changed it.

### D2. Four policies choose the tag

| Policy | Selects |
|---|---|
| `tag` | the named tag; a new deployment happens when its digest changes |
| `semver` | the highest tag that parses as a semantic version and satisfies a range |
| `alphabetical` | the tag that sorts last |
| `numerical` | the tag with the largest number |

`semver`, `alphabetical` and `numerical` accept an optional `tag_pattern`, a
regular expression the whole tag must match. When the pattern has a capture
group, the captured text is what is compared (`^main-[0-9a-f]+-(\d+)$` orders
by the trailing build number). Patterns are compiled by the linear-time `regex`
crate under a size limit.

### D3. The deployment is pinned to a digest

The reconciler resolves the selected tag to its manifest digest with a `HEAD`
on the manifest and deploys `host/repository@sha256:…`, never the tag. Every
node, every replica and every failover of that deployment pulls the same bytes,
and the engine verifies them against the digest. The tag and digest are
recorded in the deployment's trigger context (`trigger: image_automation`).

### D4. A change in the registry triggers, the difference from what runs does not

The source remembers `last_attempted_digest`. A scan deploys only when the
resolved digest differs from it. Two consequences, both intended:

- **A rollback stays.** After an operator rolls an environment back, the
  registry still resolves to the digest that was already attempted, so nothing
  is redeployed until someone pushes something new.
- **A failed deployment is not retried in a loop.** The digest that failed was
  attempted. `POST …/image-source/sync` with `redeploy: true` clears the
  memory when an operator wants it deployed again. Like a first scan, it
  deploys nothing when the environment already runs exactly that reference
  and no other deployment is on its way there.

The first scan of a new source deploys the resolved digest unless the
environment's current deployment already runs exactly that reference and no
other deployment is on its way there. A tag that moves from A to B and back to
A while B is still being pulled, or waiting for approval, is a change: A is
queued and supersedes B through the ordinary path, instead of being recorded as
already running while B goes live.

### D5. The claim is the lock

Every tick claims due rows with `FOR UPDATE SKIP LOCKED` and, in the same
statement, moves `next_scan_at` one interval ahead (±10% jitter). A second
control-plane process sees no due row, and a crashed one leaves a row that
becomes due again by itself. No leader election. Saving a shorter interval
brings the scheduled scan forward to at most one new interval from now, so a
source changed from daily to every minute does not wait out the day; a longer
one applies from the next claim. Marking a digest attempted is
a compare-and-set on the row, so two scans that both resolved the same digest
enqueue one deployment; the queue's own duplicate key (the pinned reference) is
the second guard.

A configuration change bumps `generation`; a scan writes its result only if the
generation it read is still current, so an old scan cannot overwrite the state
of a source that was repointed while it ran.

A claim can end before its scan does: the row becomes due again, and a second
process claims it while the first is still waiting for the registry. Every
claim, scheduled or requested, therefore takes the next value of `claim_seq` on
the row, and every write a scan makes (what it saw, the attempt, a failure, a
wait the registry asked for) applies only while the row still carries the
number that scan claimed. A scan that outlived its claim stores nothing and
queues nothing, whatever it found.

### D6. The registry client is bounded and pinned

- HTTPS only. The registry host and the token realm are resolved, checked
  against the outbound address rules (operator-trusted private networks
  included) and the connection is pinned to the checked addresses. Redirects are
  not followed, and every request is held to the registry's origin where it is
  sent: a next-page link is data from the registry, and one whose path starts
  with `//` would otherwise resolve to another host.
- Credentials are sent to the registry host and to the token realm it names,
  which may be another host: a self-managed GitLab and Docker Hub both serve
  tokens from one. The engine's pull of the same image answers the same
  challenge with the same credentials, so withholding them from a foreign realm
  would protect nothing and would make those registries unreadable. The realm
  must be HTTPS, is address-checked and pinned like the registry, and is
  verified against the default trust store plus the CA configured for the
  registry. The registry's skip-verification setting never extends to it.
- Reads are capped: 4 MiB per tag page, 30,000 tags, 300 pages, 64 KiB for a
  token, 4 MiB for a manifest. The page limit is sized for registries that
  serve 100 tags a page whatever is asked for. Requests time out, and a whole
  scan has a deadline.
- A tag list is used only when it is complete. A next-page link is recognised
  among several relation types (`rel="next last"`), is resolved
  against the page it came with, so a relative one works, and one that points
  at that same page fails the scan like reaching the page limit does: treating
  it as the end would choose the highest version of a partial list, which can
  be an older one.
- A digest is taken from a manifest and from nothing else. When a registry
  sends no digest header, the body is hashed only if it is a non-empty manifest
  of a known media type, so an empty answer or an error page is a failed scan
  and never an image. When the header and the body are both there, they must
  agree.
- `429` and `Retry-After` push back every source on that registry host, paused
  ones included, and each remembers until when (`registry_wait_until`). The
  wait is capped at one hour, and is five minutes when the registry named
  none, so a registry cannot switch a source off by asking for a day. No
  source is claimed before its wait ends, whatever scheduled it meanwhile: a
  shorter interval, a failure's own backoff, a requested scan or a resume. A
  source already claimed when the registry said so is not sent there either,
  and is scanned when the wait ends instead of one interval later. A source
  created on that host, or moved to it, during the wait takes the wait over.
  Other failures back off exponentially up to six hours and are shown on the
  source (`last_scan_status`, `last_scan_error`). A deployment request the
  queue refuses is such a failure: the count is reset by a request that was
  accepted, not by recording the attempt.
- Proxy settings of the process environment are not used: a proxy would
  resolve the registry's name itself, past the address check.

### D7. Credentials are the ones the pull path already has

The poller asks for a login the way the pull does, with the source's project
and the image it follows: the project's own login for the registry the image
names, else the login that serves every project, and anonymously otherwise. It
can watch exactly what the platform can already pull for that project. Both go
through the same lookup, so a registry has one spelling for the two of them. A
scan that authenticated where the pull will not would report a private image as
found and queue a deployment that cannot pull it, and one that borrowed another
project's login would read a repository its project was never given.

A login carries no certificate settings. Skipping verification and an extra
certificate authority still come from the instance's `docker_registry` setting,
for the registry that setting names, and never its password.

### D8. Who deployed

A scan of a project that can no longer be deployed (moved outside Temps,
granted host Docker access) is recorded as failed with that reason whatever the
registry answered, and records no attempt.

An automated deployment has no user. It is audited as
`IMAGE_AUTOMATION_DEPLOYMENT_REQUESTED` with no actor, the user agent
`temps-image-automation`, the source, the tag, the previous and new digest and
the user who configured the source. It goes through the same deployment gate as
every queued image deployment, so a plugin that implements approvals holds it
like any other. It is queued as an ordinary project writer, so a project that
holds host Docker access is refused, as it is for any caller that is not an
instance administrator.

### D9. Authority

Reading a source needs `deployments:read`. Creating, changing, pausing,
deleting and syncing one need `deployments:create`: whoever can point the
source at an image can deploy that image.

An API key confined to a project reaches `image-source` and
`image-source/sync` of that project's environments, and of the one environment
it is confined to when it has one. The key's role still decides between reading
and writing.

### D10. One deployment per attempt, and only for the latest one

Recording a digest as attempted also records which claim did it:
`last_attempt_seq` is that scan's `claim_seq`. The job carries the number
(`ImageAutomationTrigger.attempt`). The consumer, in the transaction that
creates the deployment and under the environment lock, locks the source row and
creates nothing when:

- the source is gone, or belongs to another environment;
- the source is paused;
- the number is not the source's latest attempt: a newer scan recorded another
  one, or the source was pointed at another image or asked to deploy again,
  both of which forget the attempt;
- that attempt already has a deployment, unless a restart cut that deployment
  short (below).

The job is then settled as superseded, with a log line that says which of these
it was. Otherwise the deployment is created. A request for an older
digest that is delivered late, or twice, can therefore no longer create its
deployment after the newer one and replace it. Jobs without an image trigger
are not checked against any source.

The consumer does not compare `generation`. A save that changes only the
interval bumps it and keeps the attempt, and the deployment that attempt asked
for is still wanted; refusing it would leave the digest attempted with nothing
deployed. A save that changes what is followed forgets the attempt, which the
latest-attempt check already refuses.

The attempt is marked settled (`last_attempt_settled_at`) once the deployment's
jobs are planned, or planning failed and the deployment says so. It is not
settled when the deployment row is created: the control plane can stop between
the two, before the first job is written or after only some are, and the row
it leaves is `pending` and never run, which no startup recovery picks up.

An attempt that is still not settled ten minutes later lost its request on the
way: the queue is in memory by default, and a restart between recording the
attempt and planning its deployment drops it. The next scan that resolves the
same digest sends the request again under the same number, once per attempt
(`last_attempt_resent_at`). If the first request was only late, the two meet
the "already has a deployment" check and one deployment is created.

A request that finds its attempt's deployment cut short by a restart creates
another, unless something newer took effect on the environment since. Cut
short means cancelled or failed with the restart as the reason, or still
`pending` two minutes after it was created while its attempt is not settled.
Settled is the record that planning finished; that a job exists is not,
because the jobs are written one by one and planning can stop after any of
them. Two minutes is far longer than planning takes, so a second delivery does
not take a deployment away from the delivery that is still planning it; a
deployment that is planned and waits, for an approval for instance, is never
replaced. Creating the new deployment cancels the one left behind.

### D11. A write names the configuration it was made for

A source's `version` is its id and generation, so it changes on every
configuration change and on delete-and-recreate. A requested scan does not
change it. `DELETE` and `POST …/sync` require it, and `PUT` checks it when it
is sent. A `PUT` that sends `none` was made for an environment that follows
nothing, and creates the source only while that is still so: two people who
both saw an empty form do not replace each other's first save. It is compared
on the locked row in the transaction of the write; a
mismatch is `409` "Image Source Changed" and nothing is written. The console
and the CLI always send the version they showed, so removing, pausing or
scanning acts on what the operator saw and not on what somebody saved in
between. After a `409` they read the source again and say what it is now. The
console also keeps **Scan now** and **Deploy again** disabled while the form
has unsaved changes, and names the saved image they act on.

Each write and its audit entry run to completion when the client disconnects,
so a client that goes away does not leave a saved source without its entry.
Writing the entry can still fail on its own: that is logged and the write
stands, as everywhere else.

### D12. A deleted environment follows nothing

Deleting an environment only marks its row, and creating one with the same name
or branch brings the row back. The source is removed in the transaction that
marks the row, and again in every path that brings a row back, so a recreated
environment starts without one. `PUT` locks the environment row and refuses a
deleted environment, so a save that races the deletion cannot leave a source
behind.

## Consequences

- A CI pipeline needs only push access to its registry. The instance needs
  outbound read access to the registry and no inbound deploy call.
- Trust moves to whoever can push the tag the source follows. Verifying a
  signature or provenance before deploying, and restricting which registries a
  source may name, are the natural next controls; this change leaves room for a
  plugin to veto a resolved image before it is queued.
- The push path is unchanged and still works beside a source.
- Additive only: one new table, one optional field on a queue job
  (`#[serde(default)]`, so jobs queued by an older binary still deserialize).
- A request that is superseded has already been given a deployment number by
  the time it is refused, so deployment numbers of an environment that follows
  a fast-moving tag can skip.

## Not in this change

- Registries that need their own token exchange (ECR).
- Asking a third time for a deployment whose request was lost twice (D10
  sends it again once). The source shows what was asked for, and a sync with
  `redeploy` asks again.
- Signature and provenance verification.
- A notification when a source keeps failing; the state is on the source.
- Disabling the push path instance-wide.
