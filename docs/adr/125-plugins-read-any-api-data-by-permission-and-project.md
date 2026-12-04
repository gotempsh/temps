<!--
SPDX-FileCopyrightText: 2024-2026 Temps Contributors
SPDX-License-Identifier: MIT OR Apache-2.0
-->

# ADR-125: Plugins read any API data, by permission and by project

**Status:** Proposed — implemented for reads
**Date:** 2026-12-03

**Amends:** [ADR-120](./120-plugin-tiers-permissions-builds-and-controls.md) D3 (reads are no longer always instance-wide)

Related: ADR-092 (plugin AI tools), ADR-122 (a plugin is a service).

## Context

A plugin granted `api_read` can read a fixed list of paths: projects, environments and deployments. Every other kind of data needed a change to Temps: the first plugin that wanted vulnerability scans could not read them at all. Adding scans to the list would also have given them to every plugin that already holds `api_read`, on every installation, without anyone deciding it.

Two more limits made the existing grant hard to give. It is all or nothing, and it covers every project.

So: a plugin must be able to ask for any existing data without a change to Temps, an administrator decides each request and can change the decision at any time, and the decision is per project.

## Decision

### D1. A plugin asks for platform permissions, with a reason

The manifest gains `api_permissions`, a list of `{ permission, reason }`. `permission` is the name of a platform permission, the same names roles and API keys use (`vulnerability_scans:read`). Temps already guards each endpoint with one, so a plugin can ask for whatever an endpoint needs, including endpoints added later.

A name this Temps does not know is shown as not available and breaks nothing. The list is additive on the wire: a plugin that does not use it sends exactly the manifest it sent before.

### D2. A grant is a permission and the projects it reaches

`external_plugin_grants` gains two columns, both empty by default:

- `api_permissions`: the permissions granted, each for every project or for a list of 1 to 1000;
- `permission_projects`: the same limit for the host permissions that read project data (`projects_read`, `environments_read`, `deployments_read`, `api_read`, `events_read`). One that is not listed reaches every project, as before.

Different permissions may reach different projects. Nothing is granted by being asked for. Grants are read for each call, so a change applies to the next one, on a channel that is already open.

The grants come with a revision, a digest of what they hold. A change sent with the revision it was decided on is refused with 409 if they changed since, so a screen left open, or a CLI change of one part, cannot put back what another administrator took away. A change that could give the plugin more to read must carry the revision, and is refused with 400 without it: one that names any platform permission, even one already granted, and one that sends the project limits of host permissions at all while host permissions stay granted, since a limit left out of that list, or an empty list, is removed and its permission reaches every project again. Only leaving both fields out keeps them as they are without a revision; so does an empty list of platform permissions, which revokes them, and a change that grants no host permission, which leaves no limit to matter. A client older than these fields, and a revoke, still work.

A build that stops asking for a permission loses the grant with it, and an update that asks for a new one waits for approval and starts with it off (ADR-120 D5).

### D3. What a call may read

A call reads what all of these allow:

1. the manifest of the approved build requests the permission;
2. an administrator granted it, for the project the data belongs to;
3. the person the plugin acts for holds it now, and has access to that project;
4. the permission is one a plugin may hold (D5).

A plugin never acts on its own: a call without the short-lived token of a signed-in person, API key or deployment token is refused, as before. An API key confined to one project reaches through a plugin only the paths it reaches over HTTP.

### D4. Enforced where every handler already asks

The check is not a list of paths in the plugin channel. The delegated call runs the real handler with an `AuthContext` that carries the delegation, and the delegation narrows what that context answers:

- `has_permission`, which every permission guard uses, answers yes only for a permission that is requested, granted and held;
- the project guards, which handlers call with the project that owns the record they loaded, refuse a project outside the grant and record the ones inside it;
- the exemptions of instance administrators from project membership still apply, but never past the grant.

After the handler answered, the delegation is asked whether the answer was covered. It is returned only if at least one granted permission was checked and, for a grant limited to some projects, the handler also proved a project inside it or filtered its list by the grant. Otherwise the answer is withheld, and the plugin gets the reason or, for an error the handler made before checking, the status alone. This fails closed for an endpoint that checks nothing, and for one written later that forgets to.

A list across projects is answered to a limited grant only if it filters by the granted projects. `GET /projects` does, in its query, so its total and its pages count only those. Other such lists are refused until they filter; the same data is available per project.

Only `GET` is delegated this way, with a time limit and a size limit, and never an event stream or a response marked `no-store`. Paths that could mean something else (`..`, encoded separators, double slashes) are refused before routing.

### D5. What is never available

Each platform permission is classified by an exhaustive match, so a new permission does not compile until someone decides: limited to projects, whole installation, never, or not a read. Never:

| Area | Why |
| --- | --- |
| Sign-in, sessions, multi-factor, accounts, teams and roles | Reading or changing who people are is a way to become them |
| API keys, deployment tokens and the tokens a machine joins with | They are authority that outlives the grant |
| Plugins, their grants, and other plugins' routes | A plugin could widen its own access, or use another's |
| Secrets (their names as well) and plaintext values | Reading one grants whatever it opens, for good |
| Container commands, sandboxes, tunnels, service network access | Control of the host or of running code |
| Contents of databases and buckets through the query explorer | Data of the user's customers, not of the platform |
| AI chats and workspaces | Private to a person |
| The audit log | It records what plugins do |
| Control of the installation | Upgrades, certificate authorities, system administration |

Where a permission does not separate such an area, its whole router refuses delegated calls (`never_for_plugins`). An action that needs recent verification is refused, because a plugin cannot present it.

Permissions over things that belong to no project (domains, backups, mail providers, settings) are granted or not; they cannot be limited, and the screen says so.

### D6. Refusals say which step

A refusal carries one of `not_requested`, `not_granted`, `not_granted_for_project`, `never_delegable` and `caller_lacks`, with a message for a person. A refusal for a project does not name it. Reads and refusals are audited with the plugin, the person, the permissions used and the projects, including those a filtered list returned; changes to grants are audited with what they were and what they became, before they are saved.

### D7. Existing plugins and writes

Nothing widens on upgrade. A plugin that holds `api_read` reads exactly the paths it read, through the path check it always had. The new columns are empty. Only if an administrator limits its `api_read` to some projects do those paths go through D4.

Writes keep ADR-120 D3 unchanged.

A client that does not send the new lists keeps what they hold, so an older CLI cannot silently change them. Migrating down removes a host permission that was limited to some projects, rather than leaving it unlimited.

## Consequences

- A plugin for another kind of data needs a manifest entry, not a change to Temps.
- A project limit is as good as the handler's own check. A handler that checks one project and returns another's record is a bug for people too, and would be one here.
- A handler that returns something without checking any permission still runs; its answer is withheld.
- A cross-project list must be taught to filter before a limited grant can use it. The helper is `AuthContext::delegated_project_filter`.
- A limit that names a project deleted since must be edited before the grants of that plugin can be saved again.

## Open questions

- Should the owner of a project be able to grant and revoke for that project? Grants stay with system administrators, with recent verification, as today.
- Should changes be requested by permission and project in the same way?
