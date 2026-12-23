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
duplicate detection, generation fence and deployment gate; the instance-wide
`docker_registry` credential the pull path attaches when the image's host
matches; `resolve_and_validate_domain` for pinned outbound calls; the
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
becomes due again by itself. No leader election. Saving a different interval
brings the scheduled scan forward to at most one new interval from now, so a
source changed from daily to every minute does not wait out the day. Marking a
digest attempted happens under the environment's row lock and only if the source
is still as the scan read it, so two scans that both resolved the same digest
enqueue one deployment. The attempt's id (D11) is the second guard, at the
consumer.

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
- `429` and `Retry-After` push back every source on that registry host. Other
  failures back off exponentially up to six hours and are shown on the source
  (`last_scan_status`, `last_scan_error`).

### D7. Credentials are the ones the pull path already has

The poller authenticates with the instance-wide `docker_registry` setting when
its host is the source's host, and anonymously otherwise: it can watch exactly
what the platform can already pull. The hosts are compared the way the pull
compares them, as `host[:port]` with no other spelling of a registry folded
in. A setting written as `https://index.docker.io/v1/` is not used by the pull
for a `docker.io/...` image, so the poller does not use it either; a scan that
authenticated where the pull will not would report a private image as found
and queue a deployment that cannot pull it. Per-project registry credentials
are a later change that has to reach the poller, the control-plane pull and
the worker pull together.

### D8. Who deployed

An automated deployment has no person behind it. It is audited as
`IMAGE_AUTOMATION_DEPLOYMENT_REQUESTED` by the system user, as other actions
Temps takes on its own are, with the user agent `temps-image-automation`, the
source, the tag, the previous and new digest and the user who configured the
source. It goes through the same deployment gate as
every queued image deployment, so a plugin that implements approvals holds it
like any other. It is queued as an ordinary project writer, so a project that
holds host Docker access is refused, as it is for any caller that is not an
instance administrator.

### D9. Authority

Reading a source needs `deployments:read`. Creating, changing, pausing,
deleting and syncing one need `deployments:create`: whoever can point the
source at an image can deploy that image.

### D10. A rollback in production pauses the source

D4 keeps a rollback until the *next* push. In an environment people depend on
that is not enough: the next push is often built from the same broken branch.
When a protected environment, or the one named `production` (how the rest of
Temps identifies it), is rolled back, its source is paused with the reason
`rollback` and the id of the rollback deployment. The API, the CLI and the
console show both. The pause is audited as the system user; the rollback's own
entry has the person.

The rollback pauses the source itself, and never fails because of it. The
reconciler makes the same check in the transaction that decides a deployment,
which covers a rollback that had to be rebuilt from source and a process that
died in between: no scan can deploy over an unnoticed rollback.

`acknowledged_deployment_id` records the environment's newest deployment when a
person last created, repointed or resumed the source, or asked it to deploy
again. Only a newer rollback pauses, so resuming is final for the rollback it
answers. `PUT` with no `paused` leaves the source as it is, so editing one does
not resume it by accident.

A rollback of any other environment does not pause: staging is where the next
image is meant to arrive.

### D11. A queued update does not undo a newer decision

The job may wait in the queue while somebody rolls back, deploys something else,
pauses the environment, or pauses, repoints or removes the source. Each attempt has an id and remembers
the environment's newest deployment at the time. The consumer creates the
deployment only if, under the environment lock every deployment takes, the
source still has that attempt, is not paused, the environment's deployment is not
paused, and nobody has deployed since. A failover recovery is not somebody's
decision and does not count.

For the same reason a scan does not start over other people's work: while
another deployment of the environment is in progress, or its current one is
paused, the image is *held* (`last_scan_status: held`, with the reason) and
looked at again on the next scan. The same holds for an update that is sent again
(D12). An earlier image of the same source is
replaced, not waited for.

### D12. A lost job is sent again

Outside durable-queue installations the queue lives in memory, so a restart
between "attempted" and "deployed" would lose the update for good: the digest
would never look new again. An attempt that has no deployment ten minutes later,
or whose deployment a restart cut short, is sent again with the same id. The
consumer creates at most one live deployment per attempt, so a second send that
was not needed is harmless.

### D13. The outcome is read from the deployments

The deployment records the source, the attempt and the digest in its trigger
context. The last deployment, the last one that went live and the last one that
failed are queried from there, not copied to the source, so they are never
behind and need no repair. A digest whose deployment failed is held even when
the tag moved away and back; `redeploy: true` retries it.

### D14. Limits per registry host, and telling somebody

At most two scans per control-plane process talk to one registry host at a time,
and one that answered `429` is not contacted again, by sources already claimed
either, until its `Retry-After` (seconds or a date, at most one hour) has
passed. A scan that is due in the meantime, because somebody asked for it for
example, runs when the wait ends. Pull tokens are kept in memory until shortly before they expire, bound
to the host, the repository and the credentials that obtained them.

After five failed scans in a row a notification goes out once through the
configured providers. It counts as sent only when somebody received it, and a
successful scan starts the count again.

## Consequences

- A CI pipeline needs only push access to its registry. The instance needs
  outbound read access to the registry and no inbound deploy call.
- Trust moves to whoever can push the tag the source follows. Verifying a
  signature or provenance before deploying, and restricting which registries a
  source may name, are the natural next controls; this change leaves room for a
  plugin to veto a resolved image before it is queued.
- The push path is unchanged and still works beside a source.
- Additive only: one new table, nullable columns on it, and optional fields on a
  queue job (`#[serde(default)]`, so jobs queued by an older binary still
  deserialize). Both migrations can run twice. An environment without a source
  behaves as before.
- **Going back to the previous version** while sources exist: that binary does
  not know the table and leaves it alone. Nothing polls, environments keep what
  they run, and pushed deployments work. An update still in the durable queue is
  deployed as an ordinary image deployment, without the checks of D11. After
  upgrading again the sources continue where they were; a rollback made
  meanwhile is newer than what was acknowledged, so it pauses its source.
- A source that is held or paused can look stuck. That is why the reason is on
  the source, in the CLI and in the console, not only in the logs.

## Work that builds on this

Every deployment goes through the ordinary image deployment job, so rules
applied there apply here without a second implementation:

- An image admission hook (#2661) and the digest and registry policies (#2663)
  see the pinned reference this feature deploys, and refuse it like any other.
- Several registry logins (#2665) change which credentials exist.
  `RegistryAccessSource` is the one place a scan asks for them and is the only
  thing to switch.

## Not in this change

- Per-project registry credentials, and registries that need their own token
  exchange (Amazon ECR).
- Signature and provenance verification.
- A "pull-only" mode that disables the push path instance-wide.
- Registry webhooks as a faster trigger than the interval.
