<!--
SPDX-FileCopyrightText: 2024-2026 Temps Contributors
SPDX-License-Identifier: MIT OR Apache-2.0
-->

# ADR-119: Multi-region edge ingress, and the test it has to pass against a CDN

**Status:** Proposed
**Date:** 2026-11-28
**Builds on:** [ADR-080](./080-control-plane-enrollment-hubs-and-ingress.md) (ingress is a node capability, D5–D8; numbered 048 until 2026-10-31), [ADR-058](./058-ingress-modes-and-a-shared-app-domain.md) D1 and D7 (an edge is a worker with ingress on and workloads off), [ADR-117](./117-ingress-provider-trait.md), [ADR-020](./020-multi-node-deployment-hardening.md) (every node accepts ingress for any domain), [ADR-017](./017-split-proxy-console-processes.md), [ADR-051](./051-public-ingress-surface.md)

## Context

The goal is caching ingress nodes in several countries (say US East, US West and Asia) in front of a control plane and workers in one region.

**The premise this ADR has to prove.** The only reason to build it is that it is measurably faster for visitors than putting a CDN's proxied DNS (free or pro tier, no private backbone add-on) in front of Temps. A design that cannot beat that should not be built, and this ADR says where it cannot.

### What the code does today

Each gap named in ADR-080 was checked against the code. Paths in ADR-080 that say `temps-agent` are now `temps-node-agent`.

| Gap | Today | Verified in |
|---|---|---|
| `temps-edge` sends everything it does not cache to one origin, the control plane | True. `upstream_peer` always returns the configured origin. | `crates/temps-edge/src/proxy.rs` |
| `temps-edge` registration fails with default settings | True. It registers its API listen address (`0.0.0.0:3200`), which the address check refuses, and sends no CSR, which a cluster requiring mTLS refuses. | `crates/temps-edge/src/server.rs`, `crates/temps-nodes/src/handlers/nodes.rs` |
| `role = "edge"` nodes are not excluded from scheduling | True. The scheduler filters on the `temps.sh/role` label (`builder`, `dedicated`) and never reads `nodes.role`. | `crates/temps-nodes/src/services/node_scheduler.rs` |
| `temps-edge` caches by file extension | Not in ADR-080, found here. Any path ending in `.json`, `.js`, `.map` and so on is stored and answered with `Cache-Control: public, max-age=31536000, immutable`, whatever the app said. An API route named `/api/config.json` is frozen for a year. | `crates/temps-edge/src/proxy.rs` `is_cacheable_static_asset` |
| Worker ingress serves only plain upstream routes | True. Redirects, sleeping environments, path routes, project security settings and non-upstream backends (static sites) stay on the control plane. | `crates/temps-routes/src/route_table/mod.rs` `worker_servable` |
| A cluster-wide policy withholds every route from every worker | True, and the list has grown: global rate limiting, global security headers, any IP access rule, any project IP access rule, any project rate limit, any enabled project edge rule, or a custom request-policy provider. One project's rate limit takes every other project off every worker. | `crates/temps-routes/src/route_sync.rs` `worker_route_policy` |
| Routes lapse 300 s after the last sync | True. | `crates/temps-node-agent/src/route_store.rs` |
| Worker ingress dials the owning worker directly | **Already done.** The snapshot carries each route's backends as `<worker data address>:<published port>`, reached over the mesh. | `crates/temps-routes/src/route_sync.rs` `RouteEntryDto` |
| No caching on worker ingress | True. | `crates/temps-node-agent/src/internal_proxy.rs` |
| Worker ingress closes every connection after one response, and speaks HTTP/1.1 only | Not in ADR-080, found here. The listener sets `keep_alive(false)` and offers no ALPN protocol. A page with 30 assets costs 30 TCP and TLS handshakes. No cache can make that competitive. | `crates/temps-node-agent/src/public_ingress.rs` |
| Control-plane proxy has no `off` mode | True. | `crates/temps-proxy` |

Two things follow.

1. **The ingress node already exists.** ADR-080's alternatives table rejects "extend `temps-edge` as the ingress" (single origin, no backends, no policy enforcement, broken registration), and ADR-058 D1 says an edge is not a node kind. The worker agent's public ingress already has the hard parts: authenticated snapshots, per-host backends on the owning worker, certificates encrypted to the node, the HTTP-01 relay, the sign-in gate, Shield, tunnels, console-managed listeners and a reachability check.
2. **What it lacks is what makes an edge fast**: a cache, connection reuse towards the visitor, staying up without the control plane, and routes that are not withheld by somebody else's policy.

## Decision

### D1. One node type: an edge is a worker with ingress on and workloads off

- A **dedicated edge** is a worker joined with the label `temps.sh/role=edge` and ingress on. The scheduler never places a replica, a compose stack, a build or a plugin build on it. Enrollment is the normal join (CSR, mesh, ingress key) with two additions: `temps join --labels temps.sh/role=edge,region=<name> --ingress fixed` so the node opens its public listeners, and an administrator turning public ingress on for that node (node page, or `PUT /internal/nodes/{id}/public-ingress/settings`). Until the second step the node listens but is sent no routes.
- An edge serves the hostnames that have **their own certificate**. The key of a wildcard certificate is not sent to a worker today (wildcard hosts stay on the control plane, ADR-080), so an app's address under the platform's wildcard domain is routed on an edge but has no certificate there; the node reports those routes as unavailable over HTTPS. Traffic for an edge therefore uses a custom domain.
- A node registered by the old `temps edge` command (`nodes.role = "edge"`) is excluded from scheduling the same way.
- `temps-edge` gets no new features. Its cache is replaced by D3 on the ingress node; the crate and the `temps edge` command are removed once D3 has shipped in a release. Until then the command keeps working as it does today.
- A node's **region** is the label `region` (free text, for example `us-east`), which the console shows. Temps does not route by it (see D6).

### D2. Connections

**Towards the visitor.** The ingress listener keeps connections alive and offers HTTP/2 over TLS (ALPN `h2`, `http/1.1`).

- A connection that has not sent one complete request head within 10 s is closed, as before. After that, a connection with no new request for 75 s is closed: at once when idle on HTTP/1.1, and after the responses in flight on HTTP/2 (a graceful shutdown, so a long download or stream is never cut).
- An HTTP/2 connection is pinged every 20 s and closed when a ping goes unanswered for 10 s. At most 128 concurrent streams per connection, and 128 KiB of response buffered per stream for a slow reader.
- The plain HTTP listener (redirects, ACME, the reachability probe) stays HTTP/1.1.
- TLS records are at most 4 KiB. A visitor cannot read a record until all of it has arrived, and a new connection carries about 14 KB in its first round trip, so a full-size 16 KB record never fits and the first byte of any larger response waited a second round trip. The benchmark measured exactly that round trip before this was set. It costs 22 bytes of framing per record, about half a percent.
- Accepted connections send small writes at once (`TCP_NODELAY`). The listener never set it; with one response per connection it rarely mattered, with kept-alive and HTTP/2 connections every held write is tens of milliseconds.
- The per-listener connection cap stays (a bound, not a queue: a connection over the cap is dropped). It is raised from 1,024 to 4,096 because a kept-alive connection holds its slot while idle. Worst case about 50 KiB each with TLS, 200 MiB, on a 2 GB edge that runs no workloads.
- An HTTP/2 request names its host in `:authority`; the listener sets `Host` from it before routing. A request whose host differs from the connection's TLS server name still gets `421`, which is the correct answer to HTTP/2 connection reuse across hosts.

**Towards the worker.** Backends are dialled directly at `<worker data address>:<published port>` over the mesh, never through the control plane (already true). The upstream is plain HTTP inside WireGuard, so a cold connection costs one round trip, not the three of TCP plus TLS 1.2 or the two of TCP plus TLS 1.3 that a CDN pays to a public origin.

- The ingress keeps upstream connections in a pool, idle for up to 90 s.
- **Not built: pre-dialled connections.** A pool is only warm if a request used it recently, and many app servers close an idle connection after 5 s. Keeping one spare connection per backend dialled in advance would make the first request after a quiet period as fast as the hundredth. It needs the forwarder moved off the current HTTP client onto one that accepts pre-dialled sockets. The benchmark measures both a kept-alive and a new upstream connection so the value of this is known before it is built.
- **Not set by Temps: `net.ipv4.tcp_slow_start_after_idle`.** Linux shrinks an idle connection's congestion window, so a kept-alive connection to a worker saves its handshake but still ramps up on a large response. An edge whose operator sets it to `0` keeps the window; the benchmark's `--no-idle-reset` shows what that is worth. It is host configuration, so the operator's to set.
- **Not built: one multiplexed connection per worker.** An HTTP/2 link from each edge to each worker's agent, with the agent forwarding locally, would be warm regardless of the app. It adds a listener on every worker and a second hop in the agent. Deferred until the benchmark shows the pre-dialled pool is not enough.

### D3. The cache

A shared cache inside the ingress node, engine-neutral (`crates/temps-node-agent/src/edge_cache/`) so it moves with the listener when the engine changes (D7).

**What is stored.** Only what the app declares cacheable for a shared cache, by RFC 9111:

- `GET`, status `200`, no `Set-Cookie`, no `Vary` other than `Accept-Encoding`;
- `Cache-Control` with `s-maxage`, or `max-age` together with `public`; never `private`, `no-store` or `no-cache`;
- a request with `Authorization`, `Range` or `Upgrade`, or a sign-in gate in front of the host, is never served from or stored in the cache;
- bodies up to 8 MiB. Larger responses are streamed through uncached.

There is no rule based on the file extension or the path. An app that sends no cache headers is not cached. This is deliberately stricter than `temps-edge`.

**Key.** `(scheme, host, deployment id, path and query, encoding class)`. The scheme is the listener's: the app is told it (`X-Forwarded-Proto`) and may answer differently for each, with an absolute link or a redirect, so what it said to the plain listener is never served by the TLS one. Pre-warming fills the `https` copies; the plain listener fills on demand. The encoding class is which of `gzip` and `br` the request accepts (four classes). Every request of a class is sent to the app with the same `Accept-Encoding`, so the stored copy fits every request that finds it, and a compressed copy is never served to a client that did not ask for that encoding.

**When it is on.** The control plane turns the cache on in the snapshot (`edge_cache`) for a node that has the edge role and takes direct traffic. A worker that also takes ingress, a tunnel origin (its provider caches already) and the private listener do not cache. An agent that predates the field ignores it.

**Purge is the deployment id in the key.** When a deployment goes live the snapshot gives the host a new deployment id, and every lookup from then on uses the new key. Nothing is scanned or deleted: what the old deployment stored can no longer be reached and ages out. It is exact (only that host), instant (the snapshot swap), and a rollback finds the old entries still warm. HTML with `s-maxage` is covered the same way, which is what makes caching HTML safe across deployments.

**Freshness.** `s-maxage`, else `max-age`, measured on the response's age: the `Age` it arrived with plus the time since the app was asked for it (RFC 9111 §4.2.3: the time the app took to answer and the time the body took both count), which is also the `Age` a hit carries, so a cache further down never takes it for younger than it is. Of a directive said twice the first counts (RFC 9111 §4.2.1), so a second `max-age` never extends the first, and a lifetime is decimal digits only: `s-maxage=+60` is no lifetime. Both stale windows start when the response goes stale (RFC 5861), not one after the other:

- `stale-while-revalidate=N` (RFC 5861): the stale copy is served and one background fetch refreshes it. A refresh that cannot be queued (bounded queue full) is dropped and counted; the next request tries again.
- `stale-if-error=N`: served when the route has no live backend, the backend cannot be reached, or it answers 500, 502, 503 or 504 (the statuses of RFC 5861). Without the directive the default is 24 h for a response whose lifetime comes from `public, max-age`, unless it said `must-revalidate` or `proxy-revalidate`. A response whose lifetime comes from `s-maxage` gets no default: `s-maxage` carries the meaning of `proxy-revalidate` (RFC 9111 §5.2.2.10), so it is served stale only as far as the app asks for by name. An app that wants its `s-maxage` responses to survive its own outage says `stale-if-error`. The copy is looked up again once the backend has failed: one that expired while the visitor waited, or that the app withdrew meanwhile, does not answer.

**A copy the app withdrew.** When the app answers a refresh, or a request that found only a copy good for a failing backend, with something this cache may not keep (`private` now, another status, too large), the stored copy is removed: it is not served for the rest of its stale window, and not brought back by a later failure. A body that turns out too large only while it streams removes it then. A `304` leaves it, and so does a backend that fails (500, 502, 503, 504, no answer, or a body that breaks midway). A refresh stores its answer only in place of the entry it refreshed: when a request has removed or replaced that entry in the meantime, the request had the later word and what the refresh fetched is dropped. Of two answers to requests for one address, the one that arrived later is kept, whichever body ends last.

**A forced reload.** A request that says `Cache-Control: no-cache` (what a browser sends on a forced reload) is the visitor asking for the app's answer: no stored copy answers it, fresh or stale, and what the app says replaces the copy for everyone. Other request directives are not acted on. This gives a visitor nothing they did not have: a new query string reaches the app as well.

**An unreachable backend.** A backend behind a broken link drops packets instead of refusing them, so what bounds the visitor's wait is the connect timeout. Listeners that take visitors' traffic give a backend 5 s to accept a connection, as the control plane's proxy does (calls between containers keep 30 s). With a stored copy, the first backend that cannot answer is enough: the copy is served without trying the other replicas, and the next request asks a backend again. When the copy can no longer answer by then, the other replicas are tried as they are for a request with no copy. Without one, up to three replicas are tried before the 502 or 504. One case is not bounded this way: a request already sent on a connection that was open when the link broke waits for the 60 s read timeout, because nothing tells a silent peer from a slow app. Bounding it means a limit on unacknowledged data on upstream sockets (`TCP_USER_TIMEOUT`), which is not built.

A stored response is served with `Age`, answers `If-None-Match` with `304`, and carries `x-temps-cache: HIT`, `STALE`, `STALE-ERROR` or `MISS`.

**Bounds.**

| Tier | Default | Notes |
|---|---|---|
| Memory | 64 MiB of bodies, weighed by size, least recently used evicted | Fits the 1 vCPU / 2 GB target next to the agent |
| Disk | **Not built.** Planned: 2 GiB under the agent's data directory, an in-memory index, writes through a bounded queue | Without it a restarted edge starts cold, and pre-warms again (below) |
| Refresh queue | 256 entries, `try_send`, drops counted | Four refreshes in flight. A queued refresh holds no body: one whose entry was evicted while it waited is skipped |
| Pre-warm | 64 hosts per pass, the rest on the next pass; four fetches in flight | A pass runs on a snapshot that changes a host's deployment, and every 60 s to retry |
| Object | 8 MiB | Larger responses are streamed through and counted |
| Copies in flight | 32 MiB across all connections | A response is copied while its client receives it, outside the memory tier until it ends. The budget is charged for what a copy allocates (its buffer doubles as a body of unknown length arrives), not for what has arrived. One that does not fit is passed on uncopied and counted; a later request fills the cache |
| Bodies still being sent | 32 MiB across all connections | A hit hands its client the stored body itself, so an entry evicted, replaced or removed while a slow client still reads it stays in memory until that response ends. While such bodies hold this much, nothing new is stored (counted); what is stored keeps being served |

Lookups are lock-free reads of a concurrent map. Counters (hits, misses, stale served, stored, not cacheable, copies skipped, stores skipped, dropped refreshes, pre-warmed) are atomics. They reach the console in the node's heartbeat (`capacity.edge_cache`), like every other agent-derived figure, so there is no new table and no new endpoint.

**Deploy-time pre-warm.** This is the lever a CDN cannot match: it fills each point of presence on demand and evicts what is rarely requested, and a deployment changes every content-hashed file name at once, so after each deploy every point of presence is cold for every asset.

- Temps already records each deployment's immutable assets (`static_asset_cache`: URL path, content hash, size), extracted from the image by the persist-static-assets job.
- When a snapshot gives a host a deployment id the node has not warmed, the node asks the control plane for that deployment's paths (`GET /internal/nodes/{id}/ingress/prewarm/{deployment_id}`, node token) and fetches each from the backend it already routes to, four at a time, as a browser would ask (`gzip, br`). The app's own headers still decide whether each is stored.
- The manifest is bounded: at most 1,000 paths and 64 MiB (the size of the memory tier), no asset over 8 MiB, smallest first, source maps left out. It says when it was truncated. The node applies the same limits to whatever it receives.
- The control plane answers only an edge node that takes direct traffic, and only for a deployment that is an environment's current one. The snapshot and that answer are read at different moments, so a node told that a deployment is not live asks again on its next passes, five in all, before it leaves the deployment to fill on demand. Assets the cache had no room for (slow clients holding the budget for bodies still being sent) are fetched again the same way, and only those.
- **The gap this leaves.** The node learns of a deployment when the route flips, so a visitor in the first seconds can still miss. Announcing the deployment to edges before the flip, and flipping when they report warm (with a deadline), closes it and is the next step.
- Deployments with no recorded assets (frameworks the persist job does not know) are not pre-warmed and fill on demand.

**What is not cached at the edge yet.** Static-site deployments are served by the control plane from its file store and never reach a worker ingress (`worker_servable`). They are the best case for an edge and need the route snapshot to carry a static backend (D7).

### D4. Staying up without the control plane (fail-static)

ADR-080 D7, implemented as a lease the control plane sets for each node:

- The snapshot carries `lease_secs`. The node keeps serving its last snapshot, routes and certificates, for that long after its last successful sync. The control plane sends the node's own lease, `nodes.public_ingress_lease_secs`, or 7 days when it has none (`NULL`, which every node has until an operator sets one, edges included).
- An explicit refusal (401, 403, 404: the node was removed or its ingress turned off) still clears everything at once, as today.
- A node that predates the field keeps 300 s; a new node talking to an old control plane gets no field and keeps 300 s. Neither side can lengthen the other's exposure by being upgraded first.
- The lease is on disk with the snapshot, so a restart during an outage keeps serving.
- Cached responses are served stale during an outage of the backend as far as D3's `stale-if-error` rules allow.
- Certificates work until they expire; renewal needs the control plane.

**The lease is a per-node setting.** It is set on the worker's page (presets of 5 minutes, 1 day, 7 days and 30 days) or with `PUT /internal/nodes/{node_id}/public-ingress/lease` (`settings:write`, audited as `NODE_PUBLIC_INGRESS_LEASE_CHANGED` with the lease it replaced); `null` goes back to the default. It is per node rather than per cluster so that an edge in a less trusted location can stop sooner than one in the operator's own rack. The API refuses, with a 400 that names the bounds, anything the agent would not apply unchanged: less than 300 s (shorter would drop routes between two ordinary syncs) or more than 30 days. A database constraint holds the same range. There is no unbounded lease: certificates cannot renew without the control plane, so serving forever is not on offer. The node gets a new lease with its next snapshot, at once if it is connected; a node that is cut off keeps the lease it was last granted, which is the trade-off the setting makes visible: a node removed while it is unreachable keeps serving until its lease ends or it reconnects and is refused.

**A node that is serving a stale snapshot says so.** Once its last snapshot is older than one sync interval (`ROUTE_SYNC_INTERVAL_SECS`, a full round of the route client with every request just inside its timeout), the agent's ingress health reads `serving last snapshot from <time>; control plane unreachable`, with the time the lease ends. It reaches the console with the next heartbeat that gets through. When none does, the console says the same from the control plane's side: the node's last heartbeat, and when its lease ends counted from it. The node page shows that line instead of the healthy listener state.

### D5. Policies travel with the route

Today one policy anywhere holds every route on the control plane. The rule becomes: **a route is held back only by a policy that applies to it and that the ingress cannot enforce.**

Built here:

- Project IP access rules, project rate limits and project edge rules hold back **that project's routes only**, on public routes, private addresses and tailnet Serve entries alike. The snapshot reports each reason once. A route that names no project is held back while any project has such a policy, since it cannot be told apart.

Still cluster-wide (each needs an enforcement on the ingress before it can be lifted; until then the reason is shown in the console as today):

| Policy | What the ingress needs |
|---|---|
| Global security headers | The header set in the snapshot, added to responses |
| Global IP access rules | The rule list in the snapshot, matched on the visitor address the listener resolved |
| Global rate limiting | A per-node limiter; the semantics with several ingress nodes are ADR-080's open question 3 |
| Custom request-policy provider | A provider-side decision; stays on the control plane |

### D6. DNS and geo-routing

Temps does not run authoritative DNS and has no anycast address, so it cannot steer a visitor to the nearest edge by itself.

| Setup | Who steers | What Temps does |
|---|---|---|
| One A/AAAA record per edge (round robin) | Nobody: a visitor in Asia gets the US edge one time in three | Lists every edge's public address in the console; with a DNS provider configured, keeps the record set to healthy edges (ADR-058 D4, not built) |
| GeoDNS or latency-based records at a DNS provider that has them | The provider | Shows each edge's `region` and address so the operator can create the records; health checks are the provider's |
| A global load balancer or an anycast address the operator buys | The provider | Nothing; edges sit behind it in `direct` or `behind_proxy` mode |

**GeoDNS is required for the premise.** Without it, most visitors do not reach their nearest edge and every number in the benchmark is void. Writing geo records through the DNS provider API is the natural follow-up; it is provider-specific, and only some of the providers Temps supports have geo records.

Certificates: an edge gets the exact-host certificates of the routes it serves, encrypted to its own key (as today). Wildcard keys are not distributed (ADR-080 D8).

### D7. The engine, and feature parity (ADR-080 D6)

ADR-080 D6 replaces the agent's listener with the control-plane proxy's Pingora engine, fed by the snapshot, for full parity (redirects, static sites, wake on request, path routes, project security settings, attack mode, rate limits).

**Not done in this change, and not required for the premise.** The proxy engine (`crates/temps-proxy`, about 90,000 lines) takes some thirty dependencies, most of them backed by Postgres (settings, IP access, proxy logs, static asset lookup, sessions). Running it on a node with no database means giving each of them a snapshot-fed implementation. That is its own project, to be planned as its own ADR.

Speed does not depend on it. With D2 and D3 the existing listener has what the benchmark measures. What D6 buys is which routes an edge can serve at all, and that list is short enough to work through one policy at a time in the snapshot (D5) while the engine question is settled.

The cache (D3) is written against neither engine so it survives the move.

### D8. Control-plane proxy `off` (ADR-080 D5)

**Not built.** It only makes sense once D5 and D7 let ingress nodes serve every route; before that, turning the control-plane proxy off drops the routes it still holds. The guardrail ADR-080 asks for (refuse to enable a feature the ingress cannot serve) needs the same per-policy work.

## The benchmark, and the kill criterion

`tools/edge-bench/` holds the harness and its instructions.

### Method

Three paths to the same origin, each through delay links that add a fixed one-way latency per direction:

- **(a) Temps edge**: client → edge (near) → origin (far). The edge is the real ingress listener and cache from this change, pre-warmed, with its upstream pool.
- **(b) CDN-like proxy**: client → proxy (near) → origin (far). Fills on demand, starts cold, keeps what it fetched. Measured twice: opening a new TCP and TLS 1.3 connection to the origin for each miss, and reusing origin connections.
- **(c) Direct**: client → origin (far).

Four request types, TTFB and total time, p50 and p95:

1. first-visit static asset (a content-hashed file nobody has requested since the deploy),
2. repeat static asset,
3. dynamic request (uncacheable, with a fixed server think time),
4. TLS handshake on a new connection.

The delay links are in-process and need no privileges, so the harness runs anywhere; the README gives the equivalent `tc netem` setup for Linux, which also models loss and jitter. They model round-trip time, the TCP handshake and slow start (ten segments, doubling each round trip, reset when a connection has been idle), because a first visit is decided by round trips and by how much fits in the first of them. Every measurement checks the cache header of the response it timed, so a "pre-warmed" request that was a miss fails the run.

### What the simulation cannot show

- **Distance to the visitor.** A CDN has hundreds of points of presence; three Temps edges do not. The harness takes the client-to-edge and client-to-CDN latencies as separate inputs so this can be modelled, and the default gives the CDN the shorter one. The honest comparison is the real run below.
- **A busy site.** A CDN with a cold cache and a cold origin connection is a CDN at its worst. For a site with steady traffic in a region its cache is warm and its origin connections are reused. Both are measured, as separate columns; which one a given site gets is for the real run.
- **Loss, congestion, the CDN's own backbone, HTTP/3, 0-RTT.**

### The real run

From machines in at least three countries (the regions the edges are in, plus one far from all of them), against the same app reached three ways: through a Temps edge (GeoDNS name), through the CDN's proxied record, and directly. `tools/edge-bench/real/measure.sh` records `curl` timings for the same four request types, including a first visit after a fresh deploy. The README has the procedure.

### Kill criterion

The edge is worth shipping only if **all** of these hold in the real run, at p50 and p95, from every region that has an edge:

1. **First visit after a deploy:** TTFB at least 30 % lower than through the CDN.
2. **Dynamic request to an app with little traffic** (first request after 60 s idle): TTFB at least 15 % lower than through the CDN.
3. **Repeat static asset and TLS handshake:** no more than 20 ms slower than through the CDN.

If 3 fails only for visitors far from every edge, the result is "use the edge where you have one and the CDN elsewhere", which is the CDN in front of Temps. If 1 or 2 fails, stop: the CDN is the answer and this work is not shipped beyond the fixes that stand on their own (connection reuse, fail-static, per-project policies, the scheduler exclusion).

### Simulation results

Run with `tools/edge-bench/run.sh --iterations 20` (150 KiB asset, 20 ms of app think time, slow start on, connections idle between samples, the targets sampled in turn with a different one first each round). Milliseconds, `TTFB p50 / p95 · total p50 / p95`; the handshake row is `p50 / p95`.

**`us-east`.** Round trips: client↔edge 20 ms, client↔CDN 10 ms, edge or CDN↔origin 90 ms, client↔origin 100 ms.

| Request | Temps edge (pre-warmed) | Temps edge (no pre-warm) | CDN, new origin connection | CDN, origin connection reused | Direct to origin |
|---|---|---|---|---|---|
| TLS handshake, new connection | 43 / 44 | n/a | 23 / 24 | 23 / 24 | 203 / 204 |
| Static asset, first visit after a deploy | 67 / 75 · 126 / 135 | 157 / 166 · 428 / 436 | 401 / 410 · 581 / 591 | 217 / 221 · 398 / 403 | 406 / 414 · 606 / 615 |
| Static asset, already at the edge or CDN | 65 / 68 · 125 / 127 | n/a | 35 / 42 · 64 / 66 | 34 / 39 · 65 / 69 | 404 / 407 · 604 / 607 |
| Dynamic request, new connection | 175 / 177 · 175 / 177 | n/a | 326 / 329 · 326 / 329 | 145 / 146 · 145 / 146 | 323 / 325 · 323 / 325 |
| Dynamic request, connection already open | 134 / 140 · 134 / 140 | n/a | 306 / 313 · 306 / 313 | 124 / 129 · 124 / 129 | 122 / 123 · 122 / 123 |

**`us-west`.** Round trips: client↔edge 25 ms, client↔CDN 10 ms, edge or CDN↔origin 150 ms, client↔origin 160 ms.

| Request | Temps edge (pre-warmed) | Temps edge (no pre-warm) | CDN, new origin connection | CDN, origin connection reused | Direct to origin |
|---|---|---|---|---|---|
| TLS handshake, new connection | 53 / 56 | n/a | 22 / 27 | 23 / 24 | 323 / 327 |
| Static asset, first visit after a deploy | 80 / 96 · 155 / 170 | 232 / 243 · 683 / 696 | 645 / 654 · 943 / 956 | 338 / 347 · 639 / 648 | 646 / 654 · 966 / 973 |
| Static asset, already at the edge or CDN | 82 / 96 · 156 / 170 | n/a | 35 / 38 · 65 / 68 | 36 / 40 · 67 / 74 | 646 / 649 · 966 / 967 |
| Dynamic request, new connection | 250 / 257 · 250 / 257 | n/a | 510 / 517 · 510 / 517 | 207 / 216 · 207 / 216 | 505 / 509 · 505 / 509 |
| Dynamic request, connection already open | 198 / 203 · 198 / 203 | n/a | 486 / 493 · 486 / 493 | 183 / 185 · 183 / 185 | 182 / 185 · 182 / 185 |

**`asia`.** Round trips: client↔edge 40 ms, client↔CDN 15 ms, edge or CDN↔origin 220 ms, client↔origin 240 ms.

| Request | Temps edge (pre-warmed) | Temps edge (no pre-warm) | CDN, new origin connection | CDN, origin connection reused | Direct to origin |
|---|---|---|---|---|---|
| TLS handshake, new connection | 83 / 85 | n/a | 32 / 34 | 33 / 35 | 483 / 485 |
| Static asset, first visit after a deploy | 125 / 132 · 245 / 252 | 348 / 358 · 1008 / 1018 | 936 / 947 · 1375 / 1384 | 492 / 496 · 933 / 935 | 966 / 971 · 1447 / 1452 |
| Static asset, already at the edge or CDN | 123 / 129 · 243 / 248 | n/a | 47 / 52 · 92 / 96 | 47 / 48 · 92 / 93 | 964 / 966 · 1443 / 1445 |
| Dynamic request, new connection | 367 / 376 · 367 / 376 | n/a | 735 / 749 · 735 / 749 | 291 / 308 · 291 / 308 | 747 / 755 · 747 / 755 |
| Dynamic request, connection already open | 284 / 296 · 284 / 296 | n/a | 703 / 714 · 703 / 714 | 258 / 263 · 258 / 263 | 263 / 281 · 263 / 281 |

**`same-distance`.** Round trips: client↔edge 10 ms, client↔CDN 10 ms, edge or CDN↔origin 90 ms, client↔origin 100 ms.

| Request | Temps edge (pre-warmed) | Temps edge (no pre-warm) | CDN, new origin connection | CDN, origin connection reused | Direct to origin |
|---|---|---|---|---|---|
| TLS handshake, new connection | 23 / 27 | n/a | 23 / 25 | 23 / 27 | 203 / 205 |
| Static asset, first visit after a deploy | 36 / 38 · 65 / 67 | 128 / 135 · 399 / 405 | 402 / 414 · 583 / 594 | 217 / 221 · 398 / 402 | 405 / 414 · 605 / 614 |
| Static asset, already at the edge or CDN | 34 / 35 · 63 / 65 | n/a | 33 / 37 · 63 / 65 | 33 / 36 · 63 / 66 | 403 / 405 · 603 / 605 |
| Dynamic request, new connection | 145 / 155 · 145 / 155 | n/a | 327 / 330 · 327 / 330 | 145 / 146 · 145 / 146 | 323 / 328 · 323 / 328 |
| Dynamic request, connection already open | 124 / 131 · 124 / 131 | n/a | 307 / 320 · 307 / 320 | 124 / 130 · 124 / 130 | 122 / 124 · 122 / 124 |

Against the criterion, on the simulation (ranges cover p50 and p95):

| Condition | CDN nearer than the edge (`us-east`, `us-west`, `asia`) | Same distance |
|---|---|---|
| 1. First visit after a deploy, TTFB at least 30 % lower | **Pass**: 66 to 88 % lower | **Pass**: 83 to 91 % lower |
| 2. Dynamic request, TTFB at least 15 % lower, the CDN's origin connection cold | **Pass**: 46 to 51 % lower | **Pass**: 53 to 56 % lower |
| 2, the CDN's origin connection reused | **Fail**: the edge is 19 to 26 % slower | **Fail**: level (0 to 6 % slower) |
| 3. Repeat static asset and handshake no more than 20 ms slower | **Fail**: the handshake 21 to 51 ms slower, a repeat asset 26 to 81 ms | **Pass**: level |

What this says, plainly:

- **The edge beats a CDN on the first visit after a deploy, everywhere, by a wide margin.** Pre-warming is the reason: the CDN has to fetch what the edge already holds. Without pre-warming the edge still wins (157 against 217 to 401 ms in `us-east`), on its kept-alive connection to the app.
- **The edge beats a CDN on a dynamic request only while the CDN has no open connection to the origin.** Once the CDN reuses one, the two paths cost the same round trips and the nearer one wins.
- **The edge does not beat a CDN on a repeat asset or a handshake, and cannot.** Those are two and three round trips to whichever is nearer. The edge is level in a city where it is as near as the CDN's point of presence and slower everywhere else, by two to three times the difference in round-trip time. More edges are the only fix.
- **A request on a connection the visitor already has open gains nothing from an edge** over going straight to the origin (124 against 122 ms at the same distance): the edge is a detour unless it answers from its cache.

So condition 3 fails in the simulation wherever the CDN is nearer, which with a handful of edges is most visitors. By the rule below that is "the edge where you have one, the CDN elsewhere". The real run has to settle two inputs the simulation only assumes: how much nearer the CDN's point of presence really is from each region, and whether its origin connection is still open after a minute.

The benchmark also found two faults in the listener, both fixed in D2: full-size TLS records cost every large response one round trip to its first byte, and the listener never set `TCP_NODELAY`.

### Cluster test on microVMs

The simulation runs one agent's listener in a process. This test runs the whole product with real packets: the binary of this change on a disposable cluster of Firecracker microVMs on one Linux host. A control plane with its database, one worker, two edges joined with `temps.sh/role=edge` (`region=us-east` and `region=asia`), and for each region a client and a CDN stand-in (an nginx caching proxy in front of the control plane's proxy, with HTTP/2, 4 KiB TLS records and TLS 1.3 to the origin). `tc netem` set the round-trip time of each pair of machines, checked with ping: 20 ms client to edge, 10 ms client to CDN, 90 ms edge or CDN to origin and 100 ms client to origin in the first region; 40, 15, 220 and 240 ms in the second. The app is a Next.js 15 application (App Router) that Temps built from uploaded source with its Next.js preset, three replicas, reached through three custom domains.

**What worked.**

- The join, the label and the scheduler: with one worker and two edges, three replicas with anti-affinity were refused with a message naming both edges; with anti-affinity off all three ran on the worker. No container ever ran on an edge.
- The snapshot an edge stored carried the seven-day lease and the cache flag. A new deployment was pre-warmed on each edge about 0.3 s after its route arrived: every one of its 16 assets was a `HIT` on its first request, over HTTP/2, byte-identical to the origin's, and a client that loaded the page the moment the deployment went live got all six scripts it references as `HIT`.
- `If-None-Match` answered 304; three requests shared one connection over HTTP/2 and over HTTP/1.1; the plain listener refused HTTP/2.
- A `private, no-store` response was never stored, a request with `Authorization` was never answered from the cache, an `s-maxage=3` response went MISS, HIT, MISS, and one with `stale-while-revalidate` went HIT, STALE, then HIT with the refreshed body.
- With the control plane cut off from one edge for seven minutes, two more than the old lease, that edge served 15 of 15 dynamic requests, including after its agent was restarted two minutes in. The other edge was unaffected, and the first one synchronised again when the link came back.
- With the app's node cut off from an edge, stored assets stayed a `HIT` and an expired response was served `STALE-ERROR`. That response was a bare `s-maxage=3`, served under the 24 h default this test ran with. Review of the change has since taken that default away from `s-maxage` responses (D3): the same response now needs `stale-if-error` from the app to be served stale, and without it the visitor gets the gateway error. That rule was not rerun on the cluster; unit tests cover it.
- The cache counters reach the control plane in each edge's heartbeat, which is what the console shows.

**What it found.**

1. *Fixed here.* An ingress node gave a backend 30 s to accept a connection, for each replica tried. Behind a link that drops packets a stale copy took more than 40 s to arrive. It is now 5 s (D3).
2. *Not fixed.* A request sent on a connection that was already open when the link broke waited 40 s for its 502 (D3, "An unreachable backend").
3. *This document was wrong.* Joining with the label is not the whole enrollment: the node needs `--ingress fixed` and an administrator has to turn its public ingress on (D1, corrected).
4. An edge has no certificate for hostnames under the platform's wildcard domain (D1). The test used custom domains with their own certificates.
5. Next.js adds `Vary: rsc, next-router-state-tree, next-router-prefetch, next-router-segment-prefetch` to every App Router page and route handler. The cache stores nothing with a `Vary` other than `Accept-Encoding`, so of a Next.js app it stores the `/_next/static` assets and Pages Router responses, not prerendered pages (open question 5).
6. Node.js closes an idle connection after 5 s. For an app with little traffic the edge therefore dials its backend again for a dynamic request, one more round trip to the origin, which decides the dynamic rows below. A connection kept dialled per backend (rollout phase 9) removes it.
7. The cache is in memory: a restarted agent starts empty. With the control plane reachable it was pre-warmed again within a second; without it, it filled on demand.

**Timings.** `tools/edge-bench/real/measure.sh`, unmodified, from each client: one sample per asset (15) for the static rows, 8 for the dynamic ones, every sample a new connection. Milliseconds, p50 / p95. "Handshake" is TCP plus TLS.

First region (20 / 10 / 90 / 100 ms):

| Request | Temps edge | CDN, origin connection reused | CDN, new origin connection | Direct to origin |
|---|---|---|---|---|
| Handshake | 52 / 53 | 33 / 34 | 33 / 36 | 214 / 214 |
| Static, first visit after a deploy, TTFB | 74 / 75 | 137 / 232 | 417 / 511 (327 / 421) | 315 / 317 |
| Static, first visit after a deploy, total | 74 / 115 | 138 / 415 | 417 / 704 | 317 / 619 |
| Static, repeat, TTFB | 73 / 78 | 44 / 45 | 44 / 45 | 316 / 317 |
| Dynamic, back to back, TTFB | 171 / 265 | 143 / 145 | 421 / 424 (331 / 334) | 322 / 327 |
| Dynamic, after 60 s idle, TTFB | 263 / 266 | 145 / 147 | 422 / 423 (332 / 333) | 321 / 323 |

Second region (40 / 15 / 220 / 240 ms):

| Request | Temps edge | CDN, origin connection reused | CDN, new origin connection | Direct to origin |
|---|---|---|---|---|
| Handshake | 92 / 95 | 43 / 43 | 43 / 45 | 494 / 495 |
| Static, first visit after a deploy, TTFB | 134 / 137 | 282 / 946 | 951 / 1172 (731 / 952) | 736 / 738 |
| Static, first visit after a deploy, total | 134 / 216 | 283 / 1411 | 951 / 1630 | 737 / 1460 |
| Static, repeat, TTFB | 134 / 135 | 59 / 60 | 60 / 61 | 736 / 737 |
| Dynamic, back to back, TTFB | 361 / 583 | 288 / 290 | 956 / 959 (736 / 739) | 743 / 744 |
| Dynamic, after 60 s idle, TTFB | 582 / 584 | 287 / 289 | 957 / 958 (737 / 738) | 744 / 746 |

Two notes on the method. The stand-in's new connections cost four round trips to the origin where a CDN needs three: a packet capture showed nginx holding the request until its handshake was acknowledged (Nagle's algorithm on its origin socket). The figures in parentheses take that round trip off and are the ones to compare with; the dynamic ones agree with the simulation. And `curl` on these machines spent 58 ms loading the system's certificate bundle during every handshake, which hid the difference between a target 10 ms away and one 20 ms away; the runs above gave it a one-certificate bundle (`CURL_CA_BUNDLE`), and the README now says to check for this.

Against the kill criterion, with real packets:

| Condition | First region | Second region |
|---|---|---|
| 1. First visit, TTFB at least 30 % lower | **Passes**: 46 % / 68 % lower than a CDN that reuses its origin connection, 77 % / 82 % lower than one that does not | **Passes**: 52 % / 86 % and 82 % / 86 % lower |
| 2. Dynamic after 60 s idle, at least 15 % lower | **Fails** against a CDN whose origin connection is still open: the edge is 81 % slower. **Passes** against one that opens a new connection: 21 % lower | **Fails**: 103 % slower. **Passes**: 21 % lower |
| 3. Repeat static and handshake within 20 ms | Handshake **passes** at the limit (+19 ms); repeat static **fails** (+29 / +33 ms) | **Fails**: +49 ms and +75 ms |

The real packets agree with the simulation on the first and third conditions and are harsher on the second. The simulation's edge kept its connection to the app; a real Node.js app closes it after five seconds, so on a quiet site the edge pays a round trip to the origin that a CDN with an open origin connection does not. With a connection kept dialled the edge's dynamic request would cost what the "back to back" row shows at p50 (171 and 361 ms): still 28 and 73 ms behind a CDN with an open origin connection, which is the distance again, and about half of one without.

So the verdict stands, with the second condition now measured rather than assumed: **the edge is faster for a first visit after a deploy, by a wide margin, and it keeps serving through a control-plane or app outage. For dynamic requests it is faster than a CDN only when the CDN has no open connection to the origin, and for repeat visits a nearer CDN wins.** Whether a real CDN's origin connection is open after a minute, and how much nearer its point of presence is, are still for the real run.

### Where a CDN wins regardless

- Handshake and cached-asset latency for visitors who are not near a Temps edge.
- Absorbing volumetric attacks, and failover with no DNS change (anycast).
- Zero machines to run.

## Security

- **An edge holds no database credentials** and no encryption key. It holds its node token, its mesh key, its ingress key, and the exact-host certificates of the routes it serves, in memory; the certificate bundles on disk are encrypted to its key.
- **An edge sees its visitors' traffic in plaintext**, like any ingress node (ADR-080). An edge in another country is another machine, in another jurisdiction, holding those private keys.
- **The cache is a shared cache.** It never stores a response with `Set-Cookie`, `private`, or to a request with `Authorization`; it never serves a host that has a sign-in gate; lookups come after Shield and the gate, so a blocked visitor is not answered from the cache. The key includes the host, so one tenant's response is never served for another's.
- **Cache poisoning.** Only headers the key includes vary the response (`Accept-Encoding`); a response with any other `Vary` is not stored. The request path and query are part of the key as received.
- **Pre-warm** is answered only for an edge node that takes direct traffic and only for a deployment that is live now. It returns paths and sizes (no content) of assets that are public by definition, and the node fetches them from the backend it already routes to. The node refuses a path that is not a plain absolute path.
- **Fail-static** keeps a removed node serving until its removal reaches it or its lease ends (D4): up to its lease (seven days by default) for a node that is cut off from the control plane at the moment it is removed, where it was five minutes. That is the price of ADR-080 D7. The lease is set per node, which is the lever to shorten it for a node in a less trusted place, and the agent never accepts more than 30 days or less than five minutes whatever it is sent.
- **The scheduler exclusion is not a security boundary.** It keeps workloads off edges; an edge still has a container runtime if one is installed.

## Scalability

Hot path, per request on the ingress listener:

- cache lookup: one lock-free map read and an `Arc` clone of the body; no I/O, no allocation of the body;
- counters: atomics;
- store, refresh and pre-warm: off the request path, through bounded queues with `try_send` and a counted drop.

Expected load: an edge on 1 vCPU serves cached assets at the listener's own request rate (the lookup is far cheaper than proxying). Memory bound, each part enforced in bytes: 64 MiB of stored bodies; 32 MiB of bodies that are no longer stored but still being sent to the clients they were served to; 32 MiB of copies being taken of responses on their way to clients, counted as allocated; at most 8 MiB for each of the eight refresh and pre-warm fetches in flight; plus the connection cap of D2. At saturation: new connections over the cap are dropped; a response that does not fit the copy budget is passed on uncopied and counted; a response is not stored, and counted, while slow clients hold the budget for bodies still being sent; refreshes that cannot be queued are dropped and counted; requests are never queued.

## Rollout

| Phase | Scope | State |
|---|---|---|
| 1 | `temps.sh/role=edge`: label accepted, scheduler exclusion (replicas, builds, compose, plugin builds), legacy `role = "edge"` rows excluded | Built |
| 2 | Listener keep-alive, HTTP/2, 4 KiB TLS records, `TCP_NODELAY` (D2) | Built |
| 3 | Cache with deployment-keyed purge, `stale-while-revalidate`, `stale-if-error` (D3) | Built |
| 4 | Deploy-time pre-warm (D3) | Built |
| 5 | Fail-static lease (D4), set per node, and the stale-snapshot health line | Built |
| 6 | Per-project policies hold back only their project (D5) | Built |
| 7 | Benchmark harness and real-run script (the benchmark section) | Built; the simulation and a cluster test on microVMs are run, the real run is not |
| 8 | Console: edges, regions, cache hit ratio, health | Built |
| 9 | Disk tier; pre-dialled upstream pool; announce before flip; a limit on unacknowledged data on upstream sockets | Not built |
| 10 | Global policies enforced on the ingress (D5 table); static sites and redirects in the snapshot | Not built |
| 11 | Pingora engine on ingress nodes (D7); control-plane proxy `off` (D8); GeoDNS records through the DNS provider (D6); remove `temps-edge` | Not built |

The "State" column is what this change contains; the report that accompanies it has the test and benchmark results.

## Alternatives considered

| Option | Why not |
|---|---|
| Extend `temps-edge` (give it backends, policies, a fixed registration) | Rejected in ADR-080 and again here: it would rebuild what the worker ingress already has, and keep two products. |
| Put the cache in the control-plane proxy only | Caches in one region; does nothing for visitors elsewhere. |
| Cache by file extension and path pattern, as `temps-edge` does | Freezes responses the app never said were cacheable. |
| Purge by scanning for a deployment's entries | The deployment id in the key gives the same result with no scan and no race. |
| Run the Pingora engine on edges first, then add the cache | Months before anything can be measured against the premise. |
| Recommend the CDN in front and build nothing | The outcome if the kill criterion fails. The fixes in phases 1, 2, 5 and 6 stand on their own either way. |

## Open questions

1. Should the flip of a deployment wait for edges to report warm, and for how long?
2. GeoDNS through the DNS provider API: which providers first, and what does Temps do for those without geo records?
3. Rate-limit semantics with several ingress nodes (ADR-080's question 3), which decides whether global rate limiting can ever leave the cluster-wide list.
4. ~~Should the lease (D4) be per node rather than per cluster?~~ Answered: per node (D4).
5. Should the cache key include the request headers a response's `Vary` names, up to a small number of them, so that prerendered Next.js pages can be stored? Today any `Vary` other than `Accept-Encoding` means the response is not stored.
6. Should an edge receive the key of the platform's wildcard certificate, as ADR-080 allows for a tenant's own ingress nodes, so that an app's default address works on it?
