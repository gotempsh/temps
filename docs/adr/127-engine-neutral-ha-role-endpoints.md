<!--
SPDX-FileCopyrightText: 2024-2026 Temps Contributors
SPDX-License-Identifier: MIT OR Apache-2.0
-->

# ADR-127: Engine-neutral HA role endpoints

**Status:** Proposed
**Date:** 2026-12-07

**Amends:** [ADR-011](./011-internal-dns-ha-databases.md) (§5: the PostgreSQL role
reconciler becomes one implementation of an engine-neutral reporter; the
"same machinery for Redis Sentinel and Mongo ReplicaSet" consequence gets the
interface it was missing)

Related: [ADR-126](./126-one-address-resolver-for-managed-services.md) (the resolver hands out
role endpoints), [ADR-128](./128-ha-connection-modes-and-direct-member-access.md) (which engines
use them, fencing), [ADR-055](./055-workload-plane-and-runtime-drivers.md) §9 (network policy closes
the control plane's endpoints).

## Context

ADR-011 built HA for PostgreSQL first and promised Redis Sentinel and MongoDB
replica sets "on the same machinery". The naming layer is engine-neutral; the
HA layer above it is not:

1. **Only PostgreSQL is a cluster.** `ExternalService::supports_cluster()`
   defaults to `false` (`crates/temps-providers-core/src/externalsvc/mod.rs`)
   and only `crates/temps-providers-postgres/src/postgres_cluster.rs` returns
   `true`. The MongoDB engine supports a single-member replica set only, and
   initiates it with the member host `127.0.0.1:27017`
   (`crates/temps-providers-mongodb/src/mongodb.rs`, `initiate_replica_set`).
2. **Role tracking reads one engine's monitor.**
   `crates/temps-providers/src/externalsvc/postgres_role_reconciler.rs` queries
   `pgautofailover.node` every 5 s. It is the only writer of
   `primary.<svc>.temps.local` and `replica.<svc>.temps.local`
   (`drafts_for_snapshot`) and of the primary endpoint targets
   (`publish_primary_endpoint`). There is no interface another engine could
   implement to report its roles.
3. **The endpoint is protocol-agnostic but Postgres-shaped.**
   `crates/temps-network/src/primary_endpoint.rs` is a TCP forwarder that
   "speaks no PostgreSQL". Around it:
   - `PrimaryEndpointTable` is an in-memory map on the control plane keyed by
     `service_id` alone (`Mutex<BTreeMap<i32, ClusterPrimary>>`), so a cluster
     has exactly one endpoint, for its primary. Workers read it every 2 s from
     `/api/internal/nodes/{node_id}/postgres/primary-endpoints`
     (`crates/temps-node-agent/src/primary_endpoint_sync.rs`);
   - its listen port is the pg_auto_failover monitor's port, the base of the
     cluster's port block (`primary_endpoint_port`, `CLUSTER_PORT_BLOCK_SIZE`
     in `crates/temps-providers/src/services/cluster_topology.rs`). An engine
     with no monitor has no such port;
   - the firewall code (`crates/temps-network/src/primary_endpoint/host_access.rs`),
     the agent's sync, the logs and the console all say "PostgreSQL HA primary
     endpoints".
4. **F-ha-19: apps lose the primary on every agent restart.** `keep_reachable`
   builds the firewall allow-list from `slot.bound_ports()`, the ports the
   forwarder has bound so far. Right after the agent starts that set is empty,
   so the first pass (`ResolverAccessGuard::ensure` with no ports) deletes the
   accept rules the previous run left. Until the next pass
   (`PASS_INTERVAL`, 5 s) a host firewall that drops by default (ufw's stock
   policy) drops every new connection from apps to the endpoint. The rule is
   derived from what this process has done, not from what should be served.
5. **The forwarder lives and dies with the agent** (and with `temps serve` on
   the control plane). Restarting or upgrading either closes every database
   connection it was forwarding on that node.
6. **Two primaries resolve to one.** When the monitor shows two primaries
   (mid-failover), `writable_primary` and the DNS drafts both pick the lowest
   node id (`drafts_pick_lowest_nodeid_when_two_primaries_visible`). After
   F-ha-21 (ADR-128) that is the wrong default: either one may be the member
   that is demoting.

## Decision

### D1. Engines report roles through one trait

```rust
#[async_trait]
pub trait RoleReporter: Send + Sync {
    /// The roles this engine's clusters have.
    fn roles(&self) -> &'static [Role];                // Primary, Replica
    /// How apps connect to each role (ADR-128).
    fn connection_mode(&self, config: &ServiceConfig) -> ConnectionMode;
    /// One observation, from the engine's own authority. Reads only.
    async fn observe(&self, cluster: &ClusterTopology) -> Result<RoleSnapshot, RoleObservationError>;
}

pub struct RoleSnapshot {
    /// "pg_auto_failover monitor", "Sentinel quorum", "replica set", for logs and the console.
    pub authority: &'static str,
    /// The authority reports no switchover or failover in progress.
    pub settled: bool,
    pub members: Vec<ObservedMember>,
}

pub struct ObservedMember {
    pub member_id: i32,                 // service_members.id
    pub role: ObservedRole,             // Primary | Replica | Promoting | Demoting | Unknown
    pub healthy: bool,
    pub accepts_writes: Option<bool>,   // None: the authority does not say
    pub fenced: bool,                   // ADR-128's fence is on this member
    pub lag_bytes: Option<u64>,
    pub reported_at: Option<DateTime<Utc>>,
}
```

The trait lives in `temps-providers-core`, beside `ExternalService`. An engine
implements it to become a cluster engine; `supports_cluster()` becomes "has a
`RoleReporter`" and ADR-128 adds the conditions it must pass first.

The first implementation, `PgAutoFailoverRoles`, is the monitor query, the
`MonitorNode` mapping and `sync_member_roles` moved out of
`postgres_role_reconciler.rs` unchanged. A reporter **reads and never
decides**, as ADR-011 §7 required of the monitor: promotion stays the engine's
(or the switchover driver's, ADR-128).

### D2. One engine-neutral reconciler derives targets

`RoleReconciler` replaces the Postgres reconciler's loop and keeps its
behaviour: one supervised task per cluster on the control plane, a 5 s tick,
an immediate tick when Temps starts a switchover, writes only on change
(`already_published`), the panic-restart budget of
`supervise_role_reconciler`. Per observation it derives, in shared pure code:

- **the primary target:** the one member with `role = Primary`, `healthy`,
  `accepts_writes != Some(false)` and not `fenced`. **Zero or several such
  members give no target**: the endpoint holds new connections and the
  `primary.<svc>` record is withdrawn. This replaces "lowest node id"; the
  test that pins the old choice changes with it. Writes failing for a few
  seconds is safer than writes going to a member that may be demoting;
- **the replica set:** healthy, settled `Replica` members;
- **the VIP:** every healthy data member.

It writes, in this order: the DNS records `<role>.<svc>.temps.local` and
`<svc>.temps.local` (one atomic `replace_endpoints_for_owner(ServiceRole, …)`
batch, as today), the role endpoint targets (D3), and member roles on
`service_members`. An observation that **fails** changes nothing, so a monitor
outage leaves the last state serving, as ADR-011 §7 requires.

### D3. Role endpoints keyed by (service, role)

`PrimaryEndpointTable` becomes `RoleEndpointTable`, keyed by
`(service_id, role)`. Two kinds of state, kept apart on purpose:

- **Allocation (durable):** which port a role endpoint listens on. A new table:

  ```sql
  CREATE TABLE service_role_endpoints (
      id          BIGSERIAL PRIMARY KEY,
      service_id  INTEGER NOT NULL REFERENCES external_services(id) ON DELETE CASCADE,
      role        TEXT    NOT NULL CHECK (role IN ('primary', 'replica')),
      listen_port INTEGER NOT NULL CHECK (listen_port BETWEEN 1024 AND 65535),
      created_at  TIMESTAMPTZ NOT NULL DEFAULT now(),
      UNIQUE (service_id, role),
      UNIQUE (listen_port)
  );
  ```

  Written when an engine with a proxy-mode role (ADR-128) creates a cluster,
  removed with the service, audit-logged with the service's create/delete.
- **Target (soft, in memory):** which member the endpoint forwards to. It is
  only ever set from a fresh observation, exactly as today. Persisting it would
  let a restarted control plane hand out a target nobody has confirmed.

Only `primary` endpoints are allocated at first. The key allows a `replica`
endpoint (read traffic spread over replicas) later without a schema change;
until then replicas are reached through `replica.<svc>.temps.local`.

Workers read the table through
`GET /api/internal/nodes/{node_id}/role-endpoints?since=<generation>`, a
generation counter like ADR-011's DNS sync, so an unchanged table costs a
304-style empty answer. The old `/postgres/primary-endpoints` route keeps
answering (primary roles only) for one release, for agents not yet upgraded.

### D4. Ports come from a reserved range, not from an engine

- `network_config` gains `role_endpoint_port_start` and
  `role_endpoint_port_end` (configuration is a column, changed through the
  cluster network settings, validated and audit-logged). Default `16000`–`16255`:
  unprivileged, below the Linux ephemeral range, clear of the engines'
  default ports, and 256 endpoints is more than a small cluster has services
  times roles.
- Every host-port allocator skips the range (`select_cluster_port_base` and
  the service and deployment port pickers), so nothing else binds there.
- Existing PostgreSQL clusters keep their port: on first reconcile after the
  upgrade, a `primary` allocation is backfilled with the monitor port it
  listens on now. Apps keep their variables; nothing is redeployed.

### D5. The allow-list never depends on what is bound (F-ha-19)

The firewall rule is written from **desired** state, which is known before any
listener binds:

- one accept for the whole range: TCP from the app network's subnet, on its
  bridge, to its gateway, ports `start:end` (the existing
  `ResolverAccessOwner::{ControlPlaneEndpoints, NodeEndpoints}` markers, one
  rule instead of one per port);
- one accept per allocation outside the range (the backfilled legacy ports).

The agent keeps the last allocation list it received in an on-disk snapshot
(next to the DNS zone snapshot, fsynced on change). On start it writes the
rules from that snapshot and the range before it contacts the control plane,
so the first pass after a restart writes exactly what the previous run left:
a no-op, no window. The set **shrinks only** when the control plane sends an
authoritative list (`loaded: true`, as today) that omits a port. Unallocated
ports in the range have no listener, so opening them exposes nothing:
connections are refused.

The reachability probe from inside an app container stays. It now reports a
port that does not open; it no longer decides which rules exist.

### D6. The forwarder outlives the agent

The forwarder moves out of the agent's process into a sibling long-lived unit,
`temps-role-endpoints.service`, started and armed by the agent the way the DNS
standby is (ADR-011 amendment): the agent sends it allocations and targets
over a local control socket, and the forwarder keeps the last ones (from the
same on-disk snapshot after a reboot). Restarting or upgrading the agent no
longer closes any forwarded connection. On the control plane `temps serve`
arms the same unit when it serves endpoints. Upgrading the forwarder itself
closes its connections; it is the one planned interruption, logged as such.
Where there is no systemd (a Docker-packaged control plane) the forwarder
stays in-process, and the console says that a restart closes connections.

### D7. Neutral names everywhere

- Module `temps_network::role_endpoint` (from `primary_endpoint`);
  `RoleEndpointTable`, `RoleEndpoint { service_id, role, listen_port, upstream }`.
- The app-facing host stays `temps-node.internal` (`NODE_ENDPOINT_HOST`), mapped
  in `/etc/hosts`, so the endpoint needs no cluster DNS.
- Logs and console text say "HA role endpoint" and carry `service`, `engine`
  and `role` as fields: "Serving the primary endpoint of `orders` (postgres) on
  port 6040". `host_access.rs`'s manual rule hint names the range.
- DNS role records are `<role>.<svc>.temps.local` for every engine, written
  only by `RoleReconciler`.

### D8. Load and memory

- **The forwarder is on the data path of database connections, not of
  requests.** Per connection: one task and two socket buffers, bounded per
  node by `ForwarderSettings::max_connections` (over the bound, a connection
  is closed at once and counted). Bytes pass through; no per-byte work. The
  target is read from a `watch` channel, so the accept path takes no lock.
  This is unchanged.
- **Table:** O(services × roles) entries, a few hundred bytes each.
- **Reconciler:** one task and one engine query per cluster every 5 s; writes
  only on change. The `RoleEndpointTable` mutexes are on the control plane's
  reconcile path, never on the forwarding path.
- **Sync:** one HTTP request per worker every 2 s, empty when nothing changed.

## Rejected alternatives

- **Add `RedisSentinelReconciler`, `MongoReplicaSetReconciler` beside the Postgres
  one.** Three copies of the derivation (what counts as the primary, what to do
  with two, when to withdraw) would drift the way the address rules did
  (ADR-126).
- **Persist targets too.** A restarted control plane would serve a target from
  before its restart that nothing has confirmed; workers already keep their
  last target while the control plane catches up (`pending`).
- **Keep the monitor port as the endpoint port.** Only pg_auto_failover has a
  monitor; Sentinel and replica sets would need invented ports anyway.
- **Fix F-ha-19 by skipping the firewall pass until the first sync.** It closes
  this window but keeps the rule derived from process state, so the next code
  path that starts with an empty set reopens it. Writing from desired state
  closes the class.
- **Open the range on every interface.** The rule stays scoped to the app
  network's bridge, subnet and gateway, like the DNS and internal-proxy rules.
- **Give role endpoints a time-to-live, so a node that stops hearing from the
  control plane drops its targets.** A control-plane outage would become a
  database outage on every node. Safety against a stale target comes from the
  engine's own demotion and ADR-128's fence instead.

## Consequences

### Positive

- A new HA engine implements `RoleReporter` and gets DNS role records, role
  endpoints, the firewall rule, the console surface and the node sync without
  touching `temps-network` or `temps-node-agent`.
- Agent restarts no longer cut apps off from the primary, neither through the
  firewall (D5) nor by closing connections (D6).
- Two visible primaries no longer route writes to either.

### Negative

- One more table, one more unit on every node that serves endpoints, and a
  control socket protocol between agent and forwarder to version.
- A reserved port range is one more thing an operator may need to open in an
  external firewall between containers and their own host (the hint names it).
- "No target when two primaries are visible" can turn a brief monitor
  ambiguity into a few seconds of failed writes that used to succeed, on
  whichever member had the lower id.

## Migration plan

1. **Trait, no behaviour change.** Add `RoleReporter`, move the monitor code into
   `PgAutoFailoverRoles`, make the reconciler call it. The existing reconciler
   tests and the switchover Docker tests pass unchanged.
2. **Two primaries give none.** Change the derivation and its test; add a
   warning and an alarm when it happens.
3. **Rename.** Modules, types, log and console strings; add the
   `/role-endpoints` route; keep the old one.
4. **Allocations.** Migration for `service_role_endpoints`, backfill from the
   monitor port on first reconcile, the reserved range in `network_config`,
   allocators skip it.
5. **Allow-list from desired state.** On-disk snapshot, range rule, shrink only
   on an authoritative list. A test reproduces F-ha-19: start `keep_reachable`
   with no bound ports and a snapshot holding one, and assert the batch deletes
   nothing.
6. **Forwarder unit.** Move the forwarder out of the agent behind the control
   socket; keep the in-process path where no service manager exists.
7. **A second engine** (ADR-128's Redis Sentinel in proxy mode) proves the
   boundary: its PR must not change a file under `crates/temps-network` or
   `crates/temps-node-agent`.
