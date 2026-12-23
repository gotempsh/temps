<!--
SPDX-FileCopyrightText: 2024-2026 Temps Contributors
SPDX-License-Identifier: MIT OR Apache-2.0
-->

# Public access for gated workloads: whole ports and single paths

**Status:** built and shipped in this PR. Kept as the design record: what
already existed, which shape was chosen over which alternative, and why.

**Decisions taken (2026-12-12):** sandbox previews only (§1); `allowed_cidrs`
keeps applying to public rules (§4); `503` + `Retry-After` for a non-running
sandbox, with real wake-on-request as a follow-up (§5); **and** `POST`/`DELETE`
for a single rule alongside `GET`/`PUT` (§3) — the lost-update race is closed by
doing the read-modify-write under a row lock in one transaction, so two
concurrent callers touching different ports cannot lose each other's rule.
**Goal:** let the owner of a gated workload expose *the whole application on a
port*, or *only named paths on a port*, to callers that carry no cookie and
cannot sign in. Everything else stays gated exactly as it is today.

A provider calling back is only one such caller. An OAuth callback, a public
read-only API, a health probe, a partner's script and a demo port are the same
problem: the caller holds no browser session, so a cookie wall is a wall it can
never pass.

---

## 1. What already exists (checked against `main` @ `153285700b`)

| Question | Answer in today's code |
|---|---|
| Can a path skip the preview wall? | **No.** `check_preview_auth` (`crates/temps-proxy/src/preview_auth.rs:960`) never looks at the path. Its `PreviewRequest` struct does not even carry one. |
| Is a sandbox port's public address stable? | **Yes.** `ws-<16 hex of public_id>-<port>.<preview_domain>` (`services/preview_urls.rs`, `parse_preview_host`). `public_id` is assigned once at creation and never changes, so restart, pause and resume keep the address. No fix needed. |
| Is there wake-on-request? | **For environments only.** `OnDemandManager` + `wake_sleeping_host_stage` wake a scale-to-zero *environment*. `ActivationKind` is `Environment | Function` — there is no sandbox variant, and nothing calls `POST /v1/sandboxes/{id}/resume` from the proxy. |
| Is there any precedent for path allow-listing? | **Yes, one.** External plugins declare `public_paths` in their manifest and `PluginProxy::is_public` (`crates/temps-external-plugins/src/proxy.rs:143`) prefix-matches them at a segment boundary. Same idea, different subject; I follow its matching rule. |
| What can be set today? | `PUT /v1/sandboxes/{id}/preview-access {access, allowed_cidrs}` (mode for the whole sandbox: `temps_login` \| `password` \| `public`), `PUT /v1/sandboxes/{id}/preview-password`, and `GET /v1/sandboxes/{id}/domain?port=N` for one port's address. |

So: the stable address exists, the gate exists, and nothing can carve an
exception out of it. That is the gap.

### Scope: which wall

Two different walls exist in Temps:

1. **Sandbox previews** — `sandboxes.preview_access`, enforced in
   `preview_auth.rs`. This is what an app *in preview* sits behind.
2. **Deployed environments** — `deployment_config.password_protection`,
   enforced in `request_filter/password_wall.rs`, on the app's own domain.

This covers **(1) sandbox previews**. "Expose the whole application" means
*the whole of one port's address*, which for a sandbox preview is the whole
application. The same rules on a deployed environment's password wall would be
a second enforcement site; the types and the matcher are deliberately reusable
for it, but nothing here touches it.

---

## 2. The model

One setting on the workload, a list of rules, one rule per port:

```jsonc
{
  "rules": [
    { "port": 3000, "paths": ["/api/hook", "/api/events/*"] },  // only these paths
    { "port": 8080 }                                            // the whole port
  ]
}
```

- **`paths` omitted (or `null`) → the whole port is public.** This is "expose
  the full application".
- **`paths` given → only those paths are public**, each either an exact path
  (`/api/hook`) or a trailing-wildcard prefix (`/api/events/*`). Every other
  path on that port stays behind the wall.
- **Empty list (`[]`) is refused**, not guessed: it reads equally as "nothing"
  and "everything". The error says to omit `paths` or drop the rule.
- **Default is an empty rule list**, so every existing sandbox behaves exactly
  as it does today.

### Why this shape and not a `public` list inside `preview-access`

`PUT /v1/sandboxes/{id}/preview-access` takes both of its members as
**required**, on purpose: "the call replaces the whole setting, so an omitted
allow-list can never be read as *clear it*"
(`handlers/preview_access.rs:35`). Adding a third required member breaks every
existing caller; adding an optional one breaks that invariant for the new
member only, which is worse than either. A sibling resource keeps both
properties, and matches how `preview-password` is already its own endpoint next
to `preview-access`.

---

## 3. API

### `GET /v1/sandboxes/{id}/public-access`

Reads the rules back, **and each rule's address**, so a caller needs one request
to learn where to point a caller instead of one per port via
`GET .../domain?port=N`.

```json
{
  "id": "sbx_deadbeef01234567",
  "preview_access": "password",
  "rules": [
    {
      "port": 3000,
      "paths": ["/api/hook", "/api/events/*"],
      "url": "https://ws-deadbeef01234567-3000.preview.example.com",
      "public_urls": [
        "https://ws-deadbeef01234567-3000.preview.example.com/api/hook",
        "https://ws-deadbeef01234567-3000.preview.example.com/api/events/*"
      ]
    },
    {
      "port": 8080,
      "url": "https://ws-deadbeef01234567-8080.preview.example.com",
      "public_urls": ["https://ws-deadbeef01234567-8080.preview.example.com/*"]
    }
  ]
}
```

### `PUT /v1/sandboxes/{id}/public-access` — replace the whole list

```http
PUT /v1/sandboxes/sbx_deadbeef01234567/public-access
Content-Type: application/json

{ "rules": [ { "port": 3000, "paths": ["/api/hook"] } ] }
```

Response: the same body as `GET`. `{"rules": []}` removes every rule and puts
the sandbox fully back behind its wall.

### `POST /v1/sandboxes/{id}/public-access` — set one port's rule

```http
POST /v1/sandboxes/sbx_deadbeef01234567/public-access
Content-Type: application/json

{ "port": 8080 }
```

Upserts the rule for that port, leaving every other port alone, so a caller can
open one port without reading the list first. Response is the same body as
`GET`.

### `DELETE /v1/sandboxes/{id}/public-access/{port}` — remove one port's rule

`200` with the same body as `GET`. `404` naming the port, and the ports that do
have rules, when that port had none.

Both read-modify-write the row **inside one transaction that locks it**
(`SELECT … FOR UPDATE`), so two callers opening two different ports at the same
time cannot lose each other's rule — the failure mode that makes
add-one/remove-one endpoints risky elsewhere.

### Validation (all 400, each naming the offending rule, index and value)

| Rule | Message |
|---|---|
| at most 20 rules, at most 20 paths each, path ≤ 256 chars | `public access has 21 rules; at most 20 are allowed` |
| one rule per port; port ≠ 0 | `rule 1: port 3000 appears in more than one rule` |
| port must be one the sandbox declared — **when it declared any** | `rule 0: port 9999 is not one this sandbox declared (3000, 8080)` |
| `paths` may not be `/` or `/*` | `… it would make every path on the port public; omit 'paths' instead` |
| `*` only as a trailing `/*` | `… '*' is only allowed as the last segment, written '/*'` |
| no `%`-escape, no `?`/`#`, no `.`/`..`, no `//`, no space or control char | each with its own reason |

**Judgement call worth naming:** `ports` on a sandbox is optional and often empty —
the code says so outright ("We don't know ports upfront, so we surface an empty
array by default", `handlers/sandboxes.rs:903`). Requiring a declared port would
make the feature unusable for most sandboxes. So: **if the sandbox declared
ports, a rule must name one of them; if it declared none, any port 1–65535 is
accepted.** A rule only ever affects the address of the port it names, so this
is not weaker — it just cannot catch a typo for sandboxes that never said what
they listen on.

### Permission and audit

Same as changing the sandbox: `sandbox_permission_guard(&auth,
Permission::SandboxesWrite, Permission::ProjectsWrite)` — byte-identical to
`update_preview_access`. Audited as `SANDBOX_PUBLIC_ACCESS_UPDATED` with the
previous and new rules, via the existing `write_audit` helper.

---

## 4. Enforcement in the proxy

`PreviewGate` (the per-sandbox decision, cached 30 s, built once per fill) gains
the compiled rules and the row's status. `check_preview_auth` grows one branch,
inserted **after** the IP allow-list and **before** the access mode:

```
1. no such sandbox / destroyed        → NotFound                 (unchanged)
2. IP allow-list refuses the client   → IpDenied                 (unchanged)
3. NEW: a rule admits (port, path)    → the sandbox is not running? AsleepRetry
                                        otherwise Allow
4. public / password / temps_login    → exactly as today         (unchanged)
```

Everything after step 3 is untouched, so a path with no rule behaves
bit-for-bit as it does now.

### Does `allowed_cidrs` still apply? **Yes, deliberately.**

The IP allow-list is checked first in every mode today and is documented as
such. A public rule says *"this path needs no credential"*; it does not say
*"this path may be reached from anywhere"*. Letting a rule silently widen an
allow-list the owner set deliberately would be the surprising reading, and an
owner who wants both can add the sender's ranges to the list. The opposite
reading is a one-line change plus its test, if it is ever wanted.

### Path matching

The pattern language is deliberately tiny — exact, or prefix at a segment
boundary — and the request path is normalised before it is matched:
percent-decoded **once**, `.` and `..` resolved, repeated slashes collapsed,
trailing slash removed.

| Request | Matched as | Against `/api/events/*` |
|---|---|---|
| `/api/events/1` | `/api/events/1` | public |
| `/api/events` | `/api/events` | public (the prefix itself) |
| `/api/events-evil` | `/api/events-evil` | **gated** — prefix only matches at `/` |
| `/api/events/../../admin` | `/admin` | **gated** |
| `/api/events/..%2f..%2fadmin` | `/admin` | **gated** |
| `/api/%65vents/1` | `/api/events/1` | public |
| `/api/events%zz` | *undecodable* | **gated** — an unreadable path is never public |

Decoding happens **once**, as a server's own router does. Decoding twice would
resolve `%252e%252e` to `..` where the app behind the proxy sees the literal
`%2e%2e`, and the two must agree on what path this is. The proxy forwards the
original path untouched, so the app always receives exactly what the client
sent.

### Normal proxy protections are unaffected

The decision lives inside `check_preview_auth`, which runs at
`request_filter` stage 5 of 20. The connection limiter, client-IP resolution,
request-id injection, header stripping, rate limits, body and timeout handling
all sit outside it and are not touched — a public path is a request that skips
*the auth decision*, nothing else. `Authorization` is still stripped before
forwarding, and the preview-login cookie is still never shown to the sandbox.

---

## 5. Sleeping and paused sandboxes

There is no wake-on-request for sandboxes (§1), so building one is a separate,
much larger piece of work: it needs an `ActivationKind::Sandbox`, a
`ContainerLifecycle`-style backend for sandbox providers, worker-node support,
and the wake-slot accounting the environment path already has.

For this PR, a request matching a public rule on a sandbox that is not
`running` gets a **fast `503` with `Retry-After: 5`** and a body saying the
sandbox is not running — never a `200` the app has not seen. Delivery systems
retry for hours or days, so a sender that honours `Retry-After` recovers by
itself once the owner resumes the sandbox.

Behaviour for non-public paths does not change (they still get the wall, and
then whatever the gateway answers).

**Recommendation:** ship the `503` now and do sandbox wake-on-request as its own
PR against `temps-workload-activator`, where it belongs and where environments
and functions already live. I will report it as outstanding, not quietly skip it.

---

## 6. Files this touches

| Area | Change |
|---|---|
| `crates/temps-workload/src/public_access.rs` | **new** — `SandboxPublicAccess`, `PublicPortRule`, validation, the compiled matcher, `normalize_request_path`. Mirrors `egress.rs`, which is the same kind of owner-declared, proxy-enforced policy. ~30 tests. |
| `crates/temps-migrations/src/migration/m2026…_sandbox_public_access.rs` | **new** — `sandboxes.public_access JSONB NOT NULL DEFAULT '{"rules":[]}'` + a `CHECK` keeping it an object with an array of rules. Additive, rollback-safe, mirrors `m20261024_000011_sandbox_egress_policy`. |
| `crates/temps-entities/src/sandboxes.rs` | the column, as `StoredPublicAccess` (same `FromJsonQueryResult` wrapper pattern as `StoredEgressPolicy`). |
| `crates/temps-sandbox/src/services/…` | `set_public_access` / read-back, `SandboxError` variants. |
| `crates/temps-sandbox/src/handlers/public_access.rs` | **new** — the two handlers, DTOs, audit record, OpenAPI registration. |
| `crates/temps-proxy/src/preview_auth.rs` | `PreviewGate` gains the compiled rules + status; `PreviewRequest` gains the path and port; one new branch and one new outcome. |
| `crates/temps-proxy/src/proxy/mod.rs` | pass the path/port in; answer the new outcome with `503` + `Retry-After`. |
| `apps/temps-cli/openapi.json`, `web/src/api/client/` | regenerated from a locally built server. |

### Tests

- matcher and validation: the table in §4 plus every rejection reason (unit);
- `check_preview_auth`: a gated path still redirects to the wall; a public path
  passes with no cookie; `/api/events-evil` does not; an encoded `..` does not;
  a whole-port rule does not leak to another port; a non-running sandbox gets
  `503`; the IP allow-list still refuses a public path;
- handlers: 401 with no token, 403 as a reader, 404 for someone else's sandbox,
  400 for each validation class, 200 + audit record for the owner, and the
  route + schemas present in the OpenAPI document;
- migration: SQL fragments (unit) and up/insert/down against a real Postgres;
- end-to-end against a locally started Temps — the three scenarios above.

---

## 7. Decisions taken

1. **Scope** — sandbox previews only (§1). A deployed environment's password
   wall is a second enforcement site and is not touched.
2. **`POST`/`DELETE` of a single rule** — shipped alongside `GET`/`PUT`, with
   the read-modify-write under a row lock so the lost-update race that usually
   argues against them cannot happen (§3).
3. **`allowed_cidrs`** — keeps applying to public rules (§4). A rule says the
   caller needs no credential, not that it may come from anywhere.
4. **Sleeping sandboxes** — a fast `503` with `Retry-After`, never a `200` the
   app has not seen (§5). Real wake-on-request for sandboxes is outstanding and
   belongs in `temps-workload-activator`, next to environments and functions.
