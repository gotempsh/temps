<!--
SPDX-FileCopyrightText: 2024-2026 Temps Contributors
SPDX-License-Identifier: MIT OR Apache-2.0
-->

# ADR-143: Public TCP and UDP ports for deployments

**Status:** Accepted (phase 1 implemented; phase 2 needs its own spike and ADR)
**Date:** 2026-12-31
**Builds on:** [ADR-055](./055-workload-plane-and-runtime-drivers.md) (§8 pinning, §10 `tcp`/`udp` ports, §12 volumes), [ADR-085](./085-pluggable-health-probes-for-workers.md) (probes without HTTP), [ADR-118](./118-workload-capabilities-written-once.md) (capabilities are written once), [ADR-135](./135-host-policy-file.md) (host policy file)

## Summary

An environment can **claim** a TCP or UDP port on one server, and clients connect to that server directly. The traffic does not pass through the Temps proxy. The first user is a dedicated game server; the same feature serves MQTT brokers, voice servers and any other protocol that is not HTTP.

- The feature is off unless the server is started with `TEMPS_PUBLIC_PORTS_ENABLED=true`.
- Once it is on, an administrator opens a pool of ports per server. Nothing is open by default.
- A claim is unique per server, transport and port, and is checked before anything is deployed.
- An environment with a claim runs one replica, pinned to that server, and is redeployed by stopping the old container before starting the new one.
- Phase 1 covers Compose first, then Dockerfile and image deployments, and publishes the port with Docker. Phase 2 may move forwarding to nftables rules Temps owns, for cutover without downtime and IP allowlists.

## Context

Users want to run game servers on Temps. Those need a fixed public port, often UDP, that the game client can be told about. Temps routes HTTP only.

### What the code does today

| Area | Today | Where |
|---|---|---|
| Image deployments | One published port, always TCP, bound to loopback or the node's private address. | `replica_port_mappings` in `crates/temps-deployments/src/jobs/deploy_image/replica.rs` |
| Dockerfile `EXPOSE` | UDP entries are skipped when the port is detected. | `parse_tcp_port` in `crates/temps-presets/src/dockerfile_expose.rs` |
| Compose | A port published on another address is moved to a random loopback port, because it "must bind to 127.0.0.1 so traffic cannot bypass the Temps proxy". | `rewrite_published_ports` in `crates/temps-deployer/src/compose/normalize.rs` |
| Docker runtime | Refuses to default to an all-interfaces address, and honours an explicit `host_ip` and protocol per mapping. | `host_port_binding` in `crates/temps-deployer/src/docker/runtime.rs` |
| Workload spec | `PortSpec` already carries `Tcp`/`Udp`, and says a host port never belongs in it. | `crates/temps-workload/src/spec.rs` |
| Ingress endpoints | The `protocol` column allows `tcp`, not `udp`. A unique index allows one endpoint per owner and path prefix. | `m20261022_000008_ingress_endpoints.rs` |
| Image redeploys | The new container starts and passes health checks before the old one is stopped. | `mark_deployment_complete.rs` |
| Compose redeploys | The old stack stops first, and is started again if the new one fails. | `give_back_previous_stack` in `deploy_compose.rs` |
| Stop timeout | Image deployments use `stop_timeout_seconds` (default 10). Compose always passes 30 seconds, which ignores that setting. | `stop_grace.rs`, `crates/temps-deployer/src/compose/lifecycle.rs` |

### The workaround today

An administrator can disable the `published_ports` check for a Compose project, which leaves its `ports:` as written. It is all or nothing: every service in the project may then publish anything on any address, two projects can want the same port and find out when Docker refuses it, and nothing shows which ports are open.

### What game servers need

- **A stable address.** Players save `play.example.com:7777`.
- **The player's IP address,** for bans and rate limits.
- **No added latency** per packet.
- **One process per world.** Two servers writing the same save corrupt it.
- **Time to save** before being stopped.

## Decision

### D0. The feature is off until the server's operator turns it on

`TEMPS_PUBLIC_PORTS_ENABLED=true` turns the feature on. It is off when unset, and a value that is not a boolean stops startup. Each process that creates containers reads it once at startup:

- On the **control plane** (`temps serve`), it enables claims and pools at all.
- On each **worker** (`temps agent`), it lets that server publish claimed ports. The worker reports it in its heartbeat, and a claim on a server without it is refused.

**Why a variable and not a column.** Runtime configuration is normally a column. This is host-level operator policy, like `TEMPS_TRAEFIK_DISCOVERY_ENABLED` and `TEMPS_DOCKER_SOCKET_PROJECTS`: publishing a port bypasses the proxy's protections, so whether a machine may do it is decided by someone with a shell on it. A stolen administrator credential cannot turn it on. Everything finer (the pool, the claims) stays in the database. The variable goes in the "Host-level operator policy" table of [`environment-variables.md`](../reference/environment-variables.md) in the change that adds it.

**Turning it off again:**

- Temps creates no container with a public port. A deployment that needs one is refused before the running container is stopped.
- Containers already running keep their open ports, because turning the variable off must not stop a live game. The startup log and the console list each port still open.
- Removing a claim still works, and is how those ports are closed.

### D1. A claim is its own record

A new table, `workload_public_ports`, holds one row per claimed port:

| Column | Meaning |
|---|---|
| `workload_kind`, `workload_id` | `WorkloadRef`; for an environment, `deployment/<environment id>` |
| `environment_id` | Set for an environment; when it is deleted, the row goes with its last container (D9) |
| `node_id` | The server that holds the port; `NULL` is the control plane, and the API says `0`. The row goes with the server |
| `transport` | `tcp` or `udp` |
| `public_port` | What clients dial |
| `container_port` | Where the process listens |
| `service_name` | The Compose service; empty for an image deployment |
| `name` | A label, such as `game` or `query` |
| `state` | `pending`, `active`, `failed` or `releasing`, with a reason |

`UNIQUE (COALESCE(node_id, 0), transport, public_port)` makes the database settle a race between two projects. The loser gets a `409`. It names the owning project only to callers who may read that project; anyone else is told the port is taken.

A game that uses one number for both transports has two rows. The form offers "TCP and UDP" and creates both in one transaction.

This is not a row in `ingress_endpoints`: that table holds one endpoint per environment and path, routed by hostname, with access policies the proxy evaluates. None of that applies to a port the proxy never sees.

The logic goes in a new crate, `temps-workload-ports`, keyed by `WorkloadRef`. Environments get the only adapter in this ADR.

### D2. An administrator opens a pool per server

Each server has a list of port ranges it may give out, and the local address to publish on. They are a row in `public_port_pools`, one per server, next to the address clients are given. **The pool is empty by default**, so upgrading opens nothing.

- The console suggests `20000-29999`, and an administrator can add single ports such as `25565` or `7777`.
- A range may not include a port Temps or the server uses: 22, 80, 443, the agent, the internal proxy, the mesh and overlay ports, or any port already bound.
- A range may not overlap the server's ephemeral range (usually `32768-60999`). Temps takes replica ports from there, so a claimed port could be taken while its game is stopped.
- Database clusters use port blocks from 6000 upwards (ADR-098). Their allocator must skip claimed ports, and a claim must skip theirs.
- Shrinking a pool below an existing claim is refused, listing the claims.
- The publish address cannot change while a container publishes a port on it: the container would stay on the old address while the console shows the new one.
- A save carries the revision of the pool it was made from. If somebody else saved in between it is refused, and the console shows what is saved now.
- A server that only builds images or only passes web traffic on runs no projects, so it has no pool to open.

The publish address defaults to that of the interface holding the default route, as worker ingress does. It is never `0.0.0.0`. The address shown to players is separate, because on many clouds the public address is not on the interface. A server whose address Temps cannot tell opens no ports until an administrator sets one.

### D3. Traffic goes straight to the container

Phase 1 adds the claimed port to the container's bindings, with the server's publish address as an explicit `host_ip`. The HTTP port, if there is one, stays private as today.

This keeps Temps out of the packet path: no per-packet work, no session table and no channel to saturate. On Linux, Docker forwards IPv4 in the kernel and the container normally sees the player's address.

Limits in phase 1:

- **IPv4 only.** Docker relays IPv6 to an IPv4-only container network through a userspace process, which hides the client's address.
- **Docker Desktop** does not reliably keep client addresses. It is fine for trying the feature.
- **Host firewalls.** Docker's own rules can admit traffic that `ufw` appears to block. The console says so beside the pool.

Code that infers the HTTP port from "the container's published port" must be told which one it is. `readiness.rs`, for example, takes the lowest published host port. With a claim there can be several, and the wrong one would be probed or routed.

### D4. One replica, pinned to its server

An environment with a claim runs exactly one replica on the claim's server.

- The first claim writes its server into the environment's `target_nodes`, the setting people already use to pin one, so scheduling and drains need no second rule. Removing the last claim leaves the pin: the data is on that server.
- Setting `replicas` above 1, choosing another target server, or enabling scale-to-zero is refused with the reason. Only an HTTP request wakes a sleeping environment, so a player could never wake one. The reverse is refused too: a claim on an environment that already has those settings.
- A Compose stack has a recorded server of its own. The claim and that record are read and written under the same lock, so neither can name another server than the other.
- Failover does not move it. If the server goes offline, the environment stays down and the alarm says why.
- Preview environments cannot hold claims, and copying an environment does not copy them.

### D5. Stop the old container, then start the new one

Two containers cannot hold one port, and two game servers must not share one world. An environment with a claim is therefore redeployed in this order:

1. Build or pull the image, and check the claim, the pool and the server. A failure here leaves the running container alone.
2. Record that the switch has started, so a control plane restarted midway knows what to finish.
3. Stop the old container and wait for it to save and exit (see below).
4. Start the new container and run its health check.
5. On success, remove the old container. On failure, remove the new one and start the old one again.

A rollback brings back the settings of the version it returns to, except that it runs one replica while the environment has a claim.

Compose already works this way. **Image deployments do not**, and this is the largest piece of work in phase 1.

**Recovery.** What was stopped is written to `public_port_handovers` before it is stopped. When a deployment fails, or a restarted control plane finds a switch that nobody finished, Temps starts the recorded containers again, unless a later deployment has taken over. If they do not start, or exit right away, the record stays, the claim says why, and each recovery pass tries again. A container that is still saving is waited for first: a cancelled deployment or a restarted control plane does not interrupt a stop that has begun. A later deployment takes the record over even when it finds nothing running to stop. Only containers of the environment's current deployment are ever started.

**Compose** keeps its own rule for what it gives back. A new stack that Compose could not create gives the old one back. Once one of the new stack's containers has started, the old stack is not started again, because both would write the same volumes.

**Stop timeout.** With a claim, the default is **60 seconds** instead of 10. A value set on the environment or project still wins, up to 3600. A server that exits sooner is replaced sooner, so the longer default only costs time when a process hangs. Compose uses the same value in place of its fixed 30 seconds: Temps writes it into the service as `stop_grace_period` and as the label `sh.temps.stop_timeout`, which is how long a later stop of that container waits, also on a worker that did not start it. If the timeout runs out and the process is killed, the deployment log warns that unsaved data may be lost.

The console states the downtime before the first claim, with the stop timeout next to it. Restarting the old container does not undo changes the new version made to the save, so the console recommends a backup before an upgrade.

### D6. Health checks

The existing kinds are enough: `http`, `tcp`, `process` and `exec`.

- With an HTTP port, nothing changes.
- With only claimed ports, the default is `process`: the container must stay up for `stable_for` seconds.
- A Compose service without a health check has to answer on the ports its file publishes. Its claimed ports are not asked: they are not on loopback, and the control plane may not be able to reach the address they are on.
- `exec` is recommended for a real check, such as a query tool in the image.
- There is no UDP check. A server that ignores an unknown packet looks the same as one that is down.
- `health.type: tcp` uses the HTTP port when there is one, and otherwise the first claimed TCP port, on the address it is published on.
- Once the last claimed TCP port is removed, `health.type: tcp` has nothing to connect to. The deployment that closes the port, and later ones of that environment, check that the container stays up instead and say so in the log. Failing would keep the port open, and a rollback or a failover cannot be edited first. A worker that never had a public TCP port still fails, and so does an app whose last running version had a web port, because it would lose its route.
- A removed port stays in the image's `EXPOSE`, where a later deployment would take it for the web port. So each deployment's health record lists the container ports that are public or were, and those are not guessed as the web port. An app that does serve HTTP there says so with the port in its settings.
- The continuous health monitor connects to the web port only. With `tcp` and no web port it watches the container.
- `tcp` on a claimed port is weak where Docker's userspace relay accepts connections before the process listens. The form says so.

### D7. Compose, then Dockerfile

Both are part of phase 1. Compose is built first because it already stops before it starts.

**Compose.** A claim names a service and a container port. Temps writes that one binding into the stack and moves every other published port to loopback, as today.

The `published_ports` check stays enforced. It accepts exactly the bindings Temps wrote for this environment's claims and nothing the author wrote. A failed stack that holds a claimed port is kept for diagnosis like any other, and like any other it is stopped first, so it publishes nothing.

Temps adds the binding in an override file of its own, after the author's files, and only for the service that was claimed. A claim on a service that does not exist, or that uses another container's or the host's network, is refused before the running stack is stopped.

**Dockerfile and prebuilt images.** These share one deployment path, so both are covered. A claim names the container port. `EXPOSE` entries, UDP included, are offered as suggestions in the form, except the app's own port, which the proxy serves; they never open a port by themselves. They are read from the image that runs, so they appear after the first deployment, and for an image on the control plane. An image with only claimed ports and no HTTP port is accepted and gets no HTTP route.

### D8. What protects a public port, and what does not

The proxy's protections **do not apply**: TLS, password, sign-in, IP rules, rate limits, Shield, geo rules and request logs. When a project has any of these turned on, the console lists them by name and asks for confirmation before creating the claim, and the API requires the same acknowledgement.

- **The gate.** Nothing below applies until the operator sets the variable in D0.
- **Permissions.** Reading claims needs `EnvironmentsRead` and changing them `EnvironmentsWrite`, both scoped to the project. Opening a pool needs `SystemAdmin`. A claim from an open pool needs no approval of its own: the operator allowed the server and the administrator chose the ports. All writes are audit-logged.
- **Host policy.** A new capability, `public_ports`, makes a server refuse claims even when the variable in D0 is set: a denial wins over a grant, as it does for the Docker socket. It is checked in the handler and again where the container is created, on the worker too. A server that already pins `published_ports` denies `public_ports` as well, so an existing pin does not become weaker on upgrade.
- **Network policy.** Workload rules still apply. A claim is not a way around a rule that blocks inbound traffic; the claim reports the conflict.
- **DDoS.** Temps cannot absorb one, and the server's address is public. The documentation says so and suggests a provider with network-level protection.

### D9. Opening and closing

Docker fixes bindings when it creates a container, so:

- **Adding or changing** a claim takes effect at the next deployment. It is `pending` until then, and the console offers to redeploy.
- **Removing** a claim must close the port, not wait. Temps deploys the environment's current version again without the binding, unless a newer deployment is already under way: that one leaves the port out, and is not cancelled to repeat the version before it. A claim that the deployment under way is itself opening cannot be removed until it ends. A claim that no container publishes is freed at once. The claim is `releasing`, and the port cannot be reused, until the server confirms the binding is gone. If Temps stops before it asked for that deployment, it asks again when it starts.
- **Deleting the environment** frees the ports that nothing ever published at once, and the others when its last container is gone. Tearing an environment down keeps the port of a container that could not be stopped.

### D10. What the user sees

The environment's network settings gain a **Public ports** section, "Let players and other clients connect directly over TCP or UDP".

- **Turned off:** the section is still shown. It says public ports are off on this server and gives the variable to set and the service to restart.
- **No pool:** it shows an example, says "No ports are open for projects on this server", and links to the server's pool. The API backs this with `configured`, `reason` and `setup_path`.
- **Set up:** each claim shows the address to give players, its state, the DNS record needed and a reminder to open the port in the cloud firewall.
- **DNS:** the record must point at the server itself, unproxied. Cloudflare's standard proxy and tunnels do not carry this traffic. The console says which record to create. *Follow-up:* creating it where Temps manages the zone.
- **Reachability:** "Open" means that the running container publishes the port, not that it was reached. For UDP the console says "Temps cannot confirm UDP from outside". *Follow-up:* testing TCP from outside, with the result saying where the test ran from.
- **Server page:** its pool, and which project holds each port.

The CLI has the same operations.

## Phase 2: forwarding rules Temps owns

Temps would publish the port privately and forward the public one with its own nftables rules, as ADR-098 does for the internal proxy.

| | Docker binding (phase 1) | nftables rules (phase 2) |
|---|---|---|
| Works on | Every Docker host | Linux, with permission to change the firewall |
| Deploys | Brief downtime | New players reach the new version; current sessions finish on the old one |
| Change a port | Recreate the container | Replace a rule |
| IP allowlist | No | Yes |

It only helps games that can run two versions at once, so stop-then-start stays the default for anything with a volume.

**It needs a spike first.** Not yet known: whether the rules work alongside the filters recent Docker versions install for unpublished ports, how long idle UDP sessions stay tracked, and what happens when Docker rewrites its rules. Phase 2 gets its own ADR if the spike succeeds.

## Alternatives considered

| Alternative | Why not |
|---|---|
| Relay TCP and UDP through the Temps proxy | Every packet costs CPU on a one-core server, the game sees the proxy's address, and restarting Temps drops every match. |
| Let projects disable the Compose check themselves | No claim, no pool, no visibility, and it opens every service in the stack. Image deployments stay unsupported. |
| `network_mode: host` | The container reaches every service on the server's loopback and can take any port. |
| Add `udp` to `ingress_endpoints` | One row per environment and path, and access policies that would not be enforced. |
| Gate the feature with a database setting | Any administrator credential could turn it on. See D0. |
| Always assign a random port | Many clients assume the game's default port. Assignment stays available when no port is given. |
| Declare public ports in `.temps.yaml` | A git push could then open a port on a server. Claims are made in the console, API or CLI; a repository declaration can be added later. |

## Consequences

**Good**

- Game servers and other non-HTTP services run without disabling a security check.
- Port clashes are found before a deploy, and every open port is visible with its owner.
- Nothing is added to the proxy's request path. The cost is one row per claim.

**Bad**

- Deployments with claims have downtime.
- A pinned environment is down while its server is down.
- Stop-then-start is a second rollout order for image deployments, with its own recovery path to maintain.
- Users can expose a service with none of the proxy's protections. D8 makes that explicit but does not prevent it.

**Existing limit: saved worlds.** An image deployment can mount a volume only on the control plane, and only with `workload_mode` set to `enforce` (`volumes_blocker`). Until that changes, a game that needs a persistent world on a worker has to use Compose. The console says so when a claim is made. `enforce` mode itself hands containers to another scheduler, which does not stop the old one first, so an environment in that mode cannot hold a claim yet. In practice a game that needs a persistent world uses Compose, on any server.

## Out of scope

- **One server per match.** Starting a server on demand, giving it a port and handing it to a matchmaker is a different product.
- **Port ranges per claim, SRV records and IPv6.** Added when someone needs them.
- **Public ports for sandboxes and managed services.** The crate allows an adapter; databases need the TLS and IP rules ADR-055 §11 requires first.

## Rollout

1. **Gate, claims and pools:** the variable, tables, service, permissions, host policy, API. No container changes.
2. **Compose:** claimed bindings, and the configured stop timeout.
3. **Dockerfile and images:** stop-then-start with recovery, then claimed bindings and `EXPOSE` suggestions.
4. **Console and CLI,** alongside steps 2 and 3. The feature is announced once both Compose and Dockerfile work.
5. **Phase 2 spike.**

### Tests that decide whether it is done

Container tests run for both Compose and Dockerfile deployments.

- With the variable unset, claims are refused and no container gets a public port, on the control plane and on a worker.
- After the variable is turned off, a running game stays reachable, its redeploy is refused without stopping it, and removing the claim closes the port.
- A process that takes 40 seconds to save exits cleanly on redeploy with the default settings.
- Two environments claim one port at the same time: one succeeds, one gets `409`. The same number on the other transport succeeds.
- A container echoing TCP and UDP is reached on the claimed port, on the control plane and on a worker, and sees the client's address on Linux.
- A new version that fails its health check leaves the old one running and reachable.
- The control plane is killed between stop and start, and one version is running after it restarts.
- A removed claim stops answering before the port can be claimed again.
- A worker whose policy denies `public_ports` refuses the container even when the control plane asks for it.
- A Compose file's own `0.0.0.0` binding is still moved to loopback beside a claimed port.
- An environment with an HTTP port and claims still gets its health check and route on the HTTP port.

## Decisions from review

1. **The feature is gated by an environment variable** (D0). Within that gate, `EnvironmentsWrite` is enough to claim a port from a pool an administrator opened.
2. **Compose first, and Dockerfile too.** Both are in phase 1 (D7).
3. **The safest stop timeout:** 60 seconds by default with a claim (D5).
