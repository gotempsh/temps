<!--
SPDX-FileCopyrightText: 2024-2026 Temps Contributors
SPDX-License-Identifier: MIT OR Apache-2.0
-->
# ADR-138: Bind single sign-on to an identity, confirm privileged roles, and let people end their sessions

**Status:** Accepted
**Date:** 2026-12-20

## Context

A console account signs in with a password or through an OpenID Connect
provider. Five gaps let a sign-in reach more than the person behind it should:

- **Email decided the account.** A sign-in whose ID token carried an
  existing account's email signed in as that account and replaced its stored
  `(provider, subject)`. Anyone who could get a provider to assert that email
  (a self-service directory, a recycled mailbox, a second provider an
  operator added for a contractor) took the account, administrators included.
- **Claims granted any role.** A provider's role claim or group mapping that
  resolved to `admin` granted it on the next sign-in, with nobody asked.
- **Second factor stopped at the password form.** `require_mfa_for_admins`
  was checked on password sign-in only; an administrator signing in through a
  provider got a session without a Temps second factor.
- **No way to end sessions.** A session lasted seven days, fixed in code. A
  person could not see their sessions or sign out elsewhere, and an
  administrator could not sign a user out after a laptop was lost.
- **No record.** A link, a refused sign-in or a withheld role left no audit
  entry.

## Decision

### D1. An account is bound to one subject per provider

`user_oidc_identities (user_id, provider_id, subject)` with unique
`(user_id, provider_id)` and `(provider_id, subject)`. A sign-in resolves its
account in this order:

1. the subject is bound: that account signs in;
2. an account has the token's (verified) email and no identity at this
   provider: the identity is linked to it, once;
3. an account has the email and **another** subject at this provider:
   refused (`identity_mismatch`); matching the email links an identity, it
   never replaces one;
4. no account: provisioned when the provider allows it, as before.

Both unique indexes decide a race: two sign-ins claiming the same account or
the same subject cannot both succeed. The migration copies the one link
`users.oidc_provider_id`/`oidc_subject` kept per account, which is the provider
it signed in through last: before this table, a sign-in through another
provider overwrote that pair. An account that also used a second provider has
no binding there after the upgrade, so its next sign-in through it links again
by email (step 2). Every provider that existed before the upgrade has
`confirm_privileged_roles` off (D3), so D2 does not hold that link, and an
administrator who used both providers keeps signing in through either. That pair stays as the identity used last, which
provider teardown and the Cloud session re-check read. D1 reads it in one
case: a release without the new table can still be serving sign-ins while or
after the migration runs, and records them on `users` only. A sign-in whose
subject has no binding adopts such a pair when the account has no binding at
that provider, which is what the migration does with it. An existing binding
always outranks it.

A credential the callback issues is tied to the binding's row, not only to its
subject: an identity that was reset and linked again meanwhile is a new row,
and a credential from before the reset does not survive it.

A table, not more columns on `users`, because an account can sign in through
more than one provider and each binding must survive a sign-in through the
other.

A subject means something only to the party that issued it, so an edit that
changes who the provider vouches for unlinks everyone at it, ends their
sessions, challenges and preview grants, and withdraws their role requests, in
the transaction that saves the edit. Which edits do:

| Edit | Unlinks |
|---|---|
| `issuer_url` to another issuer, tenant or realm | yes: the same subject there is another person |
| `issuer_url` spelled differently (host case, default port, trailing slash) | no: the same issuer |
| `client_id` at Microsoft Entra ID | yes: its subjects are per application, so no linked user could sign in again |
| `client_id` elsewhere | no: the issuer keeps a person's subject across clients. A provider configured for pairwise subjects is the exception and cannot be told apart from here; its users are refused (`identity_mismatch`) until their link is reset, never signed in as someone else |
| secret, scopes, claims, default role, JIT, email trust, confirmation, name, template | no: none of them says who a person is |

Such an edit is refused with 409 and the number of linked users until it is
sent with `unlink_users: true`; the console asks, and the CLI has
`--unlink-users`. The server decides, so no client compares issuers itself. A
sign-in whose token was verified before the edit is refused after it: it holds
the provider row shared and compares it with the one it was verified against.
The same goes for the rules it was judged by (JIT, email trust, claims, default
role, confirmation): if one changed, the person starts again under the new
ones. A first sign-in creates the account, binds it and gives it its role in
that one transaction.

An administrator unlinked this way keeps the role, so on a provider that
confirms privileged access they do not link again by themselves (D2). The
refusal counts them (`held_admins`) and says what they need: their own
decision from another way in, or another administrator's reset. Permits are
not opened for them, which would let the new issuer into admin accounts by
email. When no administrator would be left who can sign in without the
provider (by password, with a second factor if `require_mfa_for_admins` is
on, or at another enabled provider), the edit is refused even with
`unlink_users`; turning confirmation off in the same edit is the explicit way
to let the new issuer link them.

Temps Cloud moving console access to another issuer unlinks the same way,
without the question: nobody is editing it here.

Disabling a provider ends the same things and keeps the links; enabling it
again lets the same people sign in.

### D2. On a provider that confirms privileged access, a privileged account is not linked by a sign-in alone

On a provider with `confirm_privileged_roles` (D3), step 2 is refused
(`link_not_allowed`) when the account already holds a privileged role, unless a deliberate decision is open in
`user_sso_link_permits`: the account holder allowing it from a signed-in
session (`POST /users/me/sso-link/allow`, a sensitive action that needs a
recent identity check), or an administrator resetting the account's link
(`DELETE /users/{user_id}/sso-link/{provider_id}`, which removes its binding
there, ends its sessions and cancels a pending first-login password change). Both
name the provider: allowing the company directory to link says nothing about
who holds the same address at another one, so no other provider can spend the
permit, and an edit that points the provider at another issuer removes it. A
permit lasts 60 minutes and is deleted in the statement that spends it.

Every credential the SSO callback issues (a session, a pending MFA challenge,
or the password-change credential an account with a temporary password gets
instead) is kept only if, under the user's row lock the reset holds, the
identity that earned it is still bound; a reset racing the callback therefore
ends whichever it issued. Completing an MFA challenge spends it and issues the
session in one transaction under the same lock, so a reset cannot land between
the two; it locks the challenge's provider first, the order provider teardown
uses. Signing a user out of their other sessions or everywhere takes the same
user lock, so a session that replaces a challenge meanwhile is not missed.

Linking into an administrator's account hands the sign-in that account's
access, which is the same thing D3 holds back when it comes from claims, so
both follow one switch. It is not unconditional because the upgrade cannot
know every identity an account used: `users` kept one `(provider, subject)`
pair, overwritten by each sign-in through another provider, so an
administrator who used two providers has a binding copied for the last one
only. A provider that existed before the switch keeps linking by email, and
that administrator's next sign-in through the other provider links as it did
yesterday.

### D3. A provider can hold privileged access for confirmation

`oidc_providers.confirm_privileged_roles`. When true, a sign-in whose claims
resolve to a privileged role the account does not hold gets the provider's
unprivileged role, and `sso_role_elevations` keeps the request (one per user)
until an administrator confirms or dismisses it from the Users page. A request
has an id. A sign-in through the same provider asking for the same roles keeps
it; any other replaces the request and its id. Confirming and dismissing name
the id the administrator saw and answer 409 when it was replaced, so nobody
grants a request they did not read. A request ends with the access it came
from: resetting the user's link, signing the user out everywhere as an
administrator, granting or removing one of their roles by hand (the later
decision), deleting the user, and disabling, re-pointing or deleting the
provider all withdraw it, and a request of a disabled provider cannot be
confirmed. Confirming leaves the user with exactly the requested
role, and D2 applies. Confirming removes every other role the user holds,
including roles outside the standard set (the seeded `demo` role; no code
assigns one), where a sign-in's role sync removes only standard roles. That is
deliberate: the administrator confirms one role, so the account must not keep
a role the confirmation did not show. A confirmation that grants a role the
user did not hold also ends their sessions: those were issued through the
sign-in requirements for a user without the role (an unenrolled user gets no
second-factor gate before it), so the next sign-in must meet the ones for it,
`require_mfa_for_admins` included. A sign-in already past that gate when the
confirmation commits checks the rule again under the user lock as it writes its
session, and is refused (`role_changed`) instead of becoming an admin session
without a second factor. The column defaults to **false**, so
every existing provider grants what its claims say and links as it did; a provider created afterwards defaults
to true in the API and the console. The Cloud-managed provider is exempt: it
admits administrators only, so holding the role would lock everyone out.

A sign-in never removes the admin role from the last active administrator:
the role stays, and a warning and an audit entry (`SSO_LAST_ADMIN_ROLE_KEPT`)
say so. Otherwise a provider that stopped sending a claim would leave nobody to
confirm the request that brings the role back. Taking an administrator away
(a sign-in, a role removal, a user deletion) holds a lock on the `admin` role
row, so two of them cannot each count on the other.

What decides who can sign in or with what role takes `users:manage` in
addition to `settings:write`: creating a provider, role mappings, and changing
any provider field except its name and template, or enabling it. Those fields
can create an administrator, which is what `users:manage` guards when a user
is created directly. `settings:write` alone still renames a provider and turns
it off.

### D4. `require_mfa_for_admins` covers single sign-on

An administrator without a Temps second factor who signs in through a
provider gets the same pending challenge a password sign-in gets, which
authenticates nothing. From it they enrol (`POST /auth/mfa-enrollment`) and
confirm with a code through `POST /auth/verify-mfa`, which then issues the
session. The provider's sign-in, minutes earlier and bound to the challenge,
stands in for the password re-check self-service enrolment asks for. With
the setting off (the default) nothing changes.

### D5. Sessions have an issue time, a configurable lifetime, and an end

- `sessions.created_at`, nullable: existing sessions honestly have no known
  issue time, and the column is a catalog-only change.
- `AppSettings::session_lifetime_hours`, 1 to 2,160, default 168 (the seven
  days it was), applied to sessions issued afterwards. A sign-in that cannot
  read it issues the shortest lifetime, and a settings document with an
  unrelated malformed section keeps the stored value instead of falling back
  to the default.
- `GET /users/me/sessions`, `DELETE /users/me/sessions/{session_id}` and
  `POST /users/me/sessions/revoke-others` for the account holder;
  `DELETE /users/{user_id}/sessions` for an administrator. A session is
  addressed by its row id, never its token, and a person can only list and
  end their own.

### D6. Every decision is audited

Linking an identity (and whether a permit was spent), a refused sign-in with
both subjects, a withheld role, its confirmation or dismissal, a link reset,
and every session revocation are audit entries. A link commits together with
the sign-in's role sync, so a failed sync leaves neither a link nor its audit
entry, and the callback runs to completion when the browser disconnects. Refusals are also logged at
`warn!` under `temps_auth::oidc::abuse`.

Audit entries are best effort, as everywhere in Temps: the change commits
first, and a failed audit write is logged and does not undo it. Undoing it
would mean an administrator cannot revoke access while the audit store fails.
What is guaranteed is that a client that disconnects cannot come between the
two: the change and its entry run on a task of their own.

### D7. The assistant cannot reach any of it

The eleven operations are in `EXCLUDED` in the assistant's API tool policy:
they decide who can sign in and as whom, and an assistant acting for one
person must not hold or end another's access.

## Consequences

- **Changed by default, deliberately:** a sign-in that matches an account by
  email but carries a different subject than the one bound at that provider
  is refused: matching the email no longer replaces a bound identity, which
  is the takeover D1 closes. The legitimate case (a person whose directory
  account was recreated) is the administrator's "Reset SSO link" on the Users
  page, and the login page says so.
- **Changed for API keys and other principals that hold `settings:write`
  without `users:manage`** (platform administrators): they can no longer
  create a provider or change one's sign-in rules or role mappings. Use a
  key that also holds `users:manage` for those.
- **Changed for provider edits:** pointing a provider at another issuer now
  asks first and unlinks its users.
- **Changed only when configured:** D2 and D3 on providers with the switch on
  (new providers default to it), D4 with `require_mfa_for_admins` on, D5's
  lifetime when an administrator changes it.
- Sessions issued before the upgrade show no issue time.
- **Rolling back only the binary turns these protections off.** The previous
  release starts against this schema but reads none of it, so sign-ins follow
  its rules again; see below.

### Rolling back

Temps never runs a migration's `down`: migrations only go forward, and an
older binary leaves the newer tables in place. An operator has two ways back.

**The database and the binary** (the full rollback in the upgrade guide,
`docs/upgrade/page.mdx`): links, open requests, permits and sessions are again
what they were when the backup was taken. Links reset or removed since then are
back, and so are sessions ended since then that have not expired: repeat those
decisions after the restore.

**Only the binary**, a stopgap. While it serves:

- a sign-in with a matching email links the account to the identity it carries,
  also on an account whose link was reset or removed with an issuer change;
- a privileged role in a claim is granted at once, also on a provider with
  `confirm_privileged_roles` on, and `require_mfa_for_admins` does not make an
  administrator without a second factor set one up at an SSO sign-in;
- sessions it issues last seven days, and sessions cannot be listed or ended
  one by one; sessions already issued keep their expiry.

Before starting it, an operator who relies on these either disables the
provider (the previous release honours that; keep an administrator who can sign
in with a password) or removes its privileged role mappings and default role.

Starting this release again applies the stored bindings, switches and session
lifetime unchanged. An identity linked meanwhile is adopted only for an account
with no binding at that provider; where one exists, the binding wins. Roles
granted meanwhile stay, and requests opened before the rollback are still
listed: review the administrators and those requests.

`down` exists for tests and development. It drops the bindings (all but the
identity each account used last, which `users` still holds), open permits and
requests, the switch and the session issue times, and none of them can be
rebuilt.

## Not decided here

Re-checking a linked identity with its provider after sign-in (to end the
session of someone removed from the directory) needs refresh tokens stored
per session and a bounded background loop; it is a separate change.
