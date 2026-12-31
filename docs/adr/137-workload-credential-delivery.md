<!--
SPDX-FileCopyrightText: 2024-2026 Temps Contributors
SPDX-License-Identifier: MIT OR Apache-2.0
-->
# ADR-137: How a workload receives its credentials: delivery modes per environment, brokered credentials, and bounded API keys

**Status:** Proposed — file delivery and the API key bounds are implemented; wrapper delivery and brokered credentials are specified here and not built
**Date:** 2026-12-19

## Context

A deployed container needs credentials: the database URL of a linked
service, the platform token its SDK calls Temps with, the keys of the
third-party APIs it uses. Today every one of them is an environment
variable of the container.

An environment variable is the widest place a value can live inside a
workload:

- every process the container starts inherits it, including a
  dependency's post-install script and a shell opened for debugging;
- it is part of the container's configuration, so anything that can
  inspect the container reads it without entering it;
- crash reporters, debug endpoints and "print the environment" log lines
  copy it into systems that were never meant to hold secrets;
- it cannot change while the process runs, so rotating it means a
  restart.

Three earlier decisions touch this and none settles it:

- ADR-020 (WS-4.2) asked for secrets to stop being baked into the
  container environment on worker nodes.
- ADR-052 §2 gave the common workload model a `Delivery` (`Baked` at
  create, `PerExec` for sandboxes) and a secret-file channel
  (`/run/secrets/<NAME>`, a read-only bind, files `0400`, owned by the
  image's user). §3 planned credentials scoped to one deployment
  instead of the service's shared one.
- ADR-013 keeps third-party credentials out of sandboxes with a
  placeholder that an egress proxy swaps for the real value.

The file channel exists and both deploy paths honour it, but only a
value declared as a secret file uses it. Linked-service variables, the
deployment token and every user-defined variable still go into the
environment.

API keys for the control plane have a related weakness. A key created
without an expiry lives for a year, and it is accepted from any network
address, so a leaked key is useful to whoever holds it, from anywhere,
for a long time.

## Decision

### 1. Delivery is a property of the environment

`environments.credential_delivery` (`TEXT NOT NULL DEFAULT 'env'`, checked
against the known values) says how the workloads of that environment
receive credential-like values:

| Mode | Where a credential-like value goes | Status |
|---|---|---|
| `env` | The container environment, as before. | Implemented; the default. |
| `file` | Only a file under `/run/secrets`. The environment carries `<NAME>_FILE` with the path. | Implemented. |
| `wrapper` | A file under `/run/secrets`; an init process exports it to the application's own environment and execs the real entrypoint. | Specified in §5; not implemented, not a selectable value yet. |

It is a column, not a process-wide setting: production can move to
files while a preview environment of the same project stays on `env`,
the change is made per environment through the API, the console and the
CLI, and it is audit-logged (`ENVIRONMENT_CREDENTIAL_DELIVERY_CHANGED`)
with the previous and the new mode.

`GET`/`PUT /projects/{project_id}/environments/{environment_id}/credential-delivery`
read and change it (`EnvironmentsRead` / `EnvironmentsWrite`, project
scoped). The response also says whether `file` can be honoured for that
project and, when it cannot, why. The mode takes effect on the next
deployment; running containers keep what they were created with.

### 2. Defaults

- **Existing environments keep `env`.** The migration adds the column
  with that default, so nothing that is deployed today changes.
- **New environments also start on `env`.** `file` changes the contract
  with the application: a framework that reads `DATABASE_URL` from its
  environment finds it missing. Making that the default would break the
  first deployment of most projects. `file` is therefore opt-in.
- When `wrapper` ships, it becomes the default **for environments created
  after that release**: it keeps the application's contract (it still sees
  `DATABASE_URL`) while removing the value from the container
  configuration. The column default stays `env`, so existing rows are
  never rewritten; the creation path sets the mode explicitly.

### 3. What `file` moves

The rule lives once, in `temps-workload-env` (`deliver_credentials`),
against names and values only, so every kind of workload that adopts it
gets the same answer (ADR-118). A variable leaves the environment when
any of these holds:

1. **Its name is credential-like**: the existing `is_secret_variable`
   classifier (a name containing `PASSWORD`, `SECRET`, `TOKEN`, `KEY` or
   `URL`), minus names that are already a `*_FILE` pointer and names
   with a browser-public prefix (`NEXT_PUBLIC_`, `VITE_`, `PUBLIC_`, …),
   which a build inlines into client code by design.
2. **Its value embeds a credential**, whatever its name: a URL with a
   password in its user-info, or a PEM private key.
3. **Its value contains the value of a variable that moved** (eight
   characters or more), so `API_BASE=https://user:pw@host` or a
   composed connection string does not keep a copy. This is applied to
   a fixed point. A plain address that moved only because its name
   contains `URL` is no credential, and takes nothing with it: the
   instance's own address in `SENTRY_URL` must not remove
   `TEMPS_API_URL` or the OTLP endpoint.
4. **Its owner marked it secret**: a project or group variable saved as a
   secret, and every value a secrets manager supplies, whatever the name
   (`SMTP_PASS`) or the value looks like. The planner records the names
   beside the sealed variables. `PORT` is the exception: the platform sets
   it to the port it publishes.

A variable the platform sets and vouches for as public (`TEMPS_API_URL`)
stays. For each variable that moves, `<NAME>_FILE=/run/secrets/<NAME>`
is added unless the workload already defines that name. A secret file
declared under the same name wins over the variable. A name that cannot
be a file name (anything but `[A-Za-z_][A-Za-z0-9_]*`) fails the
deployment before anything is created: the value is never silently left
in the environment.

The classifier is a heuristic about names. It errs towards moving: a
harmless value in a file costs the application a file read, a
credential left in the environment defeats the mode. Rules 2 to 4
catch what a name hides.

The files are the existing channel: one host directory per container
(`0700`), one file per value (`0400`), owned by the image's user, bound
read-only at `/run/secrets`. Nothing new is written to disk compared
with a declared secret file, and the values no longer appear in the
container's configuration. They go when the container is removed and
when its creation fails; the workload plane's node runtime also removes
them when it finds the container gone.

### 4. What is covered

`file` is applied where the create request is assembled
(`prepare_replica`), which is the single place for image deployments.
That covers:

- all three workload modes (`legacy`, `shadow`, `enforce`): the legacy
  deployer and the workload plane receive the same request;
- the control plane host and worker nodes: the request sent to a node
  agent is the one already split;
- first deployments, promotions and rollbacks;
- the deployment token and the other platform secrets (§6);
- scheduled jobs that run beside a deployment and import its variables.
  A run starts that deployment's image, so it gets credentials the way
  the deployment got them, whatever the setting says since: a change
  applies to the next deployment, for jobs too. A container created under
  `file` carries the label `sh.temps.credential_delivery=file`; the run
  beside it gets its variables recomputed and its credentials as files,
  never read back from the running container. Every other container's
  variables are copied, or recomputed on a worker, as before. When a
  worker cannot say how its container was created, the current setting
  decides.

Not covered, and refused rather than silently delivered through the
environment:

- **Compose stacks.** The user's compose file decides which service gets
  which variable; Temps does not own that mapping. Selecting `file` for
  a compose project is a `422` naming the reason, and a stack whose
  environment is on `file` fails its deployment with the same message.
- **MicroVM isolation under `enforce`.** That runtime does not deliver
  secret files yet and refuses a request that carries them. The two
  settings exclude each other in both directions: `file` is refused for a
  microVM environment (`422`), and microVM isolation for an environment on
  `file` (`409`). Both are columns of the environment's row and each write
  locks it, so concurrent changes cannot leave both set.

Sandboxes are not environments and are not governed by this column;
their credentials already arrive per exec (ADR-052) or through the
placeholder proxy (ADR-013).

### 5. Wrapper delivery (specified, not built)

`file` asks the application to read files. Most frameworks only read
the environment, so a mode that needs no code change is required before
files can be the default.

**Mechanism.** A small static binary, `temps-init`, is bind-mounted
read-only into the container and set as its entrypoint. It:

1. reads every regular file directly under `/run/secrets` (no
   recursion, a size cap per file, names validated as variable names);
2. adds each as `NAME=value` to the environment it was started with,
   without overriding a variable that is already set;
3. `execve`s the image's real entrypoint and command with that
   environment.

Because it replaces itself with `execve`, the application is still
PID 1 (or the child of the same init the image already used): signals,
exit codes and the health check are unchanged. It needs no shell and no
libc from the image, so it works on distroless and scratch images. It
makes no network call. The values then live in the application's
process environment, which is where the application expects them, and
not in the container configuration; child processes still inherit them,
so `wrapper` is weaker than `file` and stronger than `env`.

**What has to exist first**, and why this is not in the change that
introduces the column:

- The binary must be on every host that creates containers: the control
  plane, every worker, a container-image install, and across upgrades.
  The release pipeline already ships static helper binaries next to
  `temps` this way; `temps-init` joins them, one per CPU architecture,
  and the upgrade path stages it like the others.
- The real entrypoint and command are resolved on the executing host
  from an image inspect, merged with the workload's overrides, and
  passed to `temps-init` as its arguments. That resolution has to be
  identical on the legacy path and in the Docker driver.
- A worker that predates the binary must refuse a `wrapper` request
  with a typed error, never fall back to `env`. The node's reported
  capabilities gate the mode in the API, and the capability endpoint
  says which nodes are missing it.
- Tests run it against a scratch image and a shell-less image: signal
  forwarding, exit code, an entrypoint with arguments, a missing or
  unreadable `/run/secrets`.

Until all of that is released, `wrapper` is not an accepted value of
the column, so no environment can select a mode some host cannot
honour.

### 6. The deployment token

The platform token (`TEMPS_API_TOKEN`) is a credential like the others
and follows the same path: under `file` it is `/run/secrets/TEMPS_API_TOKEN`
with `TEMPS_API_TOKEN_FILE` in the environment, as are `CRON_SECRET`,
`SENTRY_AUTH_TOKEN` and the OTLP header variable. `TEMPS_API_URL` stays
in the environment. The SDKs read `TEMPS_API_TOKEN` only; reading the
`_FILE` form as a fallback is a follow-up in each SDK, and until then an
application on `file` passes the token to the SDK itself.

### 7. Brokered credentials (plan)

Delivery modes decide where a long-lived secret sits. The stronger
answer is that the workload never holds one. Four parts, in the order
they should be built. None is implemented here. Each states its
expected load, its memory bound and what it does at saturation, because
each adds a component to hosts that may have one core and 2 GB.

**7.1 Platform tokens by workload identity.** The node agent already
knows which instance owns which address on the project network. A
node-local endpoint (reachable only from workload networks, answering
only the instance whose address made the request) returns a short-lived
platform token minted by the control plane for that instance; the SDK
fetches it instead of reading a baked one.

- *Load*: one request per instance per refresh (two thirds of a
  15-minute lifetime), plus one at start: 500 instances on a node is
  under 1 request/s; the control plane mints `instances / 600` tokens
  per second cluster-wide.
- *Memory*: one cached token per running instance (about 300 bytes),
  capped at 4,096 entries per node.
- *Saturation*: a per-instance token bucket (1/s, burst 5); beyond it,
  and when the control plane is unreachable, `503` with `Retry-After`.
  The SDK keeps its current token until it expires. An expired token is
  never served.

**7.2 Credentials scoped to one deployment** (ADR-052 §3). At deploy,
Temps creates a credential in the linked managed service that only that
deployment's environment uses (a database role limited to the linked
database, an ACL user, a bucket-scoped access key), delivers it through
this ADR's channel, and revokes it when the deployment is replaced or
removed.

- *Load*: one create per deployment and linked service, one revoke at
  teardown. Control plane only; nothing per request.
- *Memory*: none held in process; one encrypted row per issued
  credential.
- *Saturation*: at most four credential operations in flight per
  managed service; a deploy waits up to a deadline and then fails with
  a typed error. It never falls back to the shared credential. A
  reconciler driven by deployment state changes revokes what a failed
  teardown left behind.
- *Why not now*: each engine needs its own preflight (can the stored
  admin credential create roles, what does a replica or a pooler do
  with a new role), its own revoke semantics for open connections, and
  a migration story for environments that already share one credential.
  That is a per-engine design, not a change to delivery.

**7.3 Placeholders for third-party HTTP APIs** (ADR-013, for deployed
workloads). The workload holds a placeholder; the node's egress proxy
replaces it with the real credential on requests to the hosts that
credential is bound to. It depends on egress being steered through the
proxy, which the network policy work owns.

- *Load*: per outbound request to a bound host, so this is a hot path:
  hundreds to low thousands of requests per second per node are
  expected, and the design assumes more.
- *Memory*: the binding table is an immutable snapshot swapped on
  change (no lock on the request path), at most 64 credentials per
  workload and 16,384 per node at about 1 KB each: 16 MB. Connection
  buffers are bounded by the proxy's existing connection limit.
- *Saturation*: connections over the limit are refused. A request is
  never forwarded with an unreplaced placeholder to a bound host or a
  real credential to an unbound one. Audit events go through a bounded
  channel with `try_send`; drops are counted, and a dropped audit event
  never blocks or fails the request.

**7.4 Short-lived cloud credentials from a local endpoint.** The same
node-local endpoint as 7.1 speaks the container-credential protocols
the cloud SDKs already support, and exchanges the workload's identity
for a short-lived cloud credential (federation where the provider
supports it, so Temps stores no long-lived cloud secret at all).

- *Load*: SDKs refresh every 15 to 60 minutes per instance and once at
  start: under 1 request/s per node.
- *Memory*: one cached credential per instance and role (up to 2 KB),
  least-recently-used beyond 4,096 entries per node: 8 MB.
- *Saturation*: per-instance token bucket; `429` with `Retry-After`
  beyond it. Calls to the provider have a 5-second timeout and at most
  eight in flight per node. A cached credential is served until it
  expires and never after.

### 8. API keys: a shorter default life and allowed source networks

- **Default lifetime.** A key created without `expires_at` expires 90
  days later instead of 365 (`DEFAULT_API_KEY_LIFETIME_DAYS`). An
  explicit `expires_at` is honoured as before, so a caller that needs a
  longer life asks for it. Existing keys keep the expiry they were
  given; nothing is rewritten.
- **Allowed source networks.** `api_keys.allowed_cidrs` (`text[]`,
  nullable, 1 to 32 entries) lists the IPv4/IPv6 networks a key may be
  used from. `NULL` means no restriction, which is every existing key.
  The list is validated and stored in canonical form (network address,
  sorted, deduplicated), so what the API returns is what is enforced.
  It is set at creation and changed by update (an empty list removes
  it); rotation by a person keeps it.
- **Enforcement is where the key is verified**, not in a handler, so
  every route that accepts a key is covered: the API and console
  middleware (`ApiKeyService::validate_api_key_with_scope`) and
  telemetry ingest, which verifies API keys and service ingest tokens
  (also `api_keys` rows) on its own cached path. Vault agent keys
  (ADR-132) and project-scoped keys are API keys and go through the first.
  All decide with one rule, `temps_core::source_networks::AllowedSources`. The source is the address
  audit logging already records: the connection's peer, or the client a
  trusted proxy forwarded for. A key with a list is refused from an
  address outside it and from a request whose address is unknown. A
  request that was forwarded and still resolves to loopback counts as
  unknown: behind a proxy on the same host whose forwarded address is not
  trusted, every visitor looks like `127.0.0.1`. The
  refusal is the same `401` an unknown key gets and says nothing about
  the key or its networks; it is logged server-side with the key's id,
  and it does not stamp the key as used.
- *Cost*: at most 32 prefix comparisons on requests that present a key
  with a list, in memory, on the row the lookup already loaded. No
  additional query. On telemetry ingest, a hot path, the list is parsed
  once when the key's verdict is cached (a 5-second TTL, at most 10,000
  entries, each holding at most 32 networks of about 20 bytes: under
  7 MB in the worst case, and nothing for a key without a list), and
  a request costs the comparisons only, with no allocation. A refused
  request is logged at `warn` with the key's id and does no write.

- **A credential derived from a key keeps the key's list.** Where work
  goes on without presenting the key again, the list is read again and
  compared with the address the key was presented from:
  - an agent session's token is served by the agent proxy only to an
    address its key allows, compared with the connection's own peer (the
    proxy is a direct TLS listener and reads no forwarded header). A
    changed list holds for the next connection. A tunnel already open
    stays open until its session ends; revoking or rotating the key cuts
    it.
  - a plugin's actor token carries that address, and each platform call
    the plugin makes with it is refused once the key's list excludes it.
  - an AI chat turn checks it before every tool call.
- **A key cannot shed its own limits.** `ApiKeysWrite` is not enough to
  loosen a key. What the caller is decides, against the locked row:
  - An API key may narrow a list, on itself or on another key of its
    owner. It may never widen or clear one (`403`).
  - A key that an API key creates, and an agent key it issues, gets the
    caller's list when none is asked for; a list asked for must lie within
    the caller's. A key it rotates, whose new secret it receives, keeps
    only the networks both lists share, or is refused when they share none.
  - An API key may not move an expiry later than its own, so never extends
    itself, and a key it creates, issues or rotates does not outlive it.
  - A person signed in to the console may widen or clear a list after the
    step-up verification other sensitive actions ask for
    (`widen_api_key_networks`). Narrowing asks for nothing. Only an
    administrator changes an agent key's list, as with its expiry.

  "Within" is containment of the networks, not a comparison of text:
  IPv4-mapped IPv6 spellings count as the IPv4 network they map, and
  adjacent networks count together. Every change is audit-logged with the
  resulting list.

## Consequences

- An environment on `file` has no credential-like value in its
  containers' configuration or in the environment of the processes they
  start. The application has to read `<NAME>_FILE`; that is the cost of
  the mode and the reason it is opt-in.
- The classifier decides what "credential-like" means. A value it
  misses stays in the environment; rules 2 and 3 narrow that, and a
  secret file declared by the user is always a file.
- Compose projects and microVM workloads cannot use `file` yet and are
  told so instead of being given a weaker delivery under the same name.
- A key created by a script that never set an expiry now stops working
  after 90 days. The console and both CLIs show the expiry and accept an
  explicit one.
- A key with allowed networks stops working when its caller's address
  changes. The list can be changed without rotating the key.

## Alternatives considered

- **A process-wide switch.** Rejected: it changes every tenant at once
  and cannot be staged per environment.
- **Move every variable to files.** Rejected: `PORT`, `NODE_ENV` and
  build-inlined public variables are read from the environment by
  tools Temps does not control, and moving them buys nothing.
- **Make `file` the default for new environments now.** Rejected until
  `wrapper` exists (§2).
- **A shell-script wrapper.** Rejected: it needs a shell in the image,
  and a shell between the runtime and the application changes signal
  and exit-code behaviour unless written with care per image.
- **Fetching secrets from the control plane at start.** Rejected as a
  delivery mode: it makes every container start depend on the control
  plane being reachable. The brokered endpoints in §7 are node-local
  and serve cached values for that reason.
- **Enforcing allowed networks per route.** Rejected: a route that
  forgets the check accepts the key from anywhere.

## Follow-ups

1. `temps-init` and the `wrapper` mode (§5), then the default for new
   environments (§2).
2. `TEMPS_API_TOKEN_FILE` in the SDKs (§6).
3. Secret files for compose stacks (a generated override per service)
   and for the microVM runtime.
4. Brokered credentials in the order of §7.
