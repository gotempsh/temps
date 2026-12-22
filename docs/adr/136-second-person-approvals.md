<!--
SPDX-FileCopyrightText: 2024-2026 Temps Contributors
SPDX-License-Identifier: MIT OR Apache-2.0
-->

# ADR-136: A second person approves the changes that decide what runs

**Status:** Accepted — 2026-12-19

Related: [ADR-124](./124-worker-labels-need-approval.md) (another change that
waits for a decision).

## Context

Temps already asks an administrator to re-verify a second factor before a
destructive action (`SensitiveAction`, `SensitiveActionAuthorizer` in
`temps-core`, the default policy in `temps-auth`). That protects an account
whose session was taken. It does not help when the account itself is the
problem: one administrator, or one credential with an administrator's
permissions, can still decide alone what code runs on the installation's
hosts and how far it may reach.

Some changes are of that kind. Creating a project, pointing an existing
project at a different repository or branch, and letting a project skip the
checks made on its Compose file each decide what the hosts execute. An
installation run by more than one person may want a second one to look at
such a change before it takes effect.

The existing `ai_pending_actions` table holds an action an AI agent proposed
and a person confirms. It was considered as the base for this and set aside:
its row belongs to a conversation, the person who confirms may be the person
who asked, nothing in it is encrypted or replayed, and its lifecycle has no
running or failed state. Generalising it would have loosened invariants on
both sides.

## Decision

### D1. A fourth decision: `RequireApproval`

`SensitiveActionDecision` gains `RequireApproval`, next to `Allow`,
`RequireVerification` and `Deny`. An authorizer returns it when the action
may happen, but not on this caller's word alone.

Every caller of an authorizer handles it explicitly; there is no wildcard
arm. A handler that cannot hold its request answers it by refusing (D7).

The principal an authorizer is asked about gains `Unattended`, for a caller
with no credential of its own kind. The default policy denies it the actions
that need step-up, as before, and treats it like any other caller for the
ones that need approval.

### D2. Off by default, and unchanged while off

The default policy sorts every action into one of two classes, in an
exhaustive `match`:

- **step-up**: every action that existed before this ADR. Nothing about them
  changes.
- **second person**: updating a project's Compose security policy
  (`update_compose_security_policy`), creating a project (`create_project`),
  changing a project's source (`change_project_source`), changing the
  approval settings (`change_approval_settings`), and, for an environment
  marked protected, deploying to it by hand
  (`deploy_to_protected_environment`), promoting into it
  (`promote_to_protected_environment`), rolling it back
  (`rollback_protected_environment`) and removing its protection
  (`unprotect_environment`).

A second-person action is decided by one instance setting. Off, which is the
default and the state of every existing installation, the answer is `Allow`
for every caller, with no challenge: these actions were never challenged and
still are not. On, the answer is `RequireApproval` for every caller, a
browser session as much as an API key. No install changes behaviour by
upgrading.

The cost while off is one primary-key read of the settings row per gated
request.

### D3. The settings are one row, and turning them off needs approval

`approval_settings` holds at most one row: `enabled` (false),
`approver_mfa_min_age_hours` (24, 0 to 8760) and `request_ttl_hours` (24, 1
to 720). It is a table and not an environment variable so that it is changed
at runtime through the API and the console, and audited like any other write.

Turning approvals on is refused unless another administrator with a
Temps-local second factor exists; otherwise the first held request could
never be approved.

While approvals are on, any change to the settings is itself a held change.
Turning them off, or shortening the minimum age of an approver's second
factor to nothing, would otherwise be the way round them.

If every approver is lost, the row is changed in the database. A break-glass
procedure is out of scope (D10).

### D4. The pending change is its own table

`approval_requests` holds one row per held change: the requester (an account,
and the kind and id of the credential it used), the action, the project and
environment it concerns, the permission the action needs, a summary and a
short list of details for the person deciding, the request itself (method,
path and query, body), its status, the person who decided, an optional note,
and the expiry.

The body is encrypted at rest with `EncryptionService`. The details are not:
they are stored and listed as written, to approvers and to the assistant's
read tools. So they never carry values that are secret in the request; they
name what changes and count the rest. A Git URL is shown with its userinfo
and query masked. A command shows none of its elements, only how many there
are: nothing tells a flag name from a value, or a program from an argument to
the image's own entrypoint, without knowing the image.

Lifecycle: `pending` to `executing` to `executed` or `failed`; `pending` to
`rejected`, `cancelled` or `expired`. The move from `pending` to `executing`
is a conditional update, so two approvals of one request run it once. Overdue
requests are settled when the list is read or a decision is attempted; no
background task runs for them.

Bounds: a held body is at most 256 KiB, a path 2,048 bytes, a requester has
at most 20 pending requests, and an identical pending request from the same
credential returns the existing one. The lookup for that request, the count
and the insert run in one transaction under an advisory lock keyed by the
requester, so concurrent submissions neither record a change twice nor pass
the limit together.

### D5. What was approved is what runs

A gated handler does not describe its change to the approval service. It
hands over the request it received: the method, the original path and query,
and the exact bytes of the body, read once by the `HeldJson` extractor before
they are parsed.

On approval the stored request is sent through the console router again. It
runs the same handler, the same validation and the same permission checks as
any request, and therefore reflects the installation as it is at approval
time: a project deleted in between is a `404`, recorded on the request as
`failed`.

The replayed request carries the **approver's** identity and an
`ApprovedChange` marker naming the request and its action. The gate accepts
the marker once, and only for the action it names. The marker is a
server-side request extension; a client cannot supply it.

Nothing the requester sends after the request was held changes what runs. A
later, different request is a new pending request with its own decision.

Some held requests write a whole record rather than one field: a project
update, an environment's settings, the approval settings. Replayed over a
record someone changed while the request waited, such a request would
quietly undo that change. Those gates store a **precondition** with the
request: a SHA-256 fingerprint of the fields the request writes, as they
were when it was held (bookkeeping such as `updated_at` or the last
deployment time is left out). The replayed request carries the fingerprint
in its `ApprovedChange` marker, and the gate compares it with the record as
it is now. A mismatch answers `409 APPROVED_CHANGE_STALE`, the marker is not
claimed and nothing is written; the requester asks again against the current
state. Requests that create something, or that carry their whole subject
(a Compose policy, a deployment), store no precondition. An image deploy
that leaves its image, command or health check to the project's saved
runtime does not carry its whole subject: it is shown that runtime, and its
precondition is the runtime's fingerprint.

The gate decides from the record as the handler read it, and the write takes
its lock later. The writes therefore compare again under their own lock, in
the transaction that saves: the approval settings against the snapshot the
handler checked (`409 APPROVAL_SETTINGS_CHANGED`), an environment's settings
against the fingerprint (`409 ENVIRONMENT_SETTINGS_CHANGED`), and each write
of a project's source against the source the gate read (`409
PROJECT_SOURCE_CHANGED`). This covers a save that needed no approval against
what it read as well as an approved one: neither can write over a change
committed in between. A replayed approval of a project's source carries the
whole project state it was held against, and the write compares that state
too, so an approved change never lands over a newer edit of any setting. A
project settings save is one transaction: a refused save leaves none of its
settings changed. The webhook a save needs at the Git provider is created
before that transaction, because no provider is called with one open, and is
removed again when the save is refused; the one it replaces is removed only
after the commit. A provider that refuses the new webhook does not refuse the
save. A project that keeps its repository and its Git connection keeps the
webhook it has. One that changes either, even the connection alone, is saved
without a webhook, and the old one is removed. The save's answer does not say
so: a saved change of source is not an installed webhook. Saving the Git
settings again with the connection named asks the provider again, and it can
refuse again; without the connection nothing is asked. A replayed approval runs
the same save. The preview
environments toggle decides what a branch push runs, so a save that sets it
reads the source through the gate as a save naming a repository does, and the
write compares the source under its lock. With approvals off the gate answers
before reading the project; a save that writes the source then compares it
with its own first read, because its checks and its webhook were made for it. The
toggle's own value, like the other fields, is not gated and stays
last-writer-wins.

### D6. Who can approve

All of these hold at the moment of approval, checked against the database
and not against the session's cached copy:

1. The approver is signed in with a browser session. API keys and CLI tokens
   can request; they can never approve or reject.
2. The approver is not the requester, and did not create the credential that
   asked: an API key issued for another user records who issued it, and that
   person stands behind the request as much as its owner does.
3. The approver holds `approvals:write` and the permission the action itself
   needs.
4. The approver has a Temps-local second factor, enrolled longer ago than
   `approver_mfa_min_age_hours`. `user_mfa_enrollments` records when, kept by
   a trigger on `users` so that no code path can enrol a factor without it.
   An account whose enrolment time is unknown cannot approve.
5. The approver's session passed step-up recently; otherwise the answer is
   the usual `428 STEP_UP_REQUIRED`.
6. The requester's account still exists, and the credential that asked is
   still active and unexpired. Revoking a credential withdraws what it asked
   for.

A requester can cancel their own request. Rejecting needs the same session
and separation as approving, without the second-factor age.

`approvals:read` (every built-in role) lists requests; a caller without
`approvals:write` sees only their own. `approvals:write` is the
administrator's.

A deployment token cannot ask at all. Temps hands deployment tokens to what
it runs: every deployment receives one (reusing a non-expiring token a
person created when one fits), and a workspace's `TEMPS_API_TOKEN` is one.
Whoever can read such an environment may hold the token, so the account that
created it proves nothing about who used it, and no person can be bound to
what it asks. The gate refuses it with `403 APPROVAL_NOT_AVAILABLE`, naming
an API key or the console instead; a request recorded from one anyway can be
rejected but never approved (`409 APPROVAL_REQUESTER_UNATTRIBUTED`).

An unattended caller (a plugin's call) has no account behind it and binds
nobody; the approver is shown the kind of credential that asked. The list
offers a decision only to someone these rules allow, and Approve only when
the credential that asked still stands.

### D7. A held request answers `403`, and a path that cannot hold one refuses

A held request answers `403` with a problem of type
`https://temps.sh/probs/approval-required`: `error_code: APPROVAL_REQUIRED`,
the request's id, the action and the expiry. It is a `403` and not a `202`
because nothing was accepted to be done: a client that treats `2xx` as
success must not conclude the change happened.

Three ways for a handler to ask, all in `ApprovalGate`:

- `require`: hold the request and replay it (D5). For JSON handlers.
- `require_unheld`: refuse with `403 APPROVAL_NOT_AVAILABLE` and say what to
  do instead. For a path whose request cannot be stored and replayed
  faithfully: one that streams, runs for a long time, or creates several
  things at once.
- `allows`: ask without recording, so a handler skips work it only needs for
  the summary when the answer is `Allow`.

`require_sensitive_action`, the existing helper, answers `RequireApproval`
with the same refusal.

### D8. What is gated, and what is refused while approvals are on

Held and replayed:

- `PUT /projects/{id}/compose-security`.
- `POST /projects` and `POST /projects/from-template`.
- A change to a project's repository, branch, Git connection or kind of
  source, through any of the project update endpoints. A request that leaves
  the source as it is passes without a request for approval.
- A change to the branch an environment deploys.
- A change to the approval settings.

Refused, because the path cannot be held: importing a workload, creating a
multi-service project group from a template, importing services into one,
retrying such an instantiation, and writing a group's repository through to
its projects.

#### Protected environments

`environments.protected` already stops a Git push from deploying to an
environment. While approvals are on it also means that a person's own
deployment there waits for a second person. The handler asks only when the
environment is protected, so an unprotected environment, and every
environment while approvals are off, behaves as before without a read of
the settings.

Held and replayed, because each is a small JSON request or has no body:

- `POST /projects/{id}/trigger-pipeline` to a protected environment. A
  pipeline that names no commit builds the branch as it is when the approved
  request runs, and the approver is told so; to approve one commit, the
  requester pins it.
- `POST /projects/{id}/environments/{env}/deploy/image` and
  `.../deploy/static`. The image reference is shown as sent; a mutable tag
  resolves when the approved request runs.
- `POST /projects/{id}/deployments/{dep}/promote` into a protected
  environment.
- `POST /projects/{id}/deployments/{dep}/rollback` where the deployment's
  environment is protected.
- Turning `protected` off in `PUT .../environments/{env}/settings`, which
  would otherwise be the way round all of the above. A save that removes the
  protection and changes the branch is one approval under
  `unprotect_environment`, with the branch change among its details; the
  replayed request goes back through the gate it was approved at.

Refused, because an upload streams up to hundreds of megabytes that the
record does not keep: `.../deploy/source` and `.../deploy/image-upload` to a
protected environment, with a pointer to the request that can be held. So is
`.../deploy/image` with `claim_local`: only the plugin's own verified call
may claim an image from the host's daemon, and a replay by the approver is
not that call. The
source-drop service, which deploys an AI application workspace or a
sandbox's files, refuses a protected environment itself while approvals are
on, so a path written later cannot go round the gate either.

Not gated: a deployment the server makes on its own (moving a running
deployment off a drained node) changes where the current code runs, not
what runs; Git pushes were already kept away by `protected`.

Project creation also has a backstop in the service. `ProjectService`
refuses to create a project while approvals are on unless the caller was
cleared by the gate. Paths that create projects without a person's request
in front of them (importers, AI application workspaces, services a plugin
provisions) therefore stop instead of going round the gate, including paths
written later. The console says so where approvals are turned on.

### D9. Audit

Requesting, approving, rejecting, cancelling and the outcome of the run are
audit events, as are changes to the settings. An approval's event names both
people. The change itself is audited by its own handler when it runs, under
the approver's identity, with the request id in the approval's event tying
the two together.

### D10. What the open-source build includes

Included: the decision, the pending-change record, replay, the approver
rules of D6, one on/off setting for a fixed set of actions, the API and the
console view.

Left to a separate, stricter authorizer registered in place of the default
one: a policy per action or per environment, groups of approvers, more than
one approval for a request, and break-glass. `SensitiveActionAuthorizer` is
the extension point: an authorizer may return `RequireApproval` for any
action, and the mechanism here holds and replays it wherever the handler
asks through `ApprovalGate::require`.

## Consequences

- An installation with approvals off behaves as before, at the cost of one
  indexed read on the gated endpoints.
- With approvals on, a single compromised or mistaken administrator account
  cannot create a project, repoint one, loosen its Compose checks, or put
  code into a protected environment alone.
  Two colluding administrators can; that is the stated limit of the control.
- Automation that creates projects or changes their source with an API key
  receives `403 APPROVAL_REQUIRED` and waits for a person, as does a CI job
  that deploys to a protected environment; uploads to a protected
  environment are refused while approvals are on, as is an upload that would
  give a manual project its first source (a change of source that cannot
  be held), whatever the environment. Imports,
  multi-service templates, AI application workspaces and plugin-provisioned
  services cannot create projects while approvals are on.
- The approver's permissions are the ones that count when the change runs,
  so a requester cannot use an approval to do what neither could do alone.
- A change approved late runs against the present state. It can fail; it
  cannot apply a stale read, and a request that writes a whole record is
  refused with `409 APPROVED_CHANGE_STALE` when that record changed while it
  waited.

## Not decided here

- **Container exec, revealing a secret, and exposure changes** (making a
  project public, opening egress, removing an address rule). A read or an
  interactive session cannot be replayed; they need a grant that lasts for a
  time, which this record does not model.
- **Pausing a deployment instead of holding its request.**
  `temps_core::DeploymentGate` lets a plugin pause a deployment that has
  already started. Holding the request was chosen here because what the
  approver sees is then exactly what runs; a stricter authorizer may still
  pause deployments as well.
