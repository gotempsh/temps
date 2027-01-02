# ADR-135: A host policy file that denies capabilities the API cannot restore

**Status:** Proposed
**Date:** 2026-12-19
**Related:** [ADR-079](./079-host-docker-socket-grant.md) (host Docker socket grant), [ADR-020](./020-multi-node-deployment-hardening.md) (multi-node hardening), [ADR-015](./015-oidc-sso-authentication.md) (OIDC sign-in)

## Context

Every control that limits what Temps will do on a server can be changed
through the API by an instance administrator. That is the right default: the
operator configures their own install from the console. It also means the
controls protect against non-administrators only. Someone who holds one
administrator credential (a stolen session, a leaked API key, an account
created in a compromised identity provider) holds every one of them.

The pattern is a known one for any management console: when a setting that
decides what runs on the host is editable through the console's own API, an
administrator account is enough to get commands running as root on that host.
Nothing needs to be exploited; the product does what an administrator asked.

Temps has the same shape in at least one place today:

- **Compose security exceptions.** A Compose project is validated against a
  catalog of checks (`ComposeSecurityCheck` in
  `crates/temps-entities/src/compose_security.rs`), all enforced by default.
  An instance administrator can disable any of them per project with
  `PUT /projects/{id}/compose-security`
  (`crates/temps-projects/src/handlers/compose_security.rs`), including
  `privileged` and `docker_socket`. The write needs an acknowledgement and is
  audit-logged. It is not a sensitive action, so there is no step-up, and an
  API key with the administrator role can make it. A privileged container, or
  one holding the Docker socket, is root on the host.
- **Step-up does not close it.** `DefaultSensitiveActionAuthorizer`
  (`crates/temps-auth/src/sensitive_action.rs`) allows users with no enrolled
  second factor and all machine credentials through without a challenge.
  `require_mfa_for_admins` applies to password sign-in only; an administrator
  who signs in through OIDC is not required to enrol.
- **A worker takes the exception list from the control plane.** The Compose
  spec sent to a worker carries the project's policy, and the agent applies it
  as given (`crates/temps-node-agent/src/compose_handlers.rs`,
  `with_security_policy(spec.policy.clone())`). A worker has no way to say
  "not on this machine".

Two existing controls already work the other way, and they are the model for
this ADR:

- `temps serve --disable-self-update` is, in the words of its own doc comment,
  "a hard, API-proof off switch: unlike the settings toggle, nothing reachable
  over HTTP can clear it". It wins over the database toggle, and the console
  shows the reason the action is refused.
- `TEMPS_DOCKER_SOCKET_PROJECTS` (ADR-079) is read once at startup by each
  process that can run a deployment, because "which projects may hold root on
  this machine is a decision for whoever has a shell on this machine".

Both are single-purpose. An operator who wants a server that never runs
sandboxes, never opens a shell in a workload, never installs a plugin and
never accepts a privileged container has no way to say so that survives a
stolen administrator credential.

## Decision

Add a **host policy file**: a file on each machine, read once at startup by
`temps serve` and by `temps agent`, that lists capabilities this machine
refuses. It can only deny. Nothing reachable over HTTP reads it into a
writable form, changes it, or overrides it.

### 1. It is a file on the host, not a column and not an environment variable

`AGENTS.md` requires runtime configuration to be a column, so that an
administrator can change it per record through the API. That property is
exactly what this control must not have: a restriction the API can lift is not
a restriction against a stolen administrator credential. The rule's stated bar
for an exception, "this can only ever have one value per running process",
holds here by construction, and ADR-079 sets the precedent for the reasoning.

It is one file rather than one environment variable per capability because:

- the list is long and grows; a variable per entry is the sprawl the
  "configuration is a column" rule exists to prevent;
- one file is one artefact an operator reviews, version-controls and
  distributes with their configuration management;
- no new variable is introduced, so `disallowed-methods` on `std::env::var`
  needs no new `allow`.

The path comes from a `--host-policy <path>` flag on `temps serve` and
`temps agent`, defaulting to `/etc/temps/host-policy.toml`. Like
`--license-path`, the path is bootstrap input: it is needed before any feature
is wired.

### 2. Loading fails closed

| Situation | Behaviour |
|---|---|
| Default path, file absent | No restrictions. Identical to today. |
| `--host-policy` given, file absent | Refuse to start, naming the path. |
| The file, or a directory above it, is a symbolic link to something that does not exist | Refuse to start, naming the link. The policy may be on a disk that is not mounted yet, so this is not an absent file. |
| File unreadable or not valid TOML | Refuse to start, naming the path and the parse error. |
| Unknown key, unknown capability name, unknown Compose check | Refuse to start, naming the entry. A typo must never silently deny nothing. |
| `version` missing, or not a whole number | Refuse to start. An empty file must not read as "deny nothing". |
| `[deny]`, `deny.capabilities` or `deny.compose_exceptions` missing | Refuse to start, naming the key. A file cut off after a complete line is still valid TOML, so a missing list is an error and only an empty one denies nothing. |
| `version` newer than this binary understands | Refuse to start. A downgrade must not drop restrictions. |
| A capability from the catalog that this binary does not check yet | Refuse to start, naming it. Accepting a line and not enforcing it would report a door shut while it stays open. |
| File writable by group or others | Refuse to start, naming the mode. |
| The file, or any directory or symbolic link on the way to it, belongs to someone other than root or the user the process runs as | Refuse to start, naming it and its owner. |
| Any directory on the way to the file is writable by group or others, without the sticky bit | Refuse to start, naming the directory. Whoever can write it can put another file in its place. |
| Not a regular file, or larger than 64 KiB | Refuse to start. |

An absent default file is the one case that is not refused, so removing the
file also removes the restrictions at the next start. A machine that must never
run without them passes `--host-policy`, which makes the file required.

The file is read once. A change takes effect at the next restart of that
process. Temps never writes the file, and no API or remote CLI command edits
it. A local `temps host-policy check [--host-policy <path>]` validates a file
and prints the effective policy, so an operator can test a change before
restarting. Who may own the file depends on the user a process runs as, so the
check is run as the service's user and its output names the user it checked for.

### 3. Format

```toml
version = 1

[deny]
# Capabilities this machine refuses outright. `sandboxes` and
# `external_plugins` are in the catalog but not enforced yet, and a file that
# names them refuses to start (see Status), so they are left out here.
capabilities = [
  "container_exec",
  "node_ssh_enrollment",
  "self_update",
]

# Compose checks that may never be disabled for a project on this machine.
# Names are the `ComposeSecurityCheck` values. "all" pins every check.
compose_exceptions = [
  "privileged",
  "docker_socket",
  "capabilities",
  "devices",
  "host_network",
  "host_pid",
  "host_ipc",
  "bind_mounts",
]
```

Both lists are required. An empty one (`[]`) denies nothing in that group.

A pin holds every other way a stack can write the same thing, because the
catalog has a check per Compose field and several fields can mean one thing:

| A pin on | Also holds |
|---|---|
| `bind_mounts`, `volume_host_paths`, `config_paths`, `secret_paths` | each other, `volume_options`, `volume_drivers`, `volumes_from`, `env_files`, `label_files`, `build_context`, `dockerfile`, `build_additional_contexts`, `build_cache_from`, `build_cache_to`: every field that takes a path of the machine |
| `devices`, `device_rules`, `gpu` | each other, `runtime` (a vendor's runtime adds its GPUs), `volume_options` (a named volume of type `ext4` mounts a disk), `privileged` |
| `privileged` | `build_privileged`, `build_entitlements`, `provider` (a program Compose runs on the machine), and `privileged` inside `post_start` and `pre_stop` hooks |
| `build_privileged`, `build_entitlements` | each other |
| `capabilities`, `security_options` | `privileged` |
| `drop_capabilities` | `capabilities` |
| `no_new_privileges` | `security_options` |
| `docker_socket` | `volumes_from`, `volume_options`, `volume_drivers` |
| `host_network` | `container_namespace`, `build_network`, `build_entitlements`, and an external network named `host` |
| `host_pid`, `host_ipc`, `host_uts`, `host_cgroup` | `container_namespace` |
| `published_ports` | `host_network` |
| `external_networks`, `network_names`, `network_mode` | each other, `container_namespace`, `build_network` |
| `external_links` | `external_networks` |
| `external_volumes`, `volume_names` | each other, `volumes_from` |
| `volume_network_filesystems` | `volume_options`, `volume_drivers` |
| `tmpfs` | `volume_options` |
| `build_context`, `remote_build` | `build_additional_contexts` |
| `build_image`, `build_tags` | each other |

What a check holds brings what that one holds in turn.

`temps host-policy check`, the startup log, the heartbeat and the console list
the checks in effect, these included. A pin does not hold a check that means
something else and grants as much: a machine that pins only `privileged` still
lets a project have the Docker socket, which is root by another road. Pin the
eight checks of the example together, or `"all"`.

### 4. Deny only

The file removes capabilities and never grants one. Where a grant and a denial
meet, the denial wins: a project named in `TEMPS_DOCKER_SOCKET_PROJECTS` on a
host that pins `docker_socket` does not get the socket, and the startup log
says so at `warn!`. ADR-079's variable is unchanged; it stays the way to grant,
and this file is the way to refuse.

The denial narrows one thing only: whether *this host* binds the socket. On
the control plane the same variable also *declares* which slugs are
socket-requiring, which is what reserves those slugs for instance
administrators (ADR-079). A pin must leave that declaration in place. Emptying
the whole grant would unreserve the slug while a worker may still grant it, so
the implementation has to separate the bind decision from the declaration
before the pin can apply to it.

### 5. Enforced by the process that performs the action

Each capability is checked in two places:

- **At the handler**, so the caller gets a typed refusal instead of a late
  failure: `403` Problem Details with `type`
  `https://temps.sh/probs/host-policy-denied` (the form every problem type in
  this API takes) and a stable `code` of `host_policy_denied`, plus the
  capability name and the node that refused it.
- **At the execution site**, in the service that creates the container, spawns
  the plugin or opens the exec session, so a path that does not pass through
  the handler is refused too. The loaded policy is an `Arc<HostPolicy>` passed
  through constructors like any other required dependency; it is immutable for
  the life of the process and needs no lock.

For Compose, the executing process computes the effective policy itself: the
project's `disabled_checks` minus every check its own host pins. On a worker
that is the agent, at the point where it applies the policy today, so a
control plane cannot make a worker honour an exception the worker's operator
has pinned. On the control plane, `PUT /projects/{id}/compose-security`
refuses to add an exception for a check the control plane's own file pins,
with a `400` naming the check (`code` `host_policy_compose_check_pinned`, and
the refused `checks`). The refusal covers the whole requested policy. An
exception already stored when the check was pinned may stay in the request: it
applies nowhere while the pin lasts, and refusing it would make every
unrelated save delete a project's setting because of one machine's file. It is
removed only by a request that leaves it out, which the console sends only for
its own "Remove exception" action. What was stored is read under the write's
lock, not taken from the caller.

The control plane also removes the exceptions its own file pins from the
policy it sends a worker. The worker then removes what its file pins on top,
so the effective policy on a worker is the project's exceptions minus both.

Two things a pin refuses are values, not whole checks: a lifecycle hook with
`privileged: true` (`privileged`), and the machine's own network called `host`
(`host_network`). Each machine refuses them as it reads the files, but the list
it sends a worker cannot say so. A control plane without Docker does not read
what `include`, `extends` and merge tags bring in, because the worker merges
those. For such a stack it also keeps back the exceptions that could carry the value
(`lifecycle_hooks`; `external_networks` and `network_names`), so any worker
refuses it. The cost is that the worker then refuses an ordinary hook or
external network in that stack too; the deployment log and "Run compose check"
say why and how to avoid it. A project override on its own changes nothing: the
control plane reads both documents.

An exec session or terminal in a workload on a worker is opened by the control
plane, which relays it to the worker's agent. Both processes check
`container_exec`: a control plane whose file denies it refuses every session
it would open, on any node, and a worker whose file denies it refuses at its
agent's exec and terminal endpoints. The agent answers with the capability and
its node name, and the control plane returns that as the same typed `403`, so
the caller learns which machine refused.

A terminal is a WebSocket, and an answer given after the upgrade is no longer
an HTTP status. The control plane therefore opens the terminal on the worker
first, within a deadline, and accepts the caller's WebSocket only once the
worker has accepted its own. A worker that refuses is the typed `403`; a `403`
whose reason this control plane cannot read (a capability only a newer worker
knows) is still a `403` naming the worker; a worker that cannot be reached, or
answers anything else, is a `502`, and one that does not answer in time a
`504`, neither carrying the worker's address. If the caller leaves before its
upgrade completes, the connection to the worker is closed with it.

Because these answers now reach the caller, no failed operation on a worker
(a terminal, a command, a log stream) says where the worker is dialled: the
address a cause quotes is replaced before it is returned and kept in the
control plane's log, and the answer names the worker by name and id. That
covers a worker registered under an address that is not an `http://` or
`https://` URL, which cannot be dialled for a terminal at all.

An environment keeps its "Container exec" setting on a control plane that
denies `container_exec`: the file refuses, it does not rewrite what people
configured, and the setting applies again when the denial is lifted. A setting
that says "allowed" while every session is refused would mislead, so
`GET /projects/{project_id}/environments/{environment_id}/container-exec`
tells anyone who can read the environment whether this control plane's file
denies the capability, and why. It answers that and nothing else: which
machine denies what stays behind `GET /host-policy` and `settings:read`. The
console's setting and `temps environments container-exec` show it next to the
saved value, when it is read and when it is changed, and neither stops anyone
turning the setting off. A worker's own denial is not part of the answer: it
is reported by the request that reaches that worker.

The worker refuses every agent route that runs a command it is sent, not only
the two a person opens: the deployment probe route runs whatever command
it is sent, so it is behind the same check. A worker that denies
`container_exec` therefore fails an exec health check with the same refusal; a
deployment placed on it uses an HTTP, TCP or process check instead. The control
plane's own exec health checks are not governed by its `container_exec`: they
run the command the deployment declared, in that deployment's own candidate
container, never a command or a container a caller names.

Managed-service maintenance needs commands in containers too: backup tool
detection, cluster membership, switchover and TLS, project logins, their
previews and handovers, restored-database checks, storage reachability. It used
to go through one agent route, `/agent/services/exec`, which runs the command
line it is sent, and a worker cannot tell a legitimate one from any other. Two
changes close that:

- **The control plane names an operation; the worker builds the command.**
  `/agent/services/operation` takes one variant of a closed set
  (`ServiceOperation`) with typed parameters. The worker checks every
  parameter against what the program that reads it would do with it, builds
  the command from code it ships, and runs that. There is no variant that
  carries a command, a script or SQL. An operation it does not know, a field
  it does not expect or a parameter outside its rule is refused, and nothing
  runs. This holds with and without a policy file.
- **`/agent/services/exec` is behind the check** like every other route that
  runs a command it is sent. It remains only for control planes older than the
  operations and for the one exception below, and only on workers that do not
  deny `container_exec`.

While a worker denies `container_exec`, an operation also has to name a
container its own Docker shows as a managed service: labelled as one under its
own name, and with no mark of an application, a Compose stack or a sandbox.
The check and the command use the same container ID. Labels can be copied, so
they authorize nothing by themselves: they only narrow where the closed set
may run. A service container without them (an imported one) is refused.

The two sides may run different versions, and neither falls back to free-form
commands, with one exception:

| Control plane | Worker | Result |
|---|---|---|
| new | old | The worker has no operation route. The operation fails with a typed `409` asking to update that node's agent |
| new | old, a step of the write guard | The fence or its lift runs through `/agent/services/exec`, and the control plane logs a warning naming the node |
| new | older than the operation | The worker answers `501`; the same `409` |
| old | new, `container_exec` allowed | Works as before, through `/agent/services/exec` |
| old | new, `container_exec` denied | Typed `403` naming the worker. An older control plane reads that answer to its backup tool check as "not installed" and takes a logical dump, see below |

**The exception is the PostgreSQL write guard.** After a failover, the guard
stops a demoted primary from taking writes the new primary will never see, and
lifts that fence once the member may take writes again. It runs unattended, and
the upgrade order below leaves every worker older than the control plane for a
while, so refusing it there would lose writes with nobody watching. Its two
steps (`fence_primary` and `restore_fenced_primary`) are therefore sent as the
command the operation would run, and only when the worker answers that it has
no operation route. A refusal (its host policy, an unknown operation), any
other error or no answer is reported and nothing more is sent. No other
operation can take this path. It weakens no worker's denial: the operation
route and the check on `/agent/services/exec` arrived in the same release, so
a worker that would refuse the command is never sent it. The exception goes
away when agents without the operations are no longer supported.

Update the control plane first, then the workers right after it: until a worker
is updated, the operations above fail on it, with or without a policy. Deny
`container_exec` on a worker only once the control plane is updated. An older
one cannot be corrected from the worker's side: it takes any failed tool check
for a missing tool.

**A check without an answer is not a missing tool.** Which kind of backup a
service gets depends on whether its image has WAL-G or the MariaDB tools. Only
a check that ran and did not find them selects the logical dump. A worker that
refuses, is busy, cannot be reached or stops the check half-way has not said
so: the check is tried again when the failure can pass, and then no backup is
started. A backup someone asked for answers `403`, `409` or `503`; a scheduled
one is recorded as failed with the reason, so nobody finds out from a restore
that point-in-time recovery ended.

What this does not cover: the control plane holds the credentials of the
databases it manages, so it can still do through a database connection
whatever those credentials allow, which for a PostgreSQL superuser includes
running programs in the database's container. It also still chooses where
backups are stored. `container_exec` limits commands started in containers,
not what a credential holder can ask of the server inside one. The agent's
backup, restore and upgrade routes were already typed requests that run the
worker's own engines, and are not governed by this capability.

A container the control plane describes to a worker mounts Docker volumes by
name and joins the networks Temps manages on that machine. The worker accepts
nothing else, with or without a file, because no caller asks for more: managed
services, cluster members and database plans mount `<container>_data` on the
Temps network, and deployment instances mount named volumes. One check
(`AttachmentGuard` in `temps-workload`) runs before any Docker call for
`POST /agent/services`, `POST /agent/services/workload` and the instances of
the workload state stream. The host paths a worker does bind, a container's
secret files and an ADR-079 socket grant, are its own and not part of a
request. That holds when an environment delivers its credentials as files
(ADR-137): they reach the worker as names and values beside the environment,
never as an attachment, the worker writes them under its own secrets
directory, named after the container, and mounts that directory read-only at
`/run/secrets`. The check has nothing of theirs to refuse, and no request
chooses what is mounted there: the deploy routes carry no mount at all, and
on the routes that do, a path of the machine at `/run/secrets` is refused like
anywhere else.

The control plane names the app network as it calls its own, and a worker
installed another way calls its own differently: a Compose install's is
`temps-docker-workloads`, a local `temps start` server's `temps-local`, a
standalone worker's `temps-app-network`. Before
this check the worker handed that name to Docker and created only a network
of its own name, so such a create worked only where a bridge of the control
plane's name happened to exist on the worker, and failed with Docker's
"network not found" everywhere else. The check reads a request for the app network
under any name Temps ships for it (`APP_NETWORK_NAMES`) as a request for this
machine's own app network, and joins that one. The requested name is never
what is joined, and a name that is neither one of this machine's networks nor
one Temps ships is refused, whoever sent it; tests fail when a Compose file,
the local installer or `.env.example` ships a name the list does not have. No message changed, so a worker and a
control plane of different versions keep working together. An operator who
gives the app network a name of their own (`TEMPS_NETWORK_NAME`) sets the same
name on every machine: a custom name that differs between the two is refused
by name where it used to fail in Docker, or to join whatever bridge carried
that name.

#### Agent routes no entry in the file covers

The file narrows what a worker does to its own machine. It is not a permission
model for its control plane, which runs the workloads there. These routes
answer whatever the file says:

| Agent routes | |
|---|---|
| `/agent/services/operation` | Managed-service maintenance from a closed set of commands this worker builds. While `container_exec` is denied, only in a container this machine shows as a managed service. |
| `/agent/containers/deploy`, `/agent/v2/containers/deploy`, `/agent/v3/containers/deploy`, `/agent/services`, `/agent/services/workload`, the state stream | Creating containers, with the attachments above. |
| `/agent/containers/{id}` with its `start`, `stop`, `logs`, `stats` and `info` | Container lifecycle and logs. |
| `/agent/services/{name}` and its sub-routes, and the backup, restore, archiving and credential routes under `/agent/services` | Managed-service lifecycle and data. |
| `/agent/images/*`, `/agent/plugins/build` | Building and moving images. |
| `/agent/sandboxes/*` | `sandboxes` is in the catalog and not enforced yet. |

`/agent/compose/*` applies the pinned Compose checks and nothing else.

### 6. Per host, and placement only ever narrows

A worker advertises its effective denials in its heartbeat `capacity`, the
same channel ADR-079 uses, under the key `host_policy`
(`denied_capabilities`, `pinned_compose_checks`). A scheduler may use them to
exclude nodes that refuse something a deployment needs and to fail before a
build when no node qualifies, with the per-node reason recorded.

As in ADR-079, an advertisement only narrows. Enforcement is the node's own
check, not the scheduler's belief about it: a node that advertises nothing and
then refuses fails the deployment with the typed error from §5, and a node
that advertises a denial it does not have only loses placements.

Capabilities that execute on the control plane (plugin install, enrolling a
node over SSH, self-update) are governed by the control plane's file alone.

### 7. Existing state is reported, not changed

Starting with a new denial does not stop, remove or alter anything already
running. The file never causes a write to the database, and Temps never
mutates workloads at startup.

- A stored Compose exception for a check that is now pinned stays in the
  database and stops applying. The next deployment of that project fails
  validation with a message naming the check and the host policy.
- A running container created under such an exception keeps running. The
  project and node pages flag it: "running with an exception this server no
  longer permits; it will be refused on the next deployment".
- A denied capability with existing objects (running sandboxes, installed
  plugins) refuses new use and reports what exists. Removing them stays an
  explicit operator action.

### 8. Visible, with the reason

A denied feature is not hidden. Following the Feature Discoverability rules,
it renders in place with what it would do and why it is unavailable:
"Disabled by host policy on this server. Edit the host policy file on the
machine and restart Temps to change it."

A typed capability endpoint backs it, in the shape `SelfUpdateCapability` and
`DockerSocketCapability` already use: for each capability, `denied: bool`,
`reason: Option<String>` and the nodes that deny it. The Nodes page shows each
node's effective policy read-only. The CLI surfaces the same.

### 9. Changes are noticed

Each process logs its effective policy at `info!` on every start. The
control plane also compares the policy with the one it last recorded for each
machine and, when they differ, writes an audit event carrying the
capabilities and Compose pins added and removed. For itself, the last record
is its latest `CONTROL_PLANE_HOST_POLICY_CHANGED` event, read at startup; for
a worker, it is the policy in its latest `NODE_HOST_POLICY_CHANGED` event,
which the control plane keeps next to the node's advertised one and updates
only after that event is stored. An event that could not be written is
therefore written on the next start or heartbeat. The two writes are not one
transaction, so a failure between them can record a change twice. For a
worker it could also hide one: the event stored, the record not updated, and
the worker back at the recorded policy by its next heartbeat. The control
plane therefore stores the policy as being recorded before it writes the
event, and removes that when the record catches up; a worker back at the
recorded policy while it is there is recorded as a change from it. What can
still go unrecorded is a policy a worker held only between two heartbeats, or
only while neither write could be made.
A worker that has never advertised (older than the
file) is reported as unknown, not as unrestricted. A first record, the control
plane's or a worker's, is compared with "denies nothing", like an install
without a file: one that denies or pins something writes the event, one that
does not writes nothing. The policy holds no secrets, so the event carries the
names in full.

This is a notification, not a guarantee: someone with a shell on the host and
database access can edit both. Its purpose is that a change nobody expected is
seen by the other administrators.

### 10. Initial catalog

Version 1 covers only capabilities with one clear execution site:

| Name | Refuses | Execution site |
|---|---|---|
| `compose_exceptions` (list) | Disabling the listed Compose checks | Compose validation in `temps-deployer`, on the control plane and on each worker |
| `sandboxes` | Creating or running sandboxes on this host | Sandbox creation in `temps-sandbox` and the worker's sandbox endpoints |
| `container_exec` | Opening an exec session or terminal in a workload | `crates/temps-deployments/src/handlers/container_exec.rs` and the worker's exec endpoint |
| `external_plugins` | Discovering, spawning, installing or upgrading external plugins | `temps-external-plugins` manager and install handlers |
| `node_ssh_enrollment` | Adding a server by logging in to it over SSH | `crates/temps-nodes/src/handlers/node_ssh.rs` |
| `self_update` | Replacing the binary from the console | `BinarySelfUpdater`; equivalent to `--disable-self-update`, which stays |
| `public_ports` | Publishing a container's claimed TCP or UDP port on this host ([ADR-143](./143-public-tcp-and-udp-ports.md)). A file that pins the `published_ports` Compose check denies it too | Claims in `temps-workload-ports`; container creation in `temps-deployer`, on the control plane and on each worker |

Candidates for later versions, each needing its execution site identified
first: outbound email, outbound webhooks, imports from other platforms, the AI
gateway. Adding one is a new name in the catalog and its two checks; the file
format does not change.

### 11. Edition

The mechanism ships in the open-source build. A control that stops a single
stolen credential from reaching root on the host is a safe default, not an
organisational policy feature.

## Consequences

### Positive

- An operator can state "this server never does X" in a way that an
  administrator account, an API key or a compromised control plane cannot
  undo. Changing it needs a shell on that machine, a different credential from
  the console and from the identity provider.
- The Compose exception path to host root can be closed per host without
  removing the feature for installs that rely on it.
- A worker's operator gets a say independent of the control plane, which
  matters most where the two are run by different people.
- The refusal names its cause, so "why did this fail" has one answer.

### Negative

- A change needs a restart, and on a fleet the file must be distributed to
  every node by the operator's own tooling. Temps deliberately does not
  distribute it: a policy pushed from the control plane would be governed by
  the credential it is meant to survive.
- It is a third place a refusal can come from, after permissions and project
  settings. Mitigated by the typed error and the read-only views.
- It is coarse: per host, not per project. Per-project configuration stays in
  columns.
- A denied feature's code is still in the binary. The file reduces what can be
  reached, not what could contain a defect.
- An install that later downgrades to a binary older than its file's `version`
  will not start until the file is adjusted. That is the intended direction of
  failure.

## Alternatives considered

- **An environment variable per capability.** The existing pattern, and the
  one the contributor reference says is "not a precedent". It does not scale
  to a catalog and gives no single artefact to review.
- **A database column with a "locked" flag the API refuses to clear.** Keeps
  the rule intact on paper, but the lock is then protected by the same
  database and process the attacker is acting through, and a restore or a
  direct write clears it.
- **Compile-time features or separate builds.** Strongest, since the code is
  absent, but it multiplies release artefacts and takes the decision away from
  the operator of each host.
- **A signed policy distributed by the control plane.** Solves fleet
  distribution, and moves the root of trust to a signing key that then needs
  the same protection this file gets for free from host file permissions.

## Not solved by this ADR

- **Someone with a shell on the host.** They can edit the file. This is the
  boundary the control is built on.
- **Single-host installs where the attacker reaches the host.** The file
  protects against the console and API; it does nothing once the machine
  itself is held.
- **Who may approve an allowed action.** Approvals and stricter step-up for
  privileged changes are a separate decision; this file answers only what the
  machine will never do.
- **Secrets held by workloads.** Delivery outside the environment and
  credential brokering are separate work.

## Implementation

1. **Policy type and loader.** `HostPolicy` with the catalog as a typed enum,
   the TOML loader, the fail-closed rules of §2 and `temps host-policy check`.
   Tests: every row of the §2 table, an unknown capability, an unknown Compose
   check, a group-writable file, and an absent default file equal to an empty
   policy.
2. **Compose pinning.** The effective-policy computation at the executing
   process, the `400` on storing a pinned exception, and the report of stored
   exceptions that no longer apply. Tests: a worker with `privileged` pinned
   refuses a spec whose policy disables it; the same spec passes on a worker
   with no file; a pinned check is refused at the handler with the check
   named.
3. **Capability checks.** The handler and execution-site checks for each row
   of §10, each with a test that the action succeeds without the file and
   returns `host_policy_denied` with it, plus the `401` and `403` cases the
   handlers already carry.
4. **Advertisement and placement.** The heartbeat field, the scheduler filter
   and the early failure. Tests mirror ADR-079's: an advertisement never
   creates a gate, and a node that refuses without advertising fails the
   deployment with the typed error.
5. **Visibility and audit.** The capability endpoint, the console and CLI
   states, and the policy-changed audit event.
6. **Documentation.** The exception recorded in `AGENTS.md` next to the
   bootstrap exceptions, and a section in
   `docs/reference/environment-variables.md` stating that this file, not a new
   variable, is where host-level denials go.

Steps 1 and 2 are useful on their own and close the path described in the
context.

### Status

Implemented: steps 1, 2 and 6; step 3 for `container_exec`,
`node_ssh_enrollment` and `self_update`; the heartbeat advertisement of step 4;
and step 5 (`GET /host-policy`, the console states and both audit events).

| Capability | Enforced | Where |
|---|---|---|
| `compose_exceptions` | yes | Compose validation on the control plane and in each worker's agent; `PUT /projects/{id}/compose-security` |
| `container_exec` | yes | `ContainerOperations` in `temps-deployments` (control plane), and the agent's `/agent/containers/{id}/exec`, `/health-exec` and `/terminal`, and `/agent/services/exec` (worker); `/agent/services/operation` runs only the worker's own commands, and only in managed-service containers, see §5 |
| `node_ssh_enrollment` | yes | `POST /nodes/ssh/host-key` and `POST /nodes/ssh/enrollments`, and `NodeSshEnrollmentService` (creation and the run) |
| `self_update` | yes | `POST /settings/update` and `BinarySelfUpdater`, reported as the `disabled_by_host_policy` blocker |
| `sandboxes` | no | |
| `external_plugins` | no | |

Not implemented:

- **`sandboxes` and `external_plugins`.** Each has several creation and
  execution paths (sandboxes on the control plane and on workers, plugin
  discovery at startup as well as install and upgrade) and they are left for
  their own change. Until then the loader refuses a file that denies either
  (§2): accepting `"sandboxes"` and continuing to create sandboxes is the
  silent failure this file exists to rule out.
- **The scheduler filter of step 4.** Workers advertise their policy, and the
  console shows it, but placement does not read it yet. Enforcement does not
  depend on it (§6): a worker that refuses fails the deployment with the typed
  error.
- **The ADR-079 interaction in §4.** Pinning `docker_socket` refuses a Compose
  exception for it; it does not yet withdraw a socket granted through
  `TEMPS_DOCKER_SOCKET_PROJECTS`, which needs the bind decision separated from
  the slug declaration first.
- **The flag on a container still running under an exception that stopped
  applying (§7).** The project's Compose settings list such exceptions; the
  per-container flag on the project and node pages does not exist yet.
