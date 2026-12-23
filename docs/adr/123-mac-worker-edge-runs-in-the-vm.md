<!--
SPDX-FileCopyrightText: 2024-2026 Temps Contributors
SPDX-License-Identifier: MIT OR Apache-2.0
-->

# ADR-123: A Mac worker's edge runs in the Docker app's VM

**Status:** Proposed — implemented
**Date:** 2026-12-01
**Amends:** [ADR-090](./090-macos-workers.md) (macOS workers)

## Context

ADR-090 runs the agent natively on macOS and the worker's end of the mesh in
a sidecar in the Docker app's VM. Everything the mesh is about lives in that
VM: the mesh address, the ports workloads publish on it, the container
bridges. macOS has no route to any of it.

The agent's edge does not know that. On a Linux worker it shares the host's
network namespace with the workloads, so it dials a route's backend at
`<mesh address>:<host port>` directly. On a Mac the same code runs on macOS,
and every request it forwards fails:

- An ingress connector the control plane places on a Mac worker (ADR-058,
  ADR-107 D4 place a tunnel for an environment on the workers that run it)
  runs `cloudflared` on macOS. It hands visitors to the tunnel origin
  listener on the Mac's loopback, the internal proxy dials
  `10.201.0.2:<port>`, and the visitor gets a 502.
- The same holds for every other edge listener: public ingress, the mesh
  listener, `tailscale serve` targets.

ADR-090 bridged two paths one at a time instead: runtime health probes
through a `docker exec … socat` per connection, and later the agent's own
service connections through loopback relays built on the same exec. Each
bridge is a new place to get wrong (the relays leaked a slot per closed
connection until every later connection was refused), and every edge path
that was not bridged is broken. Bridging the proxy's backend dials the same
way would make the edge depend on a per-connection `docker exec` with a hard
connection cap.

The cause is not any one path. The edge runs in a network namespace that is
not the workloads'.

## Options

**(a) Bridge each edge path.** Publish workload ports a second time on the
VM's loopback (which colima forwards to the Mac) and point the proxy at it, or
route backend dials through the sidecar. Every new edge feature needs its own
bridge, and the known failure class stays. Rejected.

**(b) The whole agent in the VM.** ADR-090's option (c). Everything works as
on Linux, but the agent holds the Docker socket as root in a VM that mounts
the user's home directory. Rejected again for the same reason.

**(c) The edge in the VM, everything else on the Mac.** The edge needs no
Docker socket, no host path and no capability: it reads routes from the
control plane, listens, and dials workloads. Run exactly that, the same code
as on Linux, in a container in the VM's network namespace. Chosen.

## Decision

### 1. One edge, two places

The edge is one unit of the agent: the route store and its sync client,
Shield sync, the signed-in gate channel, the ingress connector supervisor and
its sync, and the tunnel origin listener it binds. A Linux worker runs it in
the agent process, as today. A Mac worker runs it, unchanged, as
`temps agent edge` in the edge container. No edge code knows which.

Public ingress listeners are not part of a Mac worker's edge: the VM has no
address the LAN or the internet reaches, and ADR-090 binds nothing on a Mac
interface other than loopback. The edge still holds the worker's ingress mode
(ADR-058 D7), so a tunnel runs only on a worker that delegated public
ingress, as on Linux.

It still provisions and registers the worker's ingress key, as the listener
manager does with ingress off: the key opens the certificate bundles and
sealed requests the control plane sends the node, whatever its mode. A key
from `temps join` or a saved `public-ingress.key` is reused; one is generated
only when there is neither.

Stopping the edge stops its connectors with their 35-second stop grace and
waits for them, so a tunnel finishes the requests it carries. The container's
stop timeout (40 seconds) leaves room for it, and the agent stops the
container that way before replacing it.

The internal routing listener on the overlay bridge (ADR-098) stays out of
both: a Mac has no overlay bridge, and it never bound there.

### 2. The edge container

- **Name and labels:** `temps-mac-edge`, labelled like the sidecar
  (`sh.temps.mac-worker.role=edge`) so the agent only ever touches the
  container it created.
- **Network:** the VM's host network namespace (`--network host`), next to
  the sidecar. The mesh address and every published port are local there.
- **Rights:** none. No capability (`--cap-drop ALL`), no Docker socket, no
  host path (so not the shared `/Users`), `no-new-privileges`, a read-only
  root. State (the route snapshot, connector binaries and their work
  directories) lives in one named volume, `temps-mac-edge-data`.
- **Image:** `temps-mac-edge:<sha256 of the Dockerfile and the binary>`,
  built in the VM from the pinned `debian:bookworm-slim` the release image
  uses (the release binary links its glibc), `ca-certificates` (connector
  downloads, provider APIs), and the Linux `temps` binary. The image carries
  the edge label, and earlier edge images are removed after a replacement.
- **Limits:** 384 MiB of memory, 512 processes, a 16 MiB `noexec` `/tmp`,
  and rotated logs.
- **Restart:** `unless-stopped`, so it survives a VM restart before the agent
  is back, serving the last route snapshot from its volume (as the Linux edge
  serves its snapshot from disk while the control plane is unreachable).

### 3. The Linux binary

The agent fetches `temps-linux-<VM architecture>.tar.gz` of its own release
version and verifies it as `temps upgrade` does: the release's `.sha256`, then
its Sigstore signature. It keeps the binary in its data directory by version
and target. The image tag includes the binary's hash, so a new agent version
builds a new image and replaces the container: the edge always runs the
agent's own version, without a handshake between them.

A build that is not a release (a developer build) has no tarball to fetch:
`temps agent --edge-binary <path>` names a Linux build instead, and is saved
in `mac-worker.json`. Without either, the agent runs without an edge and says
why in its log, with the remedy, every ten minutes until it can.

### 4. Credentials

The edge authenticates to the control plane as the node, like the agent: it
gets its own `agent.json` (node id, token, ingress mode, the sealing key, and
the URL `https://127.0.0.1:<egress port>`, the sidecar's egress forwarder on
the VM's loopback, which is local to the edge) and copies of the cluster CA
and any legacy control-plane pin. It does not get the agent's TLS server
identity: it serves no agent API.

The agent writes each file into the volume from a one-off container of the
edge image with no network and no capability, mode `0400`, before the edge
container starts. The edge runs as root without any capability, so it reads
files it owns and nothing else. They are readable by anything with the VM's
Docker socket, which on a Mac worker is the user and the projects granted the
socket (ADR-045), the same reach that socket already gives to every
container.

### 5. Only the edge's own connectors reach the tunnel origin

The origin listener trusts its callers' forwarded visitor address (and JA4)
from loopback. It must listen on `127.0.0.1`: the control plane configures a
remotely managed tunnel with one origin, `http://127.0.0.1:<edge port>`, for
every node that runs it. But the Docker apps forward VM listeners on
`127.0.0.1` to the Mac's loopback, which workloads reach through
`host-gateway`, so on a Mac a loopback peer is not necessarily the edge's
connector.

The edge container has its own PID namespace: its `/proc` lists the edge and
the connectors it started, nothing else. On a Mac worker the edge's origin
accepts a connection only when the socket at its other end is held by one of
those processes (`temps agent edge --origin-peers edge-processes`; the
socket's inode from the network namespace's TCP table, then the process
holding it). The Docker app's forwarder, Mac processes and workloads are
outside the namespace: their connections are closed before a request is
read, and logged. A Linux worker's edge, where only the node's own processes
reach its loopback, keeps admitting any loopback peer.

This closes the gap ADR-090's Security section records ("a Mac worker should
not also run a tunnel connector for untrusted workloads").

### 6. The agent on the Mac

It no longer binds the edge listeners or runs connectors. It keeps Docker
control, the agent API, heartbeats, the mesh sidecar and the launchd
lifecycle, and it checks the edge container every 30 seconds the way it
keeps the sidecar: created when missing, started when stopped, replaced when
its spec (image, arguments, any of its files) changes, and a container,
image or volume without the edge label never touched. The edge's state is
in the agent's log; connectors report their own status to the control plane
from the edge, as on Linux.

### 7. Migration

An agent with this change runs no connectors on macOS: the ones the previous
agent ran end with its process. It starts the edge container, and once that
runs it deletes the connector state it kept on macOS (specs carrying
connector secrets). The control plane's specs do not change: the edge fetches
the routes and connector specs on its first sync.

## Out of scope (follow-ups)

- Runtime health probes and the agent's service connections still use the
  sidecar exec and the loopback relays. They belong to the agent API (the
  control plane calls them), so moving them is a separate step: the edge
  container can serve them in-namespace, removing both bridges.
- `tailscale serve` on a Mac worker.
- Docker Desktop, OrbStack and Rancher Desktop: only colima is tested end to
  end, as for ADR-090.

## Security

- The edge container is less privileged than the sidecar: no capability at
  all. It holds the node's credentials, which on macOS were in the user's
  account; in the VM they are behind the Docker socket.
- Visitors reach workloads through the edge in the VM exactly as on Linux,
  and the origin listener refuses every connection that is not from the
  edge's own connectors (§5).
- Nothing new binds a Mac interface or a VM address the LAN reaches.

## Consequences

- An app on a Mac worker is reachable through a tunnel the control plane
  places there.
- The edge code has one implementation; a new edge feature works on a Mac
  worker without a bridge.
- Each release must keep publishing `temps-linux-arm64` and
  `temps-linux-amd64` (it already does), and a Mac worker downloads one
  tarball per agent version.
- A Mac worker runs two Temps containers in the VM instead of one.

## Testing

- Unit: the connector supervisor binds the tunnel origin on the configured
  loopback address; an origin for edge processes serves a connection its
  own process opened, and finds a peer socket in the kernel's TCP table; the container has no
  capability, no socket and no mount but its volume; the image tag changes
  with the binary; new credentials or a new binary replace the container;
  the edge's configuration carries the trust material but not the agent's
  server identity; a missing file is reported with its path; the edge
  refuses a non-loopback origin.
- End to end on colima: a project deployed to the Mac worker with a tunnel
  connector answers through the tunnel; a connection to the origin from the
  Mac or from a container through `host-gateway` is refused; the edge keeps
  serving across a VM restart.
