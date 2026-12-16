<!--
SPDX-FileCopyrightText: 2024-2026 Temps Contributors
SPDX-License-Identifier: MIT OR Apache-2.0
-->

# ADR-127: PostgreSQL HA apps reach the primary only through the stable endpoint

**Status:** Accepted
**Date:** 2026-12-08

**Supersedes in part:** [ADR-011](./011-internal-dns-ha-databases.md) (§6: apps
get the stable primary endpoint, not `<svc>.temps.local` with
`target_session_attrs=read-write`; ADR-011's "same machinery for Redis Sentinel
and Mongo ReplicaSet" is left to the ADR that adds the second HA engine, see
[Later](#later))

## Context

### How a linked app reaches a PostgreSQL HA cluster today

`build_cluster_env_vars` and `cluster_app_env_vars`
(`crates/temps-providers/src/services/manager/env_vars.rs`) give a linked app:

- `POSTGRES_URL`: a multi-host URL with the node's stable primary endpoint
  (`temps-node.internal:<port>`, `crates/temps-network/src/primary_endpoint.rs`)
  **first and every running data member after it**, with
  `target_session_attrs=read-write` (`crates/temps-providers-postgres/src/app_connection.rs`);
- `POSTGRES_PRIMARY_URL`, `POSTGRES_HOST`, `POSTGRES_PORT`: the endpoint alone.

That holds only while `primary_endpoint_served_everywhere` is true: the control
plane (if it runs apps) and **every** active or draining worker report listening
on the cluster's port, and workers can reach every member the control plane
runs. If one node does not (Docker in a VM, an agent older than the endpoint, a
node still starting, network policy enforced on the control plane, a
control-plane member published on loopback only), every app of that cluster
gets member addresses instead, and `POSTGRES_PRIMARY_URL` names the member the
monitor called primary at deploy time, which does not follow a switchover.

### F-ha-21: acknowledged writes lost in a switchover

In multi-node test round 5, pg_auto_failover's monitor raced itself during a
planned switchover. The old primary stayed writable for the 30 s demote
timeout, and the standby was promoted without those writes: **10 acknowledged
writes were lost**. Four of them went through the member list in
`POSTGRES_URL`, after the endpoint had already stopped forwarding to the old
primary. `target_session_attrs=read-write` skips only a member whose
`default_transaction_read_only` is on, and nothing had turned it on.

The cause was the HA layer plus the connection string Temps gave the app, not
the app. #2323 and #2326 fence the old primary before promotion (a `pg_hba.conf`
block, `default_transaction_read_only = on`, sessions terminated, catch-up
checked), and #2344 lifts a fence once its member is a standby or the settled
primary (F-ha-22, F-ha-23). Round 6 ran **59 switchovers with 0 acknowledged
writes lost**, including the round-5 trigger.

The member list stays a second way to write, whose safety depends on the fence
and on a libpq-only client feature. It is also what a node that cannot serve
the endpoint falls back to for every app of the cluster.

### Two primaries resolve to one

When the monitor shows two primaries (mid-failover), `writable_primary` in
`crates/temps-providers/src/externalsvc/postgres_role_reconciler.rs` picks the
lowest node id, and the endpoint and `primary.<svc>.temps.local` follow it
(`drafts_pick_lowest_nodeid_when_two_primaries_visible`). Either one may be the
member that is demoting. With no writable primary the forwarder already holds
new connections for `ForwarderSettings::no_primary_wait` (5 s) and then closes
them; apps give up connecting after `PGCONNECT_TIMEOUT` (3 s,
`CONNECT_TIMEOUT_SECS`).

### F-ha-19: an agent restart drops the endpoint's firewall rule

`keep_reachable` (`crates/temps-network/src/primary_endpoint/host_access.rs`)
builds the host-firewall allow-list from `slot.bound_ports()`, the ports the
forwarder has bound so far. Right after the agent starts that set is empty, so
the first pass removes the rules the previous run left; about 5 s later they
come back. Under a host firewall that drops by default, apps on that node cannot
reach the primary in between (3–5 s write gaps per agent restart in round 5).

### What managed services do

None of them guess between two primaries or let two copies take writes; all
accept a short write pause instead. AWS RDS Multi-AZ repoints a DNS name
(typically 60–120 s; under 35 s for Multi-AZ DB clusters); Aurora fails reads
and writes until a replica is promoted (under 60 s, often under 30 s); RDS
Proxy keeps one address and queues requests while there is no writer; Google
Cloud SQL moves the same IP (about 60 s); Azure Database for PostgreSQL blocks
application writes before it promotes the standby in a planned failover
(60–120 s). A Temps switchover takes about 3.5 s.

## Decision

### D1. Apps get the stable endpoint and nothing else

For every deployment, preview, sandbox and command cron linked to a PostgreSQL
HA cluster, `POSTGRES_URL`, `POSTGRES_PRIMARY_URL`, `POSTGRES_HOST` and
`POSTGRES_PORT` name the node's endpoint, `temps-node.internal:<cluster port>`,
and no member. `POSTGRES_URL` keeps `target_session_attrs=read-write` and
`tcp_user_timeout`, so a target that turned read-only behind the endpoint fails
the connection instead of handing out a read-only session. The member-snapshot
form of `POSTGRES_PRIMARY_URL` (`healthy_writable_primary_nodename` at deploy
time) is removed.

Two code paths build these variables, and both change:

- `cluster_app_env_vars` (`crates/temps-providers/src/services/manager/env_vars.rs`)
  for deployments, previews and command crons;
- `PostgresSandboxAccess::issue` (`crates/temps-providers/src/sandbox_access.rs`)
  for linked sandboxes. Today it lists the cluster's running data members on the
  control plane by container name, reached over the sandbox's Docker network.
  After this change it names the endpoint of the node the sandbox runs on. That
  needs the sandbox runtime to map `temps-node.internal` to that node's
  endpoint and the endpoint's firewall rule (D5) to admit the sandbox network as
  well as the app network. A sandbox host that does not serve the endpoint is
  not eligible (D3): sandbox access to the cluster is refused with the reason,
  never issued with member addresses.

  Two more sandbox contracts change with it:

  - *Which clusters can be linked.* `service_supports_sandbox`
    (`crates/temps-sandbox/src/services/sandbox_service/links.rs`) allows a link
    only when `PostgresSandboxAccess::containers` returns a member to attach to
    the sandbox's data network, and that list holds control-plane members only.
    A cluster whose data members all run on other nodes is refused today, and
    changing `issue` alone would leave it refused. For an HA cluster the test
    becomes "the sandbox's host serves this cluster's endpoint", wherever the
    members run, and `containers` returns no member: the sandbox reaches the
    endpoint, not the members' containers, so none is attached to its network.
  - *Revoking access on unlink.* Unlinking revokes access today by taking the
    member containers off the sandbox's private network
    (`unlink_services` → `rebuild_network`), which also drops its open
    connections. With no member attached, that removes nothing, so endpoint
    access is scoped to the link instead: linking adds a firewall rule admitting
    that sandbox's network to that cluster's endpoint port, and unlinking (one
    service or the whole project) removes the rule and closes the endpoint's
    forwarded connections that came from that network. Without the rule the
    sandbox cannot reach the endpoint at all, so a connection opened before the
    unlink ends and credentials it copied are of no use from it. A sandbox with
    no link to the cluster never has a rule to its endpoint.

    Revocation stays at the network, per sandbox, as it is today; the database
    role is not disabled on unlink. That role is not per sandbox: every sandbox
    linked through the same project gets the project namespace's role and
    database (`issue_sandbox_runtime_env` → `SandboxNamespace::project`), so
    disabling it, or ending its sessions, would cut off the project's other
    linked sandboxes, and their next credential refresh would turn it back on.
    Only a sandbox linked to the cluster directly has a role of its own.
  - *The URL's parameters.* The sandbox `POSTGRES_URL` carries no query string
    today, on purpose (`a_cluster_url_names_only_the_writable_member` asserts
    it), and the variables are resolved again on every command, so a change
    reaches running sandboxes without a redeploy. D1 does **not** add
    `target_session_attrs` or `tcp_user_timeout` to it: drivers that send
    unknown URL parameters to the server as settings (some asyncpg versions do)
    would fail every connection with `unrecognized configuration parameter`.
    The sandbox URL stays a plain single-host URL naming the endpoint, and it
    relies on the endpoint and the fence so that no write lands on the wrong
    copy: the endpoint forwards only to the one unfenced primary (D2), and the
    fence makes a stepping-down primary refuse writes. That is not a promise of
    a read-write session. A worker cut off from the control plane keeps its
    last target (an endpoint time-to-live is a rejected alternative below), so if a switchover happens during
    the outage, its endpoint can forward a sandbox to the member that is now a
    standby. The sandbox then gets a read-only session, and its writes fail
    with PostgreSQL's read-only error until the worker reconnects and learns
    the new target. Writes fail loudly; none is lost. An app's
    `target_session_attrs=read-write` turns the same case into a failed
    connection instead. A cluster-linked app's URL already carries both
    parameters today; D1 keeps them and changes only the hosts.

A cluster whose endpoint has no port (no monitor port recorded) gives apps no
URL and the deploy is refused with that reason, as a cluster with no running
data member already is.

### D2. No target unless exactly one primary

The endpoint forwards only to a member that the monitor reports as the one
healthy primary, and that is not fenced. **Zero or several such members give no
target**: the endpoint holds new connections for `no_primary_wait` (unchanged,
5 s, longer than the client's own 3 s connect timeout), then closes them, and
`primary.<svc>.temps.local` is withdrawn until one primary is settled.
`writable_primary` stops choosing by node id, and the test that pins the old
choice changes with it.

The forwarder speaks no PostgreSQL, so the app sees a refused or timed-out
connection, not a message. The explanation goes where the operator looks: when
a cluster has had no target for more than 30 s, Temps raises a warning alarm on
the service and the cluster health names why ("two members report primary",
"the primary is fenced", "no healthy primary").

### D3. Placement instead of fallback

`primary_endpoint_served_everywhere` stops choosing between two URL shapes. It
becomes a per-node condition: a node is **eligible** for replicas of an app
linked to a PostgreSQL HA cluster when it serves that cluster's endpoint now
(`PrimaryEndpointTable::worker_serves` within `WORKER_SERVING_FRESHNESS`, or the
control plane's own slot without network policy enforced) and can reach the
cluster's members.

- Placement (`crates/temps-deployments/src/services/workload_placement.rs`)
  skips ineligible nodes, and the console says why on the node and on the
  deployment ("does not serve the primary endpoint of `orders`: Docker runs in
  a VM").
- A node that is only starting (no report yet) is waited for, within the
  deploy's existing placement timeout, before it is counted as ineligible.
- If no node is eligible the deploy fails with the reasons per node and what
  fixes each (upgrade the agent, open the port, publish the control-plane
  member beyond loopback). Apps never get member addresses as a fallback.

### D4. Apps deployed before this change keep working

Nothing is redeployed automatically: a redeploy restarts the user's workload,
which is theirs to schedule. A deployment does not record which variables it was
given, so the console lists, per cluster, the linked projects whose running
deployment was created before this change was applied (the time is recorded
once, when the release that implements D1 first starts). Each row has a
**"Redeploy to follow switchovers safely"** action. After the change no new
deployment can get member addresses, so the list only shrinks.
`warn_linked_apps_holding_member_addresses`
(`crates/temps-providers/src/services/manager/stale_member_links.rs`) keeps
naming them in the log after member changes until the list is empty.

### D5. The firewall rule comes from what should be served (F-ha-19)

The agent keeps, in an on-disk snapshot next to the DNS zone snapshot, the
ports its forwarder had bound when it last changed, and writes the allow-list
from that snapshot instead of from what the current process has bound so far:

- **On start** the first pass rewrites exactly the snapshot's rules, which are
  the ones the previous run left: a no-op, so apps keep reaching the primary.
  The forwarder then binds the snapshot's ports at once, before it contacts the
  control plane (connections wait for a target as in D2).
- **A port leaves the set** when the forwarder fails to bind it (another process
  holds it, which `bound_ports()` already excludes today) or when the control
  plane sends an authoritative list that omits it. A port joins only once it is
  bound. So the rule never stays open to a port another process owns beyond
  the forwarder's first bind attempt after a start.
- Between a start and that attempt the port has no listener, so the kernel
  refuses connections to it unless another process takes it in that moment, in
  which case the bind fails and the rule goes on the same pass.

### D6. The bar for any HA engine: the lost-write test

An engine is offered as an HA cluster only when its Docker suite passes the
lost-write test: a writer opens a new connection per write through exactly what
an app is given, during repeated switchovers with the engine's known race
injected where one is known, and no acknowledged write is missing afterwards.
`a_switchover_the_monitor_races_loses_no_acknowledged_write`
(`crates/temps-providers/src/externalsvc/postgres_role_reconciler/switchover_docker_tests/lost_writes.rs`)
is the template, with one gap: its writer connects to the members' direct
addresses (the fallback part of today's `POSTGRES_URL`), not through the stable
endpoint. PostgreSQL passes it for that path today. Once D1 lands, the writer
uses the URL `cluster_app_env_vars` builds, served by a `PrimaryEndpointServer`
fed by the reconciler, so the test covers the path apps actually take,
including D2's "no target" window.

### Load and memory

Nothing here is on a request path. D1 makes variables shorter. D2 removes a
branch from the reconciler's 5 s tick and adds one timestamp per cluster for the
alarm. D3 reads the in-memory serving table the control plane already keeps
(O(nodes)) once per placement. D5 adds a snapshot of a few hundred bytes per
node, written only when the endpoint list changes.

## Owner decisions (2026-12-08)

1. **When it is unclear which member is primary, writes pause** instead of Temps
   choosing one (D2). Managed services make the same trade, with longer pauses.
2. **Nodes that cannot serve the endpoint are skipped**, and a deploy is refused
   only when no node qualifies (D3). Apps are never given member addresses.
3. **Existing apps keep working**; the console lists them with "Redeploy to
   follow switchovers safely". No automatic redeploy (D4).
4. **PostgreSQL is the only HA engine for now.** Other engines may follow; the
   lost-write test (D6) is the bar, and their shared design is decided when the
   first one is built.
5. **Keep it small.** The broader design reviewed alongside this one (a general
   address resolver, an engine-neutral role interface, a reserved port range, a
   separate forwarder process, per-engine connection modes) is deferred, not
   rejected.

## Later

Not decided here and not scheduled. Each needs its own ADR when there is a
concrete need:

- **A second HA engine** (Redis with Sentinel, MongoDB replica sets, Garage
  across nodes). It decides how its apps connect (a stable endpoint, or the
  driver's own discovery), how members advertise their names (today's MongoDB
  replica set and Garage advertise `127.0.0.1`), and which parts of the
  PostgreSQL reconciler and forwarder it can share. It must pass D6 first.
- **A reserved port range for endpoints**, needed only once an engine without a
  pg_auto_failover monitor port has an endpoint. Its firewall hint and settings
  come with it.
- **The forwarder in its own long-lived process**, so an agent restart or
  upgrade stops closing forwarded connections.
- **One address resolver for every kind of caller** (apps, backups, restores,
  the data browser, crons), which today each pick addresses with their own code.
- **A PostgreSQL error message from the endpoint** when it has no target,
  instead of a closed connection.
- **A database login per sandbox** under a project's shared sandbox database,
  so a sandbox's credentials could be revoked on their own and not only its
  network path. It changes the sandbox credential model for every database
  engine, not only HA clusters.

## Rejected alternatives

- **Keep the member list in `POSTGRES_URL` and rely on the fence.** The fence
  works today, but the list is a second write path whose safety depends on it
  and on a libpq-only feature, and it is what every app of a cluster falls back
  to when one node cannot serve the endpoint.
- **Keep choosing the lowest node id with two primaries.** It picks the member
  that is demoting half the time, at the moment a wrong choice loses writes.
- **Give the endpoint a time-to-live, so a node cut off from the control plane
  drops its target.** A control-plane outage would become a database outage on
  every node. Safety against a stale target comes from the engine's demotion and
  the fence.

## Consequences

### Positive

- The path four of F-ha-21's lost writes took no longer exists.
- One node that cannot serve the endpoint no longer changes every app's
  variables; it only stops receiving those apps, and says why.
- Agent restarts no longer close the firewall to the primary.

### Negative

- Nodes whose Docker runs in a VM (Docker Desktop, Colima, and macOS workers,
  [ADR-090](./090-macos-workers.md)) can no longer run apps linked to a
  PostgreSQL HA cluster; an install whose only app nodes are such nodes gets a
  refused deploy with the reason.
- A brief ambiguity in the monitor becomes a few seconds of failed connections
  that used to reach whichever member had the lower id.
- Apps deployed before the change keep their member list until the user
  redeploys them.

## Implementation plan

Each step ships with its tests, and the switchover Docker suite (including D6's
test) passes after each.

1. **No guessing (D2).** `writable_primary` returns `None` for zero or several
   primaries; the drafts test changes to "two primaries give no target"; the
   30 s alarm and the cluster-health reason.
2. **Firewall from the last bound ports (D5).** On-disk snapshot, apply on
   start, bind its ports at once, shrink on a failed bind or an authoritative
   list. Tests: `keep_reachable` started with no bound ports and a snapshot
   holding one removes nothing; a snapshot port another process holds is
   removed after the bind fails.
3. **Placement (D3).** Per-node eligibility in placement, the reasons on the node
   and the deployment, the refusal when none qualifies. It ships **before** D1:
   while apps still get the member fallback, skipping nodes that do not serve the
   endpoint costs nothing, whereas endpoint-only variables on a node that does
   not serve the endpoint would leave the app with no database. If the two
   cannot ship in that order, they ship in one release.
4. **Endpoint-only variables (D1)** in `cluster_app_env_vars` and
   `PostgresSandboxAccess::issue`, the cut-over time recorded once, the sandbox
   runtime's `temps-node.internal` mapping and firewall rule, the sandbox
   refusal on a host that does not serve the endpoint, and the sandbox link
   gate keyed on the endpoint instead of local members, and the link-scoped
   endpoint rule with its revocation on unlink. Tests assert no member
   host in any variable from either path; the sandbox URL still has no query
   string; a cluster whose members all run on other nodes can be linked from a
   sandbox host that serves its endpoint, and is refused with the reason from
   one that does not; unlinking a sandbox whose only link is an HA cluster
   removes its endpoint rule and ends a connection it had open; with two
   sandboxes linked through one project, unlinking one ends its connection and
   leaves the other connected and able to reconnect; and the
   lost-write test's writer switches to the app's
   URL through the endpoint (D6).
5. **Existing apps (D4).** The per-cluster list and the redeploy action in the
   console.
