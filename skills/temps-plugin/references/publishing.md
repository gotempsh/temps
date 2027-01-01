# Publishing a plugin and listing it in the catalogue

A plugin runs as an ordinary Temps service, from a container image. Temps never builds
or runs a plugin executable. Publishing is one flow for both SDKs (TypeScript
`@temps-sdk/plugin` and Rust `temps-plugin-sdk`):

1. write the plugin from a `plugin init` project;
2. push a version tag: the project's workflow builds and publishes its image;
3. share the `temps plugin add --image` line the workflow prints;
4. optionally, list the plugin in the public catalogue.

The SDKs with the service runtime are released as `0.1.0-beta.66`, and Temps runs
plugins as services from the first release after `v0.1.0-beta.65`. Verify the target
host's version before relying on this flow. Current authoritative sources:

- `apps/temps-cli/src/commands/plugin/init.ts`: what `plugin init` writes.
- `crates/temps-plugin-sdk/examples/service-plugin.rs`: the Rust project's source.
- [Catalogue contribution guide](https://github.com/gotempsh/plugins/blob/main/registry/README.md)

## 1. Write the plugin

```sh
bunx --bun @temps-sdk/cli plugin init route-checker --name route-checker          # TypeScript
bunx --bun @temps-sdk/cli plugin init route-checker --name route-checker --rust   # Rust
```

`--name` is the plugin's name: lowercase letters, digits and inner dashes, 64 characters
at most. These are the names Temps adds a plugin under, so `plugins` (Temps' own API) and
a name ending in a dash are refused here instead of after the plugin is deployed. Two
dashes in a row are refused as well: Temps takes such a name, the catalogue does not list
it. A scoped
npm name (`@your-scope/route-checker`) is also accepted; the plugin is then named after
its last part and the TypeScript package takes the scoped name. A Rust name must start
with a letter and cannot be `build`, `deps`, `examples` or `incremental`, which Cargo
keeps for its build directories. The command refuses an existing directory and publishes
nothing.

Both projects contain the source (one JSON route and one page), a `Dockerfile`,
`.dockerignore`, `.gitignore`, `README.md` and `.github/workflows/publish-image.yml`.
The TypeScript `Dockerfile` uses the `oven/bun` image and runs `bun run src/index.ts` as
the `bun` user. The Rust one is a multi-stage build ending in `debian:bookworm-slim`,
running the binary as a non-root `plugin` user. Both keep the plugin's files in `/data`.

The TypeScript project has `package.json` with a `temps` key and a `tsconfig.json`:

```json
{
  "name": "route-checker",
  "version": "0.1.0",
  "private": true,
  "type": "module",
  "description": "Find broken routes after deployment",
  "author": "Your team",
  "repository": "https://github.com/your-org/route-checker",
  "temps": {
    "name": "route-checker",
    "title": "Route checker",
    "category": "Development",
    "entrypoint": "src/index.ts"
  }
}
```

The Rust project has `Cargo.toml` with `[package.metadata.temps]`, which is what the
catalogue reads for a plugin with no `package.json`:

```toml
[package.metadata.temps]
name = "route-checker"
title = "Route checker"
permissions = []
```

Keep `temps.name` / `[package.metadata.temps] name`, the name the manifest declares
(`NAME` in `src/main.rs` for Rust) and the version aligned. List in `permissions` the host
permissions the plugin asks for. Package `temps.category` and catalogue `categories` are
separate schemas: the package value is `Development`, the catalogue slug is `seo` or
another from the list below. Replace the placeholder description, author and repository.
The README covers purpose, permissions, configuration, data kept in `/data`, resource
limits, update and removal, licence and support.

Run it locally in the simulator (see [development.md](development.md)):

```sh
# TypeScript
bun install
bunx --bun @temps-sdk/cli plugin dev --exec bun -- run src/index.ts

# Rust
cargo build
bunx --bun @temps-sdk/cli plugin dev target/debug/route-checker
```

Try it on a Temps instance without a registry. `plugin add --build` builds the
`Dockerfile` in the current directory, uploads the image, deploys it as a service and
adds it as a plugin; `plugin add --local-image <image>` does the same with an image the
local Docker already has:

```sh
bunx --bun @temps-sdk/cli plugin add --build
bunx --bun @temps-sdk/cli plugin add --local-image route-checker:dev
```

`temps plugin build` still exists, but it only compiles a TypeScript plugin into an
executable for `plugin dev <binary>`: for the machine it runs on by default, the
platforms in `temps.platforms` when that is set, or every supported platform with
`--all`. Nothing is deployed from those executables, and a new project has no
`temps.platforms`.

The image is built from a clean checkout of the tagged commit, with what `.dockerignore`
leaves out removed. Generated UI assets that the source imports must be built in the
`Dockerfile` or committed; files left by a developer's earlier local build are not in the
image. Keep one plugin per repository, at its root: the workflow builds the repository
root and a listing names only the repository. Building an image runs the project's code
and dependencies; review the source before building one you did not write.

### A project created before this flow

Create a new project with `plugin init` (with `--rust` for Rust) and copy its
`Dockerfile`, `.dockerignore` and `.github/workflows/publish-image.yml` into the existing
project. Depend on the SDK version the new project names: an older SDK cannot run as a
service, so its image is published and then fails to start. Adjust the `Dockerfile` if the
entrypoint, binary name or build steps differ, remove any leftover npm-publication files,
and check the result with `plugin add --build`. Do not skip `.dockerignore`: Docker copies
what Git ignores, and without it the image carries local files such as `.env` and `.npmrc`.

## 2. Publish: push a version tag

Before the first tag, commit the lockfile (`bun.lock` or `Cargo.lock`) and set
`repository` in `package.json` or `Cargo.toml`. Then push a tag that names the version:

```sh
git tag v0.1.0 && git push origin v0.1.0
```

That is the tag for a new project, whose version is `0.1.0`. The tag must be `v`
followed by the version in `package.json` / `Cargo.toml`; the workflow refuses any
other tag, so change the version (and commit the lockfile) before tagging another one. The **Publish image** workflow builds a
multi-architecture image (linux/amd64 and linux/arm64), pushes it to
`ghcr.io/<owner>/<repository>:<tag>`, and prints in the run summary (a registry tag has
no `+`, so a version with build metadata such as `1.2.0+build.7` tags the image
`v1.2.0_build.7`):

- the line that adds the plugin:
  `bunx --bun @temps-sdk/cli plugin add --image ghcr.io/<owner>/<repository>@sha256:<digest>`
  (written with `bunx --bun` because the `temps` executable installed from npm runs on
  Node and refuses plugin commands);
- the `image` and `commit` values a catalogue listing needs.

A new package on `ghcr.io` starts private. Make it public once, in the package's
settings under **Change visibility**, so others can pull it.

## 3. Share the printed line

Anyone adds the plugin with the printed line, or pastes the image into **Settings →
Plugins → Add plugin**:

```sh
bunx --bun @temps-sdk/cli plugin add --image ghcr.io/your-org/route-checker@sha256:<digest>
```

It creates the service, deploys the image like `temps deploy:image`, waits for it to be
live and adds it. A tag works too, but only a digest is exactly what was reviewed. Any
registry the server can pull from works for adding directly
(`registry.example.com/your-org/route-checker@sha256:<digest>`). To release a new
version run the same command with `--project <service>` and the new image: it waits for
an administrator's approval.

Temps records the content each image resolved to and lists it with the image, so a tag
that was moved shows as the same reference with other content. A running plugin never
follows a moved tag; deploying it again is an update that waits.

Alternatively deploy the repository like any app (a public repository needs no GitHub
credential), wait for the deployment to be live, then choose **Settings → Plugins → Add
plugin** and pick that service and environment. Do not embed credentials in the
repository URL. If the configured CLI supports these commands:

```sh
bunx --bun @temps-sdk/cli plugin add-service --project <service-id> --environment <environment-id>
bunx --bun @temps-sdk/cli plugin services
bunx --bun @temps-sdk/cli plugin grants get route-checker
```

`plugin grants set --grant` replaces the list of host permissions: it revokes every one it
does not repeat, `api_read` included. It does not change the named platform permissions:
without `--api` they stay granted as they are. `--api` replaces them, each for every service
or for some (`--api vulnerability_scans:read=7`), and `--api none` revokes them all.
`--limit` replaces every limit on the services host permissions such as `api_read` or
`deployments_read` reach: a host permission it does not list is no longer limited and
reaches every service. Repeat each limit to keep (`--limit api_read=7 deployments_read=8`);
`--limit none` removes them all. It does not change a named platform permission. Given
alone, `--api` and `--limit` keep the rest. A change that names a platform permission or
sets limits is refused if someone changed the grants since the CLI read them.
Show the administrator what `get` prints and the complete list you propose.

**The person runs:**

```bash person-runs
bunx --bun @temps-sdk/cli plugin grants set route-checker --grant events_read
```

The SDK reads what the plugin service receives (`PORT`, `TEMPS_PLUGIN_SECRET`,
`TEMPS_API_URL`); the plugin needs no configuration to be reachable. A plugin that stores
data keeps it in a database linked to its service: `plugin add --database postgres` (or
`mariadb`, `mongodb`, `redis`) creates one with the service and links it before the image
first runs, and `--database-service <service>` links one that exists. The plugin reads the
connection from `POSTGRES_URL`, `MARIADB_URL`, `MONGODB_URL` or `REDIS_URL`. Files in
`TEMPS_PLUGIN_DATA_DIR` (`/data` by default) are in the container, which every update
replaces: they are discarded unless a volume is mounted there, and a volume stays on one
node. A manifest that asks for the control-plane database or the instance data directory
is refused.

A newly added plugin has no permissions. Grant only permissions declared and used by the
plugin. For data beyond projects, environments and deployments, the manifest requests the
platform permission the endpoint needs with a reason (`api_permission` in Rust,
`requestApiPermission` in TypeScript), and an administrator allows each one that belongs to
a service for every service or for chosen ones, and one over the whole installation (domains,
backups) on or off; read it with `PlatformApi::get` or `ctx.temps.readApi` (`get_text` and
`readApiText` for an endpoint that answers with text), and treat a refusal as a normal state. A declaration does not self-approve a grant. An update is a new deployment of the
service. Temps does not follow it: the plugin is pinned to the build an administrator
approved, the new build waits with what it asks for beyond the approved one, and it runs
as the plugin only once an administrator approves that deployment. Approving allows no
new permission, and consent to the plugin's AI tools is asked for again.
An administrator can disable a plugin in one step (`temps plugin disable <name>`): Temps
closes its channel and sends it nothing until `temps plugin enable <name>`, while the
service keeps running with its grants and approved build kept. The container runs with
the memory and CPU limits of its service (`temps plugin limits <name>`), and each change
the plugin makes through the API is audited with the plugin and the acting user.
Removing a plugin revokes its permissions and leaves its service and files in place;
adding the service again is a new identity with fresh grants.

Verify sidebar entry, real host API behavior, denied/revoked permissions, persisted data,
intended deployment events, and a redeploy of the same service followed by approving the
update that waits.

## 4. Optional: list it in the catalogue

A plugin can be shared with its add line before it has a listing. To list it, open a
pull request to `gotempsh/plugins` adding `registry/<plugin-name>.json`, named after the
plugin:

`registry/route-checker.json`

```json
{
  "repo": "your-org/route-checker",
  "categories": ["seo"],
  "image": "ghcr.io/your-org/route-checker:1.2.0@sha256:<digest>",
  "commit": "<full SHA the image was built from>"
}
```

- `image` may be in any public registry, written with the registry's host and pinned by
  its `sha256` digest; a tag alone is refused. On `ghcr.io` the image must be under the
  owner of `repo`.
- `commit` is the commit the image was built from. The catalogue reads the plugin's
  metadata at that commit.
- `categories` are `analytics`, `automation`, `databases`, `developer-tools`,
  `observability`, `seo`, `security`, `other`; the first is primary.

The workflow's run summary prints both `image` and `commit`. Validation checks that the
image exists and that anyone can pull it; it does not build or run it, and a listing is
discovery metadata, not a security audit. A listed plugin shows a one-step **Add** in
**Settings → Plugins**. Submit the small listing file, never a hand-edited generated
catalogue, and follow the
[contribution guide](https://github.com/gotempsh/plugins/blob/main/registry/README.md)
for its validation and any changes to these fields.

A new version is another pull request to `gotempsh/plugins` that changes `image` and
`commit` together; a listing never moves on its own, and installed plugins update only
through the approval described above. After merge, confirm the catalogue shows the
intended image; do not promise an immediate refresh.

Listings by repository only (no `image`) still exist for TypeScript plugins; the
catalogue compiles them to check them. Recommend an image listing.

## Publication status

`temps plugin publish` was removed. It used to build native executables, publish them as
npm packages and submit them for review; running it now prints how a plugin is published
and exits with an error. No npm account, publisher token or signing key is involved in
publishing a plugin.

Report each status separately: source ready, image built and added on a test instance
(`plugin add --build`), tag pushed and image published, package made public, installed
and verified from the published image, catalogue PR opened, catalogue merged/listed. Do
not call the plugin published when only a local build or a PR exists. Preparing this
workflow does not authorize pushing a tag, making a package public, opening a catalogue
PR or deploying to production on the user's behalf.
