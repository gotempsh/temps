<!--
SPDX-FileCopyrightText: 2024-2026 Temps Contributors
SPDX-License-Identifier: MIT OR Apache-2.0
-->

# ADR-124: A worker asks for labels, an operator approves them

**Status:** Accepted
**Date:** 2026-12-03
**Amends:** [ADR-091](./091-change-worker-labels-after-join.md) (changing a worker's labels after it joined)

## Context

Labels decide where work is placed: which environments a selector matches,
whether a node is dedicated, builds images or is an edge. In ADR-091 the node
asserts its own labels in every heartbeat and the control plane stores whatever
it receives.

So whoever holds a worker's token decides what is placed on it. A worker that is
no longer trustworthy can report `tier=secret` and receive, on their next
deployment, the environments an operator reserved for other machines, with
their secrets; or drop `temps.sh/role=dedicated` and receive unpinned work.

## Decision

### D1. A heartbeat only asks

`nodes.labels` is what the scheduler reads, and a heartbeat never writes it. A
heartbeat that reports other labels stores them in `nodes.reported_labels`,
which nothing schedules by, and is audited once as `NODE_LABELS_REQUESTED`.
Reporting the node's own labels again withdraws the request. Labels an
operator could not read (more than 64, a key or value over the limits of ADR-091
D2, a value that is not a string, control or invisible characters) are logged and
not kept, and the heartbeat's answer says why.

This covers removing a label as well as adding one: leaving a role lets work in.

### D2. An operator approves exactly what was shown

`POST /internal/nodes/{node_id}/labels/approve` (`settings:write`) carries the
labels the operator saw. If the node asks for anything else by then, it is a 409
and nothing changes. An approval is audited as `NODE_LABELS_CHANGED` with the
user who gave it. The console offers it where the labels are shown, with what
would change, and the CLI as `temps nodes approve-labels <node-id>`.

There is no "reject": a request does nothing until it is approved, and goes away
when the worker reports its own labels again.

### D3. Joining sets labels

`temps join --labels` still decides a node's labels, because an operator issued
the token it joins with, and a join again replaces them and drops a waiting
request. A cluster that still accepts the legacy shared join token lets its
holders choose labels, as it lets them add whole nodes; single-use enrollment
tokens do not have that problem.

### D4. `temps agent labels` keeps working

It edits `agent.json` as before. The heartbeat's answer says whether the labels
are in use (`labels_pending`, or `labels_refused` with the reason), the agent records
that in `labels-status.json`, and the command says the change waits for an
administrator, or why it is refused. `list` shows it
until the approval, which the next heartbeat brings back. A command on an
older agent reports the labels as accepted when they are only received; the
console shows the truth.

### D5. Existing nodes keep their labels

The migration adds one nullable column. A node whose agent reports what is
stored, which is every one that worked before, sees no change. An older binary
run against the newer schema follows the heartbeat again.

## Consequences

- Changing a label takes two steps: the command on the worker, and one click.
- A node started with labels it did not join with (`TEMPS_NODE_LABELS` added
  later) shows them as waiting.
- A compromised worker can still lie about its capacity and architecture, and
  runs whatever is already placed on it. Labels are no longer a way to attract
  more.
