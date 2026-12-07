<!--
SPDX-FileCopyrightText: 2024-2026 Temps Contributors
SPDX-License-Identifier: MIT OR Apache-2.0
-->

# ADR-128: HA connection modes, and who may reach a member directly

**Status:** Proposed
**Date:** 2026-12-07

**Supersedes in part:** [ADR-011](./011-internal-dns-ha-databases.md) (§6: "`cluster_connection_string()` becomes one
line" with `<svc>.temps.local?target_session_attrs=read-write`; apps instead
get what their engine's connection mode gives them)

Related: [ADR-126](./126-one-address-resolver-for-managed-services.md) (the resolver enforces the
member-access rule), [ADR-127](./127-engine-neutral-ha-role-endpoints.md) (role reporters and
endpoints).

## Context

### How apps reach a PostgreSQL cluster today

`cluster_app_env_vars` (`crates/temps-providers/src/services/manager/env_vars.rs`)
and `crates/temps-providers-postgres/src/app_connection.rs` give a linked app:

- `POSTGRES_URL`: a multi-host URL with the node's primary endpoint
  (`temps-node.internal:<port>`) **first and every data member after it**, and
  `target_session_attrs=read-write`, "so a node that does not serve the
  endpoint still connects";
- `POSTGRES_PRIMARY_URL`: the endpoint alone, or, when the endpoint is not
  served on every node that runs apps (`primary_endpoint_served_everywhere`),
  the member the monitor called primary at deploy time, which does not follow
  a later failover.

ADR-011 §6's single `<svc>.temps.local` URL was never what shipped: a VIP over
all members with `target_session_attrs=read-write` is the same member fallback
in another form.

### F-ha-21: acknowledged writes lost in a switchover

During a planned switchover pg_auto_failover's monitor raced itself and left the
old primary in a state its keeper could not leave, still accepting writes, for
the 30 s demote timeout; the monitor then promoted the standby without those
writes. Ten acknowledged writes were lost. Four of them went through the
**direct-member fallback** after the endpoint had already stopped forwarding
to the old primary: `target_session_attrs=read-write` only skips a member whose
`default_transaction_read_only` is on, and nothing had turned it on.

Open PR #2326 (stacked on #2323) fences the old primary before promotion:

- a block at the top of the member's `pg_hba.conf` rejects every TCP login
  except pg_auto_failover's own roles, superusers included. The block is also
  Temps' durable record of the fence, on the member itself (with the prior
  read-only value and a `fenced-at` token, so only a fence Temps set is ever
  lifted);
- `default_transaction_read_only = on`, confirmed from a new session;
- client sessions are terminated and waited out before the WAL position is
  read and the standby must catch up to it;
- the role reconciler's write guard fences, on any tick, a member the monitor
  is demoting that still reports a writable state, and lifts the fence once one
  healthy settled primary exists;
- fenced members are reported in the cluster health response.

With the fence, the fallback skips the old primary too. But the fence is a
PostgreSQL mechanism, and the fallback is only safe because libpq has
`target_session_attrs`. Redis clients have no equivalent; a MongoDB client given
`directConnection=true` (as the single-member replica set uses today,
`crates/temps-providers-mongodb/src/mongodb.rs`) writes to whatever it was
pointed at.

### Engines that discover their own topology

- A MongoDB replica set and Redis Sentinel hand the driver the member addresses
  the **servers advertise**. Today's single-member replica set advertises
  `127.0.0.1:27017`: from any other container that is the wrong machine.
- Garage nodes find each other through the address each advertises
  (`rpc_public_addr`, today `127.0.0.1:<rpc>` with `replication_factor = 1`,
  `crates/temps-providers-s3/src/garage.rs`). Its S3 clients do not discover
  anything: any node serves any request.

### Internal callers already reach members directly

- Backups exec WAL-G inside the member the cluster health calls the single
  healthy writable primary, and refuse when that is ambiguous
  (`crates/temps-providers/src/services/manager/cluster_backup.rs`).
- The data browser connects over TCP to the primary member's data address
  (`query_service.rs`, `get_cluster_primary_address`), and can write.
- The role reconciler reads the monitor; the switchover driver and the write
  guard (#2326) exec `psql` on the member's local socket; health checks probe
  every member.

None of these declares that it reaches a member, or checks the member is not
demoting, except where #2326 added it.

## Decision

### D1. Three connection modes; an engine declares one per role

`RoleReporter::connection_mode(config)` (ADR-127) returns, per role:

| Mode | Apps get | Who moves the traffic | Engines |
|---|---|---|---|
| `Proxy` | one stable address per role: `temps-node.internal:<role endpoint port>` | Temps: the reconciler moves the endpoint's target | PostgreSQL; Redis with Sentinel for clients that do not speak Sentinel (the default) |
| `ClientDiscovery` | seeds (member names) and the engine's discovery parameter (`replicaSet=<name>`, a Sentinel master name) | the driver, from what the servers advertise | MongoDB replica sets; Redis Sentinel for Sentinel-aware clients |
| `AnyMember` | the VIP `<svc>.temps.local`; any member serves any request | nobody: there is no role to move | multi-node object stores such as Garage |

For Redis the choice is a column on the service (`redis_client_mode`:
`proxy` | `sentinel`), set at creation, changeable with a redeploy of linked
apps, audit-logged; never an environment variable.

### D2. What each mode requires from the shared layer

**`Proxy`:**
- a `RoleReporter` that reports writability (`accepts_writes`) for the primary;
- a role endpoint allocation per proxied role and the endpoint served on every
  node that runs a linked app (ADR-127);
- a write fence (D4), because moving the endpoint's target does not by itself
  stop a demoting member from taking writes on connections opened elsewhere;
- the endpoint closes connections to a previous target when the target changes
  or is withdrawn (already so in `primary_endpoint.rs`).

**`ClientDiscovery`:**
- each member advertises its tier-2 name, `<svc>-<n>.<svc>.temps.local:<internal port>`
  (ADR-011 §4): MongoDB's `rs.initiate`/`rs.reconfig` member `host`, Redis
  `replica-announce-ip` with `sentinel announce-hostnames`/`resolve-hostnames`,
  never an IP, never `127.0.0.1`, never a container name;
- the name resolves from every node and every container that may run a linked
  app (the per-node resolvers serve the full zone, ADR-011 §2), and stays
  stable because the member keeps its overlay address (`static_address.rs`) and
  its record follows it (#2307);
- the member listens on its internal port on the overlay, which is what the
  advertised name points at;
- the engine's own promotion protocol is fenced (D4) or Temps fences it.

**`AnyMember`:**
- members advertise tier-2 names to each other, as for discovery;
- the VIP holds only healthy members (ADR-127's reconciler, with the engine's
  reporter returning no roles).

The engine declares its mode; the resolver (ADR-126 rows 6–8) turns it into
the answer. No engine builds its own app URL from member addresses.

### D3. Apps never write to a member they were given by address

**Rule:** an app (any caller with `Purpose::App`: deployments, previews,
sandboxes, command crons) reaches an HA role only through its role endpoint
(`Proxy`) or its driver's discovery (`ClientDiscovery`). The resolver refuses
`Purpose::App` with `Role::Member(_)` (`MemberAccessRefused`), so no app variable
can name a member.

For PostgreSQL this means:
- `POSTGRES_URL` names the endpoint only. It keeps
  `target_session_attrs=read-write` and `tcp_user_timeout`, so a target that
  turned read-only behind the endpoint fails the connection instead of
  taking a read-only session;
- `POSTGRES_PRIMARY_URL` names the endpoint, never a member snapshot;
- `primary_endpoint_served_everywhere` stops choosing between two URL shapes.
  It becomes a **placement** condition: a node that does not serve the
  endpoint (Docker in a VM, an agent too old, a port the probe finds blocked)
  is not eligible for replicas linked to a `Proxy` role, and the console shows
  why on the node and on the deployment. If no node is eligible, the deploy is
  refused with that reason, never given member addresses.

This is the F-ha-21 rule: four of the ten lost writes took the path this
removes. With #2326's fence the PostgreSQL fallback would skip a fenced old
primary, but a member list is a fallback only for drivers with
`target_session_attrs`; for every other engine it is a list of places to
write to by mistake.

### D4. Every cluster engine has a write fence

```rust
#[async_trait]
pub trait WriteFence: Send + Sync {
    /// Stop `member` taking writes from anyone but the engine's own roles,
    /// end the sessions that could still commit, and return where its log
    /// stopped. Recorded on the member, so it survives a Temps restart.
    async fn fence(&self, member: &MemberRef) -> Result<FenceRecord, FenceError>;
    /// Lift only a fence Temps recorded, and only once the reporter shows one
    /// settled primary that is not this member, or this member re-elected.
    async fn lift(&self, member: &MemberRef, record: &FenceRecord) -> Result<(), FenceError>;
    async fn is_fenced(&self, member: &MemberRef) -> Result<bool, FenceError>;
}
```

- **Generalised from #2326.** PostgreSQL's implementation is #2326's
  `pg_hba.conf` block, `default_transaction_read_only`, terminated sessions and
  catch-up check. The switchover driver and the reconciler's write guard call
  the trait, so a second engine gets both by implementing it.
- **An engine whose own protocol is fenced** (MongoDB's `replSetStepDown`
  waits for an electable secondary to catch up and apps write with
  `w: "majority"`) implements the trait by declaring it, and proves it with
  the same test (D6). An engine with neither gets no `Proxy` or
  `ClientDiscovery` HA.
- **Order:** fence, confirm, catch up, promote. A promotion Temps requests
  without a fence record on the old primary is refused (as #2326's switchover
  does).
- **What the reporter sees:** a fenced member is `fenced: true` in its
  `RoleSnapshot` (ADR-127) and is never a primary target.

### D5. Internal callers that may reach a member directly

Only these purposes may ask the resolver for `Role::Member(_)`. Each says how it
avoids a member that is demoting.

| Purpose | Callers | Reaches | Avoids a demoting member by |
|---|---|---|---|
| `ObserveRoles` | `RoleReporter` implementations, health checks | every member, read-only | reading only; it is how demotion is seen |
| `Fence` | switchover driver, write guard | the member being fenced, through the container's local socket (`docker exec` or the agent), never TCP | being the fence |
| `Backup` | WAL-G base backups, archive setup | the primary from the **latest** observation, by exec in its container | refusing when there is no single settled primary or the member is fenced (as `cluster_backup.rs` already refuses an ambiguous primary); a backup writes no user data |
| `Restore` | restores | a member of a **new** service that serves no app yet; a restore into a serving cluster goes through `Role::Primary` | not being linked to any app until it finishes |
| `Interactive` | the data browser | `Role::Primary` resolves to the current target member, per session | a fresh observation (not older than one tick) naming it writable and not fenced; a fenced member refuses its TCP login anyway (#2326's `pg_hba.conf` rule covers superusers) |
| `Probe` | reach tests, `temps doctor` | any member | connecting only; no statement that writes |
| `Provision` | member creation, rejoin, lost-member handling | the member being changed | running under the cluster's lifecycle lock, so no switchover runs at the same time |

Anything else asking for a member gets `MemberAccessRefused` with the caller
and purpose in the error, which is how a new caller finds this table.

### D6. A cluster engine must pass the lost-write test

`supports_cluster()` (ADR-127: "has a `RoleReporter`") is `true` for an engine
only when its Docker conformance suite passes:

- a writer opens a **new connection per write** through exactly what an app
  gets (the role endpoint, or the driver with its seeds) during three
  consecutive switchovers, with the engine's known race injected where one is
  known (#2326's `a_switchover_the_monitor_races_loses_no_acknowledged_write`
  is the template), and **no acknowledged write is missing** afterwards;
- for `ClientDiscovery` and `AnyMember`: two members on two simulated nodes,
  and every address the servers advertise (`rs.conf().members[].host`, Sentinel's
  replica list, `garage status`) is a `*.temps.local` member name that resolves
  from the other node.

### D7. Load and memory

- Nothing here is on a request path. Proxy mode adds no hop beyond ADR-127's
  forwarder; discovery and any-member modes add none at all (the driver talks
  to members directly over the overlay).
- The fence runs only during switchovers and when the reporter sees a stuck
  demotion: a handful of bounded `exec` calls per member, rate-limited per
  member (#2326: at most once every 10 s).
- `Interactive` resolution requires a fresh observation; it reads the
  reconciler's last snapshot from memory (O(members)), it does not query the
  engine again.

## Rejected alternatives

- **Keep the member fallback in `POSTGRES_URL` and rely on the fence.** The
  fence covers demotions Temps drives or the monitor reports. The fallback adds
  a second path whose safety depends on a PostgreSQL-only client feature, and it
  cannot be expressed for the next engine. One path per mode is easier to
  prove (D6).
- **Proxy mode for every engine.** Sentinel-aware Redis clients and every
  MongoDB driver expect to see the topology; hiding it behind one forwarded
  port breaks read preferences, `hello`/`isMaster` handshakes and server
  selection.
- **Client discovery for PostgreSQL.** libpq's multi-host form is a fallback list,
  not discovery: it chooses by a server flag at connect time and cannot follow
  a failover on an open connection.
- **Let each engine decide what members advertise.** The `127.0.0.1` in today's
  MongoDB `rs.initiate` and Garage's `rpc_public_addr` are what that produces:
  correct on one host, wrong on two.
- **A time-to-live on role endpoint targets, so nodes fail closed when cut off
  from the control plane.** Rejected in ADR-127: it turns a control-plane outage
  into a database outage. In a partition the last guarantee is the engine's own
  (synchronous replication, self-demotion) plus the fence.

## Consequences

### Positive

- The direct-member path that lost four of F-ha-21's writes no longer exists for
  apps, for any engine.
- A new HA engine has a checklist it cannot skip: a reporter, a mode, a fence
  (or a fenced protocol), advertised member names, and the lost-write test.
- Internal direct access is a short, named list the resolver enforces.

### Negative

- Nodes that cannot serve a role endpoint can no longer run apps linked to a
  proxy-mode cluster. Today those apps run with member addresses; after this,
  they are placed elsewhere or refused with the reason. Docker-in-a-VM
  development setups with HA clusters are the main case.
- Apps deployed before the change keep their member-listing variables until
  they are redeployed. The console lists them (migration step 4).
- Redis gains a per-service mode setting that operators have to understand.

## Migration plan

1. **Land #2326** (and #2323 under it). The fence is a prerequisite for every
   later step.
2. **`WriteFence` trait** around #2326's PostgreSQL scripts; the switchover
   driver and write guard call the trait. No behaviour change.
3. **Connection mode on the reporter**; PostgreSQL returns `Proxy`.
4. **Placement instead of fallback.** Turn `primary_endpoint_served_everywhere`
   into per-node eligibility with a visible reason. New deployments get the
   endpoint-only variables. The console lists deployments still holding member
   addresses, with "Redeploy to follow switchovers safely".
5. **Purposes in the resolver** (ADR-126 step 3): every direct caller declares
   one; `Purpose::App` with a member is refused. The data browser moves to
   `Interactive`.
6. **MongoDB advertises its member name** in `rs.initiate` (single-member sets
   included), and drops `directConnection=true` once the name resolves wherever
   the app runs. Then a multi-member replica set, in `ClientDiscovery`, behind
   D6.
7. **Redis Sentinel**, `Proxy` by default and `ClientDiscovery` per service,
   behind D6; it is also the engine that proves ADR-127's boundary.
8. **Garage** across nodes in `AnyMember`, advertising member names, behind D6.
