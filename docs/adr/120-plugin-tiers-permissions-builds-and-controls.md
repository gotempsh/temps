<!--
SPDX-FileCopyrightText: 2024-2026 Temps Contributors
SPDX-License-Identifier: MIT OR Apache-2.0
-->

# ADR-120: Plugin tiers, permissions, builds and controls

**Status:** Proposed
**Date:** 2026-11-28

Related: [ADR-122](./122-a-plugin-is-a-temps-service.md) (a plugin is a Temps service), ADR-092 (plugin AI tools).

## Context

ADR-122 made a plugin an ordinary Temps service, so a plugin written by anyone runs in its own container and reaches Temps only through the platform API. What is left is what an administrator agrees to when adding one, and how they keep control afterwards: who stands behind the plugin, exactly what it may do, which build of it runs, and how to stop it.

Each decision below is a column on the plugin's row or its grants row, changed through the API and audit-logged. None is an environment variable.

## Decision

### D1. Two tiers, recorded on the plugin row

`external_plugin_actors.tier` is `community` or `verified`.

- **Community**: a plugin anyone published. It runs as a Temps service in its own container. It is never given the control-plane database or the instance data directory: a manifest that asks for either is refused by the SDK at start and by Temps at attach. It keeps its data in a database or volume of its own.
- **Verified**: a plugin from the signed registry that was reviewed, which may ask for more.

Every plugin added from a service is `community`. Nothing in the API can set `verified`.

**Verified is reserved, not implemented.** The signed registry lists native executables by digest, and nothing runs those any more (ADR-122). Until a registry entry names something deployable (a pinned image or a Git commit) and Temps can check that a service was built from it, there is no way to know that a running service is the reviewed plugin, so no plugin can be given the tier. That registry format is a separate decision.

### D2. A community plugin's own database

A plugin's own database is a managed database linked to the plugin's service, exactly as for any other service (`project_services`, whose default mode gives each service and environment a database of its own on that server). Temps does not create or link one on the administrator's behalf: the plugin list shows what is linked to each plugin's service, or that nothing is, and links to the service's storage page.

### D3. A permission to change is narrowed by area and by service

`api_write` used to mean every change the delegated API allows, in every service. It is now the outer permission only; how far it reaches is two columns on `external_plugin_grants`:

- `write_areas`: the areas it may change, out of `projects`, `environments` and `deployments` (the three resources a plugin can address through the delegated API). **Empty means nothing may change.**
- `write_project_ids`: the services (projects) its changes are limited to. `NULL` means every service; otherwise 1 to 100 existing services.

The plugin channel checks both before it delegates a mutating call, in addition to the permission itself and to the acting user's own permissions, which the real handler still enforces. The service a call targets is read from the record it names (`/projects/{id}`, or the owning project of an environment or deployment), from the project the path is below (`/projects/{id}/environments` to create an environment, `/projects/{id}/environments/{id}/deploy/image` to deploy an image, which are the routes the platform serves for those two) or, for a collection, from `project_id` in the body. A plugin limited to some services cannot create a service, and a call whose target service cannot be determined is refused. A refusal says which area or service was outside the limit, and is audited like any other denied host operation.

Reads are not narrowed by this decision: `api_read` and the `*_read` permissions keep their instance-wide meaning. ([ADR-125](./125-plugins-read-any-api-data-by-permission-and-project.md) lets an administrator limit them, and adds reads by permission and project.)

### D4. What a plugin asks for is shown before it is allowed

Adding a service as a plugin opens its permission screen at once; the plugin has no permissions until an administrator allows some there. The screen is built from one response (`GET /x/plugins/{name}/grants`) and lists:

- only the permissions the plugin's manifest asks for, each in plain words, plus any it still holds but no longer asks for, so that it can be taken away;
- for a permission to change, the areas and the services (D3);
- the routes the plugin serves without a Temps session (`public_paths`);
- the platform events it subscribes to;
- what its container may connect to: the outbound profile of the environment it runs in (`open`, `restricted` or `none`, from the network policy), with a link to where that is changed.

Outbound access is reported from the network policy that is actually enforced on the plugin's service, not from something the plugin declares: the manifest has no outbound declaration, and a declaration nothing enforces would be a promise, not a control.

### D5. A plugin is pinned to an exact build; an update is a new request

A plugin's service can be redeployed by anyone who may deploy it, and a new build is new code holding the plugin's permissions. So the build is part of what an administrator approves.

- `external_plugin_actors.pinned_build` identifies the approved build (the deployment, its image, its commit and, for a deployment made from an image, the content that image is) and `pinned_deployment_id` names it for display. Adding a service as a plugin pins the build that runs then.
- Temps attaches only to the pinned build answering a manifest that asks for no more than the approved one. Restarting the same deployment, or starting it again after it stopped for being idle, is the same build and needs nothing.
- Anything else is an **update that waits**: before the plugin is given a channel, the build, its deployment and the manifest it answered are recorded in the `pending_*` columns, an audit entry (`EXTERNAL_PLUGIN_UPDATE_HELD`, naming the plugin and no user) is written once, and Temps stays disconnected. The plugin keeps its routes and navigation and is listed as `update_waiting`; requests to it are answered with the reason.
- The list of plugins shows the waiting build with **the difference** from the approved manifest: permissions, classes of API calls, public routes and event subscriptions it newly asks for, and permissions it no longer asks for.
- Only `POST /x/plugins/{name}/update/approve` moves the pin. It requires system administration and recent verification, is audited before and after, and quotes a `review`: a digest of the waiting build and its manifest. If the service runs another build, or answers another manifest, by the time the approval arrives, nothing is attached and the new one waits for a review of its own.
- **Approving an update allows nothing.** It changes which build runs as the plugin. Permissions the update newly asks for appear on the permission screen, off.
- The alternative to approving is rolling the service back: when the pinned build is current again, the next request attaches to it and nothing waits any more.

Nothing applies an update automatically, including one that asks for nothing more: it is still unreviewed code that would run with the plugin's existing permissions.

### D6. A switch, limits and a trail

Once a plugin runs, an administrator needs to stop it faster than they can investigate it, to bound what it can consume, and to find out afterwards what it changed and for whom.

- **Switch.** `external_plugin_actors.disabled` (with `disabled_at` and `disabled_by`) switches a plugin off. `POST /x/plugins/{name}/disable` closes the plugin's channel at once and refuses every later attempt to attach: no request is forwarded, no event is delivered or starts it, none of its AI tools are offered, and it can make no call to Temps, since calls travel over the channel Temps opened. The plugin stays listed as `disabled`, with its routes, so a request to it is answered with the reason instead of a missing page. Its grants, its pinned build and its service are untouched. `POST /x/plugins/{name}/enable` clears the flag and attaches again to the approved build.
- **Asymmetric cost.** Disabling takes access away, so it is one call with no confirmation and no step-up verification. Enabling gives code its permissions back, so it requires recent verification like adding a plugin does. Both require system administration and are audited (`EXTERNAL_PLUGIN_DISABLED`, `EXTERNAL_PLUGIN_ENABLE_REQUESTED`, `EXTERNAL_PLUGIN_ENABLED` and their `_FAILED` counterparts).
- **Order of effects.** Disabling cuts the plugin off in memory first and saves the flag second: if the save fails the call reports it, and the plugin is off until the next restart rather than still on. Enabling saves first, so a plugin is never connected while its row says off. A restarted Temps reads the flag and never attaches to a disabled plugin.
- **Limits.** A plugin's container is its service's container, so its memory and CPU limits are the service's (`deployment_config` on the environment, snapshotted on each deployment and applied by the deployer). They are per plugin because each plugin is its own service, they are rows, and changing them is audited by the existing write path. The list of plugins reports, for each one, the limits of the deployment it is attached or pinned to, and says so when memory is not capped.
- **Trail.** Each delegated call that changes something and reaches the platform's handler writes `EXTERNAL_PLUGIN_CHANGE_MADE` (the handler answered 2xx) or `EXTERNAL_PLUGIN_CHANGE_REFUSED` (anything else). The entry belongs to the acting user (`user_id`) and names the plugin actor, the method, the path and the status. Before this, the handler's own entry named the user and not the plugin, and the channel's entries named the plugin and no user. A change refused before it reaches a handler (missing permission, outside the write scope) has no acting user and stays recorded as denied to the plugin.

### D7. An image is the preferred way to add and update a plugin

A plugin is a service, and a service can be deployed from an image as well as built from a repository. Attaching reads only the environment's current deployment and its container, so a service deployed from an image is a plugin on the same terms: it receives the deployment token like any deployment, is pinned to the deployment that runs, and a new image is an update that waits.

The image is the preferred route because it is the unit an administrator can review and pin. What runs is what was published, with nothing built on the server from a repository's default branch; an image named by digest cannot change after it was reviewed; and a release is one reference to pass around.

- `temps plugin add --image <image>` creates a service for the image, deploys it through the same `deploy/image` operation as `temps deploy:image`, waits for it to be live and adds it as a plugin. It never deploys over an existing service that only shares the image's name; that takes `--project`.
- The same command with `--project <service>` deploys a new image to a service that already is a plugin. It adds nothing: the deployment is an update, and the command prints what waits and how to approve it.
- The list of plugins names the image a plugin runs (`image`) and the image that waits (`pending_update.image`), so the review of an update compares two references and not only two deployment numbers.
- **The content is recorded, not only the name.** A deployment that pulls a registry image stores the Docker image ID the reference resolved to (`deployments.metadata.pulledImageId`), next to the ID an uploaded image was imported as. It is written before the deployment becomes current, because the pin is computed the moment it does. The build's identity includes it, and the list reports it as `image_id` for the plugin and for the update that waits. A tag moved to other content therefore shows as the same reference with another content ID.
- **A moved tag cannot change what runs.** Containers are created only by a deployment, from the image as it was then, and Docker binds a container to its image by ID. Restarting, stopping and starting, or waking a plugin's container starts that same container. Deploying the moved tag is a new deployment, which waits like any update.
- **Without a registry.** `temps plugin add --local-image <image>` uploads an image from the client's Docker, and `temps plugin add --build` builds the Dockerfile there first, both through the same upload operation as `temps deploy:local-image`. Such an image has no reference anybody named, so it is listed by its content ID alone.
- **In the console.** **Add plugin** opens on a form that takes an image and does the same in one click: it creates the service, deploys the image, waits until it is live and adds it, showing each step. A step that fails says why, keeps the service that was created and is tried again from where it stopped; the verification an add requires is asked for at the last step and repeats only that step. The form shows the equivalent command. Adding a service that is already deployed is the form's other choice.
- **In the catalogue.** A listing may carry `image`, the image its author publishes for the listed version (catalogue format 2). The console adds such a listing from its image and keeps the link to its source; a listing without one is deployed from its repository as before.

## Decisions taken without a precedent in the code

These were chosen conservatively and are for the owner to confirm:

1. **Existing plugin rows become `community`**, the tier with the least access.
2. **A stored tier this build does not know is read as `community`.**
3. **A plugin's database is linked by the administrator**, following the existing link between a service and a managed database, instead of being provisioned automatically when a plugin is added.
4. **Write areas are named after the delegable API resources**: `projects`, `environments`, `deployments`. The console calls the first one "Services".
5. **An existing `api_write` grant gets no area**, so after the upgrade a plugin that could change things changes nothing until an administrator chooses what. The alternative, giving existing grants every area, would keep them working and leave them as broad as before.
6. **The service limit applies to changes only**, holds at most 100 services, and `NULL` means every service.
7. **A plugin limited to some services cannot create services**, and a collection call must name `project_id` in its body to be attributed to a service.
8. **Outbound access is reported, not declared or changed, on the permission screen.** A new plugin's service keeps the default outbound profile for deployments, which is open; an administrator narrows it in the network policy.
9. **Every new build waits, not only one that asks for more.** The stricter reading of "never apply automatically". The cost is that deploying a plugin's service disconnects the plugin until an administrator approves the build. The alternative is to attach automatically when the manifest asks for nothing more, and hold only when it does.
10. **A build is identified by its deployment**, so rolling back by creating a new deployment of an old commit is a new build that waits, while re-pointing the service at the approved deployment is not.
11. **A plugin row with no pin** (one added before pins existed) is pinned to the build that runs when Temps next attaches to it.
12. **Approving reuses the `install_external_plugin` sensitive action**, since it lets new code run as the plugin.
13. **There is no "reject" action.** An update that is not approved keeps waiting; the administrator rolls the service back or removes the plugin.
14. **Disabling cuts the plugin off from Temps and leaves its service running.** The container keeps its own outbound network access and its own database; stopping it is done from the service's page. The alternative, stopping the environment as part of disabling, would make the switch depend on the deployer and on the service's on-demand settings.
15. **Disabling needs no step-up verification and enabling does.** The switch has to work for an administrator whose verification has lapsed; turning a plugin back on is treated like adding it.
16. **Enabling does not start a service that is stopped for being idle.** The next request to the plugin does, as for any idle plugin.
17. **Resource limits are the service's, with its existing defaults**: 512 MB of memory for a new service and no CPU limit. No stricter default is applied because a service is a plugin, and no plugin-specific limit columns were added, since two sources for one container's limits would disagree.
18. **There is no rate limit on a plugin's calls to Temps.** The channel protocol has no error a plugin could tell apart from a failure, so adding one changes the wire contract. Calls are bounded today by the plugin's permissions, the write scope and the AI call quota.
19. **The change entry is written after the call, best effort.** A change that went through and whose entry could not be written is logged as an error and not undone; the entry written before the call (`EXTERNAL_PLUGIN_HOST_OPERATION_ALLOWED`) is still required, and the call is not made without it.
20. **A tag is accepted and warned about, not refused.** The CLI says that a tag can be moved and recommends a digest. Refusing tags would make the first deployment of most published images fail.
21. **The pin is the deployment together with the content of its image**, not the image digest alone. A deployment is what every build has; the content ID is added to it when Temps pulled or imported the image itself. It is absent when a worker node pulled the image, because the node does not report it; such a build is still pinned by its deployment, and its content is not shown.
22. **The console form creates a new service only.** Deploying another image to a plugin's service is done from that service's page (or with the CLI), where it then waits for approval. The form does not build or upload from the browser; that is the CLI's `--build` and `--local-image`.
23. **A catalogue image must be named by digest.** A listing is unsigned discovery data, and a repository listing already has to name a commit, so an image named only by a tag is refused and makes the catalogue invalid, the same as any other unsafe entry. The alternative, accepting tags, would let the content behind a listing change without the listing changing. The image is accepted in catalogue format 2 only, as `path` is.
24. **A listing with an image is added from the image.** The console offers "Add plugin" for it and no longer offers to deploy its repository; the source stays linked for review. Nothing checks that the image was built from the listed commit: the catalogue's `validation` field says what its publisher checked.
25. **The service a `--build` creates is named after the directory that is built**, unless `--name` is given, and the image is tagged with the time of the build so two builds never share a tag.
26. **An uploaded image is listed without a reference.** Temps keeps it under a name of its own, which says nothing to an administrator, so only its content ID is shown.
27. **The deployment token of a plugin's service authenticates nothing while the service is a plugin.** Every deployment is handed a token for its own project in `TEMPS_API_TOKEN`, and the pipeline does not know, when it deploys a service, that the service will be a plugin. Withholding the variable is therefore not possible; instead the API refuses the token: the lookup that validates a deployment token leaves out every project bound to an active plugin, in the same query, so nothing is added to the cost of a request. A plugin reaches Temps only through its channel, where each call is checked against what it was granted, recorded under its name and cut off by the switch in D6. The refusal holds before anything is granted and after the plugin is disabled, and ends when the plugin is removed and its service is an ordinary one again. It covers every deployment token of that project, also one an administrator created by hand. A plugin has no platform key-value or blob storage through that token; it keeps its own files and, on the community tier, its own database (D2). The time between a service's first deployment and its being added is covered by setting the service aside first: `POST /x/plugins/services/reserve` (`SystemAdmin`, audit-logged, the same answer when asked twice) records the service in `plugin_service_reservations`, and the same lookup leaves out every project recorded there. `temps plugin add` and the console's **Add plugin** set a service aside right after creating it and before deploying the image, and the CLI does the same for an existing service that is not a plugin yet, so the plugin's code never runs with a token that works; `temps plugin reserve-service` does it for a service that is deployed by hand and added afterwards. Setting aside is undone by removing the plugin, by deleting the service, or by giving the service back: `POST /x/plugins/services/release` (`SystemAdmin`, audit-logged) and `temps plugin release-service`, for a service whose plugin was not added in the end, for example because its image never became live. It is never undone by a failed deployment on its own, since the image may have started; `temps plugin add` says so when it fails and names the command. A service that runs a plugin is not given back (409): removing the plugin is what does that. A service that is being deleted is not set aside. A service deployed without being set aside is an ordinary one until it is added, and its token works until then.
28. **A plugin's page has an origin of its own.** The console frames it without `allow-same-origin`, and Temps sends `Content-Security-Policy: sandbox` (the same permissions, no `allow-same-origin`) on everything a plugin answers, so the page is isolated also when its address is opened outside the frame. Its scripts cannot reach the console's window or storage, and the requests they make carry no session cookie: the page cannot act as the person who opened it anywhere but in the plugin. To load from its plugin as that person, the page is opened below a ticket, `/api/x/{plugin}/~{ticket}/ui/`, which the console asks for with `POST /x/plugins/{name}/page`. The ticket is sealed with the key that seals the session cookie, names the plugin, the session and an expiry twelve hours ahead, authenticates only a path below that plugin, and ends when the session does. A valid ticket is the credential of a request below it whether or not a browser also sent the cookie, so a page behaves the same in every browser. The proxy takes it out of the path before anything is decided, logged or forwarded; the admin network gate and the edge proxy, which see the request before that, write the path to their logs and to the request log with the ticket replaced (`temps_core::plugin_page::path_for_log`). The console asks for a new address an hour before the ticket runs out, so a tab left open keeps working, at the cost of the page loading again then. The plugin proxy answers the page's calls across origins only when the ticket authenticated them, and sends `Referrer-Policy: no-referrer` below a ticket so the address is not passed on. An origin of its own on a separate hostname was the alternative; it needs a second hostname and certificate on every installation. What this costs a page: it must address its plugin with relative URLs, it has no cookies, `localStorage` or `IndexedDB`, a first path segment that starts with `~` is not a route it can serve, and it reports its route to the console with `temps:route` messages, since the console can no longer read the frame's address. A page a plugin serves on a public path is isolated the same way and gets no ticket.
