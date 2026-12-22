<!--
SPDX-FileCopyrightText: 2024-2026 Temps Contributors
SPDX-License-Identifier: MIT OR Apache-2.0
-->
# ADR-132: Vault access for outside agents through bundle-scoped API keys, with an access log and alerts

**Status:** Draft
**Date:** 2026-12-17

## Context

A vault (ADR-103) holds credentials for external services. Today only
sandboxes use them: a human approves an access session from one of the
vault's bundles, and the tokenless data plane proxy on the worker (ADR-013,
`temps-service-access-runtime`) swaps placeholders for the real credential.
The sandbox never holds the secret.

Agents also run outside Temps: on a developer's laptop, in CI, on another
platform. Such an agent can only use a vault credential if someone copies
the secret into its environment. It then holds the real secret, can use it
anywhere, keeps it, and nothing records what it does.

Two gaps also exist for sandboxes:

- **No access log.** The data plane emits one `tokenless_core::audit::AuditEvent`
  per brokered request (actor, action, outcome, vault, target, details without
  secret material). Temps' `HostAudit` shipper reduces each batch to one log
  line of counts and drops the events.
- **No alerts** on repeated refusals or on an upstream rejecting a credential.

The data plane already does the hard part: it holds the credential, applies
each service's host, method and path policy, and injects the credential into
requests. What an outside agent lacks is a way to reach it: today a
connection's identity comes from the Unix socket mounted into one sandbox's
container.

## Decision

Outside agents get the same broker sandboxes use, through Temps' own
pieces: an API key, the existing access sessions, Temps API endpoints and
the Temps CLI (`bunx @temps-sdk/cli`). The agent's machine needs nothing
else installed, and Temps does not depend on any other client's protocol.

### 1. The key: an API key scoped to a bundle

An agent key is a Temps API key, like a project-scoped one:

- **Scope:** a new nullable column `api_keys.bundle_id`. Like `project_id`,
  it is set at creation, never changed, and exclusive with `project_id`,
  `environment_id` and `service_id` (check constraint).
- **Prefix:** `tkv_`. Key validation already refuses a key whose prefix
  disagrees with its scope (`tkp_` and `project_id`), and the same check
  covers `tkv_` and `bundle_id`.
- **Role:** `vault_launcher`. It grants exactly one permission, starting and
  ending access sessions of its own bundle, and nothing else on the API.
- **Confined in the authentication layer, not by each handler.** The
  `bundle_id` scope is a key scope of its own, with a deny-by-default
  allowlist of methods and routes: the three session endpoints (§3). The
  shared authentication layer checks it before any handler runs and answers
  403 for every other route, including the ones any authenticated key can
  call today (`/user/me`, `/platform/version`, the API key handlers that
  check only for a signed-in caller). A new route is closed to agent keys
  until it is added to the list. `permission_guard!` stays as a second
  check, not the boundary.
- **Everything else is the existing API key:**
  - hash-only storage, shown once with `Cache-Control: no-store`;
  - `expires_at`, `last_used_at`, revoke and rotate (see "Phase 2 as built");
  - `user_id` and `created_by_user_id`;
  - the normal audit log for issuing and revoking;
  - the API keys page.
- **Expiry is required** for this scope, at most 90 days.
- **Who issues it:** only an admin, because vault management is admin-only
  (ADR-103). Issuing the key also creates the key's consumer and its link to
  the bundle's vault, in the same transaction, so agent sessions follow the
  same link-then-session rule as sandboxes. The admin issuing the key is the
  approval.

One key reaches one bundle. A bundle can already group
several services of its vault. An agent that needs two vaults gets two keys
(see Open questions).

### 2. Sessions: the existing access sessions, with an API key as consumer

A key starts ordinary ADR-103 access sessions:

- the session's consumer is the key's row in `access_consumers` (§7), and
  its link is the one created when the key was issued;
- the bundle version is pinned at session start, and the lifetime is capped
  by the bundle's `ttl_seconds`, each service's maximum lifetime and the
  key's own `expires_at`: a session's expiry is set to the earliest of them
  when it starts, so no session outlives its key, whether or not it is
  renewed;
- the CLI renews a session before it expires; a renewal is refused once the
  key is revoked or expired;
- renewing or ending a session requires it to belong to the calling key's
  consumer: two keys of the same bundle cannot renew or end each other's
  sessions;
- revoking the key revokes its live sessions in the same transaction, and so
  does deleting it from the API keys list, which is a revocation too;
- moving the key's expiry earlier, which the key update allows, cuts every
  live session of the key to the new expiry in the same transaction, ending
  the ones already past it, and their proxy bindings with them. An update
  keeps the scope's rules: the expiry cannot be cleared or set more than 90
  days ahead, and only an admin can change it, as only an admin can issue
  the key.

So revocation, expiry and bundle pinning behave exactly as they do for
sandboxes, through the same code.

### 3. Connection: `temps vault run`, from the Temps CLI

The agent's machine runs its agent under the Temps CLI:

```
TEMPS_URL=https://<temps> TEMPS_API_KEY=tkv_... \
  bunx @temps-sdk/cli vault run -- claude
```

**The API** is ordinary Temps endpoints, in the OpenAPI spec and both
generated clients, guarded by the `vault_launcher` permission:

| Endpoint | Does |
|---|---|
| `POST /api/vault-agent/sessions` | Starts a session from the key's bundle. Returns the session ID, a short-lived session token, its expiry, the proxy address, the CA certificate to trust, and the placeholder value for each credential the agent asks for by name |
| `POST /api/vault-agent/sessions/{id}/renew` | Replaces the session before it expires. Refused once the key is revoked or expired |
| `DELETE /api/vault-agent/sessions/{id}` | Ends the session |

The session token is returned once with `Cache-Control: no-store` and never
logged. Only its hash is stored.

**The CLI command** does what a sandbox's mount does, on the agent's
machine:

1. starts a session with the key;
2. opens a proxy on `127.0.0.1` with a random password made up for this run;
3. starts the command with:
   - `HTTPS_PROXY`, `HTTP_PROXY` and `ALL_PROXY`, and their lowercase forms,
     pointing at that port, password included: many clients read the
     lowercase form first, so an inherited `https_proxy` would otherwise win;
   - `NO_PROXY` and `no_proxy` replaced by loopback only (`127.0.0.1,localhost,::1`):
     an inherited bypass list (`no_proxy=*`, or a list naming an upstream)
     would send the request, placeholder and all, straight to the upstream,
     where it fails, instead of through the proxy;
   - `SSL_CERT_FILE`, `NODE_EXTRA_CA_CERTS` and `REQUESTS_CA_BUNDLE` pointing
     at a file of the system roots plus the Temps CA;
   - the placeholders the session returned (`ANTHROPIC_API_KEY=<placeholder>`);
   - `TEMPS_API_KEY` removed;
4. for each connection, opens a TLS connection to the Temps proxy listener,
   replaces any `Proxy-Authorization` with the session token, and relays
   bytes;
5. renews the session at three quarters of its lifetime, and ends the
   sessions still live (the current one and the one it replaced, at most
   two) when the command exits or the CLI is interrupted. A replacement it
   cannot adopt (its CA file could not be written) is ended at once, or on
   exit if that end fails.

The agent process is started with placeholders, never the key, the session
token or a credential, in its environment or arguments. The local proxy and
its password stop with the command.

That is the whole guarantee: the CLI is not a security boundary against the
agent. The CLI process holds the key for the run, and on most systems a
process can read the environment and memory of another process of the same
user (`/proc/<pid>/environ` on Linux), as it can read the CLI's stored
credentials. Removing `TEMPS_API_KEY` keeps an ordinary agent from picking
the key up by accident; an agent that must not be able to reach the key at
all runs as another user, in a container, or in a Temps sandbox. The key's
single bundle, required expiry and revocation bound what a key taken this
way can do.

**The proxy listener.** The data plane proxy must be reachable from outside
the sandbox network. Temps adds a TLS listener on the control plane node:
- it reads the request head;
- it verifies the session token, which must belong to a live API-key
  session;
- it hands the connection to that session's binding, the same
  `SandboxBinding::serve` a sandbox's socket uses.

Requests without a live session token are refused before any upstream
connection, and sandbox placeholders never work there. This is the only new
network surface. The listener's port is a column on the instance's settings,
not an environment variable.

```mermaid
sequenceDiagram
    participant A as Agent (claude)
    participant C as temps vault run (agent's machine)
    participant T as Temps API /api/vault-agent
    participant P as Temps proxy listener
    participant U as Upstream (e.g. AI provider)

    C->>T: start session (Bearer tkv_ key)
    T->>T: check key scope, expiry, bundle<br/>insert session + grants, create binding
    T-->>C: session token, proxy address, CA, placeholders
    C->>A: HTTPS_PROXY=127.0.0.1:port, CA file, placeholders
    A->>C: request with placeholder
    C->>P: TLS, same request + session token
    P->>U: placeholder swapped for the real credential
    U-->>A: streamed response (via P and C)
    P--)T: AuditEvent batch
    T->>T: insert vault_access_events, update alarm counters
    C->>T: renew before expiry (refused once the key is revoked)
```

No new gateway, injection code or key cache is needed: policy evaluation and
injection are the data plane's, and key checks happen only when a session
starts or renews, not per request.

### 4. Access log: keep the events the data plane already emits

`HostAudit` is replaced by a shipper that writes each `AuditEvent` to a new
hypertable, `vault_access_events`, for sandboxes and agents alike. The
shipper runs in the control plane's data plane, which serves every agent
session (its proxy listener is on the control plane node, §3) and the
sandboxes the control plane hosts. A sandbox on a worker node keeps
`HostAudit` in phase 1, which logs a count and stores nothing, so its
requests are neither in the log nor in the alarm counts; its log view says
so instead of showing an empty list. Shipping the worker's events to the
control plane is a later phase ([Implementation phases](#implementation-phases)).

| Column | From |
|---|---|
| `at`, `event_id`, `action`, `outcome` | The event as emitted |
| `grant_id` | The event's `rule:<id>` target, which names the grant |
| `session_id`, `consumer_id`, `sandbox_id`, `service_id`, `vault_id`, `project_id` | The grant, looked up by the shipper: the data plane does not set the vault, and its target is the rule, not the upstream host. A refusal no rule matched has no grant; it takes these from the binding's trusted labels (§5) |
| `method`, `host`, `path`, `status`, `duration_ms` | The event's details; the host is the upstream it reached, and the path is redacted (below) |
| `detail` | An allowlist of the other details (the reason, request and credential IDs, rate-limit figures) |

"Who accessed it" is the session's consumer. For an agent, that is the key,
joined at read time to its name and to the user who issued it. Deleting an
API key deletes its consumer row, so the name and the issuer are also kept
in `access_consumer_attributions` (§7), which has no foreign key: events of a
deleted key still say whose they were.

- **Paths are redacted before they are stored, by an allowlist.** Tokenless
  event details carry no header, body or query string, but a path segment
  can carry a secret (`/v1/<token>/...`), and a secret can be short, lower
  case or all digits (a 12-letter webhook token, `1234`), so no rule about
  what a segment looks like can tell it apart. Nor does appearing in a
  rule: a rule can name a secret literally (a webhook's path is its
  credential). So every segment is stored as `*` unless an admin marked the
  rule that matched as safe to log (`log_path`, a per-rule flag, off by
  default, audit-logged like any policy edit); then the shipper keeps the
  rule's literal segments, `v1` and `messages` from `/v1/messages`, and
  still masks what the rule matched with a wildcard. A request no rule
  matched has every segment masked. The rule that matched is stored either
  way, so the log still says which endpoint was called. The same applies to
  the free text of an event: a refusal reason is stored as its reason code,
  and any path or value it quotes is masked the same way. The redaction the
  phase 1 access log already ships (by the shape of a segment) is replaced
  by this one in the same change, and tests cover short lower-case
  credentials, numeric secrets and credentials inside refusal reasons. The
  log is readable only by admins, like the vault and its policies.

- The data plane already batches events. The shipper inserts each batch in
  one statement through a bounded channel, with `ON CONFLICT (event_id, at)
  DO NOTHING`, so a retried batch adds no duplicate rows. When the channel is full it drops
  the batch, counts it in a metric and logs a warning; the proxy is never
  slowed.
- Retention: 30 days, through a TimescaleDB retention policy.
- Reading: admins only, like the rest of vault management. The console shows
  it on the vault, the API key and the sandbox pages, paginated (20 by
  default, 100 at most, newest first).
- A test asserts that no header, body, query string or credential reaches
  the table.

### 5. Alerts: two signals from the same events

The shipper keeps per-consumer and per-service counters in memory over a
5-minute window, so there is no extra query loop. It raises two new
`AlarmType`s through the existing alarm channels:

| Alarm | Fires when |
|---|---|
| `VaultAccessDenied` | One consumer's refused requests in 5 minutes reach 20 |
| `VaultCredentialRejected` | A service's upstream answers 401 or 403 to 10 brokered requests in 5 minutes (the stored credential was likely revoked at the provider) |

Both resolve after a window below the threshold. Key expiry needs no alarm:
the API keys page already shows expiry.

A refused request that no rule matched has no grant to look its consumer,
session or vault up by. Like a sandbox's binding, an agent session's proxy
binding carries trusted consumer, session, vault and project labels, set by
Temps from the session when it creates the binding and never taken from the
request. The shipper attributes such a refusal to its consumer and its
session's vault, so it appears in the vault's log and counts toward
`VaultAccessDenied` like any other. A sandbox's binding spans every session
of the sandbox, which can be from several vaults, so it carries no vault
label: such a refusal is stored with no `vault_id` and shows on the sandbox's
log, not a vault's.

### 6. Console

- **API keys → New key → "Agent vault access":** pick the vault, then the
  bundle, then the expiry. The key is shown once, together with the
  `bunx @temps-sdk/cli vault run` command to copy.
- **Vault page:** the keys issued for its bundles, and an access log tab.
- **No vault yet:** the option is still listed. It explains what it does
  ("Let a coding agent on your laptop call the Anthropic API without holding
  the key") and links to vault setup.

### 7. Data model changes

This builds on the consolidated access model of ADR-131 and needs its
phase 2: sessions and grants reference a consumer in `access_consumers`
instead of carrying `sandbox_id`. An API key then becomes a second kind of
consumer. Sessions, grants and links get no per-kind column.

```mermaid
erDiagram
    users ||--o{ api_keys : "issues (user_id)"
    access_bundles |o--o{ api_keys : "bundle_id (NEW scope)"
    api_keys |o--o| access_consumers : "api_key_id (NEW kind)"
    sandboxes |o--o| access_consumers : "sandbox_id"
    access_consumers ||--o{ access_vault_links : "consumer_id"
    access_consumers ||--o{ access_sessions : "access_consumer_id"
    access_vault_links ||--o{ access_sessions : "link_id"
    access_bundle_revisions ||--o{ access_sessions : "approved revision"
    access_sessions ||--|{ access_grants : "session_id"
    access_sessions ||..o{ vault_access_events : "session_id (no FK)"

    api_keys {
        int id PK
        text key_prefix "tk_, tkp_, si_, tkv_ (NEW)"
        text role_type "adds vault_launcher"
        int project_id FK "scope"
        int environment_id FK "scope"
        int service_id FK "scope"
        text bundle_id FK "NEW scope, exclusive with the others"
        timestamptz expires_at "required for tkv_, max 90 days"
    }
    access_consumers {
        text id PK
        text kind "sandbox or api_key (NEW)"
        int sandbox_id FK
        int api_key_id FK "NEW, exactly one target"
    }
    vault_access_events {
        timestamptz at "hypertable, 30-day retention"
        text event_id
        text session_id
        text consumer_id
        text grant_id
        text vault_id
        text action
        text outcome
        text host
        text path "redacted"
        jsonb detail
    }
```

**New: `vault_access_events`** (TimescaleDB hypertable on `at`, 30-day
retention policy):

```sql
at          timestamptz NOT NULL,
event_id    text        NOT NULL,  -- AuditEvent.id, for idempotent retries
action      text        NOT NULL,  -- e.g. proxy.inject
outcome     text        NOT NULL,  -- success | denied | failure
consumer_id text,                  -- access_consumers.id, from the grant
project_id  int4,                  -- from the grant
sandbox_id  int4,                  -- from the grant; null for an agent
session_id  text,                  -- from the grant; null outside a session
grant_id    text,                  -- from the event's rule:<id> target
service_id  text,                  -- from the grant
vault_id    text,                  -- from the grant
method      text,
host        text,                  -- the upstream host, from the event
path        text,                  -- redacted, see §4
status      int2,
duration_ms int8,
detail      jsonb       NOT NULL DEFAULT '{}'  -- allowlisted details
-- indexes: (vault_id, at DESC), (consumer_id, at DESC)
-- unique: (event_id, at); a hypertable's unique index includes its time column
```

No foreign keys, so deleting a key or a sandbox keeps its history; consumer
IDs are deterministic (`consumer_sandbox_<id>`, `consumer_api_key_<id>`), so
old rows still say who they were. The existing `access_vault_audit_events`
does not fit: it indexes management entries in `audit_logs` by vault, one
row per admin action, not one per brokered request.

**New: `access_consumer_attributions`**, the name and issuer of an agent
key's consumer, kept after the key is deleted:

```sql
consumer_id text        PRIMARY KEY,  -- consumer_api_key_<id>, no foreign key
name        text        NOT NULL,     -- the key's name, updated on rename
issued_by   integer,                  -- COALESCE(created_by_user_id, user_id) at issue
recorded_at timestamptz NOT NULL DEFAULT now()
```

A trigger on `api_keys` writes it when a `tkv_` key is inserted, recording
as the issuer the user who created the key, or its owner when no creator is
recorded. A rename updates only the name: the issuer recorded at issue is
never changed, and the row stays as it was when the key or the issuing user
is deleted.
The access log reads the live key first and this row when the key is gone.

**Changed: `api_keys`**

- `bundle_id text NULL REFERENCES access_bundles(id) ON DELETE CASCADE`,
  with a partial index where it is set.
- The `api_key_resource_scope` check constraint is extended: `bundle_id` is
  exclusive with `project_id`, `environment_id` and `service_id`.
- `role_type` gains the value `vault_launcher`. It is a text column, so
  this needs no schema change.

**Changed: `access_consumers`** (from ADR-131)

- New: `api_key_id integer NULL REFERENCES api_keys(id) ON DELETE CASCADE`,
  with a plain lookup index. It needs no `UNIQUE`: a consumer's ID, its
  primary key, is derived from it (`consumer_api_key_<id>`), so a second
  consumer for the same key would collide on the primary key. Phase 2
  issuing must not add a redundant unique index.
- The kind check allows `api_key`, with exactly one target matching the
  kind.
- Issuing a `tkv_` key creates its consumer and its link to the bundle's
  vault in the same transaction. Revoking the key revokes the link, which
  already revokes the link's sessions (ADR-103).

**Unchanged:**
- `access_sessions`, `access_grants` and `access_vault_links`: after
  ADR-131 phase 2 they reference the consumer, whatever its kind;
- `alarms`, whose `alarm_type` is a text column: the two new alarm types
  are new values only.

**Rollback:** each migration's `down` refuses to run while rows use the new
values (an API key with `bundle_id`, a consumer of kind `api_key`), as the
`api_keys` scope and `access_sessions` migrations already do. Before any
step it takes ACCESS EXCLUSIVE locks on every relation it checks, alters or
drops, including the views it recreates and the tables its foreign keys point
at. It takes them all at once or not at all, retrying for up to 30 seconds,
so it cannot deadlock with a write or a read under way. The upgrade does
the same before its first step, because it runs while the previous binary
still serves. Each migration is
stamped after every migration on `main` when it merges: Sea-ORM rolls back
in registry order, so a one-step rollback must find it last.

## Consequences

**Positive**

- Outside agents use vault credentials without ever holding them. Access ends
  when the key or session is revoked or expires, with nothing to rotate at
  the provider.
- Little new server code: an API key scope, a consumer kind, three session
  endpoints, a proxy listener, an audit shipper and two alarms. Policy,
  injection and sessions are reused.
- The agent's machine needs only the Temps CLI, which `bunx` runs without an
  install, and Temps controls both ends of the protocol.
- Brokered requests are logged, for the sandboxes the control plane hosts
  too; a worker's sandboxes follow with worker delivery (phase 3). Logging is best effort:
  when the shipper's channel is full it drops the batch (counted in a metric
  and logged) rather than slow the proxy, so the log can miss requests under
  saturation.

**Negative**

- The data plane proxy becomes reachable from the internet. It accepts only
  live session tokens, and sessions are short, but the exposure is new.
- A leaked key can start sessions until it is revoked or expires. One bundle,
  required expiry, revocation and the denied-requests alarm bound this.
- The CLI's local proxy is new client code to maintain: CONNECT handling,
  CA bundling per runtime, renewal and clean shutdown.
- One key per bundle: an agent that needs several vaults holds several keys.

## Implementation phases

1. **Access log and alerts for sandboxes:**
   - the hypertable and the shipper replacing `HostAudit`;
   - the two alarms;
   - the console log view.
2. **Agent keys** (after ADR-131 phase 2):
   - the `bundle_id` scope, the `tkv_` prefix and the `vault_launcher` role;
   - the `api_key` consumer kind, and sessions for it;
   - the session endpoints and the proxy listener;
   - `temps vault run` in the CLI;
   - the console flow.
3. **Worker delivery:** a worker node's data plane ships its events to the
   control plane's log (through the node agent's existing authenticated
   channel, bounded and dropping under saturation like the shipper), so the
   log and the alarms cover sandboxes on workers too.

### Phase 2 as built

Where the implementation differs from the text above, and why:

- **The listener's settings** (`enabled`, `port`, default 7443,
  `bind_address`, default `0.0.0.0`, and an optional `public_host`) are the
  `vault_agent_proxy` section of the
  instance settings row, not a column of their own: instance settings are one
  row whose sections are columns in all but storage. They change only through
  `PATCH /api/vault-agent/proxy` (admin, audit-logged), and a generic settings
  save keeps them. A save and its apply run in a task of their own, so a
  request dropped after the save still applies it, and a save not yet in
  force (its read of the stored settings failed) is applied from storage
  within 10 seconds. The listener is off until an admin turns it on, because it
  opens a public port. Starting a session while it is off answers 503 with
  `setup_path`. `bind_address` is an IP address only (`0.0.0.0` every IPv4
  interface, `::` every interface, or one interface's address, such as a
  private or VPN one), never a host name; a stored value that does not parse
  turns the section back to its default, off, rather than binding elsewhere.
- **The listener's certificate** is made when the process starts and kept in
  memory. Each session response carries it with the server name
  `vault-agent-proxy.temps.invalid`, and the CLI pins it, so no public
  certificate or DNS name is needed. After a Temps restart the CLI learns the
  new certificate at its next renewal.
- **The interception CA** belongs to the agent proxy's own worker boot, which
  is registered when the first agent session starts. It changes when Temps
  restarts: the CLI rewrites its CA file, but a process that already loaded
  the old file must restart. Keeping the agent proxy's CA across restarts is
  a follow-up.
- **Only HTTPS is relayed.** The local proxy and the listener accept only
  `CONNECT`, so every byte after the first head is the agent's own TLS and no
  later request on a connection is read without its token. The CLI sets
  `HTTPS_PROXY`, `HTTP_PROXY` and `ALL_PROXY` in both cases (plus
  `NODE_USE_ENV_PROXY=1` for Node's `fetch`) and `NO_PROXY`/`no_proxy` to
  loopback only, dropping whatever proxy variables the caller had in any
  spelling, so an inherited `no_proxy=*` cannot route the command around the
  vault. A plain HTTP request sent through the local proxy is refused, since
  only `CONNECT` is accepted; no vault credential is ever added to one.
- **Placeholders** are one fixed, non-secret value. A service with a known
  provider adds that provider's variable (`ANTHROPIC_API_KEY`, ...), and
  `temps vault run --env NAME` adds others. Names the CLI sets itself are
  refused.
- **Renewal** starts a replacing session at the bundle's current version and
  leaves the old one serving its open connections until it expires, so a
  streamed response is never cut, or until the replacement is renewed in
  turn: renewing a session ends the one it replaced, so a chain of
  renewals, however fast, holds at most two live sessions. A key holds at
  most 4 sessions that have not been renewed; one that another live session
  renewed does not count, so agents sharing a full key can all renew, and a
  key has at most 8 live sessions. A session has at most one live
  replacement: renewing it again (the CLI retries a renewal whose response
  was lost) ends the replacement the earlier renewal made, whose token never
  arrived, in the transaction that records the new one. Every start and
  renewal holds the same advisory lock, so two renewals of one session
  cannot both see no replacement. The instance cap, 128, counts every live
  session, renewed or not: each takes one data plane binding
  (`MAX_WORKER_BINDINGS`), so a session the proxy could not serve is never
  issued. `temps vault run` stops
  renewing only when the key is refused (401, 403), the session is gone (404)
  or ended (409); any other refusal is retried until the session expires.
- **Rotating an agent key** keeps its bundle and expiry and mints a new
  `tkv_` secret. Its live sessions ran on the old secret's authority, so the
  hash change ends them and their grants in the same transaction, like a
  revocation; the agent starts a new session with the new secret. A request
  that authenticated with the old secret before the rotation committed is
  refused (401) when it tries to start or renew a session afterwards:
  authentication records which secret it accepted, and the session
  transaction compares it with the key's row under the row's lock. Only an
  administrator rotates an agent key or moves its expiry (403 otherwise):
  agent keys are an administrator's to issue, and the permission ceiling
  that bounds other rotations has nothing to compare for a role with no
  permissions.
- **The route allowlist** matches the method and the route, not a path
  prefix: `POST /vault-agent/sessions`,
  `POST /vault-agent/sessions/{id}/renew` and
  `DELETE /vault-agent/sessions/{id}`. Renewing and ending a session also
  require the session to belong to the calling key's consumer, so two keys
  of one bundle cannot touch each other's sessions.
- **Issuing a key needs the same MFA step-up** as creating any other API key
  (`SensitiveAction::CreateApiKey`), since the key outlives the browser
  session that made it.
- **Turning the proxy off** closes the port and stops serving every session
  at once, cutting open tunnels; the sessions themselves stay live and are
  served again when it is turned back on.
- **A port already taken** (the previous process during a self-update
  handoff, for example) is reported on the settings page and bound again on
  each reconciliation, every 10 seconds, until it is free. Each settings
  apply advances a generation, and a bind installs its listener only if its
  generation is still the desired one when the bind returns: a retry that
  overlapped a newer disable or move closes what it bound, and an install
  that replaces a running listener stops it first.
- **Unauthenticated connections** have their own budget: 64 in the TLS
  handshake or head at once, 8 per source address, each for at most 10
  seconds. Authorized tunnels hold separate places (256), so silent clients
  cannot crowd them out; past the per-source or global budget a new
  connection is closed at once and counted. `temps vault run` keeps at most 8
  of its own connections in the handshake at once and queues the rest, so
  a burst of parallel requests only waits, up to the 32 tunnels a session's
  binding holds at once. A connection gives its place back at Temps' first
  reply, or one second after sending its head when the reply waits on DNS
  (a host with no rule), and a request still queued after 15 seconds gets a
  502, so a stalled listener never builds a growing queue. One closed anyway (several agents
  behind one address) is tried again up to four times, with jittered
  backoff from 100 ms, before the agent gets a 502: nothing has been sent
  before the handshake, so trying again is safe.
- **The command shown with a new key** does not contain the key, so copying
  it never puts the secret in shell history; the key is shown next to it
  once, to store as `TEMPS_API_KEY`.
- **Revocation** is enforced at three levels. Deactivating or deleting the key
  revokes its link, sessions and grants in the same transaction (triggers),
  whether through its vault's tab or the general API keys list. Moving the
  expiry earlier cuts the key's live sessions and grants to the new expiry,
  and an expiry already past ends them (an update cannot clear the expiry or
  set it more than 90 days after creation). Deleting a key also deletes its
  sessions and grants outright: until the access data model's copy
  (ADR-131) completes, their foreign keys to the consumer are not there to
  cascade, and a session cut from its link would fail the agent session
  check. The API keys endpoints, and revoking from the vault's tab, cut the
  key's ended sessions on the agent proxy directly (their routes and
  bindings, not through a reconciliation) before answering, within the same
  10-second deadline as an end. The cut counts as confirmed once every
  connection and tunnel those bindings had open is closed, not when they
  stop admitting new ones; a binding still closing is kept, so the next
  confirmation waits on it again. If the proxy cannot confirm the cut in time,
  the change still stands and the answer says so: revoking from the vault,
  deleting, deactivating or updating a key answers 503 (`change_saved`), and
  revoking again confirms; a rotation still answers 200, since its response
  is the only copy of the new secret, with the unconfirmed cut in `warning`.
  The sessions stop being served at the latest when their 30-second lease
  ends.
  The agent proxy applies every start, end and revoke made through the API
  before answering, and re-reads all live sessions every 10 seconds, so a
  change made elsewhere (the key expiring, the issuer losing the admin role)
  is enforced there. Snapshot leases last 30 seconds, which bounds the rest.
  A start or renewal answers 201 only once the proxy routes the new token;
  otherwise the answer is 503, so the CLI never starts a command, or moves
  to a replacement, on a session nothing serves. The unserved session is
  ended; an end that fails before it commits is retried, up to four
  attempts, and if it still has not committed the 503 says the end is
  pending and when the session expires (it stays live but unused, since no
  caller holds its token), and the audit entry is
  `*_VAULT_AGENT_SESSION_UNSERVED_END_PENDING` instead of
  `*_VAULT_AGENT_SESSION_UNSERVED`.
  An end cuts the session's route and binding directly rather than through a
  reconciliation, and answers 503 if it could not within 10 seconds: the end
  is committed either way, and ending it again confirms the cut.
- **Path logging** (`log_path`) is a field of the service's policy, so it
  applies to every prefix of that service, and changing it is a policy
  change: a new service version, recorded in the service's audit event with
  the new value. Policy prefixes have no wildcards, so "what a wildcard
  matched" is every segment after the longest matching prefix, and that is
  what stays `*`. The data plane's refusal reasons are free text, not codes,
  so a reason is kept with every path, URL, query, assignment and token-like
  word in it masked. The raw path is held in memory only until the event's
  rule is resolved, never stored or printed. Every request's rule is stored
  as its grant.
- **A sandbox on a worker node** has no access log rows yet (its credential
  proxy runs there and nothing ships its events to the control plane). The
  list response says so in a typed `coverage` field (`recorded: false` and
  the reason) when it is filtered to such a sandbox, and the console shows
  "Requests not recorded" instead of an empty log.
- **GitHub repository services** are refused for agents (409): they use the
  host's GitHub connection, which an agent outside Temps cannot use yet.
- **Console:** besides the "Agent vault access" key type on the API key page,
  a vault has an "Agent keys" tab that issues and revokes keys for its
  bundles, and the listener has its own page, Settings → Vault agent proxy.
  The general API keys pages offer an agent key neither deactivation nor
  reactivation, since either would revoke it for good or fail; they point to
  the vault's tab, where revoking asks for confirmation. A vault's link list
  leaves out agent keys' links, which can only end with their key. The issue
  form warns about a bundle holding a GitHub repository service.

## Open questions

- **Several vaults through one key.** One key per bundle keeps the scope a
  single column. If agents routinely need
  several vaults, is the better fix a bundle that spans vaults, or a key with
  several bundles?
- **Source networks and a request limit** per key: are they needed in the
  first version?
- Should retention be configurable per instance, as a column?
- Should the public proxy listener also run on worker nodes, closer to
  agents?

## Required verification before acceptance

- **Keys:**
  - a `tkv_` key is refused by every API route except starting, renewing
    and ending its own bundle's sessions, by the authentication layer's
    allowlist, including `/user/me`, `/platform/version` and the API key
    handlers;
  - it cannot start a session from another bundle, and of two keys on the
    same bundle neither can renew or end the other's sessions;
  - the prefix and scope must agree, and the database rejects `bundle_id`
    combined with another scope;
  - issuing one without an expiry, or with more than 90 days, is refused;
  - it is issued only by an admin.
- **Sessions:**
  - revoking the key, or deleting it from the API keys list, ends its live
    sessions and refuses renewal;
  - moving the key's expiry earlier shortens or ends its live sessions and
    their bindings; an update cannot clear the expiry or set it more than 90
    days ahead;
  - the bundle version is pinned.
- **CLI:** `temps vault run` works end to end against Temps, with a streamed
  model response:
  - the child process is never given the key or the session token, in its
    environment or arguments;
  - the session renews before expiry and ends when the command exits or is
    interrupted;
  - with an inherited lowercase `https_proxy` and `no_proxy=*`, the child's
    requests still go through the local proxy.
- **Public listener:** it refuses requests without a live session token, and
  sandbox placeholders.
- **Access log:**
  - rows are written for sandbox and agent requests;
  - no header, body, query string or secret material is stored: a path is
    fully masked unless its rule is marked `log_path`, and then keeps only
    that rule's literal segments, with tests for a rule that names a secret
    literally, short lower-case credentials, numeric secrets and
    credentials inside refusal reasons;
  - a refused request that no rule matched is attributed to its agent
    consumer through the binding's labels and counts toward the alarm;
  - a deleted key's events keep its name and the issuer recorded at issue
    (`COALESCE(created_by_user_id, user_id)`), unchanged by renames;
  - a full channel drops events with the metric and never blocks the proxy.
- **Alerts:** each one fires and resolves.
- **Clients and checks:** regenerate both OpenAPI clients, and run the Rust,
  web and CLI checks.

## References

- [ADR-013](./013-sandbox-egress-credential-proxy.md): sandbox egress
  credential proxy.
- [ADR-103](./103-general-access-vaults.md): general access vaults with
  explicit consumer links.
- [ADR-131](./131-access-data-model-consolidation.md): the consolidated
  access data model this builds on.
