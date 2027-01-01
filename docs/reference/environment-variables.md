<!--
SPDX-FileCopyrightText: 2024-2026 Temps Contributors
SPDX-License-Identifier: MIT OR Apache-2.0
-->

# Environment variables (contributor reference)

The variables the `temps` binary reads, and why each one is an environment
variable at all. The operator-facing guide, with examples, is the
[Environment Variables Reference](./environment-variables/page.mdx).

**Policy** (the full rule is in [`AGENTS.md`](../../AGENTS.md#configuration-is-a-column-not-an-environment-variable)):
runtime configuration is a column on the entity it configures, never a new
environment variable. The only exceptions are bootstrap values needed before a
database connection exists (`TEMPS_DATABASE_URL`, `TEMPS_DATA_DIR`,
`--license-path`) and one-shot first-boot inputs that are consumed once and then
persisted and audit-logged. `std::env::{var, var_os}` are `disallowed-methods`
in `clippy.toml`; a legitimate read carries
`#[allow(clippy::disallowed_methods, reason = "bootstrap: ...")]` on the narrowest
item. Adding a row to the tables below needs that justification in review.

## Bootstrap and listener configuration


All use `TEMPS_` prefix:

| Variable | Default | Required |
|---|---|---|
| `TEMPS_DATABASE_URL` | -- | No. `serve`, `proxy` and `setup` need a database URL from this, `--database-url`, `TEMPS_DATABASE_URL_FILE` or the `temps_database_url` credential; admin commands also fall back to the installed service's URL |
| `TEMPS_ADDRESS` | `127.0.0.1:3000` | No |
| `TEMPS_TLS_ADDRESS` | -- | No |
| `TEMPS_CONSOLE_ADDRESS` | -- | No |
| `TEMPS_CONSOLE_INGRESS_ADDRESS` | random loopback port (`temps serve`) | No -- listener serving only the console's public routes (ADR-051). Bootstrap config like `TEMPS_CONSOLE_ADDRESS`; set it only in split topology, identically on `temps serve --role=console` and `temps proxy`. Always an address of its own: never reuse `TEMPS_CONSOLE_ADDRESS`, which also serves MCP |
| `TEMPS_DATA_DIR` | `~/.temps` | No |
| `TEMPS_LOG_LEVEL` | -- | No |
| `TEMPS_DB_STARTUP_WAIT` | `120` | No -- seconds `temps serve` keeps retrying an unreachable database at startup (exponential backoff, one log line per attempt) before it exits; `0` tries once. Bootstrap-time: it is read before any database connection exists. |

Set by systemd, never by an operator or by Temps:

| Variable | Default | Required |
|---|---|---|
| `LISTEN_PID`, `LISTEN_FDS`, `LISTEN_FDNAMES` | unset | No -- the `sd_listen_fds(3)` protocol a `.socket` unit uses to pass listening sockets to the service ([ADR-017 amendment](../adr/017-split-proxy-console-processes.md#amendment-2026-12-30-systemd-holds-the-console-listeners)). Bootstrap: the sockets have to be claimed before any thread or child process exists, and there is no other channel the variables could arrive through. Read once at the start of the process, honoured only when `LISTEN_PID` is this process, and removed from the environment so that no child inherits them. They carry sockets, not configuration: which addresses the console listens on is still decided by its flags |

## Host-level operator policy and debug toggles

These are not bootstrap config and not per-tenant: each entry says why it is host-level operator policy (or a debug aid) rather than a per-record setting. They are not a precedent: new runtime configuration is a column, never a new variable.

| Variable | Default | Required |
|---|---|---|
| `TEMPS_DEPLOYMENT_KEEP_TEMP_FILES` | unset (clean up) | No -- set to any value to keep the `<data_dir>/deployment-scratch/deployment-*` directories after a deployment finishes or fails, for inspecting a build/download issue. Restart the server to change; the kept directories are then yours to remove: on Linux, `kept-directories.json` in the same directory lists them once the variable is unset; elsewhere nothing lists them. Build contexts and image transfers are removed regardless. While it is set, nothing that older versions left in `/tmp` is removed either. |
| `TEMPS_ALLOWED_POSTGRES_DOCKER_IMAGES` | unset (built-in list only) | No -- comma-separated PostgreSQL images this instance may additionally pull and run, e.g. `postgis/postgis:18-3.5,registry.internal:5000/team/pg:18`. **Additive**: it extends the built-in allowlist in `crates/temps-providers/src/externalsvc/postgres/config.rs` and can never shrink it, so a typo cannot strand existing services. Matching is exact -- no globs or prefixes -- so each entry needs a `:tag` or `@sha256:` digest. Deliberately host-level rather than an API setting: which images this machine may execute is operator policy. Restart the server to change. |
| `TEMPS_ALLOWED_MARIADB_DOCKER_IMAGES`, `TEMPS_ALLOWED_MONGODB_DOCKER_IMAGES` | unset (built-in list only) | No -- comma-separated **repositories** this instance may additionally accept as a restore-time `docker_image` override, e.g. `ghcr.io/acme/mariadb`. Restoring into a new service clones the source's root credentials into the new container, so the override is constrained to the source's own repository or a known-good one; these variables widen that set. **Additive** like the PostgreSQL variable above -- a typo can never block a restore that worked before. Unlike it, the unit is the repository rather than `image:tag`, because a restore must be able to retag (10.11 backup onto 11.4); a `:tag` in an entry is accepted and ignored. Restart the server to change. |
| `TEMPS_DISABLE_SELF_UPDATE` | unset (`false`) | No -- `true` is the environment form of `temps serve --disable-self-update`: the console's "Update now" is refused for the lifetime of the process, whatever the database toggle in Settings says. Exists so launchers that can only pass environment variables (a container started through an API) can rule the update path out; it is deliberately not a database setting, because anyone who can write settings could otherwise switch it back. Parsed by `parse_bool_setting` (`true`/`false`/`1`/`0`/`yes`/`no`/`on`/`off`, empty = `false`); any other value fails startup instead of being read as `true`. Restart the server to change. |
| `TEMPS_PRE_MIGRATION_BACKUP` | unset (`false`) | No -- `true` is the environment form of `--pre-migration-backup` on `temps serve` and `temps migrate`: dump the database to `<data dir>/backups/pre-migration/` before applying pending migrations, and refuse to migrate if the dump fails. Same value syntax as above. The console's "Update now" forwards the *flag* (not the environment) to its `temps migrate` child, so both paths agree. Restart the server to change. |
| `TEMPS_TRAEFIK_DISCOVERY_ENABLED` | unset (**off**) | No -- set to `true` to let this host adopt containers it did **not** deploy into the route table by reading their Traefik labels (`traefik.enable=true` + `traefik.http.routers.<n>.rule=Host(...)`), so an existing docker-compose / Coolify / Dokploy stack is routable with no changes to those containers. Deliberately host-level and opt-in: it changes routing for workloads that never went through Temps, so which containers this machine may adopt is operator policy, not a per-tenant API setting. Discovered routes never displace a deployment, custom route, custom domain, environment subdomain, or the console hostname, and containers carrying `sh.temps.deploy_id` are always skipped. Three limits follow from the labels being workload-controlled data: a `loadbalancer.server.port` label is only honoured when the container actually exposes that port (otherwise the router is dropped and logged -- an unvalidated label would let a container point a hostname at an arbitrary port on the Temps host); on a baremetal install (`DEPLOYMENT_MODE` unset/`baremetal`) the container must **publish** a host port, since there is no other address that reaches it and guessing the container port would land on an unrelated host service; and a container's `traefik...tls` label is recorded but never triggers certificate issuance by itself -- HTTPS for a discovered host is opt-in, via an explicit ACME request or an `acme.json` import through the `/traefik-discovery/routes/{host}/certificate` and `/traefik-discovery/tls/import` endpoints (see `docs/adr/077-discovered-route-tls-certificate-handling.md`). Discovered routes are also scoped to the network configured below: turn discovery off, or repoint it, and previously adopted routes stop being served on the next reload. See `crates/temps-deployer/src/traefik_discovery.rs`. Restart the server to change. |
| `TEMPS_PUBLIC_PORTS_ENABLED` | unset (**off**) | No -- set to `true` to let projects open TCP and UDP ports on this host that clients reach without the Temps proxy, for game servers, MQTT and other traffic that is not HTTP ([ADR-143](../adr/143-public-tcp-and-udp-ports.md)). Read once at startup by each process that creates containers: `temps serve`, where it turns the feature on at all, and `temps agent` on every worker that should open ports; a worker reports it in its heartbeat. It opens nothing by itself: an administrator still chooses the ports of each server (Worker nodes > the server > Networking, or `temps nodes public-ports set`), and a project claims one of them. Deliberately host-level rather than an API setting: an open port bypasses every protection of the proxy (TLS, sign-in, IP rules, rate limits, Shield), so a stolen administrator credential must not be able to start it. A host policy file that denies `public_ports`, or pins the `published_ports` Compose check, wins over it. Turning it off does not stop what runs: ports already open stay open until they are removed or their server stops, and a deployment that needs one is refused before the running version is stopped. Accepts `true`/`false`/`1`/`0`/`yes`/`no`/`on`/`off`; any other value fails startup. Restart the server/agent to change. |
| `TEMPS_DOCKER_SOCKET_PROJECTS` | unset (**no project gets the socket**) | No -- comma-separated **project slugs** this host grants `/var/run/docker.sock` to, e.g. `node-daemon,infra-agent` (ADR 079, formerly 045). Read once at startup by each process that can create a container: `temps serve` for local placement, `temps agent` on every worker. A named project's containers get exactly one extra bind, `/var/run/docker.sock:/var/run/docker.sock`; `cap_drop: ALL`, `no-new-privileges`, the PID limit and the read-only secrets mount are unchanged, and the container is never `privileged`. **A granted project is root-equivalent on every host that grants it** -- it can read every other tenant's volumes and start any container. It exists for operator-owned infrastructure services (a per-host node daemon, a runner, a local registry mirror) that need the engine and should still get image builds, blue/green rollout with health gating, routing and logs; granting it to a tenant application removes the isolation boundary on that host. Deliberately host-level rather than an API setting: which projects may hold root on *this machine* is a decision for whoever has a shell on it, and any account or token that could flip it would be one step from the host. Slugs match exactly -- no case folding or prefixes -- so a near miss fails closed. Applies to the **image deployment path only**: the compose executor's deny-list (`privileged`, `use_api_socket`, `cap_add`, `devices`, absolute host-path binds) is unchanged. **Set it in two places for a worker-hosted grant**: on the **control plane**, where it *declares* that the project requires the socket and creates the placement gate, and on the **host** that will run it, where it decides whether that host provides the socket. A node's heartbeat advertisement only narrows which hosts a declared project may run on -- it can never create the requirement, or one compromised worker could make itself the sole eligible placement for any project it names (advertisements outside the declared set are ignored and logged). A declared project is only scheduled on hosts advertising the grant, fails with an actionable error rather than landing somewhere that would start it without the socket, and fails the deployment if the executing host then reports it did not mount it. Moving a granted slug is restricted to instance admins in both directions, and additionally requires a recently MFA-verified session when the admin has MFA enrolled (a `428 STEP_UP_REQUIRED` the console turns into a verification prompt) -- creating a project with it or renaming one onto it (which would take host root), and renaming a project away from it (which revokes that service's access and frees the slug for the next taker) -- since the slug is what decides host root. Every deployment that receives the mount is audited (from the executing host's self-report, so it is not tamper-evident against a compromise of that host; the deployer also logs `event="docker_socket_mounted"` locally). Pair it with `--private-address`/`TEMPS_AGENT_PRIVATE_ADDRESS` below so the granted service's own port is published on the private address only. Restart the server/agent to change. |
| `--private-address` / `TEMPS_AGENT_PRIVATE_ADDRESS` (`temps agent` only) | from `agent.json`, written by `temps join` | No -- this worker's private/underlay address, and therefore the **only** address its published container ports bind to (never `0.0.0.0`). Must match the node's registered `nodes.private_address`, since that's what the control-plane proxy dials. Validated as an IP literal at startup with reserved ranges rejected -- loopback, link-local/metadata, multicast, broadcast and `0.0.0.0` itself -- so an override cannot silently reproduce all-interface exposure; a `host:port` form is accepted and normalised to the bare IP. The effective value is logged at `info` on every boot. This is the companion control to the socket grant above: a granted project's own API is root-equivalent on that host, so pin its published port to the WireGuard/overlay address only the control plane reaches. Registration deliberately permits a public IP here for WireGuard-less direct-mode nodes, which the agent warns about -- do not combine that with a socket grant. Restart the agent to change. |
| `TEMPS_TRAEFIK_DISCOVERY_NETWORK` | the Temps workload network (`temps`) | No -- Docker network whose containers are watched when the variable above is enabled. Defaults to the network Temps' own workloads run on, which is the one the proxy can reach; point it at an existing stack's network (e.g. `myapp_default`) to adopt that stack. Restart the server to change. |

## The host policy file (not a variable)

Host-level **denials** do not get a variable. They go in the host policy file
([ADR-135](../adr/135-host-policy-file.md)), which `temps serve` and
`temps agent` read once at startup from `--host-policy <path>`, or from
`/etc/temps/host-policy.toml` when the flag is absent. There is no
`TEMPS_HOST_POLICY` variable and none should be added: the path is a flag, like
`--license-path`, and the content is a file an operator reviews and
distributes with their own tooling.

```toml
version = 1

[deny]
# Capabilities this machine refuses outright.
capabilities = ["container_exec", "self_update"]
# Compose security checks no project may disable on this machine.
# Names are the `ComposeSecurityCheck` values; "all" pins every check.
compose_exceptions = [
  "privileged", "docker_socket", "capabilities", "devices",
  "host_network", "host_pid", "host_ipc", "bind_mounts",
]
```

| Rule | Behaviour |
|---|---|
| Who can change it | Someone with a shell on that machine. Temps never writes the file and no API or remote CLI command edits it. |
| When a change applies | At the next restart of that process. |
| No file at the default path | No restrictions, as on every install without one. |
| `--host-policy` names a missing file, the file is unreadable, not valid TOML, has no `version` or a newer one, an unknown key, an unknown or not-yet-enforced capability, an unknown Compose check, or lacks `[deny]` or one of its two lists | The process refuses to start and names the cause. An empty list (`[]`) denies nothing in that group. |
| The file is writable by group or others; or it, a directory or a link on the way to it belongs to neither root nor the user the process runs as; or such a directory is writable by group or others and not sticky | The process refuses to start and names the cause. |
| Checking an edit first | `temps host-policy check [--host-policy <path>]` applies the same rules and prints the effective policy. Run it as the user the service runs as: the file must belong to that user or to root, and the output names the user it checked for. |
| Equivalents | A pinned Compose check also holds the other ways to write the same thing: `bind_mounts` covers a named volume of type `none`, for example. [ADR-135 §3](../adr/135-host-policy-file.md) has the table. |
| Per host | Each worker reads its own file. A check a worker pins stays enforced there even if the control plane sends an exception for it. |

What it does today: a pinned check cannot be disabled for a project on that
machine. `PUT /projects/{id}/compose-security` answers `400` naming the check
when the control plane's own file pins it, a stored exception for a pinned
check stays in the database and stops applying, and the project's Compose
security settings show both. `deny.capabilities` refuses `container_exec`,
`node_ssh_enrollment` and `self_update` with a `403` of code
`host_policy_denied` naming the capability and the machine; a worker that
denies `container_exec` also fails exec health checks, so deployments placed
on it use an HTTP, TCP or process check. Managed-service maintenance keeps
working there: the worker builds those commands itself, and refuses command
lines a control plane from before that sends it. The catalog is in
`crates/temps-host-policy/src/policy.rs`; `sandboxes` and `external_plugins`
are in it but not enforced yet, so a file that names one refuses to start
rather than load a line that would deny nothing. Settings → Nodes shows each
machine's policy (`GET /host-policy`), and a change to it is audit-logged.

When adding a host-level denial, add it to that catalog with its handler and
execution-site checks. Do not add a `TEMPS_DISABLE_*` variable:
`TEMPS_DISABLE_SELF_UPDATE` above is not a precedent.
