<!--
SPDX-FileCopyrightText: 2024-2026 Temps Contributors
SPDX-License-Identifier: MIT OR Apache-2.0
-->

# Edge benchmark

Answers one question for [ADR-119](../../docs/adr/119-multi-region-edge-ingress.md):
is a Temps edge node faster for a visitor than a CDN in front of Temps, and for
which requests? There are two parts:

| Part | What it shows | What it cannot show |
|---|---|---|
| `run.sh`: a simulation, one process on loopback | How many round trips each path costs for each kind of request, and what the edge's cache, pre-warm and kept-alive connections change | How close a real CDN is to your visitors, loss, HTTP/3, a CDN's own backbone |
| `real/measure.sh`: `curl` from real machines | The actual latency from a place, against the actual CDN | Nothing beyond the places you run it from |

The simulation decides whether the design is worth a real run. Only the real
run decides the kill criterion in the ADR.

## The simulation

```bash
tools/edge-bench/run.sh                  # every profile, about 25 minutes
cargo run --release -p temps-node-agent --example edge_bench -- --profile us-east
```

It needs no privileges, no network and no Docker. The harness is
`crates/temps-node-agent/examples/edge_bench.rs`.

### What is compared

Three ways to the same app:

- **Temps edge**: client → edge (near) → app (far). The edge is the real public
  ingress listener of the agent, with its cache, its deploy-time pre-warm (it
  asks a stand-in control plane for the deployment's manifest and fetches the
  assets before the first measurement) and its kept-alive connections to the
  app. A second column measures the same edge for assets that were *not*
  pre-warmed.
- **CDN-like proxy**: client → proxy (near) → origin over TLS (far). It fills on
  demand and starts cold, like every point of presence does after a deploy
  changes every content-hashed file name. It is measured twice: opening a new
  TCP and TLS connection to the origin for every miss (a site with little
  traffic at that point of presence), and reusing origin connections (a busy
  one).
- **Direct**: client → origin over TLS (far).

Five measurements, time to first byte and total, p50 and p95:

1. TLS handshake on a new connection.
2. A static asset on a visitor's first request after a deploy (new connection).
3. The same asset once the edge or CDN holds it (new connection).
4. A dynamic, uncacheable request on a new connection.
5. A dynamic request on a connection the visitor already has open.

Each cache reports what it did (`x-temps-cache`, `x-cache`) and the harness
fails if a measurement was not of the state it claims, for example a
"pre-warmed" request that was a miss.

### The links

Every hop goes through an in-process TCP relay that models:

- **Round-trip time.** Bytes arrive half a round trip after they are sent, and
  the first bytes of a connection leave one round trip after it was opened
  (SYN, SYN-ACK).
- **TCP slow start.** A connection sends ten segments (14,600 bytes) in its
  first round trip and doubles each round trip. This is what makes a 150 KiB
  file cost four round trips on a new connection, and why it matters which
  round trip those are.
- **Idle.** Before every sample every connection goes back to the initial
  window, as Linux does after an idle period (`tcp_slow_start_after_idle`), so
  a kept-alive connection saves its handshakes but not slow start. Pass
  `--no-idle-reset` for a connection that keeps its window.

- **TLS records.** Nothing is modelled, it follows from the above: a client
  cannot read a TLS record until all of it has arrived, so a server that
  writes 16 KB records makes the first byte of a large response wait for the
  second round trip. The edge and the CDN stand-in write 4 KiB records; the
  origin writes 16 KB ones, as most servers do.

A link's delay is waited out in short steps and the last stretch by yielding,
because a timer on a busy machine fires late in proportion to its length.
Even so, run it on a quiet machine: with every core busy the numbers move by
tens of milliseconds between runs.

The visitor asks as a browser does (`Accept-Encoding: gzip, br`) and speaks
HTTP/1.1 to every target, so the comparison is of the paths, not the protocol.

They do not model loss, jitter, congestion, HTTP/3, 0-RTT or TLS session
resumption, and a real CDN has all of those tuned.

### Profiles

Round trips in milliseconds. The CDN always gets the nearer point of presence,
because in practice it has one.

| Profile | client↔edge | client↔CDN | edge or CDN↔origin | client↔origin |
|---|---|---|---|---|
| `us-east` (visitor on the US east coast, origin in western Europe) | 20 | 10 | 90 | 100 |
| `us-west` | 25 | 10 | 150 | 160 |
| `asia` | 40 | 15 | 220 | 240 |
| `same-distance` (the edge as near as the CDN) | 10 | 10 | 90 | 100 |

Override any of them with `--edge-rtt-ms`, `--cdn-rtt-ms`, `--origin-rtt-ms`
and `--direct-rtt-ms`. Other options: `--iterations` (20), `--asset-kb` (150),
`--think-ms` (20, the app's time to produce a dynamic response),
`--no-slow-start`, and `--raw DIRECTORY` to write every sample, in the order
taken, to `DIRECTORY/edge-bench-<profile>.tsv`.

Each kind of request is measured in rounds. A round samples every target once,
and the target that goes first changes every round, so whatever else the
machine does during a run falls on all of them alike. Every sample is checked
for the cache state it is meant to measure (a first visit is a miss everywhere
but at the pre-warmed edge, a repeat a hit); the run stops on one that is not.

### Results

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

What the numbers say, per kind of request (ranges cover p50 and p95):

| Request | Against a CDN nearer than the edge | At the same distance |
|---|---|---|
| First visit after a deploy | Edge wins: 66 to 88 % lower TTFB. Pre-warming is why; without it the edge still wins on its kept-alive connection to the app. | Edge wins: 83 to 91 % lower |
| Dynamic, the CDN's origin connection cold | Edge wins: 46 to 51 % lower TTFB | Edge wins: 53 to 56 % lower |
| Dynamic, the CDN's origin connection reused | CDN wins: the edge is 19 to 26 % slower | Level |
| Repeat static asset | CDN wins by 26 to 81 ms TTFB | Level |
| TLS handshake | CDN wins by 21 to 51 ms | Level |

The last three rows are distance and nothing else: a handshake is two round
trips and a first byte three, so each millisecond the CDN is nearer costs the
edge two or three. No software change moves them, only an edge as near as the
CDN's point of presence. The kill criterion's third condition therefore fails
in every profile where the CDN is nearer, and passes at the same distance.
Whether a real CDN's origin connection is still open after a minute of idle
(the second and third rows) is something only the real run shows.

### With real packets

The same three paths can be run on Linux with network namespaces and
`tc netem`, which adds loss and jitter the in-process links do not have. Put the
client, the edge or proxy, and the origin in three namespaces joined by veth
pairs, then shape each side of each pair:

```bash
# 10 ms each way (a 20 ms round trip), 1 ms jitter, 0.1 % loss
tc qdisc add dev veth-client root netem delay 10ms 1ms loss 0.1%
tc qdisc add dev veth-edge-c root netem delay 10ms 1ms loss 0.1%
# 45 ms each way towards the origin
tc qdisc add dev veth-edge-o root netem delay 45ms 2ms loss 0.1%
tc qdisc add dev veth-origin root netem delay 45ms 2ms loss 0.1%
```

Run an agent with public ingress in the middle namespace and point
`real/measure.sh` at it from the client namespace.

ADR-119 ("Cluster test on microVMs") has the results of such a run with the
whole product: a control plane, a worker, two edges, an nginx caching proxy as
the CDN and a client per region, each in its own virtual machine. It agrees
with the simulation on first visits and repeat visits, and is harsher on
dynamic requests: an app that closes idle connections makes the edge dial it
again, which the simulation's edge never had to.

## The real run

What decides the kill criterion. You need the same app reachable three ways:

1. **Through a Temps edge**: a hostname your GeoDNS steers to the edge nearest
   the visitor (ADR-119 D6), served by edge nodes with public ingress on.
2. **Through the CDN**: a second hostname of the same app, proxied by the CDN,
   with the CDN's default caching (it respects the app's `Cache-Control`).
3. **Directly** (optional): a third hostname pointing at the origin's own
   ingress.

Check the client before trusting small differences. A `curl` built on
OpenSSL 3.0 reads the system's certificate bundle during every handshake,
which took 58 ms on the test machines and made a target 10 ms away look no
nearer than one 20 ms away. If `tls` minus `connect` does not shrink for a
nearer target, set `CURL_CA_BUNDLE` to a file holding only the root
certificates your three hostnames chain to.

Then, from a machine in each region that has an edge and from at least one
region that has none:

1. Deploy a build whose assets changed, so every content-hashed asset has a
   name nobody has requested. Redeploying the same content keeps the same
   names, and the CDN still holds them from the last trial: change something
   every asset's hash depends on.
2. Write asset paths of that deployment to a file, one per line (from the
   build output, or from the page's HTML). Twenty or more, and only paths
   that are in the deployment's pre-warm manifest and that the app marks
   for a shared cache (`public, max-age` or `s-maxage`). The manifest is
   the deployment's recorded immutable assets of every type, smallest
   first, without source maps and without any asset over 8 MiB, cut at
   1,000 paths or 64 MiB. A deployment within those limits has all of them
   in it. One that is over them does not: a thousand small images fill the
   manifest before any script, so take your paths from the deployment's
   smallest assets, whatever their type, within its first 1,000 and its
   first 64 MiB.
3. Wait for the edge to finish pre-warming, without requesting any of those
   assets yourself. The edge's node page shows two counts, assets pre-warmed
   and assets that could not be: wait until neither has changed for a
   minute (for each hostname of the app their sum rises by the number of
   assets in the manifest, not by the number the deployment has), and check
   that the pre-warmed count rose by at least the number of paths in your
   file. The route goes live before pre-warming ends, so a run started at
   once measures an edge that is still filling. The run itself confirms
   each path: a first visit that is not a hit at the edge is left out and
   makes its row invalid.
4. Run, **once**, before anything else requests those assets:

   ```bash
   EDGE_URL=https://app-edge.example.com \
   CDN_URL=https://app-cdn.example.com \
   ORIGIN_URL=https://app-origin.example.com \
   STATIC_PATHS_FILE=assets.txt \
   DYNAMIC_PATH=/api/health \
   tools/edge-bench/real/measure.sh
   ```

   It needs `curl` 7.83 or newer and `awk`. It prints TCP connect, TLS, time to
   first byte and total, p50 and p95, for: the first request of each asset, a
   repeat of each, a dynamic request back to back, and a dynamic request after
   60 seconds of idle (so both the CDN's and the edge's connections to the
   origin are as cold as they are for a site with little traffic).

   The targets are asked in turn within each round, and the one that goes
   first changes every round, so a change in load during the run falls on all
   of them alike. Every sample is written to a file in the order it was taken,
   with its round and position.

   Only samples that answered 200, with their whole body, in the cache state
   their row is about are in the numbers: a "first visit" has to be a hit at
   the edge (pre-warmed) and a miss at the CDN, a repeat a hit at both, and
   a dynamic request has to be answered by the app (a stale copy served
   while the app is down answers 200 too, and is left out). The table shows
   how many samples were counted, how many were left
   out and why, and whether the row can be compared: `ok`, `unverified` (the
   target sent no cache header; set `CDN_CACHE_HEADER` to the one your CDN
   uses) or `invalid`. The script exits 2 when a row is invalid. Discard that
   trial and start again from step 1; do not rerun on the same deployment,
   whose assets are no longer new to anyone.
5. Deploy again, with changed assets, and repeat from another region. One
   deploy gives one first visit per asset per target, so more samples need
   more assets or more deploys, not more runs.

`python3 tools/edge-bench/real/test_measure.py` checks the script against a
local server standing in for the three targets.

Compare against the kill criterion in the ADR. Do not run this against an
instance other people depend on: every deploy and every measurement is real
traffic.
