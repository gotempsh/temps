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
with no credential of its own kind, with the account it acts for and the API
key it was called with when there are such. The default policy denies it the actions
that need step-up, as before, and treats it like any other caller for the
ones that need approval.

### D2. Off by default, and unchanged while off

The default policy gives every action one answer, in an exhaustive `match`:

- **step-up**: the actions that existed before this ADR, except those below.
  Nothing about them changes.
- **a second person, for what decides what runs**: updating a project's Compose security policy
  (`update_compose_security_policy`), creating a project (`create_project`),
  changing a project's source (`change_project_source`), changing the
  approval settings (`change_approval_settings`), and, for an environment
  marked protected, deploying to it by hand
  (`deploy_to_protected_environment`), promoting into it
  (`promote_to_protected_environment`), rolling it back
  (`rollback_protected_environment`) and removing its protection
  (`unprotect_environment`).
- **a second person, for what decides who the second person is**: a change
  that gives an administrator another account, or control of one (D8, "Who the
  second person can be"). Creating and restoring a user, changing another
  user's email address, letting the linked Temps Cloud organization sign in,
  and changing the mail server or the address that password reset links use
  were never challenged. Granting a role, resetting another user's password or
  second factor, and changing an identity provider or its role mappings
  already asked for step-up, and still do while approvals are off.

A second-person action is decided by one instance setting. Off, which is the
default and the state of every existing installation, every action is answered
as before this ADR: `Allow` with no challenge, or step-up where it asked for
step-up. On, the answer is `RequireApproval` for every caller, a browser
session as much as an API key, which step-up lets through. No install changes
behaviour by upgrading.

The cost while off is one primary-key read of the settings row per gated
request.

### D3. The settings are one row, and turning them off needs approval

`approval_settings` holds at most one row: `enabled` (false),
`approver_mfa_min_age_hours` (24, 0 to 8760) and `request_ttl_hours` (24, 1
to 720). It is a table and not an environment variable so that it is changed
at runtime through the API and the console, and audited like any other write.

A save that leaves approvals on is refused unless another administrator could
approve under the settings being saved: their Temps-local second factor and
their administrator role are both at least as old as the minimum age in that
save (D6). Otherwise the first held request, turning approvals off included,
could not be approved.

While approvals are on, any change to the settings is itself a held change.
Turning them off, or shortening the minimum age of an approver's second
factor to nothing, would otherwise be the way round them.

An administrator left alone can no longer turn approvals off, or make a
second administrator, from the console: that is the point of D8. The way out
is on the host, for whoever already holds the database credentials:

- `temps approvals disable` turns approvals off and leaves the other settings.
- `temps restore-admin --email <address>` (or `--user-id <id>`) brings a
  deleted account back if it was deleted, and gives it the administrator role.
- `temps reset-admin-password` sets a new password for an administrator who
  has not been deleted.

The first two write an audit event with no actor and the command as its
source. None of them is reachable over the API.

### D4. The pending change is its own table

`approval_requests` holds one row per held change: the requester (an account,
and the kind and id of the credential it used), the action, the project and
environment it concerns, the permission the action needs, a summary and a
short list of details for the person deciding, the request itself (method,
path and query, body), its status, the person who decided, an optional note,
and the expiry.

The body is encrypted at rest with `EncryptionService`. The summary and the
details are not: they are stored and listed as written, to approvers and to
the assistant's read tools. So they never carry values that are secret in the
request; they name what changes and count the rest. A Git URL is shown with
its userinfo and query masked. A deployment from an image or a static bundle
shows the health check that decides whether it goes live, resolved as the
deployment resolves it, with any query left out. A detail longer than 400
characters is cut, and says so.

An approver has to see what will run, and that can hold a secret: a command, a
build setting, a Compose file. Two things carry it, and both are answered only
when a person who can decide the request opens it in a browser session, never
in the list, a log or an audit event:

- A **sealed detail** is encrypted beside the body. It holds what the request
  does not say itself: the project's saved command, the build settings a
  pipeline or a rollback uses. Everybody else sees its name and that it is not
  shown.
- **Every field the request sets**, read from the held body at that moment and
  stored nowhere. Nothing is left out and nothing is cut. The value of a field
  named like a credential, every value in a set of variables, and the
  credentials in a URL are replaced by `***`; the name stays, so the approver
  knows that it is there. A command is shown whole, whatever it looks like:
  hiding part of it would hide what runs. Characters that are invisible or
  reorder the text around them are written out.

An API key gets neither of the two, whatever its permissions, because no key
can decide a request. Nor does the AI assistant: it reads as the administrator
it works for, but it decides nothing and what it reads goes to a model
provider.

Lifecycle: `pending` to `executing` to `executed`, `failed` or
`interrupted`; `pending` to `rejected`, `cancelled` or `expired`. The move
from `pending` to `executing` is a conditional update, so two approvals of
one request run it once. `failed` means the change answered with an error.
`interrupted` means nobody knows: the server stopped while the change ran, or
it did not answer within 30 minutes, so it may have taken effect. It is not
run again, since running it twice may be worse than not at all, and the
approver and requester are told to check the target first. Overdue requests
are settled when the list is read, and every five minutes by a background
sweep, three indexed statements when there is nothing to do.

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
server-side request extension; a client cannot supply it. It also names the
account that asked, because running with the approver's authority does not make
the change theirs: a project created this way, and the databases created with
it, belong to the requester, and a template is forked with the requester's own
Git connection.

Nor does it let through what else the request does. The approver was asked
about the gated change, and an administrator passes checks that are not about
it. So the marker also carries what the requester may do when the change runs,
and a handler that decides on more than its guards asks that instead of the
approver (`RequestAuthority`): which existing databases a new project may be
linked to and whose one-time claim on an unlinked one is used, whether an
environment's resource limits may exceed the instance's ceilings, and whose Git
account reads the repository a pipeline builds.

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
state. A request that creates something, or that carries its whole subject
(a Compose policy, an image deploy that names its image, command and health
check), stores no precondition.

A deployment that takes what it runs from somewhere else does not carry its
whole subject, and its precondition is a fingerprint of that:

- An image deploy that leaves its image, command or health check to the
  project's saved runtime: that runtime.
- A pipeline: the project's repository (and whether its URL or its owner and
  name is cloned), branch and Git connection, its root directory, preset and preset settings, and the environment's branch.
- A promotion or a rollback: the deployment that runs again, and the same
  source and build settings, since one whose image is gone is built again.

A change to an account stores who the account belongs to (its name, email
address and identity), and a change to an identity provider the provider as it
was: "make this account an administrator" is approved for the person it named
then.

The gate decides from the record as the handler read it, and the write takes
its lock later. The writes therefore compare again under their own lock, in
the transaction that saves: the approval settings against the snapshot the
handler checked (`409 APPROVAL_SETTINGS_CHANGED`), an environment's settings
against the fingerprint (`409 ENVIRONMENT_SETTINGS_CHANGED`), and each write
of a project's source against the source the gate read (`409
PROJECT_SOURCE_CHANGED`), with the build settings it read when the project has
a protected environment. This covers a save that needed no approval against
what it read as well as an approved one: neither can write over a change
committed in between. A replayed approval of a project's source carries the
whole project state it was held against, and a write made in one transaction
(the Git settings, the source type, a full project update) compares that
state too, so an approved change never lands over a newer edit of any
setting. A project settings save commits its parts in separate transactions:
it compares the source and the held state on its first read, before any part
commits, and its source parts again under their locks. The preview
environments toggle decides what a branch push runs, so a save that sets it
reads the source through the gate as a save naming a repository does. It is
saved in the same transaction as the source when the save writes the source,
and is compared with the source read under its own lock when it does not; a
refused source write leaves it unsaved. With approvals off the gate answers
before reading the project, and the save compares no source, as before. The
toggle's own value, like the other fields, is not gated and stays
last-writer-wins.

#### Every write confirms what its gate answered

Comparing once more is not left to each handler to remember. A gate does not
answer "go ahead". It returns a `Clearance`, which the write takes as an
argument and confirms in its own transaction, once it holds the rows it
changes:

- `Approved`: the write builds the fingerprint again from the locked row, and
  answers `409 APPROVED_CHANGE_STALE` on a difference. An approved change that
  enables an identity provider therefore never undoes a disable that committed
  just before it, and an approved rollback never builds from settings saved
  while it waited.
  An approved change also has to start its write within 30 minutes of the
  approval. Whichever comes first decides, once. When the time is over first,
  the change is stopped where it waits, what it had not committed is rolled
  back, and its request is recorded as `interrupted`; a write that gets that
  far all the same answers `409 APPROVAL_RUN_ENDED`. When the write has started
  first, it can no longer be called back: it goes on and is audit-logged, and
  the approval waits up to 10 minutes more to record what it answered. Only a
  write still unanswered after that is recorded as `interrupted` and may take
  effect later, which is why that outcome says to check the target.

  A write starts when nothing is left to wait for. Project saves and
  creations, restored environments, deployments and the approval settings start
  with the commit of their (first) transaction (`commit_cleared`), and a
  deployment built from a queue, a rollback that builds its target again
  included, starts where it is queued. A creation that makes a repository at
  the Git provider starts before that, because no rollback removes it. Every
  other write starts where it confirms, with the rows it changes locked.

  A change stopped while it waits for a database lock keeps the locks it holds
  until PostgreSQL has answered that wait. So the writes that start with their
  commit wait at most a minute for each lock (`begin_cleared`), or less where
  the database's own `lock_timeout` is shorter, and fail after that with
  nothing saved. Once a write has started nobody stops it, and its later
  transactions wait as the database is set to: giving up would leave it half
  made.
- `NotAsked`: approvals were off when the gate looked. That can go out of date
  too: checking a repository takes as long as its host likes, and somebody may
  turn approvals on meanwhile. The write reads the settings row `FOR SHARE` and
  answers `409 APPROVAL_NOW_REQUIRED` when they are on by now; sent again, the
  request is held. The lock lasts until the write commits, so approvals are
  turned on either before the change, which is then refused, or after it. The
  migration creates that row, because a lock on a row that does not exist
  holds nobody back.
  Before something a rolled-back write does not undo (a repository created at
  the Git provider), the settings are read once more without the lock.
- `Settled`: there is nobody to ask, with approvals on or off. Temps acts on
  its own, an operator acts from the host, or the request does not change what
  the gate protects. Nothing is read.

The type is `must_use` and has no default a gate could fall back to, so a gate
whose answer reaches no write is a warning, and the build denies warnings. The
service asks for itself where a request is refused rather than held: a project
insert (D8), a project group writing its repository through to its projects, a
mail server for account mail.

What else decides whether a second person is asked is read under a lock as
well. A save that protects an environment takes the same advisory lock as a
save of its project and a deployment to it, so one of them always sees the
other: a change to the build settings, or a deployment, that nobody approved
is refused once the environment is protected and approvals are on.

A pipeline is written twice, by the request that asks for it and later by the
consumer of the queue that creates the deployment. The job carries the
clearance and, for an approved one, the project state the approver was shown.
The consumer refuses an approved job when the project no longer matches, also
on the row the deployment is planned from, and a job nobody was asked about
when its environment is protected by then and approvals are on. The refusal is
recorded as a failed deployment that says why.

### D6. Who can approve

All of these hold at the moment of approval, checked against the database
and not against the session's cached copy:

1. The approver is signed in with a browser session. API keys and CLI tokens
   can request; they can never approve or reject. Nor can the AI assistant,
   which works with the session of the person it helps: the handlers that
   approve, reject and change the settings refuse its calls.
2. The approver is not the requester, did not create the credential that
   asked, is not the account the request changes, and never approved a
   password reset of anyone who stands behind the request, which showed them
   that account's new password (D8). Nor did anyone behind the request ever
   approve a reset of the approver. An API key issued for another
   user records who issued it, and that person stands behind the request as
   much as its owner does. A key made with a key records the person behind the
   key that made it; made for a third account, it would have two people behind
   it and could record one, so that is refused. Rotating a key keeps the
   person it records, unless it is rotated with a key somebody else issued:
   then that person has seen the new key, and is recorded; if the key already
   records a third person, that rotation is refused. Rotating a key also
   withdraws what its old secret asked for. A plugin's call carries the key it
   was made with, and is covered the same way.
3. The approver holds `approvals:write` and the permission the action itself
   needs.
4. The approver has a Temps-local second factor and the administrator role,
   both for longer than `approver_mfa_min_age_hours`: an account promoted a
   moment ago cannot approve. `user_mfa_enrollments` records when the factor
   was enrolled, kept by a trigger on `users` so that no code path can enrol
   one without it; `user_roles` records when the role was given. An account
   whose enrolment time is unknown cannot approve. A role that was removed and
   given again starts over.
5. The approver's session passed step-up recently; otherwise the answer is
   the usual `428 STEP_UP_REQUIRED`.
6. The requester's account still exists and still has the permission the
   action needs, on its project; they may still do everything they could when
   they asked (`requester_grant` keeps their role, or the permissions it was
   narrowed to, because a handler can ask for more than the permission a
   request names, and the replay runs as the approver, who has all of it); and
   the browser session or API key that asked is still active and unexpired.
   This is checked at approval and again right before the request is claimed.
   The claim repeats in its own statement what can end meanwhile: the
   credential, both accounts, the administrator role of each and the
   approver's verified session. Nothing that waits stands between the claim
   and the run, so access that ended before the claim stops the request, and
   a withdrawal and a claim settle on the row: whichever comes first holds. A
   requester who may do less than when they asked is refused
   (`409 APPROVAL_REQUESTER_LOST_PERMISSION`), also when what they lost has
   nothing to do with the change; they ask again. Ending the credential
   withdraws what it asked for, as signing out does. Ending every session of
   an account withdraws everything the account asked for, with any credential:
   an administrator ending someone's sessions, a password or second-factor
   reset, deleting the account, or a change to its identity provider that ends
   the sessions it opened. `temps login` creates an API key, so a CLI is
   covered as one. Work the server runs for an account with no session behind
   it (recorded as `cli_token`) has no token to revoke and stands as long as
   the account does.

A requester can cancel their own request. Rejecting needs the same session
and separation as approving, without the ages of rule 4. The account a request
changes may reject it, although it may not approve it.

`approvals:read` (every built-in role) lists requests; a caller without
`approvals:write` sees only their own. `approvals:write` is the
administrator's.

An API key bound to a project or to one of its environments, which is what a
pipeline should hold, can list, read and cancel the requests that same key
made there, and nothing else under `/approvals`: not the other requests of its
account, not the settings, and never a decision.

A deployment token cannot ask at all. Temps hands deployment tokens to what
it runs: every deployment receives one (reusing a non-expiring token a
person created when one fits), and a workspace's `TEMPS_API_TOKEN` is one.
Whoever can read such an environment may hold the token, so the account that
created it proves nothing about who used it, and no person can be bound to
what it asks. The gate refuses it with `403 APPROVAL_NOT_AVAILABLE`, naming
an API key or the console instead; a request recorded from one anyway can be
rejected but never approved (`409 APPROVAL_REQUESTER_UNATTRIBUTED`).

A plugin's call that names no account has nobody behind it and binds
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

Each returns the `Clearance` the write confirms (D5).

`require_sensitive_action`, the existing helper, answers `RequireApproval`
with the same refusal.

### D8. What is gated, and what is refused while approvals are on

Held and replayed:

- `PUT /projects/{id}/compose-security`.
- `POST /projects` and `POST /projects/from-template`.
- A change to a project's repository, branch, Git connection or kind of
  source, through any of the project update endpoints. A request that leaves
  the source as it is passes without a request for approval.
- For a project with a protected environment, a change to its root directory,
  preset or preset settings (build and install commands, Dockerfile, Compose
  file), as `change_project_source`: Temps builds a protected environment
  again from these settings with nobody deploying, when a node is drained or
  lost.
- A change to the branch an environment deploys.
- Creating an environment under the name of a deleted one, when it names
  another branch: that restores the deleted environment, and its variables and
  secrets would reach other code. The creation checks it again under the
  project's lock (`409 ENVIRONMENT_RESTORE_NOT_CHECKED`).
- A change to the approval settings.

Refused, because the path cannot be held: importing a workload, creating a
multi-service project group from a template, importing services into one,
retrying such an instantiation, and writing a group's repository through to
its projects. Leaving a group's repository, or taking it away from the group,
keeps every project's source as it is and asks nobody.

A project whose containers get the host's Docker socket (ADR-045) is deployed
and changed by administrators only. The replayed request has the approver's
authority, so that rule is asked of the requester before the request is held,
and the approver is told that what they approve is root on the server.

A project deploys through its Git connection, and a connection is used by the
person who connected it, or by the team once they share it. That is asked of
the person who wants the change, before the request is held and again when it
runs: the approver lends neither their own connections nor their permissions.

Not gated, because none of them gives anybody an account, a decision or a way
to run code:

- Sharing a Git connection with the team, or taking it back. Only its owner
  shares it, and what they share is their own access. Pointing a project at it
  is a change of source and waits.
- Turning a rule that requires a second factor on or off. Somebody who approves
  has a second factor of their own whatever the rules say (D6).
- Choosing which security notifications are sent and who receives them. The
  destinations approved until then are told of every such change, and that
  notification cannot be turned off.

#### Who the second person can be

One administrator who can make a second account, or take one over, is both
people. While approvals are on these wait for somebody else, whichever
credential asks:

- `POST /users`, restoring a deleted user, granting a role, resetting another
  user's password or second factor, and changing another user's email address
  (a password reset link goes there). An API key cannot change even its own
  account's address, nor allow an identity to be linked to it: both are done
  from the console, with step-up.
- Confirming a privileged role that single sign-on asked for (ADR-138), which
  is granting that role; dismissing one takes nothing and is not held.
  Resetting another user's single sign-on link: whoever signs in next through
  that provider with the account's address gets the account. The approval is
  for that account and that provider as the approver read them.
- Creating or changing an identity provider, and creating or deleting a role
  mapping. An edit that would unlink the provider's users, or that needs a
  permission the requester lacks, is refused before it is held, and what an
  approved edit may change is what the person who asked for it may change.
- Letting the administrators of the linked Temps Cloud organization sign in
  (`PATCH /cloud/features`). The approver is shown which organization that is,
  and the approval is for that one: linking another is not held while sign-in
  is off, so a request held against a different link is stale. Linking the
  installation anew while they may sign in is refused: an enrollment code works
  once and expires.
- Creating or changing a mail server that password reset links are sent
  through. Changing the installation's external URL, which those links point
  at, is refused: the settings document it is part of is too large to hold.

Taking access away is not held, so that an account can be contained at once:
deleting a user, removing a role, ending sessions, deleting an identity
provider or only disabling it, turning Cloud sign-in off. An update that
disables a provider and sets anything else waits whole. The console (and `temps users role
--set`) changes a role by replacing it in one request (`replace_other_roles`),
which waits whole: the account keeps the role it has until somebody approves
the new one. To take an administrator's access away at once, remove the role
(`temps users role --id <id> --remove admin`) or delete the user.

No password is ever part of a held request. Creating a user with one is
refused (`403 APPROVAL_NOT_AVAILABLE`); without one, the owner sets it from
the reset email. An approved password reset makes the temporary password when
it runs and answers it once, to the approver, with `Cache-Control: no-store`.
It is not stored, logged or audited. The approver then held a password of
that account, so they cannot approve what it asks for, nor what is asked with
a key it issued, and it cannot approve what they ask for. The owner choosing a
new password does not lift this: whoever holds the temporary one can sign in
and choose the new one too, and Temps cannot tell the two apart. Nor does a
later reset, whoever approves it: it ends the account's sessions, but not a key
that was made, rotated or issued while somebody else could sign in, nor an
email address that was changed. `user_password_recipients` records everyone
who was shown a password of an account, in the transaction that writes it, and
nothing removes a record except deleting one of the two accounts for good.

The exclusion is permanent and covers one pair of accounts. It matters when
that pair is all there is: after a third administrator left, or when an account
whose password was reset is made an administrator later. Then neither can
approve for the other, and a third administrator would have to be created or
promoted, which itself waits for an approval neither can give. With only two
administrators, neither can reset the other's password from the console in the
first place: whoever asks cannot approve, and nor can the account it is about.

The way out of both is on the host (D3): `temps approvals disable`. Then reset
the password, or create an account for a person who takes the place of one of
the two, make it an administrator and have them enrol a second factor; turn
approvals on again once that account is old enough to approve. An installation
that resets administrators' passwords needs three administrators before it does
so, and still needs two of them that never did it for each other.

#### Protected environments

`environments.protected` already keeps a push to a branch from deploying to
an environment. While approvals are on it also means that a person's own
deployment there waits for a second person. The handler asks only when the
environment is protected, so an unprotected environment, and every
environment while approvals are off, behaves as before without a read of
the settings.

Held and replayed, because each is a small JSON request or has no body:

- `POST /projects/{id}/trigger-pipeline` to a protected environment. A
  pipeline that names no commit builds the branch as it is when the approved
  request runs, and the approver is told so; to approve one commit, the
  requester pins it.
  The approver sees the project's source and build settings.
- `POST /projects/{id}/environments/{env}/deploy/image` and
  `.../deploy/static`. The image reference is shown as sent. A tag is looked
  up when the approved deployment starts, and the approver is told so; to
  approve one exact image, the requester names it by digest.
- `POST /projects/{id}/deployments/{dep}/promote` into a protected
  environment.
- `POST /projects/{id}/deployments/{dep}/rollback` where the deployment's
  environment is protected. Both run the digest recorded on the deployment
  that is approved, which the approver is shown.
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

The environment is checked again when the deployment is created, under the
lock a save of its settings takes: an archive streams for as long as its
sender likes, and protection or approvals may be turned on meanwhile. The
upload is then refused as above; a request that could have been held answers
`409 APPROVAL_NOW_REQUIRED` and is held when it is sent again. A pipeline that
waits in the queue is checked again when its deployment is created (D5); a
deployment that exists by then is under way, and protecting the environment
does not call it back.

Not gated: a deployment the server makes on its own, such as moving one off a
drained node. It runs the commit that ran before, with the settings that
decide how it is built, and those are gated above. The `protected` flag keeps
a push to a branch away from the environment, as it did before this ADR; what
a push does is decided there and not by an approval.

Refused: a deployment that a scan of an environment's image source asks for
(ADR-140), while the environment is protected and approvals are on. It runs an
image that is new to Temps, pushed by whoever can write to the registry, and
nobody is behind the scan who could ask for an approval. An approval of the
source itself would stand for images nobody has seen, so following an image is
not gated and has no effect there: the scan is shown as failed with that
reason, and the image can be deployed by hand, which is held. It is checked by
the scan and again under the lock where the deployment is created. The first
scan after approvals or the protection are turned off deploys the image; both
wait for a second person themselves.

Project creation also has a backstop in the service. `ProjectService`
refuses to create a project while approvals are on unless the caller was
cleared by the gate. Paths that create projects without a person's request
in front of them (importers, AI application workspaces, services a plugin
provisions) therefore stop instead of going round the gate, including paths
written later. The console says so where approvals are turned on.

### D9. Audit

Requesting, approving, rejecting, cancelling and the outcome of the run are
audit events, as are changes to the settings. An approval's event names both
people, with `executed`, `failed` or `interrupted` as its outcome. The request
row owes that event (`audit_due_at`, set in the statement that records the
outcome) until it is written: if the audit log is unavailable, or the server
stops first, the background sweep writes it later, at least once, under the
same request id. The change itself is audited by its own handler when it
runs, under the approver's identity, with the request id in the approval's
event tying the two together.

### D10. What the open-source build includes

Included: the decision, the pending-change record, replay, the approver
rules of D6, one on/off setting for a fixed set of actions, the API, the
console view and the host commands of D3.

Left to a separate, stricter authorizer registered in place of the default
one: a policy per action or per environment, groups of approvers, more than
one approval for a request, and break-glass from the console. `SensitiveActionAuthorizer` is
the extension point: an authorizer may return `RequireApproval` for any
action, and the mechanism here holds and replays it wherever the handler
asks through `ApprovalGate::require`. The on/off setting stays the floor: what
such an authorizer lets through unasked is still refused at the write while
approvals are on (D5), so it can ask for more than the default one and not for
less.

## Consequences

- An installation with approvals off behaves as before, at the cost of two
  primary-key reads on the gated endpoints: one at the gate and one, share
  locked, in the write.
- With approvals on, a single compromised or mistaken administrator account
  cannot, through the gated requests of D8, create a project, repoint one,
  loosen its Compose checks, put code into a protected environment, or obtain
  the second account that would approve it. The limits of that are below.
- An installation needs two administrators to turn approvals on, and keeps
  needing two: with one left, the way out is on the host.
- Automation that creates projects or changes their source with an API key
  receives `403 APPROVAL_REQUIRED` and waits for a person, as does a CI job
  that deploys to a protected environment; uploads to a protected
  environment are refused while approvals are on, as is an upload that would
  give a manual project its first source (a change of source that cannot
  be held), whatever the environment. Imports,
  multi-service templates, AI application workspaces and plugin-provisioned
  services cannot create projects while approvals are on.
- Both people's permissions count when the change runs: the approver's for the
  gated change, the requester's for everything else it does. An approval does
  not do what neither, or only the approver, was asked about.
- Lowering a requester's role, which narrows their API keys with it, stops
  their pending requests, even when the permission taken away has nothing to do
  with them. A key's own permissions cannot be changed after it is made.
- A change approved late runs against the present state. It can fail; it
  cannot apply a stale read, and a request that writes a whole record is
  refused with `409 APPROVED_CHANGE_STALE` when that record changed while it
  waited.

### Limits

- Two administrators who agree with each other can do anything one could.
- An account prepared before approvals were turned on counts as a person:
  its password, second factor and role may be old enough by then. Look through
  the administrators and the identity providers before turning them on.
- An account an identity provider already lets in belongs to whoever controls
  that provider.
- Environment variables are not gated, and some of them change a build. The
  approver of a request that sets variables sees their names, not their values.
- An external plugin acts with the permissions it was granted, and whoever has
  the database or a shell on the host is not held by any of this.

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
