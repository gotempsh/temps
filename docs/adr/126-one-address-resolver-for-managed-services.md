<!--
SPDX-FileCopyrightText: 2024-2026 Temps Contributors
SPDX-License-Identifier: MIT OR Apache-2.0
-->

# ADR-126: One address resolver for managed services

**Status:** Proposed
**Date:** 2026-12-07

**Amends:** [ADR-075](./075-runtime-context-capabilities-and-service-resolution.md) (§3: its resolver
"explicitly does not own `.temps.local`, `service_endpoints`, user-managed
service identity, or multi-node DNS records"; this ADR gives those a resolver
of their own that follows ADR-075's rules)

Related: [ADR-011](./011-internal-dns-ha-databases.md) (the `*.temps.local` names),
[ADR-059](./059-configurable-overlay-network-name.md) and
[ADR-062](./062-one-host-several-clusters-overlays.md) (the overlay is not always `temps0`),
[ADR-115](./115-the-control-plane-serves-private-addresses.md) (the control plane is node `0`),
[ADR-127](./127-engine-neutral-ha-role-endpoints.md) (role endpoints),
[ADR-128](./128-ha-connection-modes-and-direct-member-access.md) (connection modes, who may reach a member).

## Context

Six rounds of multi-node HA testing on real VMs (a control plane `cp`, workers
`w1`–`w6`, HA hosts `hx1`–`hx3`) keep finding address bugs. They are rarely in
the naming layer, which is engine-neutral and holds up:

- every service container keeps a fixed overlay address across restart and
  reboot (`crates/temps-network/src/static_address.rs`);
- the internal zone is keyed by owner kind, not by engine
  (`crates/temps-dns/src/services/dns_registry.rs`, `OwnerKind`);
- every non-HA service gets `<service>.temps.local`
  (`crates/temps-providers/src/service_dns.rs`);
- since #2307 a worker service's stored address and record follow the address
  its container really holds, for every engine, because the follower filters on
  topology, not engine
  (`crates/temps-providers/src/services/manager/service_addresses/mod.rs`);
- a standby resolver answers while the agent is down (ADR-011 amendment).

The bugs are in the step above it: deciding, for one caller, which of those
names or addresses to use. Each kind of caller decides it with its own code.

| Caller | Where it decides | Its rule today |
|---|---|---|
| Apps (deployments, previews) | `crates/temps-deployments/src/services/linked_service_addresses.rs` | Variables are built with the service's Docker container name, then the container name is **string-replaced** in every variable by `<svc>.temps.local` for replicas on another node (`replace_service_host` parses URL, key/value and host-list shapes). The control plane's map is rewritten only when the service runs on a worker. |
| Backups, WAL archiving | `crates/temps-providers/src/services/manager/s3_reach.rs` (`container_s3_endpoint`) | The source's configured endpoint when store and database both run on the control plane, otherwise the store's overlay name, otherwise `OverlayUnavailable`. A store with `topology = cluster` always keeps the configured endpoint. |
| Restores | `crates/temps-providers/src/services/manager/restore_network.rs` | The restore container is not created on the overlay; it is attached with a fixed address and waits for the route to the store's own address. |
| Data browser | `crates/temps-providers/src/query_service.rs` | A standalone service on a worker: the node's data address and published port (`worker_data_address`). A cluster: the **primary member's** data address and port (`get_cluster_primary_address`). The code notes that the control plane is not on the overlay and does not resolve `*.temps.local`. |
| HTTP crons | `crates/temps-deployments/src/services/database_cron_service.rs` (`CronReplica::of`) | A replica on the control plane through the legacy `DeploymentMode::get_effective_host_port`; one on a worker at its node's data address and host port. |
| Command crons | `crates/temps-deployments/src/services/cron_jobs.rs` (`job_spec`) | The job is **pinned to the node** of the container whose variables it imports, because those variables were rewritten for that node and would not work anywhere else. |
| Every engine | `get_effective_address_for_environment` in the Redis, MongoDB, MariaDB, S3 (`s3.rs`) and PostgreSQL (`postgres/lifecycle.rs`) crates; `get_effective_address` in Garage, RustFS and `postgres_cluster.rs` | Near-identical: `Host` → `localhost:<published port>`, `Docker` → `<container name>:<internal port>`. |
| Service manager | `crates/temps-providers/src/services/manager/networking.rs` (`effective_address_of`, `worker_service_address`, `get_service_cross_node_link`) | The `(container name, internal port, published port)` triple each of the above starts from. |

Two of these rules already disagree about the same situation. A container on
the **same node** as the service:

- an app keeps the container name (`linked_service_addresses.rs`, "same-node
  keeps the container name");
- a backup on a worker gets the overlay name, because the node has no hairpin
  from its containers to its own address (#2320);
- a backup on the control plane keeps the configured loopback endpoint
  (`configured_endpoint_reaches_store`).

**F-backup-7** was this class of bug: backups had their own rule and missed
"object store on the same worker as the database". #2320 fixed it in
`s3_reach.rs` only, the one copy of the rule that backups use. Nothing makes
the next caller (or the next engine) get the same case right.

The rewrite in `linked_service_addresses.rs` is the pattern ADR-075 §3 forbids
("Business logic MUST NOT perform string replacement on connection URLs"),
grown in the gap ADR-075 left by excluding `.temps.local`. It also costs
placement freedom: `cron_jobs.rs` must pin a job to one node only because its
variables were rewritten for that node.

## Decision

### D1. One resolver, one question

Every caller that needs to reach a managed service asks one resolver:

```rust
resolver.resolve(ReachRequest {
    service: ServiceRef,       // external_services.id
    role: Role,                // Any | Primary | Replica | Member(member_id)
    caller: CallerLocation,    // where the connection starts (D2)
    purpose: Purpose,          // App | Backup | Restore | Interactive | ObserveRoles | Fence | Probe
}) -> Reach
```

`resolve_many` takes the same request for several services and answers them
with one read (D5). `role` and `purpose` matter only for clusters; for a
standalone service every role is the service itself. Which purposes may ask for
`Member(_)` is decided in ADR-128; the resolver enforces it.

The decision itself is a pure function, `reach::decide(&ReachFacts,
&ReachRequest) -> Reach`, in `temps-providers-core` (every engine crate and
every caller already depends on it). The service that reads the facts,
`ServiceAddressResolver`, lives in `temps-providers` and is registered by its
plugin; callers get it through `require_service` and hold their own `Arc`.

### D2. What "where the caller runs" covers

```rust
pub enum CallerLocation {
    /// The `temps serve` process itself. Its execution environment (`Host` or
    /// `Docker`) comes from ADR-075's `RuntimeContext`, never from an
    /// environment variable read at the call site.
    ControlPlaneProcess,
    /// A process on a worker's host: the node agent, its primary-endpoint
    /// forwarder, an agent-run backup.
    NodeHost { node_id: i32 },
    /// A container on a node (`0` is the control plane, as in ADR-115).
    Container {
        node_id: i32,
        kind: ContainerKind,       // App | Sandbox | Job | ServiceMember | Restore | OneOff
        overlay: OverlayAttachment // Attached | NotAttached
    },
}
```

- **Control plane host vs control-plane container** are different locations: the
  process does not resolve `*.temps.local` and has no route to overlay
  addresses; a container on the control plane does both once attached.
- **Worker container** is `Container { node_id: <worker> }`.
- **Same node vs other node** is not an input. The resolver compares the
  caller's node with the service's (or member's) node from the facts, so no
  caller can get that comparison wrong.
- **Restore and one-off containers** are `Container { overlay: NotAttached }`.
  When the answer needs the overlay, it says so (`Requirement::OverlayAttachment`)
  and the container factory satisfies it. `restore_network.rs`'s
  `OverlayRestoreNetwork` becomes that generic implementation.
- **Sandboxes** are `Container { kind: Sandbox }`. The answer also lists the
  destination addresses, so the sandbox's egress policy (ADR-055 §9) can allow
  exactly them.

### D3. The rule

For a service (or the member a role names) on node `S`, the first row that
applies wins:

| # | Caller | Answer | Path |
|---|---|---|---|
| 1 | `ControlPlaneProcess`, `S = 0` | `Host`: `127.0.0.1:<published port>`; `Docker`: `<container name>:<internal port>` | `Loopback` / `ContainerName` |
| 2 | `ControlPlaneProcess`, `S` a worker | `<data address of S>:<published port>` | `NodeDataAddress` |
| 3 | `NodeHost { n }`, `S = n` | `127.0.0.1:<published port>` | `Loopback` |
| 4 | `NodeHost { n }`, `S` another worker | `<data address of S>:<published port>` | `NodeDataAddress` |
| 5 | `NodeHost { n }`, `S = 0` | the address the member is published on beyond loopback, if any; otherwise unreachable (`NotPublishedBeyondLoopback`) | `NodeDataAddress` |
| 6 | `Container`, proxy-mode role (ADR-128) | `temps-node.internal:<role endpoint port>` when the caller's node serves that endpoint; otherwise unreachable (`EndpointNotServed { node_id }`) | `NodeEndpoint` |
| 7 | `Container`, client-discovery role (ADR-128) | the seeds: member names `<svc>-<n>.<svc>.temps.local:<internal port>` | `OverlayName` |
| 8 | `Container`, any node, the service's record is published and cluster DNS is on | `<svc>.temps.local` (or `<role>.<svc>.temps.local`) `:<internal port>`, plus `OverlayAttachment` if not attached | `OverlayName` |
| 9 | `Container`, `S` = caller's node, no record (single-node installs) | `<container name>:<internal port>` on the shared app network | `ContainerName` |
| 10 | anything else | unreachable, with the reason and the fix | - |

Row 8 applies on the **same node too**. One name for every container that can
resolve it removes the same-node branch where F-backup-7 lived, and gives every
replica of a deployment the same variables wherever it runs. The container
name (row 9) is only for installs with no overlay, where every container is on
one host.

Rows 1–5 never return a `*.temps.local` name: the hosts do not resolve the zone
(the reason #2320 keeps refusing an S3 source created with an internal name),
and the mesh lockdown that drops a container's connection to a node address is
a security boundary that stays (`s3_reach.rs`).

Every name and port comes from the existing sources of truth: `service_dns`
for names, `overlay_name::current()` for the overlay (ADR-059/062), the
published records in `service_endpoints`, `nodes.data_address`, and the role
endpoint allocations of ADR-127. The resolver invents no address.

### D4. The returned shape

```rust
pub enum Reach {
    /// One address to connect to.
    Address(ServiceAddress),
    /// Seeds for a driver that discovers the topology itself (ADR-128).
    Seeds { seeds: Vec<ServiceAddress>, discovery: DiscoveryHint },
    /// No address works from there.
    Unreachable(Unreachable),
}

pub struct ServiceAddress {
    pub host: ServiceHost,            // Name(String) | Ip(IpAddr)
    pub port: u16,
    pub port_name: &'static str,      // "postgres", "s3-api", "s3-console", ...
    pub tls_server_name: Option<String>,
    pub path: ReachPath,              // Loopback | ContainerName | OverlayName | NodeEndpoint | NodeDataAddress | Configured
    pub stability: Stability,         // Follows | Snapshot
    pub requires: Vec<Requirement>,   // OverlayAttachment | EgressAllowance { .. }
}

pub struct Unreachable {
    pub service_id: i32,
    pub caller: CallerLocation,
    pub reason: UnreachableReason,    // ClusterDnsOff | RecordNotPublished | NodeGone | EndpointNotServed | NotPublishedBeyondLoopback | MemberAccessRefused | ...
    pub fix: String,                  // one sentence an operator can act on
}
```

- `stability: Follows` means the address keeps working when the container is
  recreated or a failover moves the role (a name, or a role endpoint).
  `Snapshot` means it is valid only until the member or node changes (rows 2,
  4, 5). A caller that bakes an address into long-lived configuration (an
  app's variables, `walg.env`) must get `Follows`; asking for that and getting
  a `Snapshot` is a typed error, not a silent downgrade.
- `Unreachable` replaces today's `CrossNodeServiceBlocker` reasons and
  `ContainerS3Endpoint::OverlayUnavailable`; their messages move into one
  `Display` so every surface says the same thing.
- `Reach` and its parts implement `Display` without credentials, so a caller can
  log the decision (`service_id`, caller, path, host, port) and never a URL.

### D5. Engines supply ports and formats only

The resolver owns location. An engine owns what is engine-specific:

```rust
pub trait EngineAddressing {
    /// Named container ports (S3 engines have an API and a console port).
    fn ports(&self) -> &'static [EnginePort];
    /// The variables and URLs an app gets for `reach`, with credentials.
    fn render(&self, reach: &Reach, credentials: &EngineCredentials, database: Option<&str>)
        -> Result<EngineVariables, EngineError>;
}
```

`get_effective_address`, `get_effective_address_for_environment`,
`get_docker_container_name`/`get_docker_internal_port` as an addressing API,
and the `match ExecutionEnvironment` copies in each engine are deleted.
`render` builds URLs from a typed address, so nothing downstream rewrites
strings.

### D6. Load and memory

- **Not on a hot path.** Resolution runs on deploy planning, backup and restore
  start, cron dispatch (at most once per cron per minute), and when the data
  browser opens a connection (its pool already reuses them). No proxy request
  or ingest event resolves anything. Apps hold names or role endpoints; the
  per-node resolver answers their lookups as today.
- **One read per request.** `resolve_many` reads the facts for all requested
  services in one query: `external_services` joined with `nodes`,
  `service_members` and the `service_endpoints` rows owned by those services
  and members; `network_config` once; role endpoint state from ADR-127's
  in-memory table. No per-service or per-member query (no N+1).
- **No cache.** Facts change on failover, and a cached answer is how a stale
  address survives. Memory is O(services in the request), freed when it
  returns.

### D7. A rule that cannot silently grow back

`scripts/rule_drift.py` gains a metric, `service_address_literals`: a
`format!` producing `.temps.local`, a `data_address()` paired with a port, or a
call to `get_effective_host_port`, outside `temps-providers-core::reach`,
`service_dns` and the role reconciler's record writer. The baseline is today's
count; CI fails when it rises, so a new caller cannot add its own rule.

## Rejected alternatives

- **Keep per-caller rules and share a test matrix.** #2320 added the right test
  to `s3_reach.rs`; the apps' copy had a different same-node answer and still
  does. A shared test does not make a caller use the shared code.
- **Use `*.temps.local` for every caller.** Hosts (the control plane process,
  the agent) do not resolve the zone and have no route to overlay addresses;
  containers cannot reach node addresses through the mesh lockdown. No single
  name works from both, so the resolver has to know the location.
- **Extend ADR-075's `ServiceEndpointResolver`.** It resolves control-plane
  dependencies from static startup configuration. This one needs database
  facts and the caller's node. It reuses ADR-075's `ExecutionEnvironment` and
  typed-endpoint rule, and stays a separate service so the static resolver does
  not grow a database dependency.
- **Keep building variables with container names and rewriting them.** It is
  the string replacement ADR-075 forbids, it splits one deployment's variables
  by node, and it is why command crons are pinned to a node.
- **A virtual IP per service (IPVS or similar).** Rejected in ADR-011 for the
  same reasons: a second failure domain and a hop for stateful connections.

## Consequences

### Positive

- One place decides reachability. The F-backup-7 class (one caller missing a
  case another caller handles) cannot recur by construction; a new engine
  supplies two methods and is reachable from every caller.
- Every replica of a deployment gets the same variables when the overlay is
  up, so command crons can run on any node and the per-placement split in
  `LinkedServiceAddressPlan` collapses to one map in the common case.
- Unreachable answers carry one reason and one fix, shown the same way in the
  deploy log, the backup log and the console.

### Negative

- A bug in the resolver affects every caller at once. Mitigated by the pure
  `decide` function and its table test (every row of D3, every caller kind,
  F-backup-7, a cluster-topology object store), and by the shadow phase below.
- Same-node apps move from the container name to the overlay name, so they
  depend on the node's resolver for same-node traffic too. The standby
  resolver (ADR-011 amendment) keeps it answering while the agent is down.
- An S3 store served over TLS must have `<svc>.temps.local` in its certificate,
  because `tls_server_name` follows the name the container uses.

## Migration plan

Each step ships alone and leaves every caller working.

1. **Types and `decide`, no callers.** Add `ReachRequest`, `CallerLocation`,
   `Reach`, `decide` and `ServiceAddressResolver` with a table test that pins
   today's answer for every caller, so the next step can measure differences.
2. **Shadow.** Each existing caller also calls the resolver and logs a
   structured `warn!` (`service_id`, caller, old path, new path, never a
   value) when the answers differ, then uses its own answer. One release of
   multi-node testing shows every divergence before anything changes.
3. **Move callers, smallest first**, each in its own PR with its tests
   changed to assert the resolver's answer:
   1. backups and WAL archiving (`container_s3_endpoint` becomes a call to
      `resolve` with `Purpose::Backup`; the cluster-topology store gets an
      answer instead of `Configured`);
   2. restores (`OverlayRestoreNetwork` satisfies `OverlayAttachment`);
   3. the data browser (`Purpose::Interactive`, ADR-128);
   4. HTTP crons (drops `DeploymentMode::get_effective_host_port`);
   5. apps: variables are rendered from `resolve_many` through
      `EngineAddressing::render`. The string rewrite remains only for
      user-defined variables that name a container, logs each use, and is
      removed one release later;
   6. command crons: the node pin is removed once their variables no longer
      depend on the node.
4. **Delete the engine copies** (`get_effective_address*` in every engine crate)
   and `worker_service_address`'s public use. Lower the `rule_drift.py`
   baseline.
5. **Fail closed on unknowns**: a caller location the resolver has no row for
   is a typed error at the call site, not a fallback.
