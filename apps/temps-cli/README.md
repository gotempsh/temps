<p align="center">
  <img src="https://raw.githubusercontent.com/gotempsh/temps/refs/heads/main/web/public/logo/temps-logo-light.png" alt="Temps Platform" width="700" />
</p>

<h1 align="center">@temps-sdk/cli</h1>

<p align="center">
  <a href="https://www.npmjs.com/package/@temps-sdk/cli"><img src="https://img.shields.io/npm/v/@temps-sdk/cli.svg" alt="npm version" /></a>
  <a href="https://www.npmjs.com/package/@temps-sdk/cli"><img src="https://img.shields.io/npm/dm/@temps-sdk/cli.svg" alt="npm downloads" /></a>
  <a href="https://github.com/AnomalyCo/temps/blob/main/LICENSE"><img src="https://img.shields.io/npm/l/@temps-sdk/cli.svg" alt="license" /></a>
</p>

<p align="center">
  Command-line interface for the Temps deployment platform. Deploy, manage, and monitor your applications from the terminal -- no dashboard required.
</p>

---

## Add a plugin to a self-hosted Temps server

A plugin runs as an ordinary Temps service. The preferred way to add one is from its image. Sign in as a system administrator and run:

```bash
bunx --bun @temps-sdk/cli plugin add --image registry.example.com/acme/my-plugin:1.0.0
```

This creates a service named after the image, deploys the image the way `temps deploy:image` does, waits for it to be live and adds it as a plugin, pinned to that deployment. Name the image by digest (`repository@sha256:...`) to deploy exactly what you reviewed. To release a new version, run the command again with `--project <service>` and the new image: it is deployed and then waits for approval. Use `--name` to choose the service's name, `--port` for the port the plugin listens on and `--health-check-path` when its manifest does not use `/health`.

No registry is needed for an image on your machine. Both upload it to the server the way `temps deploy:local-image` does:

```bash
# build the Dockerfile in the current directory, then upload and add it
bunx --bun @temps-sdk/cli plugin add --build

# upload an image your Docker already has
bunx --bun @temps-sdk/cli plugin add --local-image my-plugin:dev
```

`--build` takes `--dockerfile` and `--context`, and names the service after the directory it builds. Pass exactly one of `--image`, `--local-image` and `--build`.

Temps records the content each image resolved to and shows it next to the image, for the build a plugin is pinned to and for one that waits. A tag that was moved to other content is therefore visible as the same reference with another content ID, and it never changes a plugin that is already running: restarting or waking it starts the approved container again.

A service that is already deployed, from an image or from a repository, is added by its ids:

```bash
bunx --bun @temps-sdk/cli plugin add-service --project 7 --environment 9
```

Use the numeric ids shown by `temps projects list` and `temps environments list`. In the console, **Settings → Plugins → Add plugin** does both: enter an image and it creates the service, deploys the image and adds it in one step, or pick a service that is already deployed. Temps connects to the service's running deployment; it does not run the plugin's code itself. A newly added plugin has no permissions.

`temps plugin services` lists each plugin, the service it runs as and whether it is running, stopped while idle or unavailable, with the reason. It also lists plugins an earlier version of Temps installed as executables: those no longer run. Deploy such a plugin as a service, remove its entry with `temps plugin remove my-plugin`, then add the service. Removing a plugin revokes its permissions; its service and the files it stored are kept.

A plugin is pinned to the build you approved when you added it. When its service is redeployed, the new build does not run as the plugin: `temps plugin update my-plugin` shows what waits and what it asks for beyond the approved build, and prints the command that approves it: `temps plugin approve-update my-plugin --deployment <id> --review <review>` approves exactly the build that was shown, and nothing if it changed since. Nothing is applied on its own, and approving allows no new permissions. To keep the approved build, roll the service back to it.

`temps plugin disable my-plugin` cuts a plugin off at once: Temps sends it no request and no event and takes no call from it, while its service, its permissions and its approved build are kept. `temps plugin enable my-plugin` connects it again. A plugin's container runs with the memory and CPU limits of its service; `temps plugin limits my-plugin` shows them. Every change a plugin makes through the API is recorded in the audit log with both the plugin and the user it acted for.

Review declared host permissions in the plugin's **Permissions** dialog or with `temps plugin grants get my-plugin`. Use `temps plugin grants set` to approve specific permissions. A permission to change things reaches nothing until you name what may change, and it can be limited to some services: `temps plugin grants set my-plugin --grant api_write --write deployments --write-project 42`. For plugins serving MCP at `/mcp`, connect the client to `/api/x/my-plugin/mcp` with its own Temps credentials. The plugin receives the authenticated caller through the usual proxy.

## Develop and test a plugin locally

Run a compiled plugin with a simulated Temps host on macOS or Linux:

```bash
bunx @temps-sdk/cli plugin dev ./my-plugin --session demo --grant events_read
```

`./my-plugin` is an executable, not a directory. Open the printed loopback URL
to preview its UI. No Temps server, login, Docker, database, or provider key is
required. The CLI starts Bun automatically for these commands. Native plugins
execute with your OS permissions: this is a development host, not a sandbox.

To run source without compiling, pass an executable and arguments separately:

```bash
bunx @temps-sdk/cli plugin dev --session demo --exec bun -- run src/index.ts
```

In another terminal:

```bash
bunx @temps-sdk/cli plugin dev events
bunx @temps-sdk/cli plugin dev emit deployment.succeeded --session demo \
  --project-id 1 --environment-id 1 --environment production \
  --deployment-id 42 --url https://example.com --json
bunx @temps-sdk/cli plugin dev status --session demo --json
bunx @temps-sdk/cli plugin dev logs --session demo --json
bunx @temps-sdk/cli plugin dev grants set --session demo --clear
```

The plugin must subscribe to the event and declare `events_read`, and the runner
must grant it. New sessions have no grants. `grants set --grant events_read
ai_generate` replaces the complete set; `--clear` revokes everything immediately.
Manifest declarations limit effective permissions even when a grant is saved.
Use different session names to run multiple plugins. Ctrl-C stops the plugin and
its process group. Plugin data and grants persist under `~/.temps/plugin-dev/`;
`--data-dir` overrides the plugin data location. Stale session locks fail with
recovery instructions rather than risking stopping another process.

Use `emit --file event.json --repeat 2` to test duplicate delivery of the same
ID, or `--count 5` for distinct IDs. Counts are bounded at 1,000. Emission is
sequential; separate commands can deliver concurrently (maximum eight in
flight). `--transport http` exercises the authenticated fallback endpoint.
`sent` and `http_accepted` confirm transmission, **not completion of the plugin's
async handler**. Check the plugin's state to prove the resulting work completed.
There is no implicit event replay. Custom event envelopes are supported with
`--file`; listing a custom type does not mean the production host emits it.

For mock AI, supply `--fixtures fixtures.json` and explicitly grant `ai_generate`:

```json
{
  "version": 1,
  "ai": {
    "mode": "success",
    "text": "Local mock response",
    "dailyCallLimit": 3,
    "concurrency": 1,
    "delayMs": 100,
    "maxOutputTokens": 1024
  }
}
```

AI modes are `unconfigured` (default), `success`, `error`, and `timeout`. Timeout
mode returns a simulated provider-timeout error after `delayMs`; it does not
wait for a real provider. Quota counters reset when the runner restarts; they do
not emulate production database persistence or a full calendar-day rollover.
The fixture file can also supply `projects`, `environments`, and `deployments`
arrays matching the SDK DTOs; IDs and references are validated. Default fixtures
contain project 1, production environment 1, and deployment 42. Host API calls
outside discovery, these read methods, and mock AI return explicit unsupported
errors; no request is forwarded to a real Temps instance.

`--role admin|reader` changes the synthetic preview user, independently of plugin
grants. Browser cookies are intentionally isolated from the plugin; plugins
requiring cookie authentication need full-instance testing. Preview writes need
the local session cookie (open `/` first) and a same-origin Origin header.
Control/event endpoints are available only through the private local socket.
Payloads are bounded to 1 MiB, logs to 200 records, and host calls to 32 in flight.

A runnable deployment-journal example and mock AI fixtures live in
[`examples/plugin-dev.ts`](examples/plugin-dev.ts) and
[`examples/plugin-dev-fixtures.json`](examples/plugin-dev-fixtures.json).
From this repository's `apps/temps-cli` directory, run the development CLI with
`bun run src/index.ts` in place of `bunx @temps-sdk/cli` before the feature is
released. Compile the example with:

```bash
bun build --compile examples/plugin-dev.ts --outfile /tmp/temps-example-plugin
```

The example uses the repository SDK source, stores unique events across
restarts, previews its event journal, and can call mock AI. A small Rust
conformance example lives at `crates/temps-plugin-sdk/examples/plugin-dev-probe.rs`.
Run `bun run build` followed by `bun run scripts/test-plugin-dev-package.ts`
to repeat the packed-CLI end-to-end test. Simulator verification does not replace
installation testing against Temps.

## SSH setup proof of concept

From this checkout, install dependencies with `bun install` in `apps/temps-cli`.
Preview the plan before installing on an existing Linux VPS:

```bash
bun run src/index.ts setup --ssh root@server.example --email admin@example.com --dry-run
bun run src/index.ts setup --ssh root@server.example --email admin@example.com --context production --yes
```

The target must have key-based SSH access, an already verified host key in your
SSH configuration, root or passwordless sudo, and `curl`, `flock`, and `cksum` installed.
The PoC supports Linux x86_64/ARM64 and public QuickStart networking (ports 80/443).
`--identity`, `--port`, `--channel`, and `--runtime-version` are supported.

Setup downloads the existing HTTPS installer at `https://temps.sh/deploy.sh`;
`--runtime-version` pins the runtime, not the installer script. It does not create
a VPS or enroll a worker. It rejects unrecognized existing installations and
checks common port conflicts. The installer owns dependency setup and its own
durable wizard state. A remote lock prevents overlapping CLI setups. Repeating
the command inspects `/root/.temps/setup-result.json` without modifying the server
and checks context-name conflicts before installation. Valid matching results are
reused after HTTPS and API-key verification. Incomplete CLI results are backed up
and the installer resumes its wizard state. The requested release selection is
recorded before installation; retries with another channel or version fail clearly.
Setup is not an upgrade command. Legacy results must identify QuickStart and the
same channel; legacy pins or unidentifiable state require server inspection.
Rejected API keys or broken DNS/TLS still require operator repair.

The selected context is not switched when another context already exists. A
different server cannot overwrite a context with the same name. If an existing
context cannot be matched to a valid remote result, choose another context name
before recovery. Refreshes preserve the default project and active selection;
key metadata is retained for unchanged keys and cleared when the key changes. Deploy local
source using the existing command:

```bash
temps --target-context production drop .
```

Installer output can contain credentials and is retained **only on the remote
server**, in `/root/.temps/cli-setup.log` with mode 0600. The result file also
contains credentials. Neither is printed or sent to analytics. The CLI imports
the installer-created API key into its existing protected context store; it
does not import the admin password. A future production implementation should
mint a dedicated scoped client credential and pin the installer artifact.

CLI analytics are off unless `--telemetry` is explicitly supplied for that
attempt. `--no-telemetry` disables them. The sender batches `cli_setup_step` events
to the existing telemetry API with a random per-attempt UUID and only step,
status, elapsed-time bucket, method, and CLI version. It sends no host, email,
path, key, logs, or raw error. This does not measure retention or link setup to
runtime activity; runtime telemetry is disabled on new installs in this PoC.
Retries that reuse a completed installation do not change its telemetry setting.
The collector changes in this branch must be deployed before those events are
accepted. Analytics delivery has a two-second timeout and cannot fail setup;
abrupt process termination can lose the in-memory batch. Receiver/proxy IP-log
retention must be reviewed before promising strict anonymity.

Local checks use fixture installers and mocked APIs; a fresh VPS installation,
an interrupted real install, certificate issuance, and a first app deployment
remain the end-to-end release gate. No cloud resources are needed for the tests:

```bash
bun test src/commands/setup
bun run typecheck
bun run build
```

## Plugin authoring

`bunx --bun @temps-sdk/cli plugin init my-plugin --name my-plugin` writes a TypeScript
plugin project; add `--rust` for a Rust one. Both include a `Dockerfile` and a
`Publish image` GitHub workflow. Run it with a simulated host using `plugin dev`
(`--exec bun -- run src/index.ts`, or `target/debug/my-plugin` after `cargo build`), and
try it on a Temps instance with `plugin add --build`.

To publish, push a tag that names the version (`git tag v0.1.0 && git push origin
v0.1.0` for a new project, whose version is `0.1.0`). The workflow pushes a multi-architecture image to `ghcr.io` and prints the
`bunx --bun @temps-sdk/cli plugin add --image <image>@sha256:<digest>` line to share. `plugin publish` was
removed: plugins are no longer published as npm packages. The full guide is
[publishing.md](https://github.com/gotempsh/temps/blob/main/skills/temps-plugin/references/publishing.md).

## Installation

```bash
# npm
npm install -g @temps-sdk/cli

# bun
bun add -g @temps-sdk/cli

# pnpm
pnpm add -g @temps-sdk/cli

# Or run without installing
npx @temps-sdk/cli
bunx @temps-sdk/cli
```

## Quick Start

```bash
# Authenticate with your Temps instance
bunx @temps-sdk/cli login

# Initialize a project in the current directory
bunx @temps-sdk/cli init

# Deploy
bunx @temps-sdk/cli up

# Check status
bunx @temps-sdk/cli status
```

That's it. The CLI detects your framework, connects your git repo, and deploys -- all in one command.

## Configuration

### Interactive Setup

```bash
bunx @temps-sdk/cli configure
```

Walks you through setting your Temps API URL and authentication token, stored in `~/.temps/config.json`.

### Environment Variables

```bash
TEMPS_API_URL=https://your-instance.temps.dev   # Your Temps API URL
TEMPS_API_TOKEN=your-token                       # API key or deployment token
TEMPS_PROJECT=my-app                             # Project slug (optional)
```

Environment variables take precedence over config files, making CI/CD integration straightforward.

### Project-Level Config

Running `bunx @temps-sdk/cli init` or `bunx @temps-sdk/cli link` creates a `.temps/config.json` in your project directory:

```json
{
  "projectSlug": "my-app"
}
```

The CLI walks upward from your working directory to find `.temps/config.json` (like `.git` discovery). When found, the `projectSlug` is used to auto-fetch the project ID and all configuration (git connection, preset, environments) from the API -- no need to pass `--project` on every command.

**Resolution order:** `--project` flag > `.temps/config.json` > `TEMPS_PROJECT` env var > global default.

## Developer Workflow

### `init`

Initialize a new Temps project in the current directory. Detects your framework, creates a project on the platform, and links it.

```bash
bunx @temps-sdk/cli init
```

### `link <project>`

Link the current directory to an existing Temps project.

```bash
bunx @temps-sdk/cli link my-app
```

### `up`

One-command deploy. If the project is not yet linked, an interactive setup wizard walks you through framework detection, git connection, and service provisioning. If the project is already linked (via `link` or `init`), it fetches the project configuration -- including the git connection and preset -- shows a deployment preview, and triggers the pipeline with a live progress TUI.

```bash
# Deploy the current directory
bunx @temps-sdk/cli up

# Deploy a specific branch
bunx @temps-sdk/cli up --branch main

# Deploy with a specific preset (skip auto-detection)
bunx @temps-sdk/cli up --preset nextjs

# Manual deployment mode (no git, uploads a local Docker image)
bunx @temps-sdk/cli up --manual
```

**What `up` shows for a linked project:**

```
i Using project acme-api (from local-config)
✔ Found project: acme-api
i Repository: acme-org/acme-api
i Preset: fastapi

╭─ Deployment Preview ──────────────╮
│ Project:     acme-api              │
│ Environment: production            │
│ Branch:      main                  │
│ Preset:      fastapi               │
│ Repository:  acme-org/acme-api     │
╰────────────────────────────────────╯

✔ Deployment started
  🚀 Deployment Progress
  ...
```

If the project has no git provider connected, `up` warns you and suggests how to connect one or fall back to manual deployment.

### `status`

View the current project's deployment status, container health, and domain configuration.

```bash
bunx @temps-sdk/cli status
```

### `open`

Open the project's live URL in your default browser.

```bash
bunx @temps-sdk/cli open
```

### `rollback`

Rollback to the previous deployment.

```bash
bunx @temps-sdk/cli rollback
```

### `env:pull` / `env:push`

Sync environment variables between your local `.env` file and the Temps project.

```bash
# Download env vars to .env
bunx @temps-sdk/cli env:pull

# Upload .env to the project
bunx @temps-sdk/cli env:push
```

## Deployment Methods

### Git-Based Deploy

```bash
# Deploy from a branch (default: current branch)
bunx @temps-sdk/cli deploy

# Deploy a specific branch
bunx @temps-sdk/cli deploy --branch feature/new-ui

# Deploy to a specific environment
bunx @temps-sdk/cli deploy --branch main --environment production
```

### Local Docker Image

Build a Docker image locally, export it, and upload it directly -- useful when your CI builds images or for air-gapped environments.

```bash
bunx @temps-sdk/cli deploy:local-image --tag my-app:latest
```

### List Deployments

```bash
bunx @temps-sdk/cli deployments
```

## Exit Codes

Every command exits non-zero when it fails, so a CI step or script can stop on it:

| Code | Meaning |
|------|---------|
| `0` | The command did what was asked. Also `--help` and `--version`. |
| `1` | It failed: an API or network error, an invalid flag, a missing project, environment or other resource, a prompt that could not be answered because stdin is not a terminal, or a declined confirmation (nothing was changed). |
| `3` | A deployment was started, but the server refused to say how it is going, or never did before the timeout, so its outcome is unknown: it may still succeed or fail. Check it before you deploy again. Usually the API key lacks `deployments:read`, or an older server refuses it to a key limited to one environment. |
| `130` | Interrupted with Ctrl+C at an interactive prompt. |

The deploy commands (`deploy`, `deploy:static`, `deploy:image`, `deploy:local-image`, `up`) exit `1` when the deployment ends `failed`, `cancelled` or `stopped` (superseded), or when the wait times out (`--timeout` where the command has it) and the last status they could read was not a final one. When not one status could be read before that, they exit `3`. A Git deployment (`deploy`, `up`) also exits `1` when it was triggered but did not appear in the deployment list in time: it may still start, so check the list before you deploy again. With `--no-wait` they exit `0` once the deployment is started and do not report how it ends.

With an API key limited to one environment, name the project and the environment by numeric ID, because such a key may not look them up by name: `--project 7 --environment-id 9` (`deploy:image`, `deploy:static`, `deploy:local-image`).

In CI, pass `--yes` and the flags a command would otherwise prompt for.

## Multi-Instance Management

Manage multiple Temps server instances (self-hosted and cloud) from a single CLI.

```bash
# List configured instances
bunx @temps-sdk/cli instances list

# Add a new instance
bunx @temps-sdk/cli instances add

# Switch active instance
bunx @temps-sdk/cli instances switch
```

## Temps Cloud

Connect to Temps Cloud for managed hosting with automatic provisioning.

```bash
# Login via browser (device code flow)
bunx @temps-sdk/cli cloud login

# Check current user
bunx @temps-sdk/cli cloud whoami

# Manage VPS instances
bunx @temps-sdk/cli cloud vps list
bunx @temps-sdk/cli cloud vps create
bunx @temps-sdk/cli cloud vps destroy

# View billing and usage
bunx @temps-sdk/cli cloud billing
```

## Platform Migration

Migrate projects from other platforms with an interactive wizard that discovers your projects, snapshots configuration, and generates a step-by-step migration plan.

```bash
bunx @temps-sdk/cli migrate
```

**Supported platforms:**

| Platform | What's migrated |
|----------|-----------------|
| Vercel | Projects, env vars, domains |
| Coolify | Projects, services, env vars, domains |
| Dokploy | Projects, services, env vars, domains |

## Resource Management

The CLI provides full CRUD access to every Temps resource:

```bash
# Projects
bunx @temps-sdk/cli projects list
bunx @temps-sdk/cli projects create
bunx @temps-sdk/cli projects show <slug>

# Domains & SSL
bunx @temps-sdk/cli domains list
bunx @temps-sdk/cli domains provision <id>

# Services (PostgreSQL, Redis, S3)
bunx @temps-sdk/cli services list --project <slug>
bunx @temps-sdk/cli services create --project <slug>

# Monitoring
bunx @temps-sdk/cli monitors list
bunx @temps-sdk/cli monitors create

# Environment variables
bunx @temps-sdk/cli environments list --project <slug>

# Git providers
bunx @temps-sdk/cli providers list
bunx @temps-sdk/cli providers sync <id>

# Backups
bunx @temps-sdk/cli backups list --project <slug>
bunx @temps-sdk/cli backups run <id>

# Container management
bunx @temps-sdk/cli containers list --project <slug>

# Runtime logs (live streaming)
bunx @temps-sdk/cli runtime-logs --project <slug>
```

**Full resource list:** projects, deployments, environments, domains, custom-domains, DNS, DNS providers, git providers, services, backups, containers, monitors, incidents, webhooks, API keys, tokens, users, settings, audit logs, proxy logs, errors, DSN, KV, blob, scans, IP access, email domains, email providers, emails, load balancer, templates, presets, funnels, notifications, notification preferences, platform, data.

## Browsing service data

Read-only access to the data *inside* a service — tables, collections, keys and
objects across PostgreSQL, MySQL/MariaDB, MongoDB, Redis and S3. Useful for
answering questions about your application's real data from a script or a
coding agent, without opening the console.

```bash
# What does this service support, and how do its containers nest?
bunx @temps-sdk/cli data info my-db

# Databases (or buckets), then tables (or collections/keys/objects)
bunx @temps-sdk/cli data containers my-db
bunx @temps-sdk/cli data tables my-db --path mydb/public

# Columns and types, then the rows themselves
bunx @temps-sdk/cli data schema my-db users --path mydb/public
bunx @temps-sdk/cli data rows my-db users --path mydb/public --limit 20

# Filter using the backend's own syntax (see `data info` for the schema)
bunx @temps-sdk/cli data rows my-db users --path mydb/public \
  --filter '{"where":"plan = '"'"'pro'"'"'"}' --json
```

Each command prints the next one with a real path filled in. `--path` is
slash-separated and mirrors the engine's hierarchy — `mydb/public` for
PostgreSQL (database/schema), just `mydb` for MySQL and MongoDB, the database
number for Redis, the bucket name for S3.

Add `--json` for untruncated, machine-readable output.

## CI/CD Integration

Use environment variables for non-interactive deployments:

```bash
# GitHub Actions example
env:
  TEMPS_API_URL: ${{ secrets.TEMPS_API_URL }}
  TEMPS_API_TOKEN: ${{ secrets.TEMPS_API_TOKEN }}

steps:
  - run: bunx @temps-sdk/cli deploy --branch ${{ github.ref_name }} --project my-app
```

## Global Options

| Option | Description |
|--------|-------------|
| `-v, --version` | Display version number |
| `--no-color` | Disable colored output |
| `--debug` | Enable debug output |
| `-h, --help` | Display help |

## Requirements

- Node.js 20 or newer. The `temps` command runs on it, also when you install it with Bun
- A running Temps instance (self-hosted or Temps Cloud)

## Related

- [`@temps-sdk/kv`](https://www.npmjs.com/package/@temps-sdk/kv) -- Key-value store
- [`@temps-sdk/blob`](https://www.npmjs.com/package/@temps-sdk/blob) -- File storage
- [`@temps-sdk/react-analytics`](https://www.npmjs.com/package/@temps-sdk/react-analytics) -- React analytics, session replay, error tracking
- [`@temps-sdk/node-sdk`](https://www.npmjs.com/package/@temps-sdk/node-sdk) -- Full platform API client and server-side error tracking

## License

MIT
