<!--
SPDX-FileCopyrightText: 2024-2026 Temps Contributors
SPDX-License-Identifier: MIT OR Apache-2.0
-->

# ADR-134: Trust zones and component placement

**Status:** Proposed — P0 implemented (topology status, documentation of the existing layout)
**Date:** 2026-12-19
**Builds on:** [ADR-017](./017-split-proxy-console-processes.md) (split proxy and console processes), [ADR-051](./051-public-ingress-surface.md) (a public-only listener), [ADR-054](./054-plugin-builds-on-worker-nodes.md) (builds on worker nodes), [ADR-063](./063-sandboxes-on-a-control-plane-without-workloads.md) (a control plane without workloads), [ADR-080](./080-control-plane-enrollment-hubs-and-ingress.md) (ingress is a node capability), [ADR-119](./119-multi-region-edge-ingress.md) (dedicated edges), [ADR-124](./124-worker-labels-need-approval.md) (operator-approved labels)

## Context

Temps is one binary. On the default install the public proxy, the console and
its API, the public ingest endpoints, image builds, applications, managed
databases, the platform database's credentials and the installation key all sit
on one machine and mostly in one process. That is the right default: it is what
makes a 2 vCPU / 4 GB host enough, and it stays the default.

It also means the installation has one trust zone. The components differ a lot
in how exposed they are and in what they must be trusted with:

- the public proxy and the ingest endpoints parse input from anyone on the
  internet;
- builds and applications run code the operator did not write;
- the console and the scheduler decide what runs where;
- the installation key decrypts every stored credential.

Today the most exposed components run next to the most valuable material. A
flaw in any one of them is a flaw in all of them. This ADR records what each
component holds, which separations already exist, and the target placement,
so that the separations can be built in an order where each step is useful and
testable on its own.

Several splits were already built for other reasons: upgrades without dropped
connections (ADR-017), hosted control planes (ADR-063), reaching private
consoles (ADR-051) and ingress close to visitors (ADR-080, ADR-119). None of
them was designed as a trust boundary, and they are assessed here as one.

### What each component holds today

"Root obtains" is what someone with root on the machine running that component
gets beyond the component's own function. Every row was checked against the
code named in it.

| Component | Holds today | Root on its machine obtains | Splits that exist today |
|---|---|---|---|
| **Public proxy** (`temps-proxy`; in `temps serve`, or the standalone `temps proxy`) | A full database connection, the installation key (`EncryptionService`), the auth secret (`CookieCrypto`), every certificate's private key once decrypted, and the Docker socket when on-demand wake is on (`crates/temps-cli/src/commands/proxy.rs`, `crates/temps-proxy/src/server.rs`) | Everything the console has: the database, and the key that decrypts it | ADR-017 runs it as its own process, with the same database URL and key files, so it separates restarts and not trust. A worker's public ingress and a dedicated edge serve routes with no database and no installation key (below) |
| **Console and API** (`temps serve`, `--role=console`) | The database connection, the installation key, the auth secret, the cluster CA's key and every node's agent token (encrypted in the database), and in the `full` profile the Docker socket | The whole installation | The admin gate and the separate admin listener limit who can reach it. `--profile control-plane` removes the Docker socket and places no new workload on its machine; containers started before a switch from `full` stay until moved or stopped |
| **Workers** (`temps agent`) | The node's agent token and mTLS key, its WireGuard key, its ingress key, the Docker socket, and the decrypted variables and secrets of the workloads placed on it. No database credentials, no installation key (`crates/temps-cli/src/commands/agent.rs`) | The workloads on that node and their secrets; the node's identity towards the control plane's node API; published ports of other nodes over the mesh (ADR-080) | Separate machines by construction. `temps.sh/role=dedicated` keeps a node for the environments that pin it |
| **Builders** | In the `full` profile a build runs on the control plane's Docker daemon, next to the key. On a worker it receives the source and the variables that are not secret; secrets, linked-service credentials and registry tokens are withheld (`docs/features/multi-node/page.mdx`, "Building from source") | On the control plane: the whole installation. On a worker: source code and non-secret build variables of every project built there, and the ability to alter the images it produces | `temps.sh/role=builder` nodes build and never host replicas. In the `full` profile a build uses one only where its build location is *Worker node*; the default, *Control plane*, builds next to the key whatever has joined. They are preferred, not required: with no builder of the right architecture online, a worker that can run the image builds it, and in the `full` profile the control plane can |
| **Public ingest** (analytics events, session replay, performance, error envelopes, OTLP, log ingest, plus third-party callbacks) | Served by the console process through each plugin's `configure_public_routes`, so the same database connection and key as the administrative API | The whole installation | ADR-051's public-only listener (`--console-ingress-address`) guarantees a public request cannot reach an admin route. It is the same process |
| **Database** | Every row. Sensitive columns are encrypted with the installation key; everything else (users, permissions, routes, deployment configuration, analytics) is readable and writable as stored | All data that is not encrypted, and write access to the rows that decide behaviour: who is an administrator, where a hostname routes, what an environment runs. The encrypted columns need the installation key as well | `DATABASE_URL` may name another machine. Every component that connects uses the same role |
| **Key material** (installation key, auth secret) | Read at startup from a file in the data directory (mode 0600, generated on first start), a file named by `TEMPS_ENCRYPTION_KEY_FILE`, or `TEMPS_ENCRYPTION_KEY` (`crates/temps-config/src/installation_secrets.rs`). Held in process memory for the life of the process. `temps serve` marks itself non-dumpable on Linux (`make_process_non_dumpable`); the standalone `temps proxy`, which holds the same key, does not | The key, from the file or from memory | It can be injected instead of stored in the data directory. Ciphertexts carry no key identifier and there is no rotation command |

Two readings of this table drive the decisions.

1. **Only one split is a trust boundary today: workers.** A worker holds what
   it runs and nothing else. Everything that stays on the control plane's
   machine shares the database credentials and the key, whether it is one
   process or two.
2. **The database-free ingress already exists.** A worker's public ingress
   (`crates/temps-node-agent/src/public_ingress.rs`) serves routes from an
   authenticated snapshot, with certificates encrypted to a key only that node
   holds, and has no path to the console. It was built for reach and speed;
   it is also exactly the shape a front door needs.

### Proxy key-material inventory

Every use of the database connection, the installation key and the auth secret
in the standalone `temps proxy`, and what each one needs. "Snapshot" means the
data could arrive as a periodically synced, read-only snapshot, which is what a
worker's ingress receives today.

| Use | Where | Needs |
|---|---|---|
| Route table, custom routes, node liveness | `CachedPeerTable`, `LbService`, route listeners | Read of routes; `LISTEN` for changes. Snapshot |
| Certificates for the TLS handshake | `tls_cert_loader.rs` (`CertificateLoader`) | Read of `domains`; **the installation key**, to decrypt each private key. On an ingress node: bundles encrypted to the node's key instead |
| On-demand certificate issuance (ADR-018) | `serve/on_demand_cert.rs`, `temps-domains` | Read and write of `domains`; **the installation key**, to encrypt new private keys and the ACME account key. Only when on-demand TLS is enabled |
| Signed-in addresses (ADR-065) | `handler/gate.rs`, `temps_routes::gate::GateService` | Read and write of gate sessions; **the installation key**, to open the gate signing key. On an ingress node: gate material synced with the routes (`temps_routes::gate_sync`) |
| Shield challenge tokens | `shield::challenge_gate` | Subkeys derived from the installation key at startup. The key itself is not retained by Shield. On an ingress node: the derived keys, synced |
| Signed probes (`probe_auth`) | `proxy/mod.rs`, `request_filter/identity.rs` | The raw installation key as an HMAC key, read from `ServerConfig` when a probe arrives |
| Visitor cookies, preview authentication, ingress grants | `service/cookie_codec.rs`, `preview_auth.rs`, `ingress.rs` | **The auth secret**, which also protects console sessions |
| IP access rules, project IP rules, edge rules, Shield lists and bypass tokens, certificate host set, admin gate, settings | Refresh loops in `server.rs`, `ip_access.rs`, `admin_gate_service.rs` | Read. Snapshot |
| Proxy logs, tracking events, Shield events, request metrics | Batch writers | Insert only, off the request path. On an ingress node: a bounded upload |
| Route acknowledgements (`proxy_route_state`) | `temps_routes::proxy_route_ack` | One row upsert every 2 seconds |
| On-demand wake and sleep | `OnDemandManager` | Read and write of environment state, and the Docker socket |
| Cluster DNS resolver and node DNS relay | `spawn_control_plane_dns_bootstrap`, `temps_dns` | Read of DNS records; the Docker socket |
| Schema creation on an empty database | `temps_schema::establish_connection` | DDL rights for its database role |
| Shutdown cleanup | `CtrlCShutdownSignal` in `commands/proxy.rs` | Nothing. The handle was passed and never used; removed with this ADR |

Two findings of the inventory are not uses but exposure of the same
material, and are follow-ups rather than part of this change: the standalone
proxy is not marked non-dumpable as `temps serve` is, and it keeps the raw key
in its `ServerConfig` for the probe HMAC (`probe_auth`), where a probe-only
subkey would do once the console signs with the same subkey. The second is a
change on both sides of a probe and has to survive a rolling upgrade, so it is
not a narrowing without a new protocol.

No use of the installation key in the standalone proxy can be dropped without
a new channel: certificates, the sign-in gate and issuance each need it as long
as the proxy reads its material from the database. The one dependency that was
passed without being used is the shutdown signal's database handle, removed
here. The conclusion is D2: the way to a proxy without the key is not to narrow
this process further, it is to move public traffic to the role that already
receives its material over a channel.

## Decision

### D1. Four zones, and the rule between them

| Zone | Runs | May hold |
|---|---|---|
| **Edge** | Public HTTP and HTTPS, public ingest | The routes and certificates it serves, and its own node identity. No database credentials, no installation key |
| **Workload** | Applications, managed services, sandboxes, builds | What was placed on it, and its own node identity |
| **Control** | Console, API, scheduler, background jobs | Database credentials, node credentials, a handle to the key zone |
| **Key** | The installation key | The key. Answers wrap and unwrap requests from the control zone only |

The rule: **a zone never holds a credential of a zone above it**, where the
order is edge and workload, then control, then key. A machine may host several
zones. When it does, it is as trusted as the highest one, and the topology
status (D6) says so. On the default install all four are one machine, which is
a supported layout and not a degraded one.

Target placement, per component:

| Component | Zone | Target |
|---|---|---|
| Public proxy | Edge | A dedicated ingress node (D2). The control plane's proxy is closed to the internet and serves only the console host |
| Console and API | Control | Unchanged in function; reached over a private network, the admin gate or Cloud, never through the edge |
| Workers | Workload | Unchanged: what was placed on them and their own identity |
| Builders | Workload | Only `temps.sh/role=builder` nodes when the operator requires it (D4); never the control plane in that mode |
| Public ingest (telemetry) | Edge-facing, own process | `temps serve --role=ingest` with an insert-only database role and no installation key (D5). Callbacks stay with the console |
| Database | Control | Reached only from the control zone, and from the ingest role under its narrowed database role |
| Key material | Key | Per-purpose data keys wrapped by a key provider (D3): `local` by default, an external key service where one exists |

Material crosses a boundary only downwards, over an authenticated channel, for
the single node that needs it: a certificate bundle encrypted to an ingress
node's key, a workload's variables encrypted to its worker's key. Both channels
exist (ADR-020, ADR-080).

### D2. The front door is the ingress node, not a narrowed `temps proxy`

The front-door role is the **dedicated edge of ADR-119**: a worker joined with
`temps.sh/role=edge`, public ingress on and workloads off. It holds no database
credentials and no installation key. It receives its routes as an
authenticated snapshot and its certificates as bundles encrypted to a key that
never leaves the node. The control plane's own proxy then stops being reachable
from the internet (ADR-080 D5, proxy mode `off`).

Three candidates were assessed.

| Candidate | For | Against | Verdict |
|---|---|---|---|
| Extend `temps proxy` until it needs no database | Full feature parity today; one engine | Every row of the inventory above needs a snapshot or an upload path, and three of them need the installation key replaced by per-node material. That is a second implementation of what route sync already does for workers | Rejected |
| Reuse `temps edge` (`crates/temps-edge`) | Already database-free; certificates as ECIES bundles held in memory | One origin: it forwards everything it does not cache to the control plane's proxy, so that proxy stays public. No policy enforcement, registration that fails under mutual TLS, and ADR-119 D1 retires the command | Rejected |
| The worker agent's public ingress (ADR-080, ADR-119) | Authenticated snapshots, per-host backends on the owning worker, certificates encrypted to the node, the HTTP-01 relay, the sign-in gate, Shield, a lease for running without the control plane, a reachability check | Serves only plain upstream routes, a cluster-wide policy withholds every route from every worker, wildcard keys are not exported, and it cannot serve the console host | **Chosen** |

What the chosen path still lacks is known and already numbered:

- **Parity.** `worker_servable` and `worker_route_policy`
  (`crates/temps-routes/src/route_table/mod.rs`, `route_sync.rs`) keep
  redirects, sleeping environments, path routes, static sites and any
  installation with rate limits, security headers or IP rules on the control
  plane's proxy. ADR-080 D6 closes this by running the Pingora engine on
  ingress nodes, fed by the snapshot.
- **Proxy mode `off`.** Until the control plane's proxy can be closed to the
  internet, an ingress node is an additional front door, not the only one.
- **The console host.** A worker's ingress has no route to the console by
  design. The console stays behind its own listener, reached over a private
  network, the admin gate, or Cloud (ADR-045). A front door that also
  forwarded the console would put the administrative API back in the edge
  zone.
- **Wildcard certificates.** A wildcard key is not sent to a worker. Hostnames
  under the platform's wildcard domain keep terminating on the control plane
  until D8 of ADR-080 (a wildcard scoped to the operator's own ingress nodes).

**Hot path.** The decision adds nothing per request. An ingress node reads
routes, policies and prepared TLS keys from immutable `ArcSwap` maps replaced
by the sync loop; no request or handshake takes a lock, calls the control plane
or touches a disk.

- *Expected load:* the same as the control plane's proxy, up to 100,000
  requests per second on a node sized for it.
- *Memory bound:* 4,096 connections per listener at about 50 KiB each with
  TLS, 200 MiB worst case (ADR-119 D2), plus one route snapshot, which grows
  with the number of hostnames and not with traffic.
- *Saturation:* a connection over the cap is dropped, not queued. Logs and
  metrics leave through a bounded channel with `try_send`; when the upload
  falls behind they are dropped and counted, and serving is unaffected.
- *Control plane unreachable:* the node keeps its last snapshot for its lease
  (7 days by default) and drops everything on an explicit refusal.

### D3. The installation key moves behind a key provider

Today `EncryptionService` holds the 32-byte installation key and every
encrypted column is sealed directly with it. That gives the key zone no
boundary: any process that decrypts anything holds the key to everything.

1. **Envelope encryption.** New ciphertexts carry a version and a key
   identifier, and are sealed with a data key. Data keys are stored wrapped,
   one per purpose (certificates, node credentials, environment secrets,
   provider credentials). `EncryptionService` keeps its interface; a ciphertext
   without the prefix is the current format and is read with the installation
   key, so no row has to be rewritten for an upgrade to work.
2. **A key provider wraps and unwraps data keys.** One trait, two
   implementations:
   - `local`: the installation key in a file, as today. This is the default
     and stays the default.
   - `external`: a key service that performs wrap and unwrap with a key that
     never leaves it. The provider is configured by a row
     (`key_providers`: kind, address, and its authentication material),
     except for the one value needed before the database can be read.
3. **Bootstrap.** The database holds the wrapped data keys, so the process
   must reach its provider before it can decrypt anything, including the
   provider's own row. The provider reference is therefore a bootstrap value,
   in the same class as `DATABASE_URL`: a file the process reads at startup
   naming the provider and how to authenticate to it. With no such file the
   provider is `local` and nothing changes.
4. **A single host has no key service, and does not need one.** There the
   `local` provider is correct: a key service on the same machine as the
   process that calls it protects nothing that the file permissions do not.
   What a single host gains from this decision is envelope encryption itself:
   per-purpose data keys, a key identifier in every ciphertext, and therefore
   rotation, which does not exist today.
5. **Recovery.** Losing the installation key loses every encrypted column,
   today and after this change.
   - `local`: the operator keeps a copy of the key file outside the machine.
     `temps doctor` already locates the key; it gains a check that says
     whether an escrow copy was ever confirmed.
   - `external`: the key service's own backup is the recovery path. Moving to
     an external provider re-wraps the data keys and keeps the previous
     wrapping until the operator confirms the new one decrypts, so a
     misconfigured provider cannot strand the installation.
   - Moving between providers is an explicit, audited operation that needs a
     sensitive-action step-up. It is never implied by a configuration change.

**Hot path.** No request reaches the key provider. Data keys are unwrapped once
at startup and held in memory; the certificate cache (5 minutes, with a
24-hour last-known-good copy) is filled with keys decrypted locally.

- *Load:* one unwrap per data key per process start, and one per rotation.
- *Memory bound:* one 32-byte key per purpose.
- *Saturation and outage:* a provider that is unreachable at startup stops the
  process with a typed error after a bounded number of retries. A provider
  that becomes unreachable later affects nothing until the next restart or
  rotation.

A provider on another machine protects the key from a reader of the control
plane's disk and backups, and makes every unwrap an event the key service can
log and refuse. It does not protect against code running in the control
process, which can ask for the same unwrap. D2 and D4 are what remove exposed
and untrusted code from that process; D3 is worth the least on its own and is
sequenced last.

### D4. Builds can be required to run on builder nodes

A build executes commands from the repository being built. It is the workload
with the least reason to share a machine with the control zone, and today it
shares it by default.

- A new setting, stored in the settings row and changed through the API and
  the console: `builds.placement`, either `any` (today's behaviour, the
  default) or `builders_only`.
- With `builders_only`, an image build, a static build and a plugin build run
  only on an active node labelled `temps.sh/role=builder` of the required
  architecture. With none available the deployment fails before anything is
  uploaded, naming the architecture and the fix, as
  `NoBuilderForArchitecture` does today for mixed clusters. There is no
  fallback to an application worker or to the control plane.
- The setting is enforced in the four places that choose where a build runs:
  `select_offload_builder`, `select_node_builder` and
  `select_platform_builders`
  (`crates/temps-deployments/src/services/workflow_execution_service.rs`),
  and `plugin_build_nodes`
  (`crates/temps-nodes/src/services/node_scheduler.rs`), plus the local build
  path in the `full` profile.
- The label is trustworthy enough to carry this: since ADR-124 a node cannot
  give itself a role, an operator approves it.
- ADR-054 accepted that a plugin built on a worker runs in the control plane's
  process tree. Under `builders_only` that edge is limited to nodes an
  administrator marked as builders, which is the follow-up that ADR named.

Not done in this change: it touches four selection paths and the default local
build, and is specified here so it lands as one reviewed change with its own
tests.

### D5. Telemetry ingest gets its own role; callbacks stay with the console

The public surface has two kinds of route, and they should not be treated
alike.

- **Telemetry ingest**: analytics events, session replay, performance, error
  envelopes, OTLP, log ingest. High volume, parsed from untrusted input,
  attributed to a project by its host or token, and written to a small set of
  tables.
- **Callbacks**: provider webhooks, email tracking, inbound email. Low volume,
  and several verify a signature with a secret that is stored encrypted, so
  they need the key zone.

Decision: `temps serve --role=ingest` runs only the telemetry ingest routes.

- It connects with a database role that may insert into the ingest tables and
  read what attributes an event to its project, and nothing else.
- It is started without the installation key. A plugin whose ingest route
  needs the key is a callback by this definition and is not mounted in this
  role.
- The proxy sends the ingest paths to it; everything else on the public
  surface goes to the console's public-only listener (ADR-051) as today.
- A role of `serve`, unlike the proxy that ADR-017 kept as its own command:
  ingest is plugin routes, and needs the plugin system that `serve` starts.

Callbacks stay on the console's public-only listener. Moving them needs
per-purpose keys from D3, and is revisited then.

**Hot path.** Ingest is a per-event path. The role adds no buffer and no call
per event, and every route mounted in it must meet the hot-path rules before
it is mounted: a bounded channel drained by a batch writer, sent with
`try_send` (the OTLP receiver in `crates/temps-otel` is the reference).

- *Expected load:* 100,000 events per second on a node sized for it.
- *Memory bound:* each receiver's channel capacity times its largest accepted
  event. P3 states the figure per receiver; a receiver without a bound is not
  mounted.
- *Saturation:* a full channel drops the event and counts it. A separate
  process means a flood of events can no longer take the administrative API's
  memory or its database connections with it.

### D6. The installation says what its topology is

`GET /platform/topology` (implemented with this ADR) reports which roles run on
which machines: the control plane's roles, where it read the installation key
from, what kind of address its database is at, which process takes public
traffic, separate proxy processes and the host names they report (a host
name is not taken as proof of the machine), and the workers counted by role
and by whether the scheduler would place work on them now. It states one fact
above the others: whether new applications and builds are placed on the
machine that holds the installation key.

- The console shows it as one plain statement on the Worker Nodes page, with a
  link to the documented layouts. The CLI shows the same statement.
- It is a description, not a warning. A single machine is a supported layout;
  the status does not grade it, colour it or repeat it elsewhere.
- It reports placement policy, not verified isolation. Under
  `--profile control-plane` no new workload is placed on the control plane, but
  nothing looks for containers started there earlier, and the status says so
  every time.
- A joined worker is inventory. The statement names only the workers the
  scheduler would accept now, by the scheduler's own rules.
- The policy holds in every process. `temps serve` records its profile in the
  settings row at startup, and a standalone `temps proxy` starts and stops no
  local container while that record says `control-plane` or cannot be read. A
  static site has no container, so it still sleeps and wakes there, as long
  as Docker answers on that machine: a proxy that cannot reach Docker starts
  no on-demand wake or sleep at all, as before, static sites included.
  Before a console of this version has started there is no record, and the
  proxy behaves as it did before. The local screenshot provider, which opens application pages
  in a browser, is refused under `--profile control-plane`.
- A fact the process cannot establish is reported as unknown. The database is
  reported by the kind of address it is reached at and never as a role of a
  machine: a loopback address can be a forward to another machine, and another
  address can be a container on this one.
- As D2 to D5 land, each adds its role to this status, so the same place shows
  how far an installation has moved.

### D7. Everything stays optional

| Split | Opt in with | Without it | Footprint cost |
|---|---|---|---|
| None (default) | Nothing | One process, one machine, four zones | None. This is the 2 vCPU / 4 GB target and it does not change |
| Workloads off the control plane (exists) | `--profile control-plane` and one worker | Workloads share the control plane's machine | One more machine running `temps agent` and Docker. The control plane needs no Docker daemon |
| Builds on builders (D4) | `builds.placement = builders_only` and a builder node | Builds run wherever today's preference puts them | One more machine, or a builder label on an existing one. A builder is idle between builds |
| Front door on an ingress node (D2) | A dedicated edge and proxy mode `off` | The control plane's proxy is public | One more machine. ADR-119 bounds its connection memory at 200 MiB; it runs no Docker workloads |
| Ingest role (D5) | `temps serve --role=ingest` | Ingest is served by the console process | One more process of the same binary, without the console's plugins. Not measured yet; P3 states it before the role ships |
| Key provider (D3) | A provider reference file | The key is a file in the data directory | Envelope encryption costs one unwrap per data key at startup, with or without an external provider |

No split is a prerequisite for a feature. An installation that takes none of
them behaves exactly as it does today, and the 1 vCPU / 2 GB target with an
external database is unaffected: every split adds a process or a machine only
where the operator asked for one.

## Phased plan

Each phase is independently shippable and names what can be tested when it
lands.

| Phase | Scope | Testable when it lands |
|---|---|---|
| **P0** (this change) | The topology status and its console and CLI surfaces; the documentation of what the control-plane profile and worker joins protect; the proxy inventory, and the unused database handle removed from the standalone proxy's shutdown path | Handler tests for 401, 403 and the status body in each layout; the status reports `control_plane_workloads: not_placed_existing_unchecked` under `--profile control-plane` |
| **P1** Builds on builders (D4) | `builds.placement`, enforced in the four selection paths and the local build | With `builders_only` and no builder: the deployment fails before upload and names the architecture. With one: an application worker and the control plane are never asked, including when the builder is unreachable |
| **P2** Front door (D2) | Proxy mode `off` (ADR-080 P4), then the Pingora engine on ingress nodes (ADR-080 P5) | With mode `off`, a request for an app host to the control plane gets the page naming where it is served, and the console host still answers. A cluster with a rate limit or an IP rule keeps its routes on an edge. The edge's data directory and process hold no database URL and no installation key, asserted by a test that scans both |
| **P3** Ingest role (D5) | `--role=ingest`, its database role and grants, the proxy's routing of ingest paths | The process starts without the key file. Under its database role an insert into an ingest table succeeds and a read of `users` is refused. Events posted to the public host arrive; an admin path on the ingest listener is a 404 |
| **P4** Envelope encryption (D3) | Versioned ciphertexts, per-purpose data keys, the `local` provider, rotation | Old ciphertexts decrypt unchanged. A rotated data key decrypts rows written before and after. A ciphertext sealed for one purpose does not open with another purpose's key |
| **P5** External key provider (D3) | The provider trait's second implementation, the bootstrap reference, the audited move between providers | The key never appears in the control plane's data directory or environment. A provider outage at startup stops the process with the typed error; one after startup changes nothing. A move to a provider that cannot decrypt is refused and the previous wrapping still works |

P1 to P3 remove exposed or untrusted code from the machine that holds the key
and are ordered by how much they remove for how little they cost. P4 and P5 are
last because a key provider protects little while builds and a public proxy
still run in the control zone.

Before P3, the standalone `temps proxy` gets two smaller steps that need no
new channel. It is marked non-dumpable at startup, as `temps serve` already is.
And it stops creating the schema on an empty database (`establish_connection`
runs the migrations today), so a documented set of grants lets it run under a
database role that cannot change the schema. Neither is in P0: the first needs
a test that starts the proxy process on Linux, and the second changes what a
first start in the split topology does and needs its own tests against a real
database.

## Alternatives considered

| Option | Why not |
|---|---|
| Make the hardened layout the default | It needs at least two machines. The default install is one, and the footprint targets are requirements |
| Split by container or user on one machine (the proxy as another user, builds in a VM) | Useful as defence in depth, and worth doing for builds, but the machine's root still reaches every zone. This ADR is about what a machine holds; sandboxing on a machine is the host-policy work |
| A separate database role per component, with no process changes | Narrows what a database credential can do, and P3 uses it. Alone it leaves the key in every process |
| Derive the proxy's keys from the installation key and give it only those | Certificates and the gate key are sealed with the installation key itself, so the proxy would still need it until D3's per-purpose data keys exist. After P4 this becomes possible and is the natural next step for a proxy that stays on the control plane |
| Put a tunnel or a CDN in front | Already supported (the ingress providers of ADR-117). It moves where TLS terminates and nothing else: the control plane's proxy still parses every request with the key in its process |
| Report the topology as a score or a checklist of warnings | A warning the operator cannot act on within their constraints is noise, and a single machine is a legitimate choice. One statement, shown where nodes are managed |

## Consequences

- An operator can see, from the console or the CLI, whether workloads share a
  machine with the installation key, and where the documented alternative is.
- The existing layout (control-plane profile, workers, builder nodes) is
  documented for what it protects and what it does not, so it is not mistaken
  for more than it is.
- The front door is built on the ingress node. `temps proxy` keeps its place
  in the split topology for upgrades (ADR-017) and is not developed into a
  database-free proxy.
- ADR-080 P4 and P5 gain a second reason to exist and are the critical path
  for D2.
- Every later phase adds a process or a machine only on request; the default
  install has no new moving part.

## What this does not solve

- **Root on the control plane's machine obtains the installation**, in every
  phase. The phases reduce what else runs there, not what that machine is.
- **A compromised worker** still has the secrets of the workloads placed on
  it, and a compromised builder can alter the images it builds. Image
  signing and verification on the node that runs the image are not part of
  this ADR.
- **The database credential** is one role for the control zone. Row-level
  separation between tenants of one installation is out of scope.
- **Secrets delivery to workloads, network policy between nodes, the host
  policy file, sign-in, approvals and security notifications** are separate
  work with their own records.

## Open questions

1. Whether `temps proxy` should refuse to start when it would generate a new
   installation key (a data directory that is not the console's), instead of
   starting with a key that decrypts nothing.
2. Whether the ingest role's project-token lookup should be a synced snapshot
   instead of a database read, which would let it run with insert-only access.
3. Which key services the `external` provider supports first. The trait is
   wrap and unwrap of a 32-byte key, which the common ones all offer.
