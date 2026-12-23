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
  deploys nothing when the environment already runs exactly that reference.

The first scan of a new source deploys the resolved digest unless the
environment's current deployment already runs exactly that reference.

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
- `429` and `Retry-After` push back every source on that registry host, paused
  ones included, and each remembers until when (`registry_wait_until`). No
  source is claimed before its wait ends, whatever scheduled it meanwhile: a
  shorter interval, a failure's own backoff, a requested scan or a resume. A
  source already claimed when the registry said so is not sent there either.
  Other failures back off exponentially up to six hours and are shown on the
  source (`last_scan_status`, `last_scan_error`).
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

## Not in this change

- Registries that need their own token exchange (ECR).
- Asking again for a deployment that was lost before it was created. The
  digest is recorded as attempted before the job is queued, and the default
  queue is in memory: a restart in between, or a consumer that fails before it
  creates the deployment, leaves the digest attempted with no deployment. The
  source shows what was asked for, and a sync with `redeploy` asks again.
  Making the attempt and the deployment one durable step is the next change.
- Signature and provenance verification.
- A notification when a source keeps failing; the state is on the source.
- Disabling the push path instance-wide.
