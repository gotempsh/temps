<!--
SPDX-FileCopyrightText: 2024-2026 Temps Contributors
SPDX-License-Identifier: MIT OR Apache-2.0
-->

# ADR-130: Zero-downtime self-update through a socket handoff

**Status:** Proposed
**Date:** 2026-12-17

## Context

A one-click update swaps the binary, runs the new binary's migrations, then
exits so the supervisor starts temps again on the new version. Two problems
follow:

1. **Every update is an outage.** Ports 80/443 close when the process exits
   and stay closed until the new process has booted and bound them again
   (`RestartSec` plus boot, typically 10 to 45 seconds — the
   `ESTIMATED_RESTART_SECS` the console already shows).
2. **The restart depends on how the unit is configured.** On a reported
   install the unit had `Restart=on-failure`, the update exited 0, systemd
   treated that as a deliberate stop, and the host stayed down until someone
   started it by hand.

The phase 1 fix (a separate change: exit status 75 so `Restart=on-failure`
relaunches, plus reading the unit's `Restart=` and falling back to a manual
restart when it would not relaunch) removes the outage that never recovers,
but not the routine one.

[ADR-017](./017-split-proxy-console-processes.md) listed Pingora's graceful
upgrade as alternative iv for a future zero-downtime proxy upgrade; this ADR
takes it up for `temps serve --role=all`.

Pingora 0.9 already implements the hard part: a server started with
`Opt { upgrade: true }` connects to `ServerConf.upgrade_sock` during
`bootstrap()` and receives the listening sockets over `SCM_RIGHTS`; the old
server sends them when its `ShutdownSignalWatch` returns
`ShutdownSignal::GracefulUpgrade`, then drains for
`graceful_shutdown_timeout_seconds`. temps already supplies its own watch
(`ShutdownSignalBridge`) and today sets `upgrade: false`.

## Decision

An update that can hand over does so; everything else keeps the
exit-and-restart path with its fixes.

### The handoff

1. The running process (A) has swapped the binary and applied migrations, as
   today.
2. A spawns the new binary (B) as `temps serve <same arguments> --successor
   <handoff dir>`, with `upgrade_sock` set to a per-attempt path under the
   data directory (in a `0700` directory, removed afterwards).
3. B boots in **successor mode**: database pools, plugins and routing tables
   load, and no background job, scheduler, leader election or non-Pingora
   listener starts; its Pingora server bootstraps with `upgrade: true` and
   waits on the socket.
4. A's watch returns `GracefulUpgrade`; Pingora sends the 80/443 sockets; B
   starts accepting immediately; A stops accepting and drains in-flight
   requests.
5. A stops its background tasks and closes its other listeners (console,
   container DNS on the bridge, egress proxy, internal ports), then tells B
   over a control socket that they are released.
6. B binds those listeners and starts its background tasks (gap of
   milliseconds on those; public 80/443 sees no gap).
7. A tells systemd B is the main process (`sd_notify MAINPID=<B>`), writes the
   attempt journal, and exits 0. B confirms the public listeners as today
   (`confirm_public_listeners`).

### Failure before the handoff leaves A serving

If B exits or has not connected to the upgrade socket within a deadline
(120 s), A kills B, restores the `.bak` binary, keeps serving and records the
attempt as failed with B's last log lines. Migrations have already run at that
point, as today; the old binary keeps working on the migrated schema only
because migrations stay backward-compatible for one release.

### When the handoff is used

Checked at startup and reported in the capability before the click:

- `--role=all` (this process owns 80/443) on Linux;
- systemd with `Type=notify` and `NotifyAccess=main` (or `all`) — the
  installer unit gains these plus `READY=1` once listeners are bound;
- not in a container;
- enough available memory for a second process.

Otherwise fall back to exit-and-restart (exit 75, or the manual mode when
`Restart=` would not relaunch). launchd keeps the fallback.

## Consequences

- 80/443 keep serving through updates on standard Linux installs, and a new
  binary that cannot boot no longer takes the host down.
- For a few seconds two processes share the database: pool sizes must leave
  room for both, and nothing in successor mode may write before step 6 (a
  dedicated regression test covers this).
- Memory peaks at about twice the resident set during the handoff: on the
  1 vCPU / 2 GB target, check available memory first and fall back when the
  peak would not fit.
- A and B must speak the same Pingora upgrade wire format; a Pingora upgrade
  that changes it needs a release that falls back for one version.
- Existing installs keep the fallback until their unit is updated, and the
  capability says which path and why.

## Alternatives considered

- **Exit and restart.** Kept as the fallback; always a 10 to 45 s outage.
- **`execve` in place.** Keeps the PID, but cuts in-flight requests and leaves
  nothing serving if the binary cannot boot.
- **Split proxy/console** ([ADR-017](./017-split-proxy-console-processes.md)).
  Complementary; the same handoff applies to `temps proxy` there.

## Implementation phases

1. Exit status and restart-policy check (separate change).
2. Pingora handoff for 80/443 behind the capability checks, with A keeping all
   background work until release; tests for successor-mode guarantees and the
   failure path.
3. Sequenced release of non-Pingora listeners and background tasks.
4. Installer unit update (`Type=notify`, `NotifyAccess=main`, `READY=1`) and
   docs for existing installs.

## Amendment (2026-12-30): the split console queues instead of handing over

The handoff stays limited to `--role=all`. In the split topology
([ADR-017](./017-split-proxy-console-processes.md#amendment-2026-12-30-systemd-holds-the-console-listeners))
the process that updates itself is the console, which does not own 80/443. It
exits and is started again, and systemd holds its listening sockets meanwhile, so
requests wait for the new version. The capability shown before the click says
whether that will happen: sockets inherited, requests wait; not inherited,
which addresses close, with a link to the setup.

The updater's exit is no longer immediate. It finishes requests in progress
within a bounded time, as `SIGTERM` now does, before the process ends with
status 75.

A `--role=all` process can inherit its console listeners from systemd as well.
Its successor receives them by descriptor number: the predecessor's copies are
the only way in, because nothing else can bind an address systemd holds. The
gap in step 6 becomes a wait on those listeners.
