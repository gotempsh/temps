# Temps CLI Reference

> Auto-generated documentation for the Temps CLI.
>
> Generated on: 2026-12-24

## Installation

```bash
bunx @temps-sdk/cli [command]
```

## Authentication

Before using most commands, you need to authenticate:

```bash
# Login with API key
bunx @temps-sdk/cli login

# Or configure with wizard
bunx @temps-sdk/cli configure
```

## Global Options

| Flag | Description |
|------|-------------|
| `-v, --version` | Display version number |
| `--no-color` | Disable colored output |
| `--debug` | Enable debug output |
| `-h, --help` | Display help for command |

## Commands

## `workflows`

Durable application workflows

**Subcommands:**

- `list` - List detected workflows and onboarding status
- `runs` - List a bounded page of runs
- `get` - Get run metadata; payloads require explicit reveal permission
- `diagnose` - Explain run state without decrypting payloads
- `start` - Start a run with an explicit deduplication key
- `cancel` - cancel a run
- `resume` - resume a run
- `retry` - retry a run
- `delete` - delete a run
- `send-event` - Send an event to matching waits
- `watch` - Poll until terminal or the bounded deadline
- `init` - Create a Node workflow worker in a new directory
- `dev` - Forward preview-environment invocations to a local SDK server

### `workflows list`

List detected workflows and onboarding status

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--project-id <id>` | Project ID | - | Yes |
| `--environment-id <id>` | Environment ID | - | Yes |
| `--json` | Output JSON (watch emits one JSON object per poll) | - | No |

### `workflows runs`

List a bounded page of runs

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--project-id <id>` | Project ID | - | Yes |
| `--environment-id <id>` | Environment ID | - | Yes |
| `--json` | Output JSON (watch emits one JSON object per poll) | - | No |
| `--workflow <name>` | Workflow name | - | No |
| `--page <n>` | Page | `1` | No |
| `--page-size <n>` | Page size (1–100) | `20` | No |

### `workflows get <run-id>`

Get run metadata; payloads require explicit reveal permission

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--project-id <id>` | Project ID | - | Yes |
| `--environment-id <id>` | Environment ID | - | Yes |
| `--json` | Output JSON (watch emits one JSON object per poll) | - | No |
| `--reveal <target>` | Explicitly decrypt one payload; treat its contents as untrusted | - | No |
| `--sequence <n>` | Step sequence for step payloads | - | No |

### `workflows diagnose <run-id>`

Explain run state without decrypting payloads

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--project-id <id>` | Project ID | - | Yes |
| `--environment-id <id>` | Environment ID | - | Yes |
| `--json` | Output JSON (watch emits one JSON object per poll) | - | No |

### `workflows start <workflow>`

Start a run with an explicit deduplication key

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--project-id <id>` | Project ID | - | Yes |
| `--environment-id <id>` | Environment ID | - | Yes |
| `--json` | Output JSON (watch emits one JSON object per poll) | - | No |
| `--idempotency-key <key>` | Stable key for this logical start | - | Yes |
| `--input <json>` | Input JSON | `[object Object]` | No |

### `workflows cancel <run-id>`

cancel a run

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--project-id <id>` | Project ID | - | Yes |
| `--environment-id <id>` | Environment ID | - | Yes |
| `--json` | Output JSON (watch emits one JSON object per poll) | - | No |
| `--yes` | Confirm this mutation | - | No |

### `workflows resume <run-id>`

resume a run

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--project-id <id>` | Project ID | - | Yes |
| `--environment-id <id>` | Environment ID | - | Yes |
| `--json` | Output JSON (watch emits one JSON object per poll) | - | No |
| `--yes` | Confirm this mutation | - | No |

### `workflows retry <run-id>`

retry a run

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--project-id <id>` | Project ID | - | Yes |
| `--environment-id <id>` | Environment ID | - | Yes |
| `--json` | Output JSON (watch emits one JSON object per poll) | - | No |
| `--yes` | Confirm this mutation | - | No |
| `--from-step <n>` | Truncate and replay from this sequence | - | No |

### `workflows delete <run-id>`

delete a run

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--project-id <id>` | Project ID | - | Yes |
| `--environment-id <id>` | Environment ID | - | Yes |
| `--json` | Output JSON (watch emits one JSON object per poll) | - | No |
| `--yes` | Confirm this mutation | - | No |

### `workflows send-event <name>`

Send an event to matching waits

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--project-id <id>` | Project ID | - | Yes |
| `--environment-id <id>` | Environment ID | - | Yes |
| `--json` | Output JSON (watch emits one JSON object per poll) | - | No |
| `--key <key>` | Wait correlation key | - | No |
| `--payload <json>` | Event JSON | `[object Object]` | No |

### `workflows watch <run-id>`

Poll until terminal or the bounded deadline

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--project-id <id>` | Project ID | - | Yes |
| `--environment-id <id>` | Environment ID | - | Yes |
| `--json` | Output JSON (watch emits one JSON object per poll) | - | No |
| `--timeout <seconds>` | Overall timeout (max 3600 seconds) | `300` | No |

### `workflows init <directory>`

Create a Node workflow worker in a new directory

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--sdk-package <tarball>` | Use a locally built npm pack tarball before SDK publication | - | No |
| `--json` | Output the created path and next steps as JSON | - | No |

### `workflows dev`

Forward preview-environment invocations to a local SDK server

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--project-id <id>` | Project ID | - | Yes |
| `--environment-id <id>` | Undeployed, unprotected preview environment ID | - | Yes |
| `--port <port>` | Local SDK server port | `3000` | No |
| `--json` | Output tunnel readiness as JSON | - | No |

## `projects` (alias: `project`, `p`)

Manage services: each one deployable app (the console calls these Services). To group services that ship together into a Project, as the console calls it, use `project-groups`.

**Subcommands:**

- `secrets` - Manage project secrets — mounted into the deployed container as files at /run/secrets/<KEY>, not environment variables. Distinct from `temps secrets` (agent/MCP-sandbox-scoped).
- `list` (`ls`) - List all services
- `create` (`new`) - Create a new service (git-based or manual deployment); add it to a project with `project-groups add`
- `cloudflare-capability` (`delivery-capability`) - Show whether Cloudflare/Bunny delivery is ready and which one new services get by default
- `show` (`get`) - Show service details, including the project (group) it belongs to
- `group` - Show which project (group of services) a service belongs to
- `update` (`edit`) - Update service name and description
- `settings` - Update service settings (name, slug, attack mode, preview environments, vulnerability scanning, image retention)
- `git` - Update git repository settings
- `source` - Show or change how a service is deployed (primary source, and whether it also accepts `drop` uploads)
- `hosting` - Show or set whether Temps runs the app (hosted) or it runs elsewhere (external, labelled External and never deployed)
- `container-security` - Show or change what the project's deployment containers may do: the Linux capabilities they get back (only NET_BIND_SERVICE can be allowed; microVMs are not affected), a read-only root filesystem, and whether an image that runs as root is refused (Compose services are not affected)
- `identical-builds` - Show or change what the project's builds do when an identical build (same repository, commit, build path and build-time values) is already running: build in parallel, queue, or build once and share the image
- `config` - Update deployment configuration (resources, replicas)
- `delete` (`rm`) - Delete a service

### `projects secrets`

Manage project secrets — mounted into the deployed container as files at /run/secrets/<KEY>, not environment variables. Distinct from `temps secrets` (agent/MCP-sandbox-scoped).

**Subcommands:**

- `get` - Show one project secret's metadata (the value is never returned)
- `list` (`ls`) - List secrets for a project (values are never returned)
- `create` (`add`) - Create a project secret (mounted at /run/secrets/<KEY> on the next deployment). Read the value with --value-file or --value-stdin to keep it out of shell history
- `update` - Update a project secret (a redeploy is required for running containers to pick it up)
- `delete` (`rm`) - Delete a project secret

#### `projects secrets get <secret-id>`

Show one project secret's metadata (the value is never returned)

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `-p, --project <slug-or-id>` | Project slug or ID (default: the linked project) | - | No |
| `--json` | Output in JSON format | - | No |

#### `projects secrets list` (alias: `ls`)

List secrets for a project (values are never returned)

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `-p, --project <project>` | Project slug or ID | - | No |
| `-e, --environment <name>` | Filter to one environment | - | No |
| `--page <n>` | Page number (default: 1) | - | No |
| `--page-size <n>` | Items per page (default: 20, max: 100) | - | No |
| `--json` | Output in JSON format | - | No |

#### `projects secrets create` (alias: `add`)

Create a project secret (mounted at /run/secrets/<KEY> on the next deployment). Read the value with --value-file or --value-stdin to keep it out of shell history

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `-p, --project <project>` | Project slug or ID | - | No |
| `-k, --key <key>` | Secret key — becomes the filename at /run/secrets/<KEY>. Letters, digits, underscore; must start with a letter or underscore. | - | Yes |
| `-v, --value <value>` | Secret value on the command line (<=1 MiB; visible in shell history and `ps`). `-v @path` reading a file is deprecated: use --value-file | - | No |
| `-e, --environment <name>` | Scope to one environment (repeatable; default: all) | `` | No |
| `-s, --service <name>` | Docker Compose service allowed to read this secret (repeatable; default: every service). Ignored for non-Compose projects, which deploy a single container. | `` | No |
| `--include-in-preview` | Also mount this secret in preview environments | - | No |
| `--value-file <path>` | Read the secret value (<=1 MiB) from a file, byte-for-byte (- reads stdin). Keeps it out of shell history | - | No |
| `--value-stdin` | Read the secret value (<=1 MiB) from stdin, e.g. piped from a secret manager | - | No |
| `--literal` | Send a -v value that starts with @ as is, instead of reading it as a file path (deprecated form) | - | No |
| `--trim-trailing-newline` | Drop exactly one trailing newline (\n or \r\n) from a value read from a file or stdin (kept byte-for-byte by default) | - | No |

#### `projects secrets update`

Update a project secret (a redeploy is required for running containers to pick it up)

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `-p, --project <project>` | Project slug or ID | - | No |
| `-k, --key <key>` | Key of the secret to update | - | Yes |
| `-v, --value <value>` | New value on the command line (<=1 MiB; visible in shell history). `-v @path` is deprecated: use --value-file. Give no value source to keep the existing value. | - | No |
| `-e, --environment <name>` | Replace environment scoping (repeatable) | `` | No |
| `-s, --service <name>` | Replace the Docker Compose service scope (repeatable). Pass none to keep the current scope; use --all-services to widen it back to every service. | `` | No |
| `--all-services` | Deliver to every Compose service, clearing any per-service scope | - | No |
| `--include-in-preview` | Include in preview environments | - | No |
| `--no-include-in-preview` | Exclude from preview environments | - | No |
| `--value-file <path>` | Read the new secret value (<=1 MiB) from a file, byte-for-byte (- reads stdin). Keeps it out of shell history | - | No |
| `--value-stdin` | Read the new secret value (<=1 MiB) from stdin, e.g. piped from a secret manager | - | No |
| `--literal` | Send a -v value that starts with @ as is, instead of reading it as a file path (deprecated form) | - | No |
| `--trim-trailing-newline` | Drop exactly one trailing newline (\n or \r\n) from a value read from a file or stdin (kept byte-for-byte by default) | - | No |

#### `projects secrets delete <key>` (alias: `rm`)

Delete a project secret

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `-p, --project <project>` | Project slug or ID | - | No |
| `-f, --force` | Skip confirmation | - | No |
| `-y, --yes` | Skip confirmation (alias for --force) | - | No |

### `projects list` (alias: `ls`)

List all services

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--json` | Output in JSON format | - | No |
| `--page <n>` | Page number | - | No |
| `--per-page <n>` | Items per page | - | No |
| `--group <id>` | Only services in this project group (its numeric ID) | - | No |
| `--ungrouped` | Only services in no project group | - | No |

### `projects create` (alias: `new`)

Create a new service (git-based or manual deployment); add it to a project with `project-groups add`

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `-n, --name <name>` | Service name | - | No |
| `-d, --description <description>` | Service description | - | No |
| `--repo <repository>` | Repository in owner/name format (nested groups supported: group/subgroup/name) | - | No |
| `--branch <branch>` | Git branch | - | No |
| `--directory <directory>` | Root directory (relative to repo) | - | No |
| `--preset <preset>` | Build preset slug, as listed by `temps presets list` (e.g., nextjs, vite, nixpacks-node, dockerfile) | - | No |
| `--connection <id>` | Git connection ID | - | No |
| `--manual` | Create a manual (non-git) service - deploy via Docker image or static files | - | No |
| `--source-type <type>` | Manual deployment method: manual (flexible), docker_image, or static_files | - | No |
| `--image <image>` | Docker image for the first deployment (manual mode) | - | No |
| `--port <port>` | Application/container port (manual mode, default: 3000) | - | No |
| `--external` | The app runs elsewhere (Vercel, Netlify, a VPS): Temps only receives its telemetry and never deploys it (needs --name with --yes) | - | No |
| `--delivery-provider <provider>` | Delivery provider for the new service: none, cloudflare or bunny (default: instance setting; see `projects cloudflare-capability`) | - | No |
| `-y, --yes` | Skip optional prompts (services, env vars, set-default) | - | No |
| `--cloudflare-enabled` | Serve through Cloudflare (overrides the instance default) | - | No |
| `--no-cloudflare-enabled` | Set cloudflare_enabled to false | - | No |
| `--custom-domain <value>` | Custom domain to attach to the production environment | - | No |
| `--expected-slug <value>` | Fail unless the project gets exactly this URL slug | - | No |
| `--git-url <value>` | Clone URL of a public repository (default: `https://github.com/<owner>/<name>.git`; needs --is-public-repo) | - | No |
| `--is-on-demand` | Start containers on the first request and stop them when idle | - | No |
| `--no-is-on-demand` | Set is_on_demand to false | - | No |
| `--is-public-repo` | The repository is public (cloned without a git connection) | - | No |
| `--no-is-public-repo` | Set is_public_repo to false | - | No |
| `--is-web-app` | The app serves HTTP (false for a worker with no port) | - | No |
| `--no-is-web-app` | Set is_web_app to false | - | No |
| `--managed-services <json>` | Managed services to create with the project and link to it; on a failure what was created is removed, and an error names anything that could not be, e.g. [{"name":"shop-db","service_type":"postgres","env_aliases":{"DATABASE_URL":"POSTGRES_URL"}}] (JSON) | - | No |
| `--performance-metrics-enabled` | Collect web performance metrics | - | No |
| `--no-performance-metrics-enabled` | Set performance_metrics_enabled to false | - | No |
| `--storage-service-env-aliases <json>` | Variable aliases per linked storage service, keyed by service id: app name to injected name, e.g. {"12":{"DATABASE_URL":"POSTGRES_URL"}} (JSON) | - | No |
| `--use-default-wildcard` | Give environments a hostname under the instance's wildcard domain | - | No |
| `--no-use-default-wildcard` | Set use_default_wildcard to false | - | No |

### `projects cloudflare-capability` (alias: `delivery-capability`)

Show whether Cloudflare/Bunny delivery is ready and which one new services get by default

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--json` | Output in JSON format | - | No |

### `projects show` (alias: `get`)

Show service details, including the project (group) it belongs to

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `-p, --project <project>` | Service slug or ID | - | No |
| `--json` | Output in JSON format | - | No |

### `projects group`

Show which project (group of services) a service belongs to

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `-p, --project <project>` | Service slug or ID | - | No |
| `--json` | Output in JSON format | - | No |

### `projects update` (alias: `edit`)

Update service name and description

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `-p, --project <project>` | Project slug or ID | - | No |
| `-n, --name <name>` | New project name | - | No |
| `-d, --description <description>` | New project description | - | No |
| `--json` | Output in JSON format | - | No |
| `-y, --yes` | Skip prompts, use provided values (for automation) | - | No |
| `--build-command <value>` | Build command (overrides the preset) | - | No |
| `--install-command <value>` | Install command (overrides the preset) | - | No |
| `--output-dir <value>` | Build output directory (static sites) | - | No |
| `--cloudflare-enabled` | Serve through Cloudflare | - | No |
| `--no-cloudflare-enabled` | Set cloudflare_enabled to false | - | No |
| `--custom-domain <value>` | Custom domain of the production environment | - | No |
| `--expected-slug <value>` | Fail unless the project keeps exactly this URL slug | - | No |
| `--is-on-demand` | Start containers on the first request and stop them when idle | - | No |
| `--no-is-on-demand` | Set is_on_demand to false | - | No |
| `--is-public-repo` | The repository is public (cloned without a git connection) | - | No |
| `--no-is-public-repo` | Set is_public_repo to false | - | No |
| `--is-web-app` | The app serves HTTP (false for a worker with no port) | - | No |
| `--no-is-web-app` | Set is_web_app to false | - | No |
| `--performance-metrics-enabled` | Collect web performance metrics | - | No |
| `--no-performance-metrics-enabled` | Set performance_metrics_enabled to false | - | No |
| `--preset-config <json>` | Preset-specific build settings as JSON, e.g. {"buildCommand":"bun run build"} (JSON) | - | No |
| `--use-default-wildcard` | Give environments a hostname under the instance's wildcard domain | - | No |
| `--no-use-default-wildcard` | Set use_default_wildcard to false | - | No |

### `projects settings`

Update service settings (name, slug, attack mode, preview environments, vulnerability scanning, image retention)

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `-p, --project <project>` | Project slug or ID | - | No |
| `--name <name>` | Project display name (does not change the URL) | - | No |
| `--slug <slug>` | Project URL slug | - | No |
| `--attack-mode` | Enable attack mode (CAPTCHA protection) | - | No |
| `--no-attack-mode` | Disable attack mode | - | No |
| `--preview-envs` | Enable preview environments | - | No |
| `--no-preview-envs` | Disable preview environments | - | No |
| `--vulnerability-scanning` | Enable Trivy vulnerability scanning of deployed Docker images (post-deploy + daily) | - | No |
| `--no-vulnerability-scanning` | Disable vulnerability scanning | - | No |
| `--image-retention-hours <hours>` | Hours to keep built images before nightly cleanup removes them (1-8760). Images are needed to roll back, so this is the project rollback window | - | No |
| `--reset-image-retention` | Clear the per-project image retention override and use the system default | - | No |
| `--json` | Output in JSON format | - | No |
| `-y, --yes` | Skip prompts (for automation) | - | No |
| `--ai-alert-summaries-enabled` | Summarize metric alert notifications with AI | - | No |
| `--no-ai-alert-summaries-enabled` | Set ai_alert_summaries_enabled to false | - | No |
| `--ai-api-traffic-summary-enabled` | Summarize API traffic analytics with AI | - | No |
| `--no-ai-api-traffic-summary-enabled` | Set ai_api_traffic_summary_enabled to false | - | No |
| `--cross-project-trace-sharing` | Show this project's spans in other projects' traces | - | No |
| `--no-cross-project-trace-sharing` | Set cross_project_trace_sharing to false | - | No |
| `--error-source-context-enabled` | Show source code in error stack traces (uploads source files) | - | No |
| `--no-error-source-context-enabled` | Set error_source_context_enabled to false | - | No |
| `--error-source-root <value>` | Source root for error source context, relative to the checkout | - | No |
| `--log-ingest-lines-per-sec <n>` | Log ingestion budget for the project's containers, lines per second (0 lifts it) | - | No |
| `--log-ingest-kib-per-sec <n>` | Log ingestion budget in KiB per second (0 lifts it) | - | No |
| `--preview-envs-on-demand` | New preview environments start on demand and stop when idle | - | No |
| `--no-preview-envs-on-demand` | Set preview_envs_on_demand to false | - | No |
| `--preview-envs-idle-timeout-seconds <n>` | Idle seconds (60-86400) before an on-demand preview stops | - | No |
| `--preview-envs-wake-timeout-seconds <n>` | Seconds (5-120) to wait for an on-demand preview to wake | - | No |
| `--serves-own-temps-api` | Send /api/_temps* and /api/otel* on the project's domains to the app instead of Temps | - | No |
| `--no-serves-own-temps-api` | Set serves_own_temps_api to false | - | No |
| `--shield-mode <value>` | How Shield acts on its verdicts (one of: off, log, selective, attack) | - | No |

### `projects git`

Update git repository settings

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `-p, --project <project>` | Project slug or ID | - | No |
| `--owner <owner>` | Repository owner | - | No |
| `--repo <repo>` | Repository name | - | No |
| `--branch <branch>` | Main branch | - | No |
| `--directory <directory>` | App directory path | - | No |
| `--preset <preset>` | Build preset slug, as listed by `temps presets list` (e.g., nextjs, vite, nixpacks-node, dockerfile) | - | No |
| `--connection <id>` | Git connection ID (links the project to an actual clone-access connection; omit to leave the existing connection unchanged) | - | No |
| `--json` | Output in JSON format | - | No |
| `-y, --yes` | Skip prompts, use provided/existing values (for automation) | - | No |
| `--is-public-repo` | The repository is public: clone it without a git connection | - | No |
| `--no-is-public-repo` | Set is_public_repo to false | - | No |
| `--git-url <value>` | Clone URL of a public repository | - | No |
| `--preset-config <json>` | Preset-specific build settings as JSON, e.g. {"buildCommand":"bun run build"} (JSON) | - | No |
| `--pull-only-root-directory` | Clone only --directory instead of the whole repository | - | No |
| `--no-pull-only-root-directory` | Set pull_only_root_directory to false | - | No |

### `projects source`

Show or change how a service is deployed (primary source, and whether it also accepts `drop` uploads)

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `-p, --project <project>` | Project slug or ID | - | No |
| `--type <type>` | Set the primary source: docker_image, static_files, uploaded_source or manual (use `projects git` to switch to git) | - | No |
| `--allow-alternate` | Also accept an uploaded source archive from `drop`, keeping the current source as default | - | No |
| `--no-allow-alternate` | Only deploy from the configured source | - | No |
| `--json` | Output in JSON format | - | No |

### `projects hosting [hosting]`

Show or set whether Temps runs the app (hosted) or it runs elsewhere (external, labelled External and never deployed)

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `-p, --project <project>` | Project slug or ID | - | No |
| `--json` | Output in JSON format | - | No |

### `projects container-security`

Show or change what the project's deployment containers may do: the Linux capabilities they get back (only NET_BIND_SERVICE can be allowed; microVMs are not affected), a read-only root filesystem, and whether an image that runs as root is refused (Compose services are not affected)

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `-p, --project <project>` | Project slug or ID | - | No |
| `--allow <capabilities...>` | Allow these capabilities, e.g. NET_BIND_SERVICE (asks for confirmation) | - | No |
| `--remove <capabilities...>` | Stop allowing these capabilities | - | No |
| `--read-only-root` | Make the root filesystem read-only, except /tmp and volumes (a deployment that runs in a microVM is refused while this is on) | - | No |
| `--no-read-only-root` | Make the root filesystem writable again | - | No |
| `--writable-path <paths...>` | Read-only root filesystem with these folders writable too, e.g. /run (replaces the saved ones) | - | No |
| `--refuse-root-images` | Fail a deployment whose image runs as root, or whose user cannot be told | - | No |
| `--no-refuse-root-images` | Deploy images that run as root again, with a warning | - | No |
| `--json` | Output in JSON format | - | No |
| `-y, --yes` | Skip the confirmation (for automation) | - | No |

### `projects identical-builds`

Show or change what the project's builds do when an identical build (same repository, commit, build path and build-time values) is already running: build in parallel, queue, or build once and share the image

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `-p, --project <project>` | Project slug or ID | - | No |
| `--mode <mode>` | parallel (default), queue or share | - | No |
| `--scope <scope>` | Which builds wait for each other: source (same repository and path, the default) or fingerprint (only identical builds) | - | No |
| `--json` | Output in JSON format | - | No |

### `projects config`

Update deployment configuration (resources, replicas)

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `-p, --project <project>` | Project slug or ID | - | No |
| `--replicas <n>` | Number of container replicas | - | No |
| `--cpu-limit <limit>` | CPU limit in cores (e.g., 0.5, 1, 2) | - | No |
| `--memory-limit <limit>` | Memory limit in MB | - | No |
| `--auto-deploy` | Enable automatic deployments | - | No |
| `--no-auto-deploy` | Disable automatic deployments | - | No |
| `--request-timeout <seconds>` | Default timeout for regular HTTP requests, in seconds | - | No |
| `--sse-idle-timeout <seconds>` | Default idle timeout for SSE streams, in seconds | - | No |
| `--websocket-idle-timeout <seconds>` | Default idle timeout for WebSocket connections, in seconds | - | No |
| `--json` | Output in JSON format | - | No |
| `-y, --yes` | Skip prompts (for automation) | - | No |
| `--build-location <value>` | Where a source deployment's image is built (one of: control_plane, node, ci) | - | No |
| `--cross-architecture-builds` | Build one image per architecture the eligible nodes run | - | No |
| `--no-cross-architecture-builds` | Set crossArchitectureBuilds to false | - | No |
| `--cpu-request <n>` | CPU reserved per container, in microcores | - | No |
| `--memory-request <n>` | Memory reserved per container, in MB | - | No |
| `--exposed-port <n>` | Port the container listens on | - | No |
| `--health <json>` | Health check settings as JSON, e.g. {"path":"/healthz"} (JSON) | - | No |
| `--health-check-timeout-seconds <n>` | Seconds (30-3600) a new deployment's containers get to become ready | - | No |
| `--stop-timeout-seconds <n>` | Seconds (1-3600) the previous deployment gets to finish in-flight requests | - | No |
| `--load-balancing <json>` | Load balancing settings as JSON (JSON) | - | No |
| `--max-concurrent-connections <n>` | Default cap on concurrent requests to an environment's upstream (0 = unlimited) | - | No |
| `--performance-metrics-enabled` | Collect web performance metrics | - | No |
| `--no-performance-metrics-enabled` | Set performanceMetricsEnabled to false | - | No |
| `--session-recording-enabled` | Record visitor sessions | - | No |
| `--no-session-recording-enabled` | Set sessionRecordingEnabled to false | - | No |

### `projects delete` (alias: `rm`)

Delete a service

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `-p, --project <project>` | Project slug or ID | - | No |
| `-f, --force` | Skip confirmation | - | No |
| `-y, --yes` | Skip confirmation (alias for --force) | - | No |

## `drop <path>`

Detect and deploy a local source directory or ZIP without Git (a directory honours .gitignore and .tempsignore; a ZIP is uploaded as it is)

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--name <name>` | Name for the new project (slugified automatically) | - | No |
| `--project <project>` | Deploy into an existing project (slug or ID) instead of creating one | - | No |
| `--environment <env>` | Target environment (requires --project, default: production) | - | No |
| `--preset <preset>` | Select a detected preset | - | No |
| `--directory <directory>` | Select a detected project root | - | No |
| `--no-wait` | Do not wait for deployment to complete | - | No |
| `--timeout <seconds>` | Deployment timeout | `600` | No |

## `deploy [project]`

Deploy a project from git

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `-p, --project <project>` | Project slug or ID | - | No |
| `-e, --environment <env>` | Target environment name | - | No |
| `--environment-id <id>` | Target environment ID | - | No |
| `-b, --branch <branch>` | Git branch to deploy | - | No |
| `-c, --commit <sha>` | Specific commit SHA to deploy | - | No |
| `--no-wait` | Do not wait for deployment to complete | - | No |
| `-y, --yes` | Skip confirmation prompts (for automation) | - | No |

## `deploy:static` (alias: `deploy-static`)

Deploy static files (tar.gz, zip, or directory)

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--path <path>` | Path to static files archive or directory | - | Yes |
| `-p, --project <project>` | Project slug or ID | - | No |
| `-e, --environment <env>` | Target environment name | `production` | No |
| `--environment-id <id>` | Target environment ID | - | No |
| `--no-wait` | Do not wait for deployment to complete | - | No |
| `-y, --yes` | Skip confirmation prompts (for automation) | - | No |
| `--metadata <json>` | Additional metadata (JSON format) | - | No |
| `--health-check-path <path>` | HTTP health-check path (must start with "/", e.g. /api/healthz). Overrides .temps.yaml; also updates the uptime monitor. | - | No |
| `--timeout <seconds>` | Timeout in seconds for --wait | `300` | No |

## `deploy:image` (alias: `deploy-image`)

Deploy a pre-built Docker image

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--image <image>` | Docker image reference (e.g., ghcr.io/org/app:v1.0) | - | No |
| `--external-image-id <id>` | Deploy an image already registered with Temps instead of --image | - | No |
| `--claim-local` | --image is on the platform host's Docker daemon, not in a registry: claim it | - | No |
| `-p, --project <project>` | Project slug or ID | - | No |
| `-e, --environment <env>` | Target environment name | `production` | No |
| `--environment-id <id>` | Target environment ID | - | No |
| `--no-wait` | Do not wait for deployment to complete | - | No |
| `-y, --yes` | Skip confirmation prompts (for automation) | - | No |
| `--metadata <json>` | Additional metadata (JSON format) | - | No |
| `--health-check-path <path>` | HTTP health-check path (must start with "/", e.g. /api/healthz). Overrides .temps.yaml; also updates the uptime monitor. | - | No |
| `--timeout <seconds>` | Timeout in seconds for --wait | `300` | No |

## `deploy:local-image` (alias: `deploy-local-image`)

Build and deploy a local Docker image (or deploy existing image with --image)

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--image <image>` | Use existing local image instead of building (skips build) | - | No |
| `-f, --dockerfile <path>` | Path to Dockerfile | `Dockerfile` | No |
| `-c, --context <path>` | Build context directory | `.` | No |
| `--build-arg <arg...>` | Build arguments (can be specified multiple times) | - | No |
| `--build-command <cmd>` | With no Dockerfile: the build command in the one generated from the project's preset | - | No |
| `--install-command <cmd>` | With no Dockerfile: the install command in the generated one | - | No |
| `--output-dir <dir>` | With no Dockerfile: the static output directory in the generated one | - | No |
| `--no-build` | Skip building, requires --image | - | No |
| `-p, --project <project>` | Project slug or ID | - | No |
| `-e, --environment <env>` | Target environment name | `production` | No |
| `--environment-id <id>` | Target environment ID | - | No |
| `-t, --tag <tag>` | Tag for the built/uploaded image | - | No |
| `--no-wait` | Do not wait for deployment to complete | - | No |
| `-y, --yes` | Skip confirmation prompts (for automation) | - | No |
| `--metadata <json>` | Additional metadata (JSON format) | - | No |
| `--health-check-path <path>` | HTTP health-check path (must start with "/", e.g. /api/healthz). Overrides .temps.yaml; also updates the uptime monitor. | - | No |
| `--timeout <seconds>` | Timeout in seconds for --wait | `600` | No |

## `deployments` (alias: `deploys`)

Manage deployments

**Subcommands:**

- `list` (`ls`) - List deployments
- `status` - Show deployment status
- `rollback` - Rollback to previous deployment
- `cancel` - Cancel a running deployment
- `pause` - Pause a deployment
- `resume` - Resume a paused deployment
- `teardown` - Teardown a deployment and remove all resources
- `logs` - Show deployment build logs
- `container-logs` - Show live container logs, including retained failed deployments
- `failure-report` - Preview or send a redacted deploy-failure trace

### `deployments list` (alias: `ls`)

List deployments

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `-p, --project <project>` | Project slug or ID | - | No |
| `-e, --environment <env>` | Filter by environment name (client-side) | - | No |
| `--environment-id <id>` | Filter by environment ID (server-side) | - | No |
| `-n, --limit <number>` | Limit results | `10` | No |
| `--page <n>` | Page number | - | No |
| `--per-page <n>` | Items per page | - | No |
| `--json` | Output in JSON format | - | No |

### `deployments status`

Show deployment status

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `-p, --project <project>` | Project slug or ID (defaults to the linked project) | - | No |
| `-d, --deployment-id <id>` | Deployment ID | - | Yes |
| `--json` | Output in JSON format | - | No |

### `deployments rollback`

Rollback to previous deployment

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `-p, --project <project>` | Project slug or ID (defaults to the linked project) | - | No |
| `-e, --environment <env>` | Target environment | `production` | No |
| `--to <deployment>` | Rollback to specific deployment ID | - | No |
| `-y, --yes` | Skip confirmation | - | No |

### `deployments cancel`

Cancel a running deployment

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `-p, --project-id <id>` | Project ID | - | Yes |
| `-d, --deployment-id <id>` | Deployment ID | - | Yes |
| `-f, --force` | Skip confirmation | - | No |

### `deployments pause`

Pause a deployment

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `-p, --project-id <id>` | Project ID | - | Yes |
| `-d, --deployment-id <id>` | Deployment ID | - | Yes |

### `deployments resume`

Resume a paused deployment

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `-p, --project-id <id>` | Project ID | - | Yes |
| `-d, --deployment-id <id>` | Deployment ID | - | Yes |

### `deployments teardown`

Teardown a deployment and remove all resources

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `-p, --project-id <id>` | Project ID | - | Yes |
| `-d, --deployment-id <id>` | Deployment ID | - | Yes |
| `-f, --force` | Skip confirmation | - | No |

### `deployments logs`

Show deployment build logs

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `-p, --project <project>` | Project slug or ID | - | No |
| `-e, --environment <env>` | Environment | `production` | No |
| `-f, --follow` | Follow log output | - | No |
| `-n, --lines <number>` | Number of lines to show | `100` | No |
| `-d, --deployment <id>` | Specific deployment ID | - | No |

### `deployments container-logs`

Show live container logs, including retained failed deployments

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `-p, --project <project>` | Project slug or ID | - | No |
| `-e, --environment <env>` | Environment | `production` | No |
| `-d, --deployment <id>` | Deployment ID | - | Yes |
| `-c, --container <id>` | Container ID or name (partial match supported) | - | No |
| `-n, --tail <lines>` | Number of lines to tail | `1000` | No |
| `-t, --timestamps` | Show timestamps | - | No |
| `-f, --follow` | Follow log output | - | No |

### `deployments failure-report`

Preview or send a redacted deploy-failure trace

**Subcommands:**

- `preview` - Preview the redacted, editable failure-report text for a failed job
- `send` - Send a failure report to the Temps team. Reads report text from --text-file, or stdin if piped, or defaults to the redacted preview.

#### `deployments failure-report preview`

Preview the redacted, editable failure-report text for a failed job

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `-p, --project-id <id>` | Project ID | - | Yes |
| `-d, --deployment-id <id>` | Deployment ID | - | Yes |
| `-j, --job-id <id>` | Failed job ID (see "deployments logs") | - | Yes |

#### `deployments failure-report send`

Send a failure report to the Temps team. Reads report text from --text-file, or stdin if piped, or defaults to the redacted preview.

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `-p, --project-id <id>` | Project ID | - | Yes |
| `-d, --deployment-id <id>` | Deployment ID | - | Yes |
| `-j, --job-id <id>` | Failed job ID (see "deployments logs") | - | Yes |
| `--text-file <path>` | Read the (already-reviewed) report text from a file | - | No |

## `domains` (alias: `domain`)

Manage custom domains

**Subcommands:**

- `list` (`ls`) - List domains
- `add` - Add a custom domain
- `verify` - Verify domain and provision SSL certificate
- `remove` (`rm`) - Remove a domain
- `ssl` - Manage SSL certificate
- `status` - Check domain status
- `renewal-attempts` - Show the certificate renewal-attempt history for a domain
- `orders` (`order`) - Manage ACME orders for SSL certificate provisioning
- `dns-challenge` - Setup DNS challenge records automatically using a DNS provider
- `http-debug` - Debug HTTP-01 challenge for a domain
- `address-record` - Show, or create with --create, the A record an HTTP-01 challenge needs, through the DNS provider that manages the zone

### `domains list` (alias: `ls`)

List domains

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--json` | Output in JSON format | - | No |
| `--search <value>` | Only domains whose name contains this | - | No |
| `--sort-by <value>` | Sort column (default created_at) (one of: created_at, domain, status, expiration) | - | No |
| `--sort-order <value>` | Sort direction (one of: asc, desc) | - | No |

### `domains add`

Add a custom domain

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `-d, --domain <domain>` | Domain name | - | Yes |
| `-c, --challenge <type>` | Challenge type (http-01 or dns-01) | `http-01` | No |
| `--manual-dns` | With dns-01, print the TXT record to add by hand even when a DNS provider in Temps manages the zone | - | No |
| `-y, --yes` | Skip confirmation prompts | - | No |

### `domains verify`

Verify domain and provision SSL certificate

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `-d, --domain <domain>` | Domain name | - | Yes |

### `domains remove` (alias: `rm`)

Remove a domain

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `-d, --domain <domain>` | Domain name | - | No |
| `--id <id>` | Domain ID: removes that domain only, including a duplicate of another domain with the same name | - | No |
| `-f, --force` | Skip confirmation | - | No |
| `-y, --yes` | Skip confirmation prompts (alias for --force) | - | No |

### `domains ssl`

Manage SSL certificate

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `-d, --domain <domain>` | Domain name | - | Yes |
| `--renew` | Force certificate renewal | - | No |

### `domains status`

Check domain status

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `-d, --domain <domain>` | Domain name | - | Yes |

### `domains renewal-attempts`

Show the certificate renewal-attempt history for a domain

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `-d, --domain <domain>` | Domain name | - | Yes |
| `--page <page>` | Page number (1-indexed) | `1` | No |
| `--page-size <pageSize>` | Items per page (max 100) | `20` | No |
| `--json` | Output in JSON format | - | No |

### `domains orders` (alias: `order`)

Manage ACME orders for SSL certificate provisioning

**Subcommands:**

- `list` (`ls`) - List all ACME orders
- `show` - Show ACME order for a domain
- `create` - Create or recreate an ACME order for a domain
- `finalize` - Finalize an ACME order (complete challenge validation)
- `cancel` - Cancel an ACME order for a domain

#### `domains orders list` (alias: `ls`)

List all ACME orders

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--json` | Output in JSON format | - | No |
| `--sort-by <value>` | Sort column (default created_at) | - | No |
| `--sort-order <value>` | Sort direction (one of: asc, desc) | - | No |

#### `domains orders show`

Show ACME order for a domain

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--domain-id <id>` | Domain ID | - | Yes |
| `--json` | Output in JSON format | - | No |

#### `domains orders create`

Create or recreate an ACME order for a domain

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--domain-id <id>` | Domain ID | - | Yes |

#### `domains orders finalize`

Finalize an ACME order (complete challenge validation)

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--domain-id <id>` | Domain ID | - | Yes |

#### `domains orders cancel`

Cancel an ACME order for a domain

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--domain-id <id>` | Domain ID | - | Yes |
| `-f, --force` | Skip confirmation | - | No |
| `-y, --yes` | Skip confirmation prompts (alias for --force) | - | No |

### `domains dns-challenge`

Setup DNS challenge records automatically using a DNS provider

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--domain-id <id>` | Domain ID | - | Yes |
| `--provider-id <id>` | DNS provider ID | - | Yes |

### `domains http-debug`

Debug HTTP-01 challenge for a domain

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `-d, --domain <domain>` | Domain name | - | Yes |
| `--json` | Output in JSON format | - | No |

### `domains address-record`

Show, or create with --create, the A record an HTTP-01 challenge needs, through the DNS provider that manages the zone

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `-d, --domain <domain>` | Domain name | - | Yes |
| `--create` | Create the record (never overwrites a record Temps does not own) | - | No |
| `--proxied` | Proxy the record through the provider (default: DNS only, which HTTP-01 needs) | - | No |
| `--json` | Output in JSON format | - | No |

## `environments` (alias: `envs`, `env`)

Manage environments and environment variables

**Subcommands:**

- `list` (`ls`) - List environments for a project
- `create` - Create a new environment
- `delete` (`rm`) - Delete an environment
- `vars` - Manage environment variables
- `resources` - View or set CPU/memory resources for an environment
- `timeouts` - View or set upstream request/idle timeouts for an environment
- `force-https` - View or set the HTTP to HTTPS redirect override for an environment
- `container-exec` - View, allow or refuse running commands and terminals in an environment's containers
- `scale` - View or set the number of replicas for an environment
- `placement` - Where the scheduler would run an environment's replicas, and why
- `isolation` - How an environment's replicas are isolated: a container (process) or a Firecracker microVM (micro_vm). Honoured only for environments whose deployments run on the workload plane
- `volumes` - Persistent volumes mounted into an environment's replicas; a replica that mounts one is pinned to its node
- `ingress` - Whether visitors must sign in to Temps to open an environment
- `recording` - Show or set whether the environment's deployments record their outbound connections (destination, outcome, bytes; never headers or bodies). Takes effect on the next deployment
- `outbound` - List the outbound connections a recording environment's deployments made, newest first
- `image-source` - The image an environment follows in a registry and redeploys when it changes
- `credential-delivery` - Show or set how the environment's containers receive credentials: `env` (environment variables) or `file` (only files under /run/secrets, with NAME_FILE holding the path). Takes effect on the next deployment
- `crons` - Manage cron jobs

### `environments list` (alias: `ls`)

List environments for a project

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `-p, --project <project>` | Project slug or ID | - | No |
| `--json` | Output in JSON format | - | No |

### `environments create`

Create a new environment

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `-p, --project <project>` | Project slug or ID | - | No |
| `-n, --name <name>` | Environment name | - | No |
| `-b, --branch <branch>` | Git branch | - | No |
| `--preview` | Set as preview environment | - | No |

### `environments delete <environment>` (alias: `rm`)

Delete an environment

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `-p, --project <project>` | Project slug or ID | - | No |
| `-f, --force` | Skip confirmation | - | No |

### `environments vars`

Manage environment variables

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `-p, --project <project>` | Project slug or ID | - | No |

**Subcommands:**

- `list` (`ls`) - List environment variables
- `get` - Get a specific environment variable
- `set` - Set an environment variable. For a secret, read the value from a file or stdin (--value-file, --value-stdin) so it stays out of shell history and `ps`; the CLI never prints it
- `delete` (`rm`, `unset`) - Delete an environment variable
- `import` - Import environment variables from a .env file
- `export` - Export environment variables to .env format

#### `environments vars list` (alias: `ls`)

List environment variables

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `-e, --environment <name>` | Filter by environment name | - | No |
| `--show-values` | Show actual values (hidden by default) | - | No |
| `--json` | Output in JSON format | - | No |

#### `environments vars get <key>`

Get a specific environment variable

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `-e, --environment <name>` | Specify environment (if variable exists in multiple) | - | No |

#### `environments vars set <key> [value]`

Set an environment variable. For a secret, read the value from a file or stdin (--value-file, --value-stdin) so it stays out of shell history and `ps`; the CLI never prints it

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `-e, --environments <names>` | Comma-separated environment names (interactive if not provided) | - | No |
| `--preview` | Also include in current and future preview environments | - | No |
| `--no-preview` | Exclude from preview environments | - | No |
| `--update` | Update existing variable instead of creating new | - | No |
| `--secret` | Store as a secret: the value is masked in the UI and never returned by the API. One-way — to make a secret readable again you must delete the variable and create it anew | - | No |
| `--generate-secret [bytes\|laravel]` | Have the server generate a random secret of this many bytes (16 to 64, 32 by default, hex), stored as a secret and never shown; for a new variable, instead of a value. `laravel`, the default for APP_KEY, makes a Laravel application key (base64:, 32 bytes) | - | No |
| `--value-file <path>` | Read the value from a file, byte-for-byte (- reads stdin). Keeps it out of shell history | - | No |
| `--value-stdin` | Read the value from stdin, e.g. piped from a secret manager | - | No |
| `--trim-trailing-newline` | Drop exactly one trailing newline (\n or \r\n) from a value read from a file or stdin (kept byte-for-byte by default) | - | No |

#### `environments vars delete <key>` (alias: `rm`, `unset`)

Delete an environment variable

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `-e, --environment <name>` | Delete only from specific environment | - | No |
| `-f, --force` | Skip confirmation | - | No |

#### `environments vars import [file]`

Import environment variables from a .env file

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `-e, --environments <names>` | Comma-separated environment names | - | No |
| `--overwrite` | Overwrite existing variables | - | No |

#### `environments vars export`

Export environment variables to .env format

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `-e, --environment <name>` | Export from specific environment | - | No |
| `-o, --output <file>` | Write to file instead of stdout | - | No |

### `environments resources <environment>`

View or set CPU/memory resources for an environment

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `-p, --project <project>` | Project slug or ID | - | No |
| `--cpu <millicores>` | CPU limit in millicores (1000 = 1 core, e.g., 500 = 0.5 CPU) | - | No |
| `--memory <mb>` | Memory limit in MB (e.g., 512) | - | No |
| `--cpu-request <millicores>` | CPU request in millicores (recorded; not currently enforced) | - | No |
| `--memory-request <mb>` | Memory request in MB (recorded; not currently enforced) | - | No |
| `--json` | Output in JSON format | - | No |

### `environments timeouts <environment>`

View or set upstream request/idle timeouts for an environment

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `-p, --project <project>` | Project slug or ID | - | No |
| `--request <seconds>` | Timeout for regular (non-streaming) HTTP requests, in seconds | - | No |
| `--sse-idle <seconds>` | Idle timeout for Server-Sent Events streams, in seconds | - | No |
| `--websocket-idle <seconds>` | Idle timeout for WebSocket connections, in seconds | - | No |
| `--inherit` | Clear all three overrides (inherit the project/global defaults) | - | No |
| `--json` | Output in JSON format | - | No |

### `environments force-https <environment>`

View or set the HTTP to HTTPS redirect override for an environment

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `-p, --project <project>` | Project slug or ID | - | No |
| `--enable` | Always redirect plain HTTP to HTTPS, even without a local certificate | - | No |
| `--disable` | Never redirect: keep serving this environment over plain HTTP | - | No |
| `--inherit` | Clear the override and follow the proxy default | - | No |
| `--json` | Output in JSON format | - | No |

### `environments container-exec <environment>`

View, allow or refuse running commands and terminals in an environment's containers

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `-p, --project <project>` | Project slug or ID | - | No |
| `--enable` | Allow the container exec and terminal API (needs environments:write and containers:exec) | - | No |
| `--disable` | Refuse exec and terminal sessions in this environment, the default (needs environments:write and containers:exec) | - | No |
| `--json` | Output in JSON format | - | No |

### `environments scale`

View or set the number of replicas for an environment

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `-p, --project <project>` | Project slug or ID | - | No |
| `-e, --environment <env>` | Environment name or slug | `production` | No |
| `-r, --replicas <count>` | Number of replicas to set | - | No |
| `--load-balancing <json>` | Replica routing policy as JSON; null restores project inheritance | - | No |
| `--json` | Output in JSON format | - | No |

### `environments placement`

Where the scheduler would run an environment's replicas, and why

**Subcommands:**

- `explain` - Show the nodes each replica would run on now, the eligible nodes ranked, and the ones excluded with the reason
- `recommend` - Recommend target nodes from where the environment actually ran (recommended, never applied)

#### `environments placement explain <environment>`

Show the nodes each replica would run on now, the eligible nodes ranked, and the ones excluded with the reason

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `-p, --project <project>` | Project slug or ID | - | No |
| `--json` | Output in JSON format | - | No |

#### `environments placement recommend <environment>`

Recommend target nodes from where the environment actually ran (recommended, never applied)

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `-p, --project <project>` | Project slug or ID | - | No |
| `--window-days <days>` | How many days of history to consider (1-90, default 7) | - | No |
| `--json` | Output in JSON format | - | No |

### `environments isolation`

How an environment's replicas are isolated: a container (process) or a Firecracker microVM (micro_vm). Honoured only for environments whose deployments run on the workload plane

**Subcommands:**

- `show` - Show the isolation and whether it takes effect
- `set` - Set the isolation: process or micro_vm (a microVM replica only runs on a node that provides one)

#### `environments isolation show <environment>`

Show the isolation and whether it takes effect

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `-p, --project <project>` | Project slug or ID | - | No |
| `--json` | Output in JSON format | - | No |

#### `environments isolation set <environment> <isolation>`

Set the isolation: process or micro_vm (a microVM replica only runs on a node that provides one)

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `-p, --project <project>` | Project slug or ID | - | No |
| `--json` | Output in JSON format | - | No |

### `environments volumes`

Persistent volumes mounted into an environment's replicas; a replica that mounts one is pinned to its node

**Subcommands:**

- `list` (`ls`) - List the environment's volumes, newest first
- `create` - Create a volume (attach it to mount it)
- `status` - Show whether the next deploy mounts the attached volumes, and what to fix if not
- `attach` - Mount a volume (id or name) into every replica at --mount-path
- `detach` - Stop mounting a volume (id or name); its data is kept
- `rm` (`delete`) - Delete a volume (id or name), and its data unless it was created with --retain

#### `environments volumes list <environment>` (alias: `ls`)

List the environment's volumes, newest first

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `-p, --project <project>` | Project slug or ID | - | No |
| `--page <page>` | Page number (default 1) | - | No |
| `--page-size <size>` | Results per page (default 20, max 100) | - | No |
| `--json` | Output in JSON format | - | No |

#### `environments volumes create <environment>`

Create a volume (attach it to mount it)

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `-p, --project <project>` | Project slug or ID | - | No |
| `-n, --name <name>` | Volume name: 2-64 characters of a-z, 0-9, "_", "." or "-" | - | Yes |
| `--size-mb <mb>` | Size in MB, when the backend supports a size | - | No |
| `--retain` | Keep the data when the volume is deleted | - | No |
| `--json` | Output in JSON format | - | No |

#### `environments volumes status <environment>`

Show whether the next deploy mounts the attached volumes, and what to fix if not

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `-p, --project <project>` | Project slug or ID | - | No |
| `--json` | Output in JSON format | - | No |

#### `environments volumes attach <environment> <volume>`

Mount a volume (id or name) into every replica at --mount-path

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `-p, --project <project>` | Project slug or ID | - | No |
| `--mount-path <path>` | Absolute path inside each replica | - | Yes |
| `--read-only` | Mount it read-only | - | No |
| `--json` | Output in JSON format | - | No |

#### `environments volumes detach <environment> <volume>`

Stop mounting a volume (id or name); its data is kept

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `-p, --project <project>` | Project slug or ID | - | No |
| `--json` | Output in JSON format | - | No |

#### `environments volumes rm <environment> <volume>` (alias: `delete`)

Delete a volume (id or name), and its data unless it was created with --retain

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `-p, --project <project>` | Project slug or ID | - | No |
| `-f, --force` | Skip confirmation | - | No |
| `-y, --yes` | Skip confirmation (alias for --force) | - | No |
| `--json` | Output in JSON format | - | No |

### `environments ingress`

Whether visitors must sign in to Temps to open an environment

**Subcommands:**

- `show` - Show the login requirement and whether the proxy enforces it now
- `set` - Require visitors to sign in to Temps, or stop requiring it

#### `environments ingress show <environment>`

Show the login requirement and whether the proxy enforces it now

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `-p, --project <project>` | Project slug or ID | - | No |
| `--json` | Output in JSON format | - | No |

#### `environments ingress set <environment>`

Require visitors to sign in to Temps, or stop requiring it

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `-p, --project <project>` | Project slug or ID | - | No |
| `--require-login` | Require sign-in only when ingress mode is enforce. Check login_enforced in JSON output or Enforced now in text output | - | No |
| `--no-require-login` | Visitors do not need to sign in | - | No |
| `--json` | Output in JSON format | - | No |

### `environments recording <environment>`

Show or set whether the environment's deployments record their outbound connections (destination, outcome, bytes; never headers or bodies). Takes effect on the next deployment

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `-p, --project <project>` | Project slug or ID | - | No |
| `--on` | Record outbound connections | - | No |
| `--off` | Stop recording | - | No |
| `--json` | Output in JSON format | - | No |

### `environments outbound <environment>`

List the outbound connections a recording environment's deployments made, newest first

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `-p, --project <project>` | Project slug or ID | - | No |
| `--page <n>` | Page number (default 1) | - | No |
| `--per-page <n>` | Records per page (default 20, max 100) | - | No |
| `--outcome <outcome>` | Only allowed, refused or failed connections | - | No |
| `--json` | Output in JSON format | - | No |

### `environments image-source`

The image an environment follows in a registry and redeploys when it changes

**Subcommands:**

- `show` - Show what the environment follows and how its last scan went
- `set` - Follow an image, or replace what the environment follows
- `sync` - Scan the registry now instead of waiting for the next interval
- `pause` - Keep the configuration and stop scanning
- `resume` - Scan again after a pause
- `remove` - Stop following the image; the environment keeps its current deployment

#### `environments image-source show <environment>`

Show what the environment follows and how its last scan went

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `-p, --project <project>` | Project slug or ID | - | No |
| `--json` | Output in JSON format | - | No |

#### `environments image-source set <environment>`

Follow an image, or replace what the environment follows

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `-p, --project <project>` | Project slug or ID | - | No |
| `--image <image>` | Repository to follow, without a tag or digest (e.g. ghcr.io/org/app) | - | Yes |
| `--policy <policy>` | Which tag to deploy: tag, semver, alphabetical, numerical (default: tag with --tag, semver with --semver-range) | - | No |
| `--tag <tag>` | The tag to follow (policy tag) | - | No |
| `--semver-range <range>` | Version requirement, e.g. ">=1.0.0, <2.0.0" (policy semver) | - | No |
| `--tag-pattern <regex>` | Only tags matching this expression count; its first group is what is compared (not with policy tag) | - | No |
| `--interval <seconds>` | Seconds between scans, 60 to 86400 (default 300) | - | No |
| `--paused` | Save the configuration without scanning | - | No |
| `--json` | Output in JSON format | - | No |

#### `environments image-source sync <environment>`

Scan the registry now instead of waiting for the next interval

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `-p, --project <project>` | Project slug or ID | - | No |
| `--redeploy` | Deploy what the registry serves even if it was deployed before (after a failed deployment or a rollback); nothing is deployed if the environment already runs it and no other deployment is on its way | - | No |
| `--json` | Output in JSON format | - | No |

#### `environments image-source pause <environment>`

Keep the configuration and stop scanning

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `-p, --project <project>` | Project slug or ID | - | No |
| `--json` | Output in JSON format | - | No |

#### `environments image-source resume <environment>`

Scan again after a pause

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `-p, --project <project>` | Project slug or ID | - | No |
| `--json` | Output in JSON format | - | No |

#### `environments image-source remove <environment>`

Stop following the image; the environment keeps its current deployment

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `-p, --project <project>` | Project slug or ID | - | No |
| `-y, --yes` | Skip confirmation | - | No |
| `--json` | Output in JSON format | - | No |

### `environments credential-delivery <environment>`

Show or set how the environment's containers receive credentials: `env` (environment variables) or `file` (only files under /run/secrets, with NAME_FILE holding the path). Takes effect on the next deployment

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `-p, --project <project>` | Project slug or ID | - | No |
| `--mode <mode>` | env or file | - | No |
| `--json` | Output in JSON format | - | No |

### `environments crons`

Manage cron jobs

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `-p, --project <project>` | Project slug or ID | - | No |
| `-e, --environment <env>` | Environment name or slug | - | Yes |

**Subcommands:**

- `list` (`ls`) - List cron jobs for an environment
- `show` - Show cron job details
- `executions` (`execs`) - Show cron job execution history

#### `environments crons list` (alias: `ls`)

List cron jobs for an environment

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--json` | Output in JSON format | - | No |

#### `environments crons show`

Show cron job details

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--id <id>` | Cron job ID | - | Yes |
| `--json` | Output in JSON format | - | No |

#### `environments crons executions` (alias: `execs`)

Show cron job execution history

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--id <id>` | Cron job ID | - | Yes |
| `--page <page>` | Page number | `1` | No |
| `--per-page <count>` | Items per page | `20` | No |
| `--json` | Output in JSON format | - | No |

## `providers` (alias: `provider`)

Manage Git providers

**Subcommands:**

- `list` (`ls`) - List configured Git providers
- `add` - Add a new Git provider
- `remove` (`rm`) - Remove a Git provider
- `show` - Show Git provider details
- `activate` - Activate a Git provider
- `deactivate` - Deactivate a Git provider
- `safe-delete` - Safely delete a Git provider (checks dependencies first)
- `deletion-check` - Check if a Git provider can be safely deleted
- `git` - Manage Git providers
- `connections` (`conn`) - Manage Git provider connections

### `providers list` (alias: `ls`)

List configured Git providers

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--json` | Output in JSON format | - | No |

### `providers add`

Add a new Git provider

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `-p, --provider <provider>` | Provider type (github, gitlab, bitbucket, gitea, generic) | - | No |
| `-n, --name <name>` | Provider name | - | No |
| `-t, --token <token>` | Personal access token (or Bitbucket access token / app password) | - | No |
| `--base-url <url>` | Instance base URL (GitLab/Gitea self-hosted; required for gitea) | - | No |
| `--username <username>` | Bitbucket username (selects app-password auth) | - | No |
| `--password <password>` | Bitbucket app password (used with --username) | - | No |
| `--clone-url <url>` | HTTPS clone URL (generic provider) | - | No |
| `--token-username <username>` | HTTP Basic username for the token (generic; default x-access-token) | - | No |
| `-y, --yes` | Skip confirmation prompts (for automation) | - | No |
| `--token-file <path>` | Read the access token from a file (- reads stdin) instead of --token | - | No |
| `--token-stdin` | Read the access token from stdin instead of --token | - | No |
| `--password-file <path>` | Read the Bitbucket app password from a file (- reads stdin) instead of --password | - | No |
| `--password-stdin` | Read the Bitbucket app password from stdin instead of --password | - | No |
| `--trim-trailing-newline` | Drop exactly one trailing newline (\n or \r\n) from a value read from a file or stdin (kept byte-for-byte by default) | - | No |

### `providers remove` (alias: `rm`)

Remove a Git provider

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--id <id>` | Provider ID | - | Yes |
| `-f, --force` | Skip confirmation | - | No |
| `-y, --yes` | Skip confirmation prompts (alias for --force) | - | No |

### `providers show`

Show Git provider details

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--id <id>` | Provider ID | - | Yes |
| `--json` | Output in JSON format | - | No |

### `providers activate`

Activate a Git provider

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--id <id>` | Provider ID | - | Yes |

### `providers deactivate`

Deactivate a Git provider

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--id <id>` | Provider ID | - | Yes |

### `providers safe-delete`

Safely delete a Git provider (checks dependencies first)

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--id <id>` | Provider ID | - | Yes |
| `-f, --force` | Skip confirmation | - | No |
| `-y, --yes` | Skip confirmation prompts (alias for --force) | - | No |

### `providers deletion-check`

Check if a Git provider can be safely deleted

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--id <id>` | Provider ID | - | Yes |
| `--json` | Output in JSON format | - | No |

### `providers git`

Manage Git providers

**Subcommands:**

- `connect` - Connect a Git provider (github, gitlab, bitbucket, gitea, generic)
- `repos` - List available repositories

#### `providers git connect`

Connect a Git provider (github, gitlab, bitbucket, gitea, generic)

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `-p, --provider <provider>` | Provider type (github, gitlab, bitbucket, gitea, generic) | - | Yes |
| `-n, --name <name>` | Provider name | - | No |
| `-t, --token <token>` | Personal access token (or Bitbucket access token / app password) | - | No |
| `--base-url <url>` | Instance base URL (GitLab/Gitea self-hosted; required for gitea) | - | No |
| `--username <username>` | Bitbucket username (selects app-password auth) | - | No |
| `--password <password>` | Bitbucket app password (used with --username) | - | No |
| `--clone-url <url>` | HTTPS clone URL (generic provider) | - | No |
| `--token-username <username>` | HTTP Basic username for the token (generic; default x-access-token) | - | No |
| `-y, --yes` | Skip confirmation prompts (for automation) | - | No |
| `--token-file <path>` | Read the access token from a file (- reads stdin) instead of --token | - | No |
| `--token-stdin` | Read the access token from stdin instead of --token | - | No |
| `--password-file <path>` | Read the Bitbucket app password from a file (- reads stdin) instead of --password | - | No |
| `--password-stdin` | Read the Bitbucket app password from stdin instead of --password | - | No |
| `--trim-trailing-newline` | Drop exactly one trailing newline (\n or \r\n) from a value read from a file or stdin (kept byte-for-byte by default) | - | No |

#### `providers git repos`

List available repositories

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--id <id>` | Connection ID (lists every synced repository if omitted) | - | No |
| `--json` | Output in JSON format | - | No |
| `--search <term>` | Search repositories by name | - | No |
| `--page <n>` | Page number | - | No |
| `--per-page <n>` | Items per page (max: 100) | - | No |
| `--sort <field>` | Sort by field (name, created_at, updated_at, stars) | - | No |
| `--direction <dir>` | Sort direction: asc or desc | - | No |
| `--language <lang>` | Filter by programming language | - | No |
| `--owner <owner>` | Filter by repository owner | - | No |
| `--updated-after <value>` | Only repositories updated on or after this time (RFC 3339) | - | No |
| `--preset <value>` | Only repositories detected as this preset (e.g. nextjs); not with --id | - | No |
| `--git-provider-connection-id <n>` | Only repositories of this connection; not with --id | - | No |

### `providers connections` (alias: `conn`)

Manage Git provider connections

**Subcommands:**

- `list` (`ls`) - List all Git connections
- `get` - Show one Git connection: account, health and sync state
- `show` - Show connection details for a provider
- `delete` (`rm`) - Delete a Git connection
- `activate` - Activate a Git connection
- `deactivate` - Deactivate a Git connection
- `sync` - Sync repositories for a Git connection
- `update-token` - Update access token for a Git connection
- `validate` - Validate a Git connection

#### `providers connections list` (alias: `ls`)

List all Git connections

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--json` | Output in JSON format | - | No |
| `--page <n>` | Page number | - | No |
| `--per-page <n>` | Items per page (default: 30, max: 100) | - | No |
| `--sort <field>` | Sort by field (created_at, updated_at, account_name) | - | No |
| `--direction <dir>` | Sort direction: asc or desc (default: desc) | - | No |

#### `providers connections get`

Show one Git connection: account, health and sync state

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--id <id>` | Connection ID | - | Yes |
| `--json` | Output in JSON format | - | No |

#### `providers connections show`

Show connection details for a provider

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--id <id>` | Provider ID | - | Yes |
| `--json` | Output in JSON format | - | No |

#### `providers connections delete` (alias: `rm`)

Delete a Git connection

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--id <id>` | Connection ID | - | Yes |
| `-f, --force` | Skip confirmation | - | No |
| `-y, --yes` | Skip confirmation prompts (alias for --force) | - | No |

#### `providers connections activate`

Activate a Git connection

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--id <id>` | Connection ID | - | Yes |

#### `providers connections deactivate`

Deactivate a Git connection

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--id <id>` | Connection ID | - | Yes |

#### `providers connections sync`

Sync repositories for a Git connection

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--id <id>` | Connection ID | - | Yes |

#### `providers connections update-token`

Update access token for a Git connection

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--id <id>` | Connection ID | - | Yes |
| `-t, --token <token>` | New access token (prefer --token-file or --token-stdin, which keep it out of shell history) | - | No |
| `--refresh-token <token>` | New refresh token, for providers whose access tokens expire (prefer --refresh-token-file or --refresh-token-stdin) | - | No |
| `--token-file <path>` | Read the new access token from a file (- reads stdin) instead of --token | - | No |
| `--token-stdin` | Read the new access token from stdin instead of --token | - | No |
| `--refresh-token-file <path>` | Read the new refresh token from a file (- reads stdin) instead of --refresh-token | - | No |
| `--refresh-token-stdin` | Read the new refresh token from stdin instead of --refresh-token | - | No |
| `--trim-trailing-newline` | Drop exactly one trailing newline (\n or \r\n) from a value read from a file or stdin (kept byte-for-byte by default) | - | No |

#### `providers connections validate`

Validate a Git connection

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--id <id>` | Connection ID | - | Yes |
| `--json` | Output in JSON format | - | No |

## `backups` (alias: `backup`)

Manage backup schedules and backups

**Subcommands:**

- `schedules` (`schedule`) - Manage backup schedules
- `sources` (`source`) - Manage S3 backup sources
- `list` (`ls`) - List backups for a schedule
- `show` - Show backup details
- `delete` (`rm`) - Permanently delete one terminal backup
- `cleanup` - Delete backups expired by their schedule retention policy
- `run-service` - Run a backup for an external service

### `backups schedules` (alias: `schedule`)

Manage backup schedules

**Subcommands:**

- `list` (`ls`) - List backup schedules
- `create` - Create a backup schedule
- `show` - Show backup schedule details
- `enable` - Enable a backup schedule
- `disable` - Disable a backup schedule
- `delete` (`rm`) - Delete a backup schedule

#### `backups schedules list` (alias: `ls`)

List backup schedules

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--json` | Output in JSON format | - | No |

#### `backups schedules create`

Create a backup schedule

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `-n, --name <name>` | Schedule name | - | No |
| `-t, --type <type>` | Backup type: only "full", the default | - | No |
| `-s, --schedule <cron>` | Schedule expression: six-field cron with seconds first, e.g. "0 0 2 * * *" | - | No |
| `-r, --retention <days>` | Retention period in days | - | No |
| `-d, --description <desc>` | Description | - | No |
| `--s3-source-id <id>` | S3 Source ID | - | No |
| `-y, --yes` | Skip confirmation prompts (for automation) | - | No |
| `--target-all-services` | Back up every external service (the default when no --service-ids) | - | No |
| `--no-target-all-services` | Set target_all_services to false | - | No |
| `--service-ids <n>` | Back up only these external services (repeatable) (repeatable) | - | No |
| `--include-control-plane` | Also back up Temps' own database | - | No |
| `--no-include-control-plane` | Set include_control_plane to false | - | No |
| `--max-runtime-secs <n>` | Cancel a run that takes longer than this | - | No |

#### `backups schedules show`

Show backup schedule details

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--id <id>` | Schedule ID | - | Yes |
| `--json` | Output in JSON format | - | No |

#### `backups schedules enable`

Enable a backup schedule

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--id <id>` | Schedule ID | - | Yes |

#### `backups schedules disable`

Disable a backup schedule

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--id <id>` | Schedule ID | - | Yes |

#### `backups schedules delete` (alias: `rm`)

Delete a backup schedule

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--id <id>` | Schedule ID | - | Yes |
| `-f, --force` | Skip confirmation | - | No |
| `-y, --yes` | Skip confirmation prompts (alias for --force) | - | No |

### `backups sources` (alias: `source`)

Manage S3 backup sources

**Subcommands:**

- `list` (`ls`) - List S3 sources
- `create` - Create an S3 source
- `show` - Show S3 source details
- `update` - Update an S3 source
- `remove` (`rm`) - Delete an S3 source
- `backups` - List backups for an S3 source
- `run` - Trigger a backup for an S3 source

#### `backups sources list` (alias: `ls`)

List S3 sources

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--json` | Output in JSON format | - | No |

#### `backups sources create`

Create an S3 source

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `-n, --name <name>` | Source name | - | No |
| `--bucket <bucket>` | S3 bucket name | - | No |
| `--region <region>` | S3 region | - | No |
| `--endpoint <endpoint>` | S3 endpoint (for S3-compatible services) | - | No |
| `--access-key <key>` | Access key ID | - | No |
| `--secret-key <key>` | Secret access key | - | No |
| `--prefix <prefix>` | Bucket path/prefix | - | No |
| `-y, --yes` | Skip confirmation prompts (for automation) | - | No |
| `--use-tls` | Connect to the endpoint over TLS (default true) | - | No |
| `--no-use-tls` | Set use_tls to false | - | No |
| `--worker-credentials <json>` | Separate credentials the backup workers use, as JSON (JSON) | - | No |
| `--backing-service-id <n>` | The external service (S3/MinIO) that hosts this bucket | - | No |
| `--is-default` | Make this the default backup destination | - | No |
| `--no-is-default` | Set is_default to false | - | No |
| `--secret-key-file <path>` | Read the S3 secret access key from a file (- reads stdin) instead of --secret-key | - | No |
| `--secret-key-stdin` | Read the S3 secret access key from stdin instead of --secret-key | - | No |
| `--trim-trailing-newline` | Drop exactly one trailing newline (\n or \r\n) from a value read from a file or stdin (kept byte-for-byte by default) | - | No |

#### `backups sources show`

Show S3 source details

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--id <id>` | S3 source ID | - | Yes |
| `--json` | Output in JSON format | - | No |

#### `backups sources update`

Update an S3 source

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--id <id>` | S3 source ID | - | Yes |
| `-n, --name <name>` | New source name | - | No |
| `--bucket <bucket>` | New S3 bucket name | - | No |
| `--region <region>` | New S3 region | - | No |
| `--endpoint <endpoint>` | New S3 endpoint | - | No |
| `--access-key <key>` | New access key ID | - | No |
| `--secret-key <key>` | New secret access key | - | No |
| `--prefix <prefix>` | New bucket path/prefix | - | No |
| `--use-tls` | Connect to the endpoint over TLS (default true) | - | No |
| `--no-use-tls` | Set use_tls to false | - | No |
| `--worker-credentials <json>` | Separate credentials the backup workers use, as JSON (JSON) | - | No |
| `--secret-key-file <path>` | Read the S3 secret access key from a file (- reads stdin) instead of --secret-key | - | No |
| `--secret-key-stdin` | Read the S3 secret access key from stdin instead of --secret-key | - | No |
| `--trim-trailing-newline` | Drop exactly one trailing newline (\n or \r\n) from a value read from a file or stdin (kept byte-for-byte by default) | - | No |

#### `backups sources remove` (alias: `rm`)

Delete an S3 source

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--id <id>` | S3 source ID | - | Yes |
| `-f, --force` | Skip confirmation | - | No |
| `-y, --yes` | Skip confirmation prompts (alias for --force) | - | No |

#### `backups sources backups`

List backups for an S3 source

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--id <id>` | S3 source ID | - | Yes |
| `--json` | Output in JSON format | - | No |
| `--include-s3-scan` | Also list backups found in the bucket that this server has no record of | - | No |
| `--no-include-s3-scan` | Set include_s3_scan to false | - | No |

#### `backups sources run`

Trigger a backup for an S3 source

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--id <id>` | S3 source ID | - | Yes |

### `backups list` (alias: `ls`)

List backups for a schedule

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--schedule-id <id>` | Schedule ID | - | Yes |
| `--page <n>` | Page number (default: 1) | - | No |
| `--page-size <n>` | Items per page (default: 20, max: 100) | - | No |
| `--json` | Output in JSON format | - | No |

### `backups show`

Show backup details

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--id <id>` | Backup ID | - | Yes |
| `--json` | Output in JSON format | - | No |

### `backups delete` (alias: `rm`)

Permanently delete one terminal backup

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--id <id>` | Backup UUID | - | Yes |
| `-f, --force` | Skip confirmation | - | No |
| `-y, --yes` | Skip confirmation prompts (alias for --force) | - | No |

### `backups cleanup`

Delete backups expired by their schedule retention policy

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--dry-run` | Preview expired backups without deleting them | - | No |
| `--schedule-id <id>` | Limit cleanup to one schedule | - | No |
| `-y, --yes` | Skip confirmation prompt | - | No |
| `--json` | Output the cleanup report as JSON | - | No |

### `backups run-service`

Run a backup for an external service

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--id <id>` | External service ID | - | Yes |
| `--s3-source-id <id>` | S3 source ID to store the backup | - | Yes |
| `-t, --type <type>` | Backup type (e.g., full, incremental) | - | No |
| `--confirm-restart` | Allow the backup to restart the database (PostgreSQL with WAL archiving off restarts once to turn it on) | - | No |

## `runtime-logs` (alias: `rlogs`)

View runtime container logs (use -f to follow in real-time)

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `-p, --project <project>` | Project slug or ID | - | No |
| `-e, --environment <env>` | Environment name | `production` | No |
| `-c, --container <id>` | Container ID (partial match supported) | - | No |
| `-d, --deployment <id>` | Deployment ID, including failed retained containers | - | No |
| `-n, --tail <lines>` | Number of lines to tail | `1000` | No |
| `-t, --timestamps` | Show timestamps | - | No |
| `-f, --follow` | Follow log output (stream in real-time) | - | No |

## `notifications` (alias: `notify`)

Manage notification providers (Slack, Email, Webhook, Telegram, etc.)

**Subcommands:**

- `list` (`ls`) - List configured notification providers
- `add` - Add a new notification provider
- `update` - Update a notification provider
- `enable` - Enable a notification provider
- `disable` - Disable a notification provider
- `show` - Show notification provider details
- `remove` (`rm`) - Remove a notification provider
- `test` - Send a test notification
- `routes` - Manage severity-based notification routes (which providers receive which severities)

### `notifications list` (alias: `ls`)

List configured notification providers

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--json` | Output in JSON format | - | No |
| `--sort-by <value>` | Sort column (default created_at) | - | No |
| `--sort-order <value>` | Sort direction (one of: asc, desc) | - | No |

### `notifications add`

Add a new notification provider

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `-t, --type <type>` | Provider type (slack, email, webhook, telegram) | - | No |
| `-n, --name <name>` | Provider name | - | No |
| `-w, --webhook-url <url>` | Webhook URL (for slack) | - | No |
| `-c, --channel <channel>` | Channel name (for slack, optional) | - | No |
| `--smtp-host <host>` | SMTP host (for email) | - | No |
| `--smtp-port <port>` | SMTP port (for email) | - | No |
| `--username <username>` | SMTP username (for email) | - | No |
| `--password <password>` | SMTP password (for email) | - | No |
| `--from-address <address>` | From email address (for email) | - | No |
| `--from-name <name>` | From display name (for email, optional) | - | No |
| `--to-addresses <addresses>` | Comma-separated recipient addresses (for email) | - | No |
| `--url <url>` | Webhook URL (for webhook) | - | No |
| `--method <method>` | HTTP method: POST, PUT, PATCH (for webhook, default: POST) | - | No |
| `--header <header>` | Request header "Name: value" (for webhook, repeatable) | - | No |
| `--bot-token <token>` | Bot token from @BotFather (for telegram) | - | No |
| `--chat-id <id>` | Chat ID, e.g. -1001234567890 or @channelname (for telegram) | - | No |
| `--topic-id <id>` | Forum topic ID (for telegram, optional) | - | No |
| `-y, --yes` | Skip confirmation prompts (for automation) | - | No |
| `--webhook-url-file <path>` | Read the Slack webhook URL from a file (- reads stdin) instead of --webhook-url | - | No |
| `--webhook-url-stdin` | Read the Slack webhook URL from stdin instead of --webhook-url | - | No |
| `--password-file <path>` | Read the SMTP password from a file (- reads stdin) instead of --password | - | No |
| `--password-stdin` | Read the SMTP password from stdin instead of --password | - | No |
| `--bot-token-file <path>` | Read the Telegram bot token from a file (- reads stdin) instead of --bot-token | - | No |
| `--bot-token-stdin` | Read the Telegram bot token from stdin instead of --bot-token | - | No |
| `--trim-trailing-newline` | Drop exactly one trailing newline (\n or \r\n) from a value read from a file or stdin (kept byte-for-byte by default) | - | No |

### `notifications update`

Update a notification provider

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--id <id>` | Provider ID | - | Yes |
| `-n, --name <name>` | New provider name | - | No |
| `--enabled <enabled>` | Enable or disable (true/false) | - | No |
| `-w, --webhook-url <url>` | Webhook URL (for slack) | - | No |
| `-c, --channel <channel>` | Channel name (for slack) | - | No |
| `--smtp-host <host>` | SMTP host (for email) | - | No |
| `--smtp-port <port>` | SMTP port (for email) | - | No |
| `--username <username>` | SMTP username (for email) | - | No |
| `--password <password>` | SMTP password (for email) | - | No |
| `--from-address <address>` | From email address (for email) | - | No |
| `--from-name <name>` | From display name (for email) | - | No |
| `--to-addresses <addresses>` | Comma-separated recipient addresses (for email) | - | No |
| `--url <url>` | Webhook URL (for webhook) | - | No |
| `--method <method>` | HTTP method: POST, PUT, PATCH (for webhook) | - | No |
| `--header <header>` | Request header "Name: value" (for webhook, repeatable; replaces the stored headers) | - | No |
| `--bot-token <token>` | Bot token from @BotFather (for telegram) | - | No |
| `--chat-id <id>` | Chat ID, e.g. -1001234567890 or @channelname (for telegram) | - | No |
| `--topic-id <id>` | Forum topic ID (for telegram; empty string clears it) | - | No |
| `--json` | Output in JSON format | - | No |
| `-y, --yes` | Skip confirmation prompts | - | No |
| `--webhook-url-file <path>` | Read the Slack webhook URL from a file (- reads stdin) instead of --webhook-url | - | No |
| `--webhook-url-stdin` | Read the Slack webhook URL from stdin instead of --webhook-url | - | No |
| `--password-file <path>` | Read the SMTP password from a file (- reads stdin) instead of --password | - | No |
| `--password-stdin` | Read the SMTP password from stdin instead of --password | - | No |
| `--bot-token-file <path>` | Read the Telegram bot token from a file (- reads stdin) instead of --bot-token | - | No |
| `--bot-token-stdin` | Read the Telegram bot token from stdin instead of --bot-token | - | No |
| `--trim-trailing-newline` | Drop exactly one trailing newline (\n or \r\n) from a value read from a file or stdin (kept byte-for-byte by default) | - | No |

### `notifications enable`

Enable a notification provider

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--id <id>` | Provider ID | - | Yes |
| `--json` | Output in JSON format | - | No |

### `notifications disable`

Disable a notification provider

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--id <id>` | Provider ID | - | Yes |
| `--json` | Output in JSON format | - | No |

### `notifications show`

Show notification provider details

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--id <id>` | Provider ID | - | Yes |
| `--json` | Output in JSON format | - | No |

### `notifications remove` (alias: `rm`)

Remove a notification provider

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--id <id>` | Provider ID | - | Yes |
| `-f, --force` | Skip confirmation | - | No |
| `-y, --yes` | Skip confirmation prompts (alias for --force) | - | No |

### `notifications test`

Send a test notification

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--id <id>` | Provider ID | - | Yes |

### `notifications routes`

Manage severity-based notification routes (which providers receive which severities)

**Subcommands:**

- `list` (`ls`) - List notification routes
- `show` - Show notification route details
- `create` - Create a notification route
- `update` - Update a notification route
- `remove` (`rm`) - Remove a notification route

#### `notifications routes list` (alias: `ls`)

List notification routes

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--json` | Output in JSON format | - | No |
| `--sort-by <value>` | Sort column (default created_at) | - | No |
| `--sort-order <value>` | Sort direction (one of: asc, desc) | - | No |

#### `notifications routes show`

Show notification route details

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--id <id>` | Route ID | - | Yes |
| `--json` | Output in JSON format | - | No |

#### `notifications routes create`

Create a notification route

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `-n, --name <name>` | Route name | - | No |
| `--min-severity <severity>` | Minimum severity: debug, info, warning, error, critical, emergency | - | No |
| `--max-severity <severity>` | Maximum severity: debug, info, warning, error, critical, emergency | - | No |
| `--provider-ids <ids>` | Comma-separated notification provider IDs | - | No |
| `--projects <projects>` | Comma-separated project IDs to forward, each optionally narrowed to an environment as <project_id>:<environment_id> (default: every project) | - | No |
| `--sources <sources>` | Comma-separated notification kinds to forward: uptime, http_check, cron_monitor, error_tracking, metric_alert, deployment, platform (default: every kind) | - | No |
| `--enabled <enabled>` | Enable or disable (true/false, default: true) | - | No |
| `--json` | Output in JSON format | - | No |
| `-y, --yes` | Skip confirmation prompts (for automation) | - | No |

#### `notifications routes update`

Update a notification route

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--id <id>` | Route ID | - | Yes |
| `-n, --name <name>` | New route name | - | No |
| `--min-severity <severity>` | Minimum severity: debug, info, warning, error, critical, emergency | - | No |
| `--max-severity <severity>` | Maximum severity: debug, info, warning, error, critical, emergency | - | No |
| `--provider-ids <ids>` | Comma-separated notification provider IDs (replaces the current set) | - | No |
| `--projects <projects>` | Comma-separated project IDs to forward, each optionally narrowed to an environment as <project_id>:<environment_id>; replaces the current filter, "" forwards every project | - | No |
| `--sources <sources>` | Comma-separated notification kinds to forward: uptime, http_check, cron_monitor, error_tracking, metric_alert, deployment, platform; replaces the current filter, "" forwards every kind | - | No |
| `--enabled <enabled>` | Enable or disable (true/false) | - | No |
| `--expected-updated-at <time>` | Change the route only if it was last saved at this time (its updated_at in `routes show --json`); refused when someone saved it since | - | No |
| `--json` | Output in JSON format | - | No |

#### `notifications routes remove` (alias: `rm`)

Remove a notification route

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--id <id>` | Route ID | - | Yes |
| `-f, --force` | Skip confirmation | - | No |
| `-y, --yes` | Skip confirmation prompts (alias for --force) | - | No |

## `security-notifications` (alias: `security-alerts`)

Notify administrators when security-relevant changes happen

**Subcommands:**

- `show` (`get`) - List security notifications, whether each is sent and which destinations receive them
- `enable` - Send the given security notifications (keys from `show`)
- `disable` - Stop sending the given security notifications (keys from `show`)
- `approve` - Send security notifications to the given destinations (keys from `show`)
- `remove` - Stop sending security notifications to the given destinations (keys from `show`)

### `security-notifications show` (alias: `get`)

List security notifications, whether each is sent and which destinations receive them

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--json` | Output in JSON format | - | No |

### `security-notifications enable <keys...>`

Send the given security notifications (keys from `show`)

### `security-notifications disable <keys...>`

Stop sending the given security notifications (keys from `show`)

### `security-notifications approve <destinations...>`

Send security notifications to the given destinations (keys from `show`)

### `security-notifications remove <destinations...>`

Stop sending security notifications to the given destinations (keys from `show`)

## `dns`

Manage DNS providers and Temps-managed DNS records

**Subcommands:**

- `list` (`ls`) - List configured DNS providers
- `add` - Add a new DNS provider
- `show` - Show DNS provider details
- `remove` (`rm`) - Remove a DNS provider
- `test` - Test DNS provider connection
- `zones` - List available zones in a DNS provider
- `records` (`record`) - Manage A, AAAA and CNAME records on managed domains (ownership-guarded: Temps only changes records it owns)

### `dns list` (alias: `ls`)

List configured DNS providers

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--json` | Output in JSON format | - | No |

### `dns add`

Add a new DNS provider

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `-t, --type <type>` | Provider type (cloudflare, bunny, route53, digitalocean, namecheap, gcp, azure, manual) | - | No |
| `-n, --name <name>` | Provider name | - | No |
| `-d, --description <description>` | Provider description | - | No |
| `--api-token <token>` | API token (Cloudflare, DigitalOcean; prefer --api-token-stdin to keep it out of shell history) | - | No |
| `--api-token-stdin` | Read the API token from stdin | - | No |
| `--account-id <id>` | Cloudflare account ID (optional) | - | No |
| `--access-key-id <key>` | AWS access key ID | - | No |
| `--secret-access-key <secret>` | AWS secret access key (prefer --secret-access-key-stdin to keep it out of shell history) | - | No |
| `--secret-access-key-stdin` | Read the AWS secret access key from stdin | - | No |
| `--region <region>` | AWS region | - | No |
| `--api-user <user>` | Namecheap API user | - | No |
| `--api-key <key>` | API key (Bunny, Namecheap; prefer --api-key-stdin to keep it out of shell history) | - | No |
| `--api-key-stdin` | Read the Bunny or Namecheap API key from stdin | - | No |
| `--username <username>` | Namecheap username | - | No |
| `--client-ip <ip>` | Namecheap whitelisted client IP | - | No |
| `--project-id <id>` | GCP project ID | - | No |
| `--service-account-email <email>` | GCP service account email | - | No |
| `--private-key-id <id>` | GCP private key ID | - | No |
| `--private-key <key>` | GCP private key (prefer --private-key-stdin to keep it out of shell history) | - | No |
| `--private-key-stdin` | Read the GCP private key from stdin | - | No |
| `--tenant-id <id>` | Azure tenant ID | - | No |
| `--client-id <id>` | Azure client ID | - | No |
| `--client-secret <secret>` | Azure client secret (prefer --client-secret-stdin to keep it out of shell history) | - | No |
| `--client-secret-stdin` | Read the Azure client secret from stdin | - | No |
| `--subscription-id <id>` | Azure subscription ID | - | No |
| `--resource-group <name>` | Azure resource group | - | No |
| `-y, --yes` | Skip confirmation prompts (for automation) | - | No |

### `dns show`

Show DNS provider details

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--id <id>` | Provider ID | - | Yes |
| `--json` | Output in JSON format | - | No |

### `dns remove` (alias: `rm`)

Remove a DNS provider

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--id <id>` | Provider ID | - | Yes |
| `-f, --force` | Skip confirmation | - | No |
| `-y, --yes` | Skip confirmation (alias for --force) | - | No |

### `dns test`

Test DNS provider connection

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--id <id>` | Provider ID | - | Yes |

### `dns zones`

List available zones in a DNS provider

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--id <id>` | Provider ID | - | Yes |
| `--json` | Output in JSON format | - | No |

### `dns records` (alias: `record`)

Manage A, AAAA and CNAME records on managed domains (ownership-guarded: Temps only changes records it owns)

**Subcommands:**

- `ownership` (`owner`) - Show whether Temps owns a DNS record and may change it
- `set` (`create`) - Create or update a Temps-owned DNS record
- `import` (`adopt`) - Adopt an existing DNS record into Temps management
- `remove` (`rm`, `delete`) - Delete a Temps-owned DNS record

#### `dns records ownership` (alias: `owner`)

Show whether Temps owns a DNS record and may change it

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `-d, --domain <domain>` | Domain under a managed zone, e.g. example.com | - | Yes |
| `--name <name>` | Record name relative to the zone ("@" for apex) | - | Yes |
| `-t, --type <type>` | Record type (A, AAAA, CNAME) | - | Yes |
| `--json` | Output in JSON format | - | No |

#### `dns records set` (alias: `create`)

Create or update a Temps-owned DNS record

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `-d, --domain <domain>` | Domain under a managed zone, e.g. example.com | - | Yes |
| `--name <name>` | Record name relative to the zone ("@" for apex) | - | Yes |
| `-t, --type <type>` | Record type (A, AAAA, CNAME) | - | Yes |
| `--value <value>` | Record value: IPv4 address (A), IPv6 address (AAAA) or target hostname (CNAME) | - | No |
| `--ttl <seconds>` | TTL in seconds, 60-86400; omit (or use 1) for the provider default | - | No |
| `--proxied` | Proxy through the provider CDN (Cloudflare orange cloud) | - | No |
| `--no-proxied` | Do not proxy (DNS only) | - | No |
| `-p, --project <project>` | Project slug or ID to stamp as the record owner | - | No |
| `--environment-id <id>` | Environment ID to stamp as the record owner | - | No |
| `--json` | Output in JSON format | - | No |

#### `dns records import` (alias: `adopt`)

Adopt an existing DNS record into Temps management

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `-d, --domain <domain>` | Domain under a managed zone, e.g. example.com | - | Yes |
| `--name <name>` | Record name relative to the zone ("@" for apex) | - | Yes |
| `-t, --type <type>` | Record type (A, AAAA, CNAME) | - | Yes |
| `-p, --project <project>` | Project slug or ID to stamp as the record owner | - | No |
| `--environment-id <id>` | Environment ID to stamp as the record owner | - | No |
| `--json` | Output in JSON format | - | No |

#### `dns records remove` (alias: `rm`, `delete`)

Delete a Temps-owned DNS record

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `-d, --domain <domain>` | Domain under a managed zone, e.g. example.com | - | Yes |
| `--name <name>` | Record name relative to the zone ("@" for apex) | - | Yes |
| `-t, --type <type>` | Record type (A, AAAA, CNAME) | - | Yes |
| `-f, --force` | Skip confirmation | - | No |
| `-y, --yes` | Skip confirmation (alias for --force) | - | No |

## `registry-logins`

Accounts used to pull private images from container registries

**Subcommands:**

- `list` (`ls`) - List registry logins
- `show` - Show a registry login, without its password
- `add` - Add a login for a registry, such as ghcr.io or docker.io, and try it
- `update` - Change a registry login; what is not given stays as it is
- `check` - Ask the registry whether it accepts a login
- `remove` (`rm`) - Delete a registry login; running containers are not touched

### `registry-logins list` (alias: `ls`)

List registry logins

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--page <n>` | Page number | - | No |
| `--per-page <n>` | Logins per page (at most 100) | - | No |
| `--json` | Output in JSON format | - | No |

### `registry-logins show <id>`

Show a registry login, without its password

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--json` | Output in JSON format | - | No |

### `registry-logins add <registry>`

Add a login for a registry, such as ghcr.io or docker.io, and try it

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `-u, --username <username>` | Username at the registry | - | Yes |
| `--password <password>` | Password or access token (prefer --password-stdin) | - | No |
| `-n, --name <name>` | Name to recognise it by (default: the registry) | - | No |
| `-p, --project <projects...>` | Only these projects may use it: slugs or IDs (default: every project) | - | No |
| `--expires <date>` | When the password stops working, to be warned a week before | - | No |
| `--json` | Output in JSON format | - | No |
| `--password-file <path>` | Read the registry password from a file (- reads stdin) instead of --password | - | No |
| `--password-stdin` | Read the registry password from stdin instead of --password | - | No |
| `--trim-trailing-newline` | Drop exactly one trailing newline (\n or \r\n) from a value read from a file or stdin (kept byte-for-byte by default) | - | No |

### `registry-logins update <id>`

Change a registry login; what is not given stays as it is

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `-n, --name <name>` | New name | - | No |
| `--registry <registry>` | Move it to another registry (needs the password again) | - | No |
| `-u, --username <username>` | New username | - | No |
| `--password <password>` | New password or access token (prefer --password-stdin) | - | No |
| `-p, --project <projects...>` | Only these projects may use it: slugs or IDs | - | No |
| `--all-projects` | Every project may use it | - | No |
| `--expires <date>` | When the password stops working, or "never" | - | No |
| `--enable` | Use it again | - | No |
| `--disable` | Keep it without using it | - | No |
| `--expected-revision <revision>` | Refuse the change if the login is no longer at this revision (from show --json) | - | No |
| `--json` | Output in JSON format | - | No |
| `--password-file <path>` | Read the registry password from a file (- reads stdin) instead of --password | - | No |
| `--password-stdin` | Read the registry password from stdin instead of --password | - | No |
| `--trim-trailing-newline` | Drop exactly one trailing newline (\n or \r\n) from a value read from a file or stdin (kept byte-for-byte by default) | - | No |

### `registry-logins check <id>`

Ask the registry whether it accepts a login

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--json` | Output in JSON format | - | No |

### `registry-logins remove <id>` (alias: `rm`)

Delete a registry login; running containers are not touched

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `-y, --yes` | Skip the confirmation | - | No |
| `--json` | Output in JSON format | - | No |

## `services` (alias: `svc`)

Manage external services (databases, caches, storage)

**Subcommands:**

- `list` (`ls`) - List all external services
- `create` (`add`) - Create a new external service
- `show` - Show service details
- `remove` (`rm`) - Remove a service
- `start` - Start a stopped service
- `stop` - Stop a running service
- `retry` - Retry creating a cluster service whose creation failed
- `types` - List available service types
- `projects` - List projects linked to a service
- `update` - Update a service
- `upgrade` - Upgrade a service to a newer version
- `repoint-continuous-archive-source` - Repoint a Postgres/MariaDB service's continuous archiving (WAL-G, or MariaDB's binlog shipper) to a different S3 source. Data archived before this call stays under the previous source and will no longer be verifiable or replayable once archiving points at the new one.
- `import` - Import an existing external service
- `link` - Link a service to a project
- `unlink` - Unlink a service from a project
- `connect` - Get connection info for a service by name or slug
- `env` - Show environment variables for a linked service
- `env-var` - Get a specific environment variable
- `logs` - View persisted logs for an external service
- `slow-queries` - Show slowest PostgreSQL queries from pg_stat_statements
- `enable-pg-stat-statements` - Enable pg_stat_statements on a standalone Postgres service by restarting its container (drops active connections briefly)
- `metrics` - Resource and engine metrics for a database/cache/storage service
- `restore-capabilities` - Show what restore modes a service supports (in-place / new service / PITR)
- `list-backups` - List backups stored on an S3 source
- `restore` - Restore a service from a backup (in-place, new service, or PITR)
- `restore-runs` - List recent restore runs for a service
- `restore-run` - Show a single restore run
- `restore-cancel` - Cancel a restore run that has not started writing data yet (refused once it has)
- `import-data-availability` - Show whether a service can receive data imported from an external database, and what source it accepts
- `import-data` - Copy a database from an external server into a database of this service (PostgreSQL, MariaDB/MySQL, MongoDB, Redis)
- `import-data-runs` - List data imports into a service, newest first
- `import-data-run` - Show one data import: outcome, phase, timings, who started it and the transfer output
- `import-data-cancel` - Cancel a running data import (refused once the data has been copied)
- `wal-health` - Probe a PostgreSQL service's WAL / archive_command health right now (archiver failures, backlog, stale replication slots) — diagnoses "Cloud backup mirror unavailable ... check that PostgreSQL's archive_command is succeeding" warnings

### `services list` (alias: `ls`)

List all external services

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--json` | Output in JSON format | - | No |

### `services create` (alias: `add`)

Create a new external service

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `-t, --type <type>` | Service type (postgres, mongodb, redis, s3) | - | No |
| `-n, --name <name>` | Service name | - | No |
| `-s, --set <key=value>` | Set a parameter (repeatable) | `` | No |
| `-e, --env <KEY=VALUE>` | Container environment override (repeatable, e.g. TZ=Europe/Madrid). Variables Temps manages (credentials, ports, data paths, proxies, TEMPS_*) are refused with the reason | `` | No |
| `--backend <backend>` | S3 storage engine: rustfs (default) or garage (s3/blob only) | - | No |
| `--bucket <name>` | Bucket to create (repeatable, s3/blob only; the first is S3_BUCKET) | `` | No |
| `--node <id>` | Worker node to run the service on (default: the control plane) | - | No |
| `--topology <topology>` | standalone (default) or cluster (highly available, several members) | - | No |
| `--member <role[@node]>` | With --topology cluster: a member, monitor, primary or replica, optionally on a node id (repeatable; exactly one monitor) | `` | No |
| `-y, --yes` | Skip confirmation prompts (for automation) | - | No |

### `services show`

Show service details

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--id <id>` | Service ID | - | Yes |
| `--json` | Output in JSON format | - | No |

### `services remove` (alias: `rm`)

Remove a service

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--id <id>` | Service ID | - | Yes |
| `-f, --force` | Skip confirmation | - | No |
| `-y, --yes` | Skip confirmation prompts (alias for --force) | - | No |

### `services start`

Start a stopped service

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--id <id>` | Service ID | - | Yes |

### `services stop`

Stop a running service

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--id <id>` | Service ID | - | Yes |

### `services retry`

Retry creating a cluster service whose creation failed

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--id <id>` | Service ID | - | Yes |
| `--member <role[@node]>` | Members to create instead of the original ones: monitor, primary or replica, optionally on a node id (repeatable) | `` | No |

### `services types`

List available service types

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--json` | Output in JSON format | - | No |

**Subcommands:**

- `info` - Show parameters schema for a service type (useful for automation)

#### `services types info <type>`

Show parameters schema for a service type (useful for automation)

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--json` | Output as raw JSON schema (default) | - | No |

### `services projects`

List projects linked to a service

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--id <id>` | Service ID | - | Yes |
| `--json` | Output in JSON format | - | No |

### `services update`

Update a service

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--id <id>` | Service ID | - | Yes |
| `-n, --name <name>` | Docker image name (e.g., postgres:18-alpine) | - | No |
| `-s, --set <key=value>` | Set a parameter (repeatable) | `` | No |
| `-e, --env <KEY=VALUE>` | Set a container environment override (repeatable, e.g. TZ=Europe/Madrid). Recreates the container; data is kept | `` | No |
| `--unset-env <KEY>` | Remove a container environment override (repeatable) | `` | No |
| `--clear-env` | Remove every container environment override | - | No |

### `services upgrade`

Upgrade a service to a newer version

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--id <id>` | Service ID | - | Yes |
| `-v, --version <version>` | Docker image to upgrade to (e.g., postgres:18-alpine) | - | No |

### `services repoint-continuous-archive-source`

Repoint a Postgres/MariaDB service's continuous archiving (WAL-G, or MariaDB's binlog shipper) to a different S3 source. Data archived before this call stays under the previous source and will no longer be verifiable or replayable once archiving points at the new one.

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--id <id>` | Service ID | - | Yes |
| `--s3-source <id>` | S3 source ID to point continuous archiving at | - | Yes |

### `services import`

Import an existing external service

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `-t, --type <type>` | Service type (postgres, mongodb, redis, s3) | - | No |
| `-n, --name <name>` | Service name | - | No |
| `--container-id <id>` | Container ID or name to import | - | No |
| `-s, --set <key=value>` | Set a parameter (repeatable) | `` | No |
| `--version <version>` | Optional version override | - | No |
| `-y, --yes` | Skip confirmation prompts (for automation) | - | No |

### `services link`

Link a service to a project

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--id <id>` | Service ID | - | Yes |
| `-p, --project <slug>` | Project slug (auto-detected from .temps/config.json) | - | No |
| `--database-mode <mode>` | Which database deployments get: project (one per project), project_environment (one per environment) or custom | - | No |
| `--database-name <name>` | With --database-mode custom: the exact database name | - | No |
| `--env-alias <APP_NAME=INJECTED_NAME>` | Also inject a variable under the name the app reads, e.g. DATABASE_URL=POSTGRES_URL (repeatable) | - | No |

### `services unlink`

Unlink a service from a project

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--id <id>` | Service ID | - | Yes |
| `-p, --project <slug>` | Project slug (auto-detected from .temps/config.json) | - | No |
| `-f, --force` | Skip confirmation | - | No |
| `-y, --yes` | Skip confirmation prompts (alias for --force) | - | No |

### `services connect <name>`

Get connection info for a service by name or slug

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `-p, --project <slug>` | Project slug (auto-detected from .temps/config.json) | - | No |
| `--json` | Output in JSON format | - | No |

### `services env`

Show environment variables for a linked service

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--id <id>` | Service ID | - | Yes |
| `-p, --project <slug>` | Project slug (auto-detected from .temps/config.json) | - | No |
| `--json` | Output in JSON format | - | No |

### `services env-var`

Get a specific environment variable

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--id <id>` | Service ID | - | Yes |
| `-p, --project <slug>` | Project slug (auto-detected from .temps/config.json) | - | No |
| `--var <name>` | Environment variable name | - | Yes |
| `--json` | Output in JSON format | - | No |

### `services logs`

View persisted logs for an external service

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--id <id>` | Service ID | - | Yes |
| `--from <datetime>` | Start of time range. ISO 8601 timestamp or a relative duration like "1h", "24h", "7d" (default: 24h ago) | - | No |
| `--to <datetime>` | End of time range. ISO 8601 timestamp (default: now) | - | No |
| `-l, --level <levels>` | Comma-separated log levels to include: ERROR,WARN,INFO,DEBUG,TRACE | - | No |
| `-n, --tail <lines>` | Maximum number of log lines to fetch (default: 200, max: 1000) | `200` | No |
| `-t, --text <query>` | Filter log lines by text (case-insensitive) | - | No |
| `--json` | Output raw JSON instead of formatted lines | - | No |

### `services slow-queries`

Show slowest PostgreSQL queries from pg_stat_statements

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--id <id>` | Service ID | - | Yes |
| `--page <n>` | Page number (1-based, default: 1) | `1` | No |
| `--page-size <n>` | Rows per page (1–100, default: 20) | `20` | No |
| `--sort-by <column>` | Sort column: calls, total_exec_time_ms, mean_exec_time_ms, rows, cache_hit_ratio (default: mean_exec_time_ms) | - | No |
| `--sort-order <order>` | Sort direction: asc or desc (default: desc) | - | No |
| `--json` | Output raw JSON instead of a formatted table | - | No |

### `services enable-pg-stat-statements`

Enable pg_stat_statements on a standalone Postgres service by restarting its container (drops active connections briefly)

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--id <id>` | Service ID | - | Yes |
| `-y, --yes` | Skip the restart confirmation prompt (for automation) | - | No |

### `services metrics`

Resource and engine metrics for a database/cache/storage service

**Subcommands:**

- `latest` - Show the most recent value of every tracked metric
- `range` - Show a time-series range for a single metric
- `status` - Show when metrics were last received for a service
- `by-database` - Per-database metric breakdown (PostgreSQL services only)
- `enable` - Enable metric collection for a service (seeds default alert rules)
- `disable` - Disable metric collection for a service
- `alert-rules` - Manage monitoring alert rules for a service

#### `services metrics latest`

Show the most recent value of every tracked metric

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--id <id>` | Service ID | - | Yes |
| `--json` | Output in JSON format | - | No |

#### `services metrics range`

Show a time-series range for a single metric

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--id <id>` | Service ID | - | Yes |
| `-m, --metric <name>` | Metric name, e.g. "pg.connections_active" | - | Yes |
| `-r, --range <window>` | Time window: 1h, 6h, 24h, 7d (default: 24h) | - | No |
| `--json` | Output raw JSON instead of a formatted table | - | No |

#### `services metrics status`

Show when metrics were last received for a service

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--id <id>` | Service ID | - | Yes |
| `--json` | Output in JSON format | - | No |

#### `services metrics by-database`

Per-database metric breakdown (PostgreSQL services only)

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--id <id>` | Service ID | - | Yes |
| `--json` | Output in JSON format | - | No |

#### `services metrics enable`

Enable metric collection for a service (seeds default alert rules)

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--id <id>` | Service ID | - | Yes |

#### `services metrics disable`

Disable metric collection for a service

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--id <id>` | Service ID | - | Yes |

#### `services metrics alert-rules`

Manage monitoring alert rules for a service

**Subcommands:**

- `list` (`ls`) - List alert rules for a service
- `create` (`add`) - Create an alert rule for a service
- `update` - Update an existing alert rule
- `remove` (`rm`) - Delete an alert rule

##### `services metrics alert-rules list` (alias: `ls`)

List alert rules for a service

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--id <id>` | Service ID | - | Yes |
| `--json` | Output in JSON format | - | No |

##### `services metrics alert-rules create` (alias: `add`)

Create an alert rule for a service

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--id <id>` | Service ID | - | Yes |
| `-n, --name <name>` | Alert rule name | - | Yes |
| `-m, --metric <name>` | Metric name, e.g. "pg.connections_active" | - | Yes |
| `-c, --comparator <op>` | Comparator: >, <, >=, <= | - | Yes |
| `-t, --threshold <n>` | Threshold value that triggers the alert | - | Yes |
| `-s, --severity <level>` | warning or critical (default: warning) | - | No |
| `--for-duration <secs>` | Seconds the breach must persist before firing (default: 0) | - | No |
| `--disabled` | Create the rule disabled | - | No |
| `--json` | Output in JSON format | - | No |

##### `services metrics alert-rules update`

Update an existing alert rule

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--id <id>` | Service ID | - | Yes |
| `--rule-id <id>` | Alert rule ID | - | Yes |
| `-n, --name <name>` | Alert rule name | - | No |
| `-m, --metric <name>` | Metric name | - | No |
| `-c, --comparator <op>` | Comparator: >, <, >=, <= | - | No |
| `-t, --threshold <n>` | Threshold value | - | No |
| `-s, --severity <level>` | warning or critical | - | No |
| `--for-duration <secs>` | Seconds the breach must persist before firing | - | No |
| `--enable` | Enable the rule | - | No |
| `--disable` | Disable the rule | - | No |
| `--json` | Output in JSON format | - | No |

##### `services metrics alert-rules remove` (alias: `rm`)

Delete an alert rule

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--id <id>` | Service ID | - | Yes |
| `--rule-id <id>` | Alert rule ID | - | Yes |
| `-y, --yes` | Skip confirmation prompt | - | No |

### `services restore-capabilities`

Show what restore modes a service supports (in-place / new service / PITR)

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--id <id>` | Service ID | - | Yes |
| `--json` | Output in JSON format | - | No |

### `services list-backups`

List backups stored on an S3 source

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--s3-source-id <id>` | S3 source ID | - | Yes |
| `--json` | Output in JSON format | - | No |

### `services restore`

Restore a service from a backup (in-place, new service, or PITR)

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--id <id>` | Source service ID (the service the backup came from) | - | Yes |
| `--backup-id <id>` | Backup ID to restore from (see `list-backups`) | - | No |
| `--backup-location <s3-key>` | Instead of --backup-id: the S3 key of a backup this instance did not record (one found by an S3 scan, made by another Temps instance) | - | No |
| `--backup-engine <engine>` | With --backup-location: postgres, redis, mongodb or s3 | - | No |
| `--s3-source <id>` | With --backup-location: the S3 source the backup is in | - | No |
| `--new-service [name]` | Clone into a new service. Omit the value or pass "auto" to accept the auto-suggested name. | - | No |
| `--pitr <iso>` | Point-in-time recovery target, ISO 8601 timestamp (requires a PITR-capable backup). Combine with --new-service to route PITR into a new service. | - | No |
| `--confirm-cross-service` | Confirm an in-place (or PITR in-place) restore of a backup produced by a different service. Required by the server for such restores; recorded in the audit log. | - | No |
| `-y, --yes` | Skip confirmation | - | No |
| `--no-wait` | Return immediately without polling run status | - | No |
| `--json` | Output in JSON format | - | No |

### `services restore-runs`

List recent restore runs for a service

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--id <id>` | Service ID | - | Yes |
| `--json` | Output in JSON format | - | No |

### `services restore-run`

Show a single restore run

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--id <id>` | Restore run ID | - | Yes |
| `--json` | Output in JSON format | - | No |

### `services restore-cancel`

Cancel a restore run that has not started writing data yet (refused once it has)

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--id <id>` | Restore run ID | - | Yes |
| `--json` | Output in JSON format | - | No |

### `services import-data-availability`

Show whether a service can receive data imported from an external database, and what source it accepts

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--id <id>` | Service ID | - | Yes |
| `--json` | Output in JSON format | - | No |

### `services import-data`

Copy a database from an external server into a database of this service (PostgreSQL, MariaDB/MySQL, MongoDB, Redis)

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--id <id>` | Service ID to import into | - | Yes |
| `--target <name>` | Database that receives the data (created if missing; for Redis, the resource name, usually <project>_<environment>) | - | Yes |
| `--source-url-env <var>` | Name of an environment variable holding the source connection string (recommended: keeps the password out of shell history) | - | No |
| `--source-url <url>` | Source connection string (visible in shell history and the process list; prefer --source-url-env) | - | No |
| `--replace` | Drop the target database first if it already holds data (DESTRUCTIVE) | - | No |
| `--confirm-target <name>` | Required with --replace when not interactive: repeat the target name | - | No |
| `--timeout <minutes>` | Stop the copy after this many minutes (server default when omitted) | - | No |
| `-y, --yes` | Skip the confirmation prompt | - | No |
| `--no-wait` | Return after starting instead of waiting for the result | - | No |
| `--json` | Output in JSON format | - | No |

### `services import-data-runs`

List data imports into a service, newest first

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--id <id>` | Service ID | - | Yes |
| `--page <n>` | Page number (default 1) | - | No |
| `--page-size <n>` | Items per page (default 20, max 100) | - | No |
| `--json` | Output in JSON format | - | No |

### `services import-data-run`

Show one data import: outcome, phase, timings, who started it and the transfer output

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--id <id>` | Service ID | - | Yes |
| `--run <id>` | Data import ID | - | Yes |
| `--json` | Output in JSON format | - | No |

### `services import-data-cancel`

Cancel a running data import (refused once the data has been copied)

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--id <id>` | Service ID | - | Yes |
| `--run <id>` | Data import ID | - | Yes |
| `--json` | Output in JSON format | - | No |

### `services wal-health`

Probe a PostgreSQL service's WAL / archive_command health right now (archiver failures, backlog, stale replication slots) — diagnoses "Cloud backup mirror unavailable ... check that PostgreSQL's archive_command is succeeding" warnings

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--id <id>` | Service ID | - | Yes |
| `--json` | Output in JSON format | - | No |

## `settings`

Manage platform settings

**Subcommands:**

- `show` (`get`) - Show current platform settings
- `update` (`set`) - Update platform settings
- `geo-status` - Show the freshness of the geolocation (GeoLite2) database
- `set-external-url` - Set the external URL for the platform
- `set-preview-domain` - Set the preview domain pattern
- `fields` - List every instance setting, or print the value at a field path (e.g. shield, otel_ingest.max_spans_per_second)
- `apply` - Change any instance setting by field path: field=value (JSON or text), field:=text, or a bare field with --value-stdin
- `admin-gate` - Show, or change with flags, which hosts and source IPs may reach the console and API listener
- `telemetry` - Show anonymous telemetry status, or turn it on/off with --enable/--disable
- `ci-builder` - Configure the external CI builder that runs builds off the control plane
- `disk-status` - Show the control plane's disk usage and alert threshold
- `public-ingress` - Show where third parties (webhooks, email tracking) call back into Temps, and whether it is reachable
- `refresh-routes` - Rebuild the proxy route table now instead of waiting for the next change
- `weekly-digest` - Generate and send the weekly digest now
- `outbound` - List every address this server contacts and what stops it, or make the server private
- `unenforced-rules` - List rules that are set on this server while the plugin that enforces them is not running

### `settings show` (alias: `get`)

Show current platform settings

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--json` | Output in JSON format | - | No |

### `settings update` (alias: `set`)

Update platform settings

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `-s, --setting <setting>` | Setting to update (external_url, preview_domain, letsencrypt, rate_limiting, security_headers, screenshots) | - | No |
| `-v, --value <value>` | Value for the setting | - | No |
| `--external-url <url>` | External URL for the platform | - | No |
| `--preview-domain <domain>` | Preview domain pattern | - | No |
| `--letsencrypt-email <email>` | Let's Encrypt email | - | No |
| `--letsencrypt-mode <mode>` | Let's Encrypt mode (staging, production) | - | No |
| `--rate-limiting-enabled <enabled>` | Enable rate limiting (true/false) | - | No |
| `--rate-limiting-rpm <rpm>` | Requests per minute | - | No |
| `--screenshots-enabled <enabled>` | Enable screenshots (true/false) | - | No |
| `--max-request-timeout <seconds>` | Hard ceiling for all upstream request/idle timeouts, in seconds | - | No |
| `--default-http-timeout <seconds>` | Default timeout for regular HTTP requests, in seconds | - | No |
| `--default-sse-idle-timeout <seconds>` | Default idle timeout for SSE streams, in seconds | - | No |
| `--default-websocket-idle-timeout <seconds>` | Default idle timeout for WebSocket connections, in seconds | - | No |
| `--max-memory-limit-mb <mb>` | Ceiling on a project/environment memory limit override, in MB (0 = no ceiling) | - | No |
| `--max-concurrent-connections-ceiling <count>` | Ceiling on a project/environment concurrent-connection override (0 = no ceiling) | - | No |
| `--allow-unlimited-timeouts <enabled>` | Whether projects may set a timeout of 0, i.e. no timeout (true/false) | - | No |
| `--console-force-https <mode>` | Redirect the console host to HTTPS: auto (once a cert exists), always, or never | - | No |
| `-y, --yes` | Skip confirmation prompts (for automation) | - | No |

### `settings geo-status`

Show the freshness of the geolocation (GeoLite2) database

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--json` | Output in JSON format | - | No |

### `settings set-external-url`

Set the external URL for the platform

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--url <url>` | External URL | - | Yes |

### `settings set-preview-domain`

Set the preview domain pattern

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--domain <domain>` | Preview domain pattern | - | Yes |

### `settings fields [path]`

List every instance setting, or print the value at a field path (e.g. shield, otel_ingest.max_spans_per_second)

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--json` | Output in JSON format | - | No |

### `settings apply [assignments...]`

Change any instance setting by field path: field=value (JSON or text), field:=text, or a bare field with --value-stdin

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--from-file <path>` | Merge a JSON object of settings from a file (- for stdin) | - | No |
| `--value-stdin` | Read the value of the one bare field from stdin (for secrets) | - | No |
| `-y, --yes` | Do not ask before changing a setting that can lock you out | - | No |
| `--json` | Print the saved settings response as JSON | - | No |

### `settings admin-gate`

Show, or change with flags, which hosts and source IPs may reach the console and API listener

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--allowed-host <host>` | Host header to allow (repeatable; replaces the list) | - | No |
| `--allowed-ip <ip-or-cidr>` | Source IP or CIDR to allow (repeatable; replaces the list) | - | No |
| `--clear-hosts` | Allow any Host header | - | No |
| `--clear-ips` | Allow any source address | - | No |
| `--trust-forwarded-for` | Trust X-Forwarded-For from loopback peers | - | No |
| `--no-trust-forwarded-for` | Ignore X-Forwarded-For | - | No |
| `-y, --yes` | Do not ask before saving a gate that may lock you out | - | No |
| `--json` | Output in JSON format | - | No |

### `settings telemetry`

Show anonymous telemetry status, or turn it on/off with --enable/--disable

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--enable` | Send anonymous telemetry | - | No |
| `--disable` | Stop sending anonymous telemetry | - | No |
| `--json` | Output in JSON format | - | No |

### `settings ci-builder`

Configure the external CI builder that runs builds off the control plane

**Subcommands:**

- `show` - Show whether the CI builder is configured, and its settings (credentials are never returned)
- `set` - Save CI builder settings from --from-file and/or field=value assignments (e.g. limits.concurrency=2)
- `provision` - Create the builder repository and its pinned runner shim at the configured provider

#### `settings ci-builder show`

Show whether the CI builder is configured, and its settings (credentials are never returned)

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--json` | Output in JSON format | - | No |

#### `settings ci-builder set [assignments...]`

Save CI builder settings from --from-file and/or field=value assignments (e.g. limits.concurrency=2)

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--from-file <path>` | JSON object of CI builder settings (- for stdin) | - | No |
| `--dispatch-token-stdin` | Read the dispatch token from stdin | - | No |
| `--json` | Output in JSON format | - | No |

#### `settings ci-builder provision`

Create the builder repository and its pinned runner shim at the configured provider

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `-y, --yes` | Do not ask for confirmation | - | No |

### `settings disk-status`

Show the control plane's disk usage and alert threshold

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--json` | Output in JSON format | - | No |

### `settings public-ingress`

Show where third parties (webhooks, email tracking) call back into Temps, and whether it is reachable

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--json` | Output in JSON format | - | No |

### `settings refresh-routes`

Rebuild the proxy route table now instead of waiting for the next change

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--json` | Output in JSON format | - | No |

### `settings weekly-digest`

Generate and send the weekly digest now

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--json` | Output in JSON format | - | No |

### `settings outbound`

List every address this server contacts and what stops it, or make the server private

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--allowlist` | Print only host and ports, for a firewall | - | No |
| `--private` | Stop the calls Temps makes on its own (updates, usage data, downloaded lists, address lookups) | - | No |
| `--public` | Allow them again | - | No |
| `--public-address <ip>` | Address DNS records should point at, instead of asking a third party | - | No |
| `--clear-public-address` | Forget the address | - | No |
| `--json` | Output in JSON format | - | No |

### `settings unenforced-rules`

List rules that are set on this server while the plugin that enforces them is not running

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--dismiss <key>` | Stop the warning about one of them, for every administrator | - | No |
| `--json` | Output in JSON format | - | No |

## `platform` (alias: `plat`)

View platform and server information

**Subcommands:**

- `topology` - Show which roles run on which machines, and whether applications and builds are placed on the machine that holds the installation key
- `host-facts` - What Temps reads about the control plane's machine: processor, memory, swap, disk, Docker, ports 80 and 443, its addresses and Tailscale
- `operations` (`ops`) - List recent and in-flight operations: deployments, rollbacks, promotions, restores, backups, autofixes
- `maturity` - Show the compatibility promise (stable, beta, experimental) for every feature
- `geo` - Look up the location of an IP address in the server's geolocation database
- `file` - Print a file from the server's static directory (or save it with -o)
- `info` - Get platform information
- `version` - Show the version of the Temps server you are signed in to
- `features` - Show which capabilities the server process actually provides
- `images` - List the database and helper images this release runs, by digest
- `access` - Get access and networking information
- `reach` - Check whether deployed apps can reach Temps at the address they are given (TEMPS_API_URL). The connection is tried from one container on the control-plane host; apps on worker nodes are not tried
- `private-ip` - Get the server private IP address
- `public-ip` - Get the server public IP address
- `update` - Check for and apply temps releases on the server
- `alert-rules` - Inspect and retune the control-plane's own monitoring alert rules

### `platform topology`

Show which roles run on which machines, and whether applications and builds are placed on the machine that holds the installation key

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--json` | Output in JSON format | - | No |

### `platform host-facts`

What Temps reads about the control plane's machine: processor, memory, swap, disk, Docker, ports 80 and 443, its addresses and Tailscale

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--json` | Output in JSON format | - | No |

### `platform operations` (alias: `ops`)

List recent and in-flight operations: deployments, rollbacks, promotions, restores, backups, autofixes

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--status <status>` | Which ones: running, waiting, finished, all (default: the server's) | - | No |
| `--kind <kind>` | Only one kind: deployment, rollback, promotion, restore, backup, autofix | - | No |
| `--project <id>` | Only this project ID | - | No |
| `--page <n>` | Page (default 1) | - | No |
| `--page-size <n>` | Operations per page (max 100) | - | No |
| `--json` | Output in JSON format | - | No |

### `platform maturity`

Show the compatibility promise (stable, beta, experimental) for every feature

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--json` | Output in JSON format | - | No |

### `platform geo <ip>`

Look up the location of an IP address in the server's geolocation database

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--json` | Output in JSON format | - | No |

### `platform file <path>`

Print a file from the server's static directory (or save it with -o)

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `-o, --output <file>` | Write it to a file instead of stdout | - | No |

### `platform info`

Get platform information

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--json` | Output in JSON format | - | No |

### `platform version`

Show the version of the Temps server you are signed in to

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--json` | Output in JSON format | - | No |

### `platform features`

Show which capabilities the server process actually provides

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--json` | Output in JSON format | - | No |

### `platform images`

List the database and helper images this release runs, by digest

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--plain` | Print one image reference per line, to feed a mirroring script | - | No |
| `--json` | Output in JSON format | - | No |

### `platform access`

Get access and networking information

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--json` | Output in JSON format | - | No |

### `platform reach`

Check whether deployed apps can reach Temps at the address they are given (TEMPS_API_URL). The connection is tried from one container on the control-plane host; apps on worker nodes are not tried

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--json` | Output in JSON format | - | No |

### `platform private-ip`

Get the server private IP address

### `platform public-ip`

Get the server public IP address

### `platform update`

Check for and apply temps releases on the server

**Subcommands:**

- `status` - Show the available release and whether it can be applied from here
- `check` - Ask the release API for the newest version on this channel now
- `channel` - Show or set the release channel: stable, beta, nightly, or "auto" to follow the installed version
- `apply` - Install a release on the server and restart it

#### `platform update status`

Show the available release and whether it can be applied from here

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--json` | Output in JSON format | - | No |

#### `platform update check`

Ask the release API for the newest version on this channel now

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--json` | Output in JSON format | - | No |

#### `platform update channel [channel]`

Show or set the release channel: stable, beta, nightly, or "auto" to follow the installed version

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--json` | Output in JSON format | - | No |

#### `platform update apply`

Install a release on the server and restart it

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--version <version>` | Release tag to install (default: newest on this channel) | - | No |
| `-y, --yes` | Skip the confirmation prompt | - | No |
| `--json` | Output in JSON format | - | No |

### `platform alert-rules`

Inspect and retune the control-plane's own monitoring alert rules

**Subcommands:**

- `list` - List the alert rules watching this node (proxy health, socket exhaustion)
- `set` - Retune, enable, or disable an alert rule on this node

#### `platform alert-rules list`

List the alert rules watching this node (proxy health, socket exhaustion)

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--node <id>` | Node ID (default: 0, the control plane) | - | No |
| `--json` | Output in JSON format | - | No |

#### `platform alert-rules set <rule-id>`

Retune, enable, or disable an alert rule on this node

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--node <id>` | Node ID (default: 0, the control plane) | - | No |
| `--threshold <n>` | Value the metric must cross to fire | - | No |
| `--comparator <op>` | Comparison operator: >, >=, <, <= | - | No |
| `--severity <level>` | Alert severity: warning or critical | - | No |
| `--for-duration <secs>` | Seconds the condition must hold before firing | - | No |
| `--enable` | Enable the rule | - | No |
| `--disable` | Disable the rule (survives the startup re-seed; deleting does not) | - | No |
| `--json` | Output in JSON format | - | No |

## `users`

Manage platform users

**Subcommands:**

- `get` - Show one platform user
- `list` (`ls`) - List all users
- `create` (`add`) - Create a new user
- `me` - Show current user info
- `remove` (`rm`) - Remove a user
- `restore` - Restore a deleted user
- `reset-password` - Reset another user's password to a generated temporary one. The user is signed out of every browser session and must choose a new password at next sign-in
- `reset-mfa` - Remove another user's MFA (authenticator and recovery codes) after they lost both. The user is signed out of every session. Password sign-in is blocked when require_mfa_for_admins applies; arrange SSO access or a temporary policy change before resetting MFA. Otherwise, sign in with a password to enroll again
- `role` - Manage user roles

### `users get <user-id>`

Show one platform user

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--json` | Output in JSON format | - | No |

### `users list` (alias: `ls`)

List all users

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--json` | Output in JSON format | - | No |

### `users create` (alias: `add`)

Create a new user

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `-u, --username <username>` | Username | - | No |
| `-e, --email <email>` | Email address | - | No |
| `-p, --password <password>` | Password (if not provided, invite email will be sent) | - | No |
| `-r, --roles <roles>` | Comma-separated roles (admin, user) | - | No |
| `--must-change-password` | Make the user choose a new password at first sign-in | - | No |
| `-y, --yes` | Skip confirmation prompts (for automation) | - | No |
| `--password-file <path>` | Read the password from a file (- reads stdin) instead of --password | - | No |
| `--password-stdin` | Read the password from stdin instead of --password | - | No |
| `--trim-trailing-newline` | Drop exactly one trailing newline (\n or \r\n) from a value read from a file or stdin (kept byte-for-byte by default) | - | No |

### `users me`

Show current user info

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--json` | Output in JSON format | - | No |

### `users remove` (alias: `rm`)

Remove a user

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--id <id>` | User ID | - | Yes |
| `-f, --force` | Skip confirmation | - | No |
| `-y, --yes` | Skip confirmation prompts (alias for --force) | - | No |

### `users restore`

Restore a deleted user

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--id <id>` | User ID | - | Yes |

### `users reset-password`

Reset another user's password to a generated temporary one. The user is signed out of every browser session and must choose a new password at next sign-in

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--id <id>` | User ID | - | Yes |
| `--json` | Output in JSON format | - | No |
| `-y, --yes` | Skip confirmation prompt (for automation) | - | No |

### `users reset-mfa`

Remove another user's MFA (authenticator and recovery codes) after they lost both. The user is signed out of every session. Password sign-in is blocked when require_mfa_for_admins applies; arrange SSO access or a temporary policy change before resetting MFA. Otherwise, sign in with a password to enroll again

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--id <id>` | User ID | - | Yes |
| `--json` | Output in JSON format | - | No |
| `-y, --yes` | Skip confirmation prompt (for automation) | - | No |

### `users role`

Manage user roles

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--id <id>` | User ID | - | Yes |
| `--add <role>` | Add a role to user | - | No |
| `--remove <role>` | Remove a role from user | - | No |

## `apikeys` (alias: `keys`)

Manage API keys for programmatic access

**Subcommands:**

- `list` (`ls`) - List all API keys
- `create` (`add`) - Create a new API key
- `show` - Show API key details
- `remove` (`rm`) - Delete an API key
- `activate` - Activate a deactivated API key
- `deactivate` - Deactivate an API key
- `networks` - Narrow the source networks an API key is accepted from (widen or clear them in the console)
- `permissions` - List available API key permissions
- `limits` - Show how long a new API key or project token may live on this server

### `apikeys list` (alias: `ls`)

List all API keys

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--json` | Output in JSON format | - | No |
| `--page <n>` | Query parameter page | - | No |
| `--page-size <n>` | Keys per page (max 100) | - | No |

### `apikeys create` (alias: `add`)

Create a new API key

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `-n, --name <name>` | API key name | - | No |
| `-r, --role <role>` | Role type (admin, platform_admin, user, reader, api_reader, custom, metrics_ingest) | - | No |
| `-e, --expires-in <days>` | Expires in N days (default: 90, or when this login expires if that is sooner) | - | No |
| `--allowed-cidrs <cidrs>` | Comma-separated IP addresses or CIDRs the key is accepted from (default: those of the key you sign in with, or any address) | - | No |
| `-p, --permissions <permissions>` | Comma-separated list of the key's exact permissions (the key uses the custom role) | - | No |
| `--owner-user-id <id>` | Issue for another active user (instance admin and explicit permissions required) | - | No |
| `--project-id <id>` | Confine to one project’s deployment and environment APIs | - | No |
| `--environment-id <id>` | Confine to one environment (requires --project-id) | - | No |
| `-y, --yes` | Skip confirmation prompts (for automation) | - | No |

### `apikeys show`

Show API key details

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--id <id>` | API key ID | - | Yes |
| `--json` | Output in JSON format | - | No |

### `apikeys remove` (alias: `rm`)

Delete an API key

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--id <id>` | API key ID | - | Yes |
| `-f, --force` | Skip confirmation | - | No |
| `-y, --yes` | Skip confirmation prompts (alias for --force) | - | No |

### `apikeys activate`

Activate a deactivated API key

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--id <id>` | API key ID | - | Yes |

### `apikeys deactivate`

Deactivate an API key

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--id <id>` | API key ID | - | Yes |

### `apikeys networks`

Narrow the source networks an API key is accepted from (widen or clear them in the console)

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--id <id>` | API key ID | - | Yes |
| `--set <cidrs>` | Comma-separated IP addresses or CIDRs, all within the ones it has now | - | Yes |
| `--json` | Output in JSON format | - | No |

### `apikeys permissions`

List available API key permissions

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--json` | Output in JSON format | - | No |

### `apikeys limits`

Show how long a new API key or project token may live on this server

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--json` | Output in JSON format | - | No |

## `monitors` (alias: `monitoring`)

Manage uptime monitors for status pages

**Subcommands:**

- `list` (`ls`) - List all monitors for a project
- `create` (`add`) - Create a new monitor for a project
- `add-target` - Monitor a URL, port, TLS certificate or DNS record outside Temps
- `update-target` - Change a monitor of a target outside Temps; omitted flags keep their value
- `locations` - List where monitors checked from worker nodes are checked from
- `show` - Show monitor details and current status
- `remove` (`rm`) - Delete a monitor
- `status` - Get current status — all monitors for a project, or a single monitor by ID
- `history` - Get monitor uptime history

### `monitors list` (alias: `ls`)

List all monitors for a project

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--project-id <id>` | Project ID | - | Yes |
| `--json` | Output in JSON format | - | No |

### `monitors create` (alias: `add`)

Create a new monitor for a project

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--project-id <id>` | Project ID | - | Yes |
| `-n, --name <name>` | Monitor name | - | No |
| `-t, --type <type>` | Monitor type (http, tcp, ping) | - | No |
| `-i, --interval <seconds>` | Check interval in seconds (60, 300, 600, 900, 1800) | - | No |
| `--check-path <path>` | HTTP health-check path (must start with "/", e.g. /api/healthz). Defaults to "/" for HTTP monitors. | - | No |
| `--environment-id <id>` | Environment ID (default: 0 for production) | - | No |
| `--accepted-statuses <codes>` | HTTP codes counted as healthy, e.g. 200 or 2xx,3xx or 200-299,401 (default: any response below 500) | - | No |
| `--failure-threshold <n>` | Failed checks in a row before an outage opens, 1 to 10 (default 1) | - | No |
| `-y, --yes` | Skip confirmation prompts (for automation) | - | No |

### `monitors add-target`

Monitor a URL, port, TLS certificate or DNS record outside Temps

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--project-id <id>` | Project ID | - | Yes |
| `--kind <kind>` | http, tcp, tls or dns | - | Yes |
| `--target <target>` | URL (http), host:port (tcp, tls) or host name (dns) | - | Yes |
| `-n, --name <name>` | Monitor name | - | Yes |
| `-i, --interval <seconds>` | Check interval in seconds (default 60, at least 30) | - | No |
| `--keyword-absent` | Fail when --keyword is present instead of missing | - | No |
| `--from-nodes` | Also check from online worker nodes; down only when most locations agree | - | No |
| `--failure-threshold <n>` | Failed checks in a row before an outage opens, 1 to 10 (default 1) | - | No |
| `--method <method>` | HTTP method (default GET) | - | No |
| `--expect-status <codes>` | Codes or classes counted as up, e.g. 200,204 or 2xx (default 2xx or 3xx) | - | No |
| `--keyword <text>` | Text the response body must contain (first 256 KiB; never stored) | - | No |
| `--degraded-after-ms <ms>` | Slower than this is degraded (http, tcp) | - | No |
| `--warn-days <days>` | Degraded when the certificate expires within this many days (tls, default 14) | - | No |
| `--record <type>` | DNS record type: A, AAAA, CNAME, MX, TXT, NS (default A) | - | No |
| `--expect <values>` | Comma-separated DNS values; any match is up (default: any answer) | - | No |
| `--header-file <path>` | File of "Name: value" request headers; stored encrypted, never shown | - | No |
| `--body-file <path>` | File with the request body; stored encrypted | - | No |
| `--json` | Output in JSON format | - | No |

### `monitors update-target`

Change a monitor of a target outside Temps; omitted flags keep their value

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--project-id <id>` | Project ID | - | Yes |
| `--monitor-id <id>` | Monitor ID | - | Yes |
| `--kind <kind>` | Change the check kind (pass the check flags for it) | - | No |
| `--target <target>` | New target | - | No |
| `-n, --name <name>` | New name | - | No |
| `-i, --interval <seconds>` | Check interval in seconds | - | No |
| `--keyword-absent` | Fail when --keyword is present instead of missing | - | No |
| `--pause` | Stop checking | - | No |
| `--resume` | Start checking again | - | No |
| `--from-nodes` | Also check from online worker nodes | - | No |
| `--no-from-nodes` | Check from this server only | - | No |
| `--failure-threshold <n>` | Failed checks in a row before an outage opens, 1 to 10 (1 is the default) | - | No |
| `--method <method>` | HTTP method (default GET) | - | No |
| `--expect-status <codes>` | Codes or classes counted as up, e.g. 200,204 or 2xx (default 2xx or 3xx) | - | No |
| `--keyword <text>` | Text the response body must contain (first 256 KiB; never stored) | - | No |
| `--degraded-after-ms <ms>` | Slower than this is degraded (http, tcp) | - | No |
| `--warn-days <days>` | Degraded when the certificate expires within this many days (tls, default 14) | - | No |
| `--record <type>` | DNS record type: A, AAAA, CNAME, MX, TXT, NS (default A) | - | No |
| `--expect <values>` | Comma-separated DNS values; any match is up (default: any answer) | - | No |
| `--header-file <path>` | File of "Name: value" request headers; stored encrypted, never shown | - | No |
| `--body-file <path>` | File with the request body; stored encrypted | - | No |
| `--json` | Output in JSON format | - | No |

### `monitors locations`

List where monitors checked from worker nodes are checked from

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--project-id <id>` | Project ID | - | Yes |
| `--json` | Output in JSON format | - | No |

### `monitors show`

Show monitor details and current status

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--id <id>` | Monitor ID | - | Yes |
| `--json` | Output in JSON format | - | No |

### `monitors remove` (alias: `rm`)

Delete a monitor

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--id <id>` | Monitor ID | - | Yes |
| `-f, --force` | Skip confirmation | - | No |
| `-y, --yes` | Skip confirmation prompts (alias for --force) | - | No |

### `monitors status`

Get current status — all monitors for a project, or a single monitor by ID

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--id <id>` | Monitor ID (omit to show all monitors for the project) | - | No |
| `-p, --project <slug>` | Project slug (auto-detected from .temps/config.json or TEMPS_PROJECT) | - | No |
| `--json` | Output in JSON format | - | No |

### `monitors history`

Get monitor uptime history

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--id <id>` | Monitor ID | - | Yes |
| `--json` | Output in JSON format | - | No |
| `--days <days>` | Number of days to show | `7` | No |

## `webhooks` (alias: `hooks`)

Manage webhooks for project events

**Subcommands:**

- `list` (`ls`) - List all webhooks for a project
- `create` (`add`) - Create a new webhook for a project
- `show` - Show webhook details
- `update` - Update a webhook
- `remove` (`rm`) - Delete a webhook
- `enable` - Enable a webhook
- `disable` - Disable a webhook
- `events` - List available webhook event types
- `deliveries` - Manage webhook deliveries

### `webhooks list` (alias: `ls`)

List all webhooks for a project

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--project-id <id>` | Project ID | - | Yes |
| `--json` | Output in JSON format | - | No |
| `--page <n>` | Query parameter page | - | No |
| `--page-size <n>` | Webhooks per page (max 100) | - | No |
| `--sort-by <value>` | Sort column (default created_at) | - | No |
| `--sort-order <value>` | Sort direction (one of: asc, desc) | - | No |

### `webhooks create` (alias: `add`)

Create a new webhook for a project

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--project-id <id>` | Project ID | - | Yes |
| `-u, --url <url>` | Webhook URL | - | No |
| `-e, --events <events>` | Comma-separated event types (or "all" for all events) | - | No |
| `-s, --secret <secret>` | Webhook secret for signature verification | - | No |
| `-y, --yes` | Skip confirmation prompts (for automation) | - | No |
| `--secret-file <path>` | Read the webhook signing secret from a file (- reads stdin) instead of --secret | - | No |
| `--secret-stdin` | Read the webhook signing secret from stdin instead of --secret | - | No |
| `--trim-trailing-newline` | Drop exactly one trailing newline (\n or \r\n) from a value read from a file or stdin (kept byte-for-byte by default) | - | No |

### `webhooks show`

Show webhook details

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--project-id <id>` | Project ID | - | Yes |
| `--webhook-id <id>` | Webhook ID | - | Yes |
| `--json` | Output in JSON format | - | No |

### `webhooks update`

Update a webhook

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--project-id <id>` | Project ID | - | Yes |
| `--webhook-id <id>` | Webhook ID | - | Yes |
| `-u, --url <url>` | New webhook URL | - | No |
| `-e, --events <events>` | Comma-separated event types (or "all" for all events) | - | No |
| `-s, --secret <secret>` | New webhook secret for signature verification | - | No |
| `--secret-file <path>` | Read the webhook signing secret from a file (- reads stdin) instead of --secret | - | No |
| `--secret-stdin` | Read the webhook signing secret from stdin instead of --secret | - | No |
| `--trim-trailing-newline` | Drop exactly one trailing newline (\n or \r\n) from a value read from a file or stdin (kept byte-for-byte by default) | - | No |

### `webhooks remove` (alias: `rm`)

Delete a webhook

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--project-id <id>` | Project ID | - | Yes |
| `--webhook-id <id>` | Webhook ID | - | Yes |
| `-f, --force` | Skip confirmation | - | No |
| `-y, --yes` | Skip confirmation prompts (alias for --force) | - | No |

### `webhooks enable`

Enable a webhook

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--project-id <id>` | Project ID | - | Yes |
| `--webhook-id <id>` | Webhook ID | - | Yes |

### `webhooks disable`

Disable a webhook

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--project-id <id>` | Project ID | - | Yes |
| `--webhook-id <id>` | Webhook ID | - | Yes |

### `webhooks events`

List available webhook event types

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--json` | Output in JSON format | - | No |

### `webhooks deliveries`

Manage webhook deliveries

**Subcommands:**

- `list` (`ls`) - List deliveries for a webhook
- `show` - Show delivery details
- `retry` - Retry a failed delivery

#### `webhooks deliveries list` (alias: `ls`)

List deliveries for a webhook

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--project-id <id>` | Project ID | - | Yes |
| `--webhook-id <id>` | Webhook ID | - | Yes |
| `--limit <n>` | Number of deliveries to return (default: 50) | - | No |
| `--json` | Output in JSON format | - | No |

#### `webhooks deliveries show`

Show delivery details

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--project-id <id>` | Project ID | - | Yes |
| `--webhook-id <id>` | Webhook ID | - | Yes |
| `--delivery-id <id>` | Delivery ID | - | Yes |
| `--json` | Output in JSON format | - | No |

#### `webhooks deliveries retry`

Retry a failed delivery

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--project-id <id>` | Project ID | - | Yes |
| `--webhook-id <id>` | Webhook ID | - | Yes |
| `--delivery-id <id>` | Delivery ID | - | Yes |

## `containers` (alias: `cts`)

Manage project containers in environments

**Subcommands:**

- `list` (`ls`) - List containers in an environment, or across all environments if -e omitted
- `show` - Show container details
- `start` - Start a stopped container
- `stop` - Stop a running container
- `restart` - Restart a container
- `history` - List containers that have run in an environment, including ones replaced by a later redeploy; every currently-running container is always included
- `metrics` - Get container resource metrics (all containers if no container ID specified)

### `containers list` (alias: `ls`)

List containers in an environment, or across all environments if -e omitted

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `-p, --project-id <id>` | Project ID | - | Yes |
| `-e, --environment-id <id>` | Environment ID (optional - lists all environments if omitted) | - | No |
| `--json` | Output in JSON format | - | No |

### `containers show`

Show container details

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `-p, --project-id <id>` | Project ID | - | Yes |
| `-e, --environment-id <id>` | Environment ID | - | Yes |
| `-c, --container-id <id>` | Container ID | - | Yes |
| `--json` | Output in JSON format | - | No |

### `containers start`

Start a stopped container

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `-p, --project-id <id>` | Project ID | - | Yes |
| `-e, --environment-id <id>` | Environment ID | - | Yes |
| `-c, --container-id <id>` | Container ID | - | Yes |

### `containers stop`

Stop a running container

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `-p, --project-id <id>` | Project ID | - | Yes |
| `-e, --environment-id <id>` | Environment ID | - | Yes |
| `-c, --container-id <id>` | Container ID | - | Yes |
| `-f, --force` | Skip confirmation | - | No |

### `containers restart`

Restart a container

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `-p, --project-id <id>` | Project ID | - | Yes |
| `-e, --environment-id <id>` | Environment ID | - | Yes |
| `-c, --container-id <id>` | Container ID | - | Yes |

### `containers history`

List containers that have run in an environment, including ones replaced by a later redeploy; every currently-running container is always included

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `-p, --project-id <id>` | Project ID | - | Yes |
| `-e, --environment-id <id>` | Environment ID | - | Yes |
| `-d, --deployment-id <id>` | Only list containers belonging to this deployment | - | No |
| `-l, --limit <count>` | Max REPLACED container rows to return on top of the running ones, newest first (default 20, max 100) | - | No |
| `--json` | Output in JSON format | - | No |

### `containers metrics`

Get container resource metrics (all containers if no container ID specified)

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `-p, --project-id <id>` | Project ID | - | Yes |
| `-e, --environment-id <id>` | Environment ID | - | Yes |
| `-c, --container-id <id>` | Container ID (optional - shows all if not specified) | - | No |
| `--json` | Output in JSON format | - | No |
| `-w, --watch` | Watch mode - continuously update metrics | - | No |
| `-i, --interval <seconds>` | Refresh interval in seconds (default: 2) | `2` | No |

## `nodes`

Worker nodes and workload placement

**Subcommands:**

- `capability` - Show whether this install can run workloads at all — local workloads plus joined worker nodes — so a deploy that could never be scheduled is visible before it is queued
- `transport` - Show which nodes the control plane reaches without mutual TLS and whether the shared join token is still accepted, with the setting that closes each
- `mesh` - WireGuard mesh: lets nodes that only share the internet with the control plane join it, encrypted. Shows whether it is on and how each node is connected
- `pair` - Pair nodes this control plane dials: for a control plane nodes cannot reach (a laptop, a server behind NAT). Lists recent pairings and their progress
- `ssh` - Add servers over SSH: the control plane logs in, installs temps if needed, pairs the server and starts its agent. Lists recent ones and their progress
- `resources` - What the scheduler keeps for the OS and Temps on a node, and whether a placement that does not fit the remaining capacity is refused
- `state-status` - Show the workload plane's desired-state stream: whether it runs here, its lag and counters
- `host-policy` - Show what each machine's host policy file refuses whatever the API is asked. Read-only: edit the file on the machine and restart Temps there to change it
- `list` (`ls`) - List the nodes of the cluster with the ids the other node commands take
- `show` - Show one node: status, addresses, labels and capacity
- `approve-labels` - Approve the scheduling labels a worker asks for (it asks with `temps agent labels`)
- `containers` - List the containers running on a node
- `drain` - Stop scheduling on a node and move its replicas elsewhere (redeploys the affected environments)
- `undrain` - Let a drained node accept new deployments again
- `remove` (`rm`) - Remove a drained node from the cluster and from every placement that targets it
- `build-limits` - Show a worker node's build limits, or change them with flags
- `public-ingress` - Show or change whether a node serves public HTTP(S) traffic itself, and on which ports and addresses
- `workload-mode` - Show an environment's workload mode, or set it (legacy, shadow, enforce); operator-only

### `nodes capability`

Show whether this install can run workloads at all — local workloads plus joined worker nodes — so a deploy that could never be scheduled is visible before it is queued

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--json` | Output in JSON format | - | No |

### `nodes transport`

Show which nodes the control plane reaches without mutual TLS and whether the shared join token is still accepted, with the setting that closes each

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--json` | Output in JSON format | - | No |

### `nodes mesh`

WireGuard mesh: lets nodes that only share the internet with the control plane join it, encrypted. Shows whether it is on and how each node is connected

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--json` | Output in JSON format | - | No |

**Subcommands:**

- `enable` - Turn the WireGuard mesh on. The control plane and every agent move onto it within a minute; it can be turned off again only while no node is on it
- `disable` - Turn the WireGuard mesh off. Refused, with the reason, while a node is on it, a pairing is in progress or the cluster network runs over it. The control plane stops tending its end; the interface itself goes away when `temps serve` restarts
- `hub` - Mesh hub: a member that relays between members that cannot reach each other (two nodes behind NAT). Shows the hub and every pair it carries
- `doctor` - Check the mesh from the control plane: its end, every node link and every pairing in progress, each failure with what fixes it. Exits 1 when a check fails. For a node's own end, run `temps doctor mesh` on it

#### `nodes mesh enable`

Turn the WireGuard mesh on. The control plane and every agent move onto it within a minute; it can be turned off again only while no node is on it

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--cidr <cidr>` | Mesh address pool (private IPv4, clear of the compute pool) | - | No |
| `--port <port>` | UDP port every node must accept from the others | - | No |
| `--node-api-port <port>` | TCP port nodes reach this control plane on over the mesh (default: the mesh port) | - | No |
| `-y, --yes` | Skip the confirmation prompt (for automation) | - | No |
| `--json` | Output in JSON format | - | No |

#### `nodes mesh disable`

Turn the WireGuard mesh off. Refused, with the reason, while a node is on it, a pairing is in progress or the cluster network runs over it. The control plane stops tending its end; the interface itself goes away when `temps serve` restarts

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `-y, --yes` | Skip the confirmation prompt (for automation) | - | No |
| `--json` | Output in JSON format | - | No |

#### `nodes mesh hub`

Mesh hub: a member that relays between members that cannot reach each other (two nodes behind NAT). Shows the hub and every pair it carries

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--json` | Output in JSON format | - | No |

**Subcommands:**

- `set` - Make <member> the hub: control-plane, or a node name. Pairs that never connect move onto it within a few minutes. The hub can read the traffic it relays: pick your own machine
- `unset` - Remove the hub: relayed pairs go back to trying the direct path

##### `nodes mesh hub set <member>`

Make <member> the hub: control-plane, or a node name. Pairs that never connect move onto it within a few minutes. The hub can read the traffic it relays: pick your own machine

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `-y, --yes` | Skip the confirmation prompt (for automation) | - | No |
| `--json` | Output in JSON format | - | No |

##### `nodes mesh hub unset`

Remove the hub: relayed pairs go back to trying the direct path

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `-y, --yes` | Skip the confirmation prompt (for automation) | - | No |
| `--json` | Output in JSON format | - | No |

#### `nodes mesh doctor`

Check the mesh from the control plane: its end, every node link and every pairing in progress, each failure with what fixes it. Exits 1 when a check fails. For a node's own end, run `temps doctor mesh` on it

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--json` | Output in JSON format | - | No |

### `nodes pair`

Pair nodes this control plane dials: for a control plane nodes cannot reach (a laptop, a server behind NAT). Lists recent pairings and their progress

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--json` | Output in JSON format | - | No |

**Subcommands:**

- `create` - Start pairing the node at --address. Prints the one command to run on it; the control plane then dials it on the mesh port until it answers (30 minutes)
- `cancel` - Cancel a pending pairing: its command stops working and its address is released

#### `nodes pair create`

Start pairing the node at --address. Prints the one command to run on it; the control plane then dials it on the mesh port until it answers (30 minutes)

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--address <ip[:port]>` | The node's public IP (and mesh port, if not the default) | - | Yes |
| `--name <name>` | Name the node registers under (default: worker-<random>) | - | No |
| `--json` | Output in JSON format (includes the command, which holds a secret) | - | No |

#### `nodes pair cancel <id>`

Cancel a pending pairing: its command stops working and its address is released

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `-y, --yes` | Skip the confirmation prompt (for automation) | - | No |
| `--json` | Output in JSON format | - | No |

### `nodes ssh`

Add servers over SSH: the control plane logs in, installs temps if needed, pairs the server and starts its agent. Lists recent ones and their progress

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--page <n>` | Page to show (default 1) | - | No |
| `--per-page <n>` | Servers per page (default 20, max 100) | - | No |
| `--json` | Output in JSON format | - | No |

**Subcommands:**

- `add` - Add the server at --host. Shows its SSH host key to confirm first (or pass --host-key). Credentials are used for this enrollment only and never stored
- `host-key` - Read the SSH host key of the server at --host, to verify it before `nodes ssh add --host-key`. Nothing is logged in to or changed
- `show` - Show one enrollment: its progress and the log with the server output

#### `nodes ssh add`

Add the server at --host. Shows its SSH host key to confirm first (or pass --host-key). Credentials are used for this enrollment only and never stored

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--host <host>` | Hostname or IP address of the server | - | Yes |
| `--port <port>` | SSH port | `22` | No |
| `--user <user>` | User to log in as: root, or a user with sudo | `root` | No |
| `--identity-file <path>` | Log in with this private key | - | No |
| `--ask-passphrase` | Prompt for the private key passphrase | - | No |
| `--passphrase-stdin` | Read the private key passphrase from stdin (not with --password-stdin) | - | No |
| `--password-stdin` | Read the password from stdin (default: prompt for it) | - | No |
| `--host-key <fingerprint>` | The SHA256:… host key fingerprint you verified (see `nodes ssh host-key`) | - | No |
| `--name <name>` | Name the node registers under (default: worker-<random>) | - | No |
| `--node-address <ip[:port]>` | The server's public address for WireGuard, if not the one SSH connects to | - | No |
| `--no-wait` | Return once started instead of following the progress | - | No |
| `--json` | Output in JSON format | - | No |

#### `nodes ssh host-key`

Read the SSH host key of the server at --host, to verify it before `nodes ssh add --host-key`. Nothing is logged in to or changed

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--host <host>` | Hostname or IP address of the server | - | Yes |
| `--port <port>` | SSH port | `22` | No |
| `--json` | Output in JSON format | - | No |

#### `nodes ssh show <id>`

Show one enrollment: its progress and the log with the server output

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--json` | Output in JSON format | - | No |

### `nodes resources`

What the scheduler keeps for the OS and Temps on a node, and whether a placement that does not fit the remaining capacity is refused

**Subcommands:**

- `show` - Show a node's reservation and resource policy (node id; 0 or "control-plane" for the control plane)
- `set` - Change a node's resource policy or reservation. Giving only one of --reserve-cpu and --reserve-memory keeps the node's current value for the other

#### `nodes resources show <node>`

Show a node's reservation and resource policy (node id; 0 or "control-plane" for the control plane)

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--json` | Output in JSON format | - | No |

#### `nodes resources set <node>`

Change a node's resource policy or reservation. Giving only one of --reserve-cpu and --reserve-memory keeps the node's current value for the other

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--policy <policy>` | best_effort (reservations not checked) or enforced (placements that do not fit are refused) | - | No |
| `--reserve-cpu <millis>` | CPU kept for the OS and Temps, in millicores (1000 = one core) | - | No |
| `--reserve-memory <mb>` | Memory kept for the OS and Temps, in MB | - | No |
| `--reset-reserved` | Go back to the default reservation for the node's role | - | No |
| `--json` | Output in JSON format | - | No |

### `nodes state-status`

Show the workload plane's desired-state stream: whether it runs here, its lag and counters

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--json` | Output in JSON format | - | No |

### `nodes host-policy`

Show what each machine's host policy file refuses whatever the API is asked. Read-only: edit the file on the machine and restart Temps there to change it

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--json` | Output in JSON format | - | No |

### `nodes list` (alias: `ls`)

List the nodes of the cluster with the ids the other node commands take

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--json` | Output in JSON format | - | No |

### `nodes show <node-id>`

Show one node: status, addresses, labels and capacity

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--json` | Output in JSON format | - | No |

### `nodes approve-labels <node-id>`

Approve the scheduling labels a worker asks for (it asks with `temps agent labels`)

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `-y, --yes` | Approve whatever it asks for now, without showing it first | - | No |
| `--json` | Output in JSON format | - | No |

### `nodes containers <node-id>`

List the containers running on a node

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--json` | Output in JSON format | - | No |

### `nodes drain <node-id>`

Stop scheduling on a node and move its replicas elsewhere (redeploys the affected environments)

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--status` | Only show drain progress | - | No |
| `-y, --yes` | Do not ask for confirmation | - | No |
| `--json` | Output in JSON format | - | No |

### `nodes undrain <node-id>`

Let a drained node accept new deployments again

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--json` | Output in JSON format | - | No |

### `nodes remove <node-id>` (alias: `rm`)

Remove a drained node from the cluster and from every placement that targets it

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--force` | Remove even if the node is not drained (its containers are not moved first) | - | No |
| `-y, --yes` | Do not ask for confirmation | - | No |
| `--json` | Output in JSON format | - | No |

### `nodes build-limits <node-id>`

Show a worker node's build limits, or change them with flags

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--timeout <seconds>` | Longest a build may run | - | No |
| `--concurrency <n>` | Builds that may run at once | - | No |
| `--queue-wait <seconds>` | Longest a build may wait for a slot | - | No |
| `--json` | Output in JSON format | - | No |

### `nodes public-ingress <node-id>`

Show or change whether a node serves public HTTP(S) traffic itself, and on which ports and addresses

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--enable` | Serve public traffic on this node | - | No |
| `--disable` | Stop serving public traffic on this node | - | No |
| `--http-port <port>` | HTTP port to listen on | - | No |
| `--https-port <port>` | HTTPS port to listen on | - | No |
| `--listen-address <addr>` | Local address to bind ("" for automatic) | - | No |
| `--public-address <addr>` | Address DNS points at ("" for the listen address) | - | No |
| `--lease <duration>` | How long it keeps serving without the control plane: 5m to 30d, or default (7d) | - | No |
| `--toggle-only` | Only flip enabled with --enable/--disable, without saving ports or addresses | - | No |
| `--check` | Check from the control plane that the node answers on its public address | - | No |
| `-y, --yes` | Do not ask before disabling | - | No |
| `--json` | Output in JSON format | - | No |

### `nodes workload-mode <environment-id> [mode]`

Show an environment's workload mode, or set it (legacy, shadow, enforce); operator-only

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `-y, --yes` | Do not ask before changing it | - | No |
| `--json` | Output in JSON format | - | No |

## `flags` (alias: `flag`)

Manage feature flags (runtime config that changes without a redeploy)

**Subcommands:**

- `list` (`ls`) - List feature flags
- `get` - Show a feature flag and its per-environment values
- `create` - Create a feature flag
- `update` - Update a flag definition (default value, description, visibility)
- `rules` - Targeting rules: serve a different value to some users, or to a percentage of them
- `evaluate` (`eval`) - Show what a user would get, and why, in one environment
- `reshuffle` - Draw new rollout buckets for every rollout and split of this flag (never during an experiment)
- `set` - Set a flag value in one environment
- `clear` - Clear a flag override so the environment inherits the default
- `disable` - Kill switch: serve the default in this environment, ignoring any override
- `enable` - Re-enable a flag in this environment after a kill switch
- `restore` - Restore an archived flag
- `archive` - Archive a flag (callers fall back to their own default)

### `flags list` (alias: `ls`)

List feature flags

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `-p, --project <project>` | Project slug or ID | - | No |
| `-e, --environment <name>` | Show values for this environment | - | No |
| `--include-archived` | Include archived flags | - | No |
| `--page <n>` | Page number (default: 1) | - | No |
| `--page-size <n>` | Items per page (default: 20, max: 100) | - | No |
| `--json` | Output in JSON format | - | No |

### `flags get <key>`

Show a feature flag and its per-environment values

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `-p, --project <project>` | Project slug or ID | - | No |
| `--json` | Output in JSON format | - | No |

### `flags create <key>`

Create a feature flag

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `-p, --project <project>` | Project slug or ID | - | No |
| `-t, --type <type>` | Value type: bool, string, number, or json | - | Yes |
| `-d, --default <value>` | Default value, served when nothing more specific applies | - | Yes |
| `--description <text>` | What this flag controls | - | No |
| `--client-visible` | Allow this flag to be exposed to browsers (default: server-only) | - | No |
| `--json` | Output in JSON format | - | No |

### `flags update <key>`

Update a flag definition (default value, description, visibility)

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `-p, --project <project>` | Project slug or ID | - | No |
| `-d, --default <value>` | New default value | - | No |
| `--description <text>` | New description | - | No |
| `--client-visible` | Expose this flag to browsers | - | No |
| `--no-client-visible` | Make this flag server-only | - | No |
| `--variants <json\|@file>` | Replace the variants, as a JSON array of {key, value, description?} (or @path to a file) | - | No |
| `--exposure-rate <percent>` | Share of visitors (0-100) whose browser records a flag_exposure event; 0 turns it off | - | No |
| `--json` | Output in JSON format | - | No |

### `flags rules`

Targeting rules: serve a different value to some users, or to a percentage of them

**Subcommands:**

- `list` (`ls`) - Show the ordered rules of a flag in one environment
- `set` - Replace the rules of a flag in one environment, from a JSON array (or @path to a file, or - for stdin)
- `clear` - Remove every rule of a flag in one environment

#### `flags rules list <key>` (alias: `ls`)

Show the ordered rules of a flag in one environment

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `-p, --project <project>` | Project slug or ID | - | No |
| `-e, --environment <name>` | Environment name or slug | - | Yes |
| `--json` | Output the rules as JSON (the format `rules set` reads) | - | No |

#### `flags rules set <key> <rules>`

Replace the rules of a flag in one environment, from a JSON array (or @path to a file, or - for stdin)

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `-p, --project <project>` | Project slug or ID | - | No |
| `-e, --environment <name>` | Environment name or slug | - | Yes |
| `--json` | Output in JSON format | - | No |

#### `flags rules clear <key>`

Remove every rule of a flag in one environment

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `-p, --project <project>` | Project slug or ID | - | No |
| `-e, --environment <name>` | Environment name or slug | - | Yes |

### `flags evaluate <key>` (alias: `eval`)

Show what a user would get, and why, in one environment

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `-p, --project <project>` | Project slug or ID | - | No |
| `-e, --environment <name>` | Environment name or slug | - | Yes |
| `-s, --subject <key>` | Bucketing subject, e.g. a user id | - | No |
| `-a, --attr <name=value>` | Targeting attribute (repeatable) | `` | No |
| `--json` | Output in JSON format | - | No |

### `flags reshuffle <key>`

Draw new rollout buckets for every rollout and split of this flag (never during an experiment)

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `-p, --project <project>` | Project slug or ID | - | No |
| `-y, --yes` | Skip the confirmation | - | No |

### `flags set <key> <value>`

Set a flag value in one environment

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `-p, --project <project>` | Project slug or ID | - | No |
| `-e, --environment <name>` | Environment name or slug | - | Yes |
| `--json` | Output in JSON format | - | No |

### `flags clear <key>`

Clear a flag override so the environment inherits the default

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `-p, --project <project>` | Project slug or ID | - | No |
| `-e, --environment <name>` | Environment name or slug | - | Yes |

### `flags disable <key>`

Kill switch: serve the default in this environment, ignoring any override

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `-p, --project <project>` | Project slug or ID | - | No |
| `-e, --environment <name>` | Environment name or slug | - | Yes |

### `flags enable <key>`

Re-enable a flag in this environment after a kill switch

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `-p, --project <project>` | Project slug or ID | - | No |
| `-e, --environment <name>` | Environment name or slug | - | Yes |

### `flags restore <key>`

Restore an archived flag

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `-p, --project <project>` | Project slug or ID | - | No |

### `flags archive <key>`

Archive a flag (callers fall back to their own default)

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `-p, --project <project>` | Project slug or ID | - | No |
| `--purge` | Delete an already archived flag for good, freeing its key | - | No |
| `-y, --yes` | Skip the confirmation for --purge | - | No |

## `data`

Browse the data inside a service (tables, collections, keys, objects) — read-only

**Subcommands:**

- `info` - Show what a service supports and how its containers nest
- `containers` (`databases`) - List top-level containers (databases, or buckets for S3)
- `tables` (`entities`) - List tables, collections, keys or objects in a container
- `schema` (`columns`) - Show an entity's columns, types and row count
- `rows` (`select`) - Read rows from an entity

### `data info <service>`

Show what a service supports and how its containers nest

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--json` | Output in JSON format | - | No |

### `data containers <service>` (alias: `databases`)

List top-level containers (databases, or buckets for S3)

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--path <path>` | List containers nested under this path instead of the root | - | No |
| `--json` | Output in JSON format | - | No |

### `data tables <service>` (alias: `entities`)

List tables, collections, keys or objects in a container

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--path <path>` | Container path, slash-separated (e.g. mydb/public) | - | Yes |
| `--limit <n>` | Maximum entities to return (default: 100) | - | No |
| `--next-token <token>` | Continue from the next_token of a previous page | - | No |
| `--json` | Output in JSON format | - | No |

### `data schema <service> <entity>` (alias: `columns`)

Show an entity's columns, types and row count

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--path <path>` | Container path, slash-separated (e.g. mydb/public) | - | Yes |
| `--json` | Output in JSON format | - | No |

### `data rows <service> <entity>` (alias: `select`)

Read rows from an entity

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--path <path>` | Container path, slash-separated (e.g. mydb/public) | - | Yes |
| `--filter <json>` | Backend-specific filter as JSON (SQL: '{"where":"id > 5"}'). See: temps data info <service> | - | No |
| `--limit <n>` | Maximum rows to return (default: 20) | - | No |
| `--offset <n>` | Rows to skip (default: 0) | - | No |
| `--sort-by <field>` | Field to sort by | - | No |
| `--sort-order <order>` | asc or desc (default: asc) | - | No |
| `--json` | Output in JSON format | - | No |

## `analytics` (alias: `stats`)

View project analytics

**Subcommands:**

- `keys` - Manage analytics ingest keys (pa_...) for apps Temps does not deploy
- `conversions` (`goals`) - Conversion goals: events or pages that count as success
- `identity` - Whether visitors are recognised by a stored id or tracked cookieless, and who may identify them
- `persons` - Find a person and read their profile and history across visitors
- `capabilities` - Which analytics answers this project can give now, and what to set up for the rest
- `impact` - Did a deployment, flag change, alarm or instant move visitors, conversion, bounce, errors, latency or revenue?
- `deploy-impact` - Recent deployments, newest first, each with its impact on one metric
- `drop-off` - Why sessions leave a funnel at a step: errors, latency, browsers and devices compared
- `error-impact` - Errors ranked by the paying customers, persons and visitors they reach, with revenue at risk
- `page-speed` - Whether visitors with slow page loads (LCP) convert less, per page
- `experiments` - A/B tests on a flag's variants: results and safety checks that can stop them
- `ai-cost` - AI gateway cost per customer and per plan, against what they pay (requests tagged 'user:<user id>')
- `incident-impact` - Visitors, conversions and revenue an alarm or incident cost, against the same hours of earlier weeks
- `what-changed` - Why a metric moved: deploys, flag changes, incidents, errors, routes and channels ranked as causes
- `compare` - Visitors, sessions, page views and bounce rate against the previous period of the same length
- `retention` - Weekly cohorts and the share of visitors returning each week after
- `saved` - Analytics questions kept to run again, each with the path that answers it now
- `export` - Download events, a breakdown or a funnel as CSV
- `overview` (`o`) - Show analytics dashboard overview
- `top` - Show breakdown by dimension: pages, referrers, browsers, os, devices, countries, regions, cities, channels, events, languages, utm_source, utm_medium, utm_campaign
- `outbound` - Show the outbound links visitors clicked (outbound_click events)
- `downloads` - Show the files visitors downloaded (file_download events)
- `not-found` - Show pages visitors could not find: 404s Temps answered and not_found events
- `funnels` - Show funnel conversion metrics for all funnels
- `performance` (`speed`) - Show real-user Web Vitals and optional dimension breakdowns
- `ai-agents` - Show AI crawler / provider breakdown (web /analytics/ai-agents)
- `ai-pages` - Show pages crawled by AI agents, with distinct-agent counts
- `ai-page` - Show which agents/providers crawled a single page (e.g. /docs)
- `api-overview` - Show API traffic timeseries (requests, errors, latency) from /api-analytics/timeseries
- `api-routes` - Show top API routes by request count from /api-analytics/routes
- `api-callers` - Show top API callers by client IP from /api-analytics/callers
- `api-ip` - Show routes called by one client IP with latency and error analytics
- `api-path` - Show client IPs calling one path with latency and error analytics
- `api-query` - Run a typed multi-dimensional API traffic aggregation
- `api-summary` - Show an AI-generated summary of API traffic from /api-analytics/summary (requires AI Assistance to be configured and enabled on the project)
- `enrich` - Attach identity or attributes to a visitor (merges into custom_data; a null value removes a key)
- `identify` - Label a visitor with your app's user id, as your backend would (browser identify cannot replace it)

### `analytics keys`

Manage analytics ingest keys (pa_...) for apps Temps does not deploy

**Subcommands:**

- `get` - Show one analytics ingest key
- `list` (`ls`) - List analytics ingest keys for a project
- `create` (`add`) - Mint a new analytics ingest key
- `update` - Update an ingest key's label, origin allowlist, or rate limit
- `rotate` - Replace an ingest key value, keeping the same row and scope
- `revoke` - Revoke (deactivate) an analytics ingest key

#### `analytics keys get <key-id>`

Show one analytics ingest key

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `-p, --project <slug-or-id>` | Project slug or ID (default: the linked project) | - | No |
| `--json` | Output in JSON format | - | No |

#### `analytics keys list` (alias: `ls`)

List analytics ingest keys for a project

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `-p, --project <project>` | Project slug or ID | - | No |
| `--page <n>` | Page number (default: 1) | - | No |
| `--page-size <n>` | Items per page (default: 20, max: 100) | - | No |
| `--json` | Output in JSON format | - | No |

#### `analytics keys create` (alias: `add`)

Mint a new analytics ingest key

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `-p, --project <project>` | Project slug or ID | - | No |
| `-n, --name <name>` | Operator-facing label for the key | - | No |
| `--environment-id <id>` | Scope the key to one environment (omit for a project-wide key) | - | No |
| `--allowed-origins <origins...>` | Browser origins allowed to use this key (omit to allow any origin) | - | No |
| `--rate-limit <n>` | Requests per minute (omit for the server default; 0 or less for unlimited) | - | No |
| `-y, --yes` | Skip confirmation prompts (for automation) | - | No |
| `--json` | Output in JSON format | - | No |

#### `analytics keys update`

Update an ingest key's label, origin allowlist, or rate limit

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `-p, --project <project>` | Project slug or ID | - | No |
| `--key-id <id>` | Analytics ingest key ID | - | Yes |
| `-n, --name <name>` | New operator-facing label | - | No |
| `--allowed-origins <origins...>` | Replace the origin allowlist with these origins | - | No |
| `--clear-origins` | Clear the origin allowlist (allow any origin) | - | No |
| `--rate-limit <n>` | New requests-per-minute limit | - | No |
| `--clear-rate-limit` | Clear the rate limit (unlimited) | - | No |
| `--json` | Output in JSON format | - | No |

#### `analytics keys rotate`

Replace an ingest key value, keeping the same row and scope

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `-p, --project <project>` | Project slug or ID | - | No |
| `--key-id <id>` | Analytics ingest key ID | - | Yes |
| `-f, --force` | Skip confirmation | - | No |
| `-y, --yes` | Skip confirmation (alias for --force) | - | No |
| `--json` | Output in JSON format | - | No |

#### `analytics keys revoke`

Revoke (deactivate) an analytics ingest key

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `-p, --project <project>` | Project slug or ID | - | No |
| `--key-id <id>` | Analytics ingest key ID | - | Yes |
| `-f, --force` | Skip confirmation | - | No |
| `-y, --yes` | Skip confirmation (alias for --force) | - | No |

### `analytics conversions` (alias: `goals`)

Conversion goals: events or pages that count as success

**Subcommands:**

- `list` - List conversions with visitors, rate and revenue in a period
- `create` - Define a conversion
- `update` - Replace a conversion's definition
- `delete` - Delete a conversion (recorded events are kept)
- `breakdown` - Where the visitors who converted came from

#### `analytics conversions list`

List conversions with visitors, rate and revenue in a period

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `-p, --project <project>` | Project slug or ID | - | No |
| `--period <period>` | Time period: today, <n>h, <n>d, <n>m (e.g. 7d, 30d, 3m) | `30d` | No |
| `--json` | Output in JSON format | - | No |
| `--environment-id <n>` | Only this environment of the project (an ID) | - | No |

#### `analytics conversions create`

Define a conversion

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `-p, --project <project>` | Project slug or ID | - | No |
| `-n, --name <name>` | Name shown in reports, e.g. Signup | - | No |
| `--event <name>` | Count this event, e.g. signup | - | No |
| `--page <path>` | Count visits to this path; * matches anything, e.g. /docs/* | - | No |
| `--property <key=value>` | Only events whose property has this value, e.g. plan=pro | - | No |
| `--revenue-property <key>` | Event property holding the amount, e.g. amount | - | No |
| `--currency <code>` | ISO 4217 currency of the amount, e.g. EUR | - | No |
| `--json` | Output in JSON format | - | No |

#### `analytics conversions update`

Replace a conversion's definition

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `-p, --project <project>` | Project slug or ID | - | No |
| `--goal-id <id>` | Conversion ID (see list) | - | Yes |
| `-n, --name <name>` | Name shown in reports, e.g. Signup | - | No |
| `--event <name>` | Count this event, e.g. signup | - | No |
| `--page <path>` | Count visits to this path; * matches anything, e.g. /docs/* | - | No |
| `--property <key=value>` | Only events whose property has this value, e.g. plan=pro | - | No |
| `--revenue-property <key>` | Event property holding the amount, e.g. amount | - | No |
| `--currency <code>` | ISO 4217 currency of the amount, e.g. EUR | - | No |
| `--json` | Output in JSON format | - | No |

#### `analytics conversions delete`

Delete a conversion (recorded events are kept)

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `-p, --project <project>` | Project slug or ID | - | No |
| `--goal-id <id>` | Conversion ID (see list) | - | Yes |
| `-f, --force` | Skip confirmation | - | No |
| `-y, --yes` | Skip confirmation (alias for --force) | - | No |

#### `analytics conversions breakdown`

Where the visitors who converted came from

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `-p, --project <project>` | Project slug or ID | - | No |
| `--goal-id <id>` | Conversion ID (see list) | - | Yes |
| `--by <dimension>` | One of channel, referrer, utm_source, utm_medium, utm_campaign, page, country, device_type, browser, operating_system | `channel` | No |
| `--period <period>` | Time period: today, <n>h, <n>d, <n>m (e.g. 7d, 30d, 3m) | `30d` | No |
| `--limit <n>` | Rows (default: 10, max: 100) | - | No |
| `--json` | Output in JSON format | - | No |
| `--environment-id <n>` | Only this environment of the project (an ID) | - | No |

### `analytics identity`

Whether visitors are recognised by a stored id or tracked cookieless, and who may identify them

**Subcommands:**

- `show` - Show the identity mode, whether browser identify is accepted, and what they change
- `set` - Switch between persistent and cookieless tracking, or accept/refuse browser identify

#### `analytics identity show`

Show the identity mode, whether browser identify is accepted, and what they change

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `-p, --project <project>` | Project slug or ID | - | No |
| `--json` | Output in JSON format | - | No |

#### `analytics identity set`

Switch between persistent and cookieless tracking, or accept/refuse browser identify

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `-p, --project <project>` | Project slug or ID | - | No |
| `--mode <mode>` | One of persistent, cookieless | - | No |
| `--browser-identify <accept\|refuse>` | Whether identify() from the browser is applied; refuse leaves identify to the app's backend | - | No |
| `-y, --yes` | Skip confirmation | - | No |
| `--json` | Output in JSON format | - | No |

### `analytics persons`

Find a person and read their profile and history across visitors

**Subcommands:**

- `search` - Find persons by user id, email, name, plan or customer reference
- `show` - Show a person: traits, devices and how they first arrived
- `timeline` - What a person did, newest first: pages, events, conversions, errors, emails, payments
- `unlink` - Undo a wrong identify: the visitor stops belonging to the person it was identified as
- `delete` - Delete a person: every visitor of a user id, or one anonymous visitor, in the background
- `deletions` - List person deletion jobs, newest first
- `deletion` - Show one person deletion job: status and what it removed

#### `analytics persons search <query>`

Find persons by user id, email, name, plan or customer reference

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `-p, --project <project>` | Project slug or ID | - | No |
| `--field <field>` | One of any, user_id, email, name, plan, customer_ref (default any) | - | No |
| `--page <n>` | Page, from 1 | - | No |
| `--page-size <n>` | Results per page, 1 to 100 (default 20) | - | No |
| `--json` | Output in JSON format | - | No |

#### `analytics persons show`

Show a person: traits, devices and how they first arrived

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `-p, --project <project>` | Project slug or ID | - | No |
| `--user-id <id>` | The app's user id | - | No |
| `--visitor-id <id>` | A visitor id, for a person who never identified | - | No |
| `--json` | Output in JSON format | - | No |

#### `analytics persons timeline`

What a person did, newest first: pages, events, conversions, errors, emails, payments

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `-p, --project <project>` | Project slug or ID | - | No |
| `--user-id <id>` | The app's user id | - | No |
| `--visitor-id <id>` | A visitor id, for a person who never identified | - | No |
| `--start <iso>` | Window start (default 90 days before --end) | - | No |
| `--end <iso>` | Window end (default now) | - | No |
| `--cursor <cursor>` | Continue from a previous page | - | No |
| `--limit <n>` | Entries per page, 1 to 100 (default 20) | - | No |
| `--json` | Output in JSON format | - | No |

#### `analytics persons unlink <visitor-id>`

Undo a wrong identify: the visitor stops belonging to the person it was identified as

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `-p, --project <project>` | Project slug or ID | - | No |
| `--json` | Output in JSON format | - | No |

#### `analytics persons delete`

Delete a person: every visitor of a user id, or one anonymous visitor, in the background

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `-p, --project <project>` | Project slug or ID | - | No |
| `--user-id <id>` | The app's user id | - | No |
| `--visitor-id <id>` | One anonymous visitor | - | No |
| `-y, --yes` | Skip confirmation | - | No |
| `--json` | Output in JSON format | - | No |

#### `analytics persons deletions`

List person deletion jobs, newest first

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `-p, --project <project>` | Project slug or ID | - | No |
| `--page <n>` | Page, from 1 | - | No |
| `--page-size <n>` | Results per page, 1 to 100 (default 20) | - | No |
| `--json` | Output in JSON format | - | No |

#### `analytics persons deletion <deletion-id>`

Show one person deletion job: status and what it removed

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `-p, --project <project>` | Project slug or ID | - | No |
| `--json` | Output in JSON format | - | No |

### `analytics capabilities`

Which analytics answers this project can give now, and what to set up for the rest

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `-p, --project <project>` | Project slug or ID | - | No |
| `--json` | Output in JSON format | - | No |

### `analytics impact`

Did a deployment, flag change, alarm or instant move visitors, conversion, bounce, errors, latency or revenue?

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `-p, --project <project>` | Project slug or ID | - | No |
| `--deployment <id>` | A deployment: compared around when it became ready | - | No |
| `--flag-change <id>` | The audit log id of a feature flag change | - | No |
| `--alarm <id>` | An alarm: the after window is while it fired | - | No |
| `--at <iso>` | Any instant, ISO 8601 | - | No |
| `--metrics <list>` | Comma-separated, from visitors, conversion, bounce_rate, error_rate, p95_latency, revenue (default all) | - | No |
| `--goal-id <id>` | Goal for the conversion metric (default the first goal) | - | No |
| `--window-hours <n>` | Hours on each side, 1 to 168 (default 24) | - | No |
| `--json` | Output in JSON format | - | No |

### `analytics deploy-impact`

Recent deployments, newest first, each with its impact on one metric

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `-p, --project <project>` | Project slug or ID | - | No |
| `--metric <metric>` | One of visitors, conversion, bounce_rate, error_rate, p95_latency, revenue (default error_rate) | - | No |
| `--goal-id <id>` | Goal for the conversion metric | - | No |
| `--environment-id <id>` | Only this environment's deployments | - | No |
| `--window-hours <n>` | Hours on each side, 1 to 168 (default 24) | - | No |
| `--page <n>` | Page, from 1 | - | No |
| `--page-size <n>` | Deployments per page, 1 to 100 (default 20) | - | No |
| `--json` | Output in JSON format | - | No |

### `analytics drop-off <funnel-id>`

Why sessions leave a funnel at a step: errors, latency, browsers and devices compared

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `-p, --project <project>` | Project slug or ID | - | No |
| `--step <n>` | The step sessions reached, from 1 (not the last step) | - | Yes |
| `--start <iso>` | Window start (default 30 days before --end, at most 90 days) | - | No |
| `--end <iso>` | Window end (default now) | - | No |
| `--environment-id <id>` | Only this environment's events | - | No |
| `--json` | Output in JSON format | - | No |

### `analytics error-impact`

Errors ranked by the paying customers, persons and visitors they reach, with revenue at risk

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `-p, --project <project>` | Project slug or ID | - | No |
| `--start <iso>` | Window start (default 7 days before --end, at most 90 days) | - | No |
| `--end <iso>` | Window end (default now) | - | No |
| `--environment-id <id>` | Only this environment's errors | - | No |
| `--page <n>` | Page, from 1 | - | No |
| `--page-size <n>` | Groups per page (default 20, at most 100) | - | No |
| `--json` | Output in JSON format | - | No |

### `analytics page-speed`

Whether visitors with slow page loads (LCP) convert less, per page

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `-p, --project <project>` | Project slug or ID | - | No |
| `--goal-id <id>` | The goal to compare (default the project's first) | - | No |
| `--start <iso>` | Window start (default 30 days before --end, at most 90 days) | - | No |
| `--end <iso>` | Window end (default now) | - | No |
| `--limit <n>` | Most visited pages to compare (default 20, at most 100) | - | No |
| `--json` | Output in JSON format | - | No |

### `analytics experiments`

A/B tests on a flag's variants: results and safety checks that can stop them

**Subcommands:**

- `list` - List experiments, newest first
- `show` - Show an experiment
- `create` - Define an experiment as a draft
- `update` - Change a draft experiment
- `start` - Start a draft: raise the flag's exposure rate and record variants
- `stop` - Stop a running experiment and restore the flag's exposure rate
- `run-again` - Copy a stopped or completed experiment into a new draft to run it again
- `delete` - Delete an experiment that is not running, with its exposures
- `results` - Which variant is winning, and is any of them unsafe
- `safety` - Show the project's experiment safety settings
- `safety-set` - Change automatic stop and the safety thresholds

#### `analytics experiments list`

List experiments, newest first

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `-p, --project <project>` | Project slug or ID | - | No |
| `--status <status>` | Only one state: draft, running, stopping, stopped, completed | - | No |
| `--page <n>` | Page, from 1 | - | No |
| `--page-size <n>` | Per page (default 20, at most 100) | - | No |
| `--json` | Output in JSON format | - | No |

#### `analytics experiments show <experiment-id>`

Show an experiment

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `-p, --project <project>` | Project slug or ID | - | No |
| `--json` | Output in JSON format | - | No |

#### `analytics experiments create`

Define an experiment as a draft

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `-p, --project <project>` | Project slug or ID | - | No |
| `--flag <key>` | The flag whose variants are compared | - | No |
| `--name <name>` | Experiment name | - | No |
| `--hypothesis <text>` | What you expect to happen | - | No |
| `--control <variant>` | The control variant | - | No |
| `--variants <keys>` | Comma-separated variant keys (default: every variant of the flag) | - | No |
| `--goal-id <id>` | Primary metric: a conversion goal | - | No |
| `--funnel-id <id>` | Primary metric: a funnel completed | - | No |
| `--secondary-goals <ids>` | Up to five more goal ids, comma-separated | - | No |
| `--sample-rate <rate>` | Share of subjects whose exposure is recorded, (0, 1]; default 1 | - | No |
| `--days <n>` | How long it runs once started, 1 to 90; default 14 | - | No |
| `--json` | Output in JSON format | - | No |

#### `analytics experiments update <experiment-id>`

Change a draft experiment

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `-p, --project <project>` | Project slug or ID | - | No |
| `--name <name>` | Experiment name | - | No |
| `--hypothesis <text>` | What you expect to happen | - | No |
| `--control <variant>` | The control variant | - | No |
| `--variants <keys>` | Comma-separated variant keys (default: every variant of the flag) | - | No |
| `--goal-id <id>` | Primary metric: a conversion goal | - | No |
| `--funnel-id <id>` | Primary metric: a funnel completed | - | No |
| `--secondary-goals <ids>` | Up to five more goal ids, comma-separated | - | No |
| `--sample-rate <rate>` | Share of subjects whose exposure is recorded, (0, 1]; default 1 | - | No |
| `--days <n>` | How long it runs once started, 1 to 90; default 14 | - | No |
| `--json` | Output in JSON format | - | No |

#### `analytics experiments start <experiment-id>`

Start a draft: raise the flag's exposure rate and record variants

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `-p, --project <project>` | Project slug or ID | - | No |
| `--json` | Output in JSON format | - | No |

#### `analytics experiments stop <experiment-id>`

Stop a running experiment and restore the flag's exposure rate

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `-p, --project <project>` | Project slug or ID | - | No |
| `--reason <text>` | Why it is stopped (kept and audit-logged) | - | Yes |
| `--serve-control` | Also replace the flag's rules so it serves the control everywhere | - | No |
| `-y, --yes` | Skip confirmation | - | No |
| `--json` | Output in JSON format | - | No |

#### `analytics experiments run-again <experiment-id>`

Copy a stopped or completed experiment into a new draft to run it again

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `-p, --project <project>` | Project slug or ID | - | No |
| `--json` | Output in JSON format | - | No |

#### `analytics experiments delete <experiment-id>`

Delete an experiment that is not running, with its exposures

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `-p, --project <project>` | Project slug or ID | - | No |
| `-y, --yes` | Skip confirmation | - | No |
| `--json` | Output in JSON format | - | No |

#### `analytics experiments results <experiment-id>`

Which variant is winning, and is any of them unsafe

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `-p, --project <project>` | Project slug or ID | - | No |
| `--json` | Output in JSON format | - | No |

#### `analytics experiments safety`

Show the project's experiment safety settings

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `-p, --project <project>` | Project slug or ID | - | No |
| `--json` | Output in JSON format | - | No |

#### `analytics experiments safety-set`

Change automatic stop and the safety thresholds

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `-p, --project <project>` | Project slug or ID | - | No |
| `--auto-stop <on\|off>` | Stop automatically on a breach and serve the control | - | No |
| `--max-error-rate-increase <n>` | Largest acceptable error-rate rise, 0 to 1 (0.02 = 2 points) | - | No |
| `--max-p95-latency-increase <n>` | Largest acceptable p95 rise, relative (0.25 = 25%) | - | No |
| `--min-exposed <n>` | Exposed visitors per side before a breach is called (10 or more) | - | No |
| `--json` | Output in JSON format | - | No |

### `analytics ai-cost`

AI gateway cost per customer and per plan, against what they pay (requests tagged 'user:<user id>')

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `-p, --project <project>` | Project slug or ID | - | No |
| `--start <iso>` | Window start (default 30 days before --end, at most 90 days) | - | No |
| `--end <iso>` | Window end (default now) | - | No |
| `--plan-trait <name>` | The person trait naming their plan (default plan) | - | No |
| `--plan <value>` | Only customers on this plan | - | No |
| `--page <n>` | Page, from 1 | - | No |
| `--page-size <n>` | Customers per page (default 20, at most 100) | - | No |
| `--json` | Output in JSON format | - | No |

### `analytics incident-impact`

Visitors, conversions and revenue an alarm or incident cost, against the same hours of earlier weeks

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `-p, --project <project>` | Project slug or ID | - | No |
| `--alarm <id>` | An alarm: from when it fired until it resolved | - | No |
| `--incident <id>` | An uptime incident: from its start until it resolved | - | No |
| `--start <iso>` | Window start, with --end (5 minutes to 7 days) | - | No |
| `--end <iso>` | Window end | - | No |
| `--goal-id <id>` | The goal for conversions (default the project's first) | - | No |
| `--json` | Output in JSON format | - | No |

### `analytics what-changed`

Why a metric moved: deploys, flag changes, incidents, errors, routes and channels ranked as causes

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `-p, --project <project>` | Project slug or ID | - | No |
| `--metric <metric>` | One of visitors, conversion, bounce_rate, error_rate, p95_latency, revenue | - | Yes |
| `--start <iso>` | Window start (default 24 hours before --end; 1 hour to 7 days) | - | No |
| `--end <iso>` | Window end (default now) | - | No |
| `--goal-id <id>` | The goal for conversion (default the project's first) | - | No |
| `--limit <n>` | Causes to show (default 10, at most 50) | - | No |
| `--json` | Output in JSON format | - | No |

### `analytics compare`

Visitors, sessions, page views and bounce rate against the previous period of the same length

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `-p, --project <project>` | Project slug or ID | - | No |
| `--period <period>` | Time period: today, <n>h, <n>d, <n>m (e.g. 1h, 24h, 7d, 30d); at most 366 days | `24h` | No |
| `--json` | Output in JSON format | - | No |
| `--environment-id <n>` | Only this environment of the project (an ID) | - | No |

### `analytics retention`

Weekly cohorts and the share of visitors returning each week after

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `-p, --project <project>` | Project slug or ID | - | No |
| `--start-event <name>` | Event that starts a cohort (default a page view) | - | No |
| `--return-event <name>` | Event that counts as returning (default a page view) | - | No |
| `--cohorts <n>` | Weekly cohorts, 1 to 12 (default 8) | - | No |
| `--periods <n>` | Weeks followed after each cohort, 1 to 12 (default 8) | - | No |
| `--start <iso>` | Any instant in the first cohort's week (default: last cohort is this week) | - | No |
| `--environment-id <id>` | Only this environment's events | - | No |
| `--split <kind>` | Split each cohort: flag_variant or error_in_first_session | - | No |
| `--flag-key <key>` | The flag for --split flag_variant | - | No |
| `--json` | Output in JSON format | - | No |

### `analytics saved`

Analytics questions kept to run again, each with the path that answers it now

**Subcommands:**

- `list` - List saved insights, newest first
- `show` - Show a saved insight and the path that runs it
- `create` - Save an analytics question
- `update` - Rename, describe or redefine a saved insight
- `delete` - Delete a saved insight (no data is deleted)

#### `analytics saved list`

List saved insights, newest first

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `-p, --project <project>` | Project slug or ID | - | No |
| `--kind <kind>` | Only one kind: retention, impact, what_changed, funnel_drop_off, breakdown | - | No |
| `--page <n>` | Page, from 1 | - | No |
| `--page-size <n>` | Per page (default 20, at most 100) | - | No |
| `--json` | Output in JSON format | - | No |

#### `analytics saved show <saved-insight-id>`

Show a saved insight and the path that runs it

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `-p, --project <project>` | Project slug or ID | - | No |
| `--json` | Output in JSON format | - | No |

#### `analytics saved create`

Save an analytics question

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `-p, --project <project>` | Project slug or ID | - | No |
| `--name <name>` | Unique in the project, 1 to 200 characters | - | Yes |
| `--description <text>` | What it answers | - | No |
| `--definition <json>` | The question: {"kind": "retention" \| "impact" \| "what_changed" \| "funnel_drop_off" \| "breakdown", ...that endpoint's parameters} | - | Yes |
| `--json` | Output in JSON format | - | No |

#### `analytics saved update <saved-insight-id>`

Rename, describe or redefine a saved insight

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `-p, --project <project>` | Project slug or ID | - | No |
| `--name <name>` | New name | - | No |
| `--description <text>` | New description; an empty one clears it | - | No |
| `--definition <json>` | New definition | - | No |
| `--json` | Output in JSON format | - | No |

#### `analytics saved delete <saved-insight-id>`

Delete a saved insight (no data is deleted)

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `-p, --project <project>` | Project slug or ID | - | No |
| `-y, --yes` | Skip confirmation | - | No |
| `--json` | Output in JSON format | - | No |

### `analytics export`

Download events, a breakdown or a funnel as CSV

**Subcommands:**

- `events` - Every event, oldest first, streamed (at most 1,000,000)
- `breakdown` - Top values of a property (country, browser, utm_source, pathname, ...)
- `funnel` - A funnel's steps: completions, conversion, drop-off

#### `analytics export events`

Every event, oldest first, streamed (at most 1,000,000)

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `-p, --project <project>` | Project slug or ID | - | No |
| `--start <iso>` | Period start (default 30 days before --end; at most 366 days) | - | No |
| `--end <iso>` | Period end (default now) | - | No |
| `--environment <id>` | Only this environment | - | No |
| `-o, --output <file>` | Write the CSV to a file instead of stdout | - | No |
| `--event <name>` | Only events with this name | - | No |
| `--crawlers` | Include crawler traffic | - | No |
| `--max-rows <n>` | Stop after this many events (default and most 1000000) | - | No |
| `--after-id <id>` | Resume a truncated export: with --start, both from its #truncated row | - | No |

#### `analytics export breakdown <property>`

Top values of a property (country, browser, utm_source, pathname, ...)

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `-p, --project <project>` | Project slug or ID | - | No |
| `--start <iso>` | Period start (default 30 days before --end; at most 366 days) | - | No |
| `--end <iso>` | Period end (default now) | - | No |
| `--environment <id>` | Only this environment | - | No |
| `-o, --output <file>` | Write the CSV to a file instead of stdout | - | No |
| `--event <name>` | Only events with this name | - | No |
| `--level <level>` | Count events, sessions, visitors (default events) | - | No |
| `--limit <n>` | Values, 1 to 100 (default 100) | - | No |

#### `analytics export funnel <funnel-id>`

A funnel's steps: completions, conversion, drop-off

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `-p, --project <project>` | Project slug or ID | - | No |
| `--start <iso>` | Period start (default 30 days before --end; at most 366 days) | - | No |
| `--end <iso>` | Period end (default now) | - | No |
| `--environment <id>` | Only this environment | - | No |
| `-o, --output <file>` | Write the CSV to a file instead of stdout | - | No |

### `analytics overview` (alias: `o`)

Show analytics dashboard overview

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `-p, --project <project>` | Project slug or ID | - | No |
| `--period <period>` | Time period: today, <n>h, <n>d, <n>m (e.g. 1h, 6h, 48h, 7d, 30d, 3m) | `24h` | No |
| `--json` | Output in JSON format | - | No |
| `--environment-id <n>` | Only this environment of the project (an ID) | - | No |
| `--deployment-id <n>` | Only this deployment (an ID) | - | No |

### `analytics top <dimension>`

Show breakdown by dimension: pages, referrers, browsers, os, devices, countries, regions, cities, channels, events, languages, utm_source, utm_medium, utm_campaign

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `-p, --project <project>` | Project slug or ID | - | No |
| `--period <period>` | Time period: today, <n>h, <n>d, <n>m (e.g. 1h, 6h, 48h, 7d, 30d, 3m) | `24h` | No |
| `--limit <n>` | Number of results (default: 20, max: 100) | - | No |
| `--json` | Output in JSON format | - | No |
| `--environment-id <n>` | Only this environment of the project (an ID) | - | No |
| `--deployment-id <n>` | Only this deployment (an ID) | - | No |
| `--filter-browser <value>` | Only visitors on this browser | - | No |
| `--filter-channel <value>` | Only visitors from this channel (e.g. Organic Search) | - | No |
| `--filter-country <value>` | Only visitors from this country | - | No |
| `--filter-os <value>` | Only visitors on this operating system | - | No |
| `--filter-referrer <value>` | Only visitors from this referrer | - | No |
| `--filter-region <value>` | Only visitors from this region | - | No |
| `--include-crawlers` | Count crawler traffic too | - | No |
| `--no-include-crawlers` | Set include_crawlers to false | - | No |

### `analytics outbound`

Show the outbound links visitors clicked (outbound_click events)

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `-p, --project <project>` | Project slug or ID | - | No |
| `--period <period>` | Time period: today, <n>h, <n>d, <n>m (e.g. 1h, 6h, 48h, 7d, 30d, 3m) | `7d` | No |
| `--limit <n>` | Number of results (default: 20, max: 100) | - | No |
| `--json` | Output in JSON format | - | No |
| `--environment-id <n>` | Only this environment of the project (an ID) | - | No |

### `analytics downloads`

Show the files visitors downloaded (file_download events)

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `-p, --project <project>` | Project slug or ID | - | No |
| `--period <period>` | Time period: today, <n>h, <n>d, <n>m (e.g. 1h, 6h, 48h, 7d, 30d, 3m) | `7d` | No |
| `--limit <n>` | Number of results (default: 20, max: 100) | - | No |
| `--json` | Output in JSON format | - | No |
| `--environment-id <n>` | Only this environment of the project (an ID) | - | No |

### `analytics not-found`

Show pages visitors could not find: 404s Temps answered and not_found events

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `-p, --project <project>` | Project slug or ID | - | No |
| `--period <period>` | Time period: today, <n>h, <n>d, <n>m (e.g. 1h, 6h, 48h, 7d, 30d, 3m) | `7d` | No |
| `--limit <n>` | Number of results (default: 20, max: 100) | - | No |
| `--json` | Output in JSON format | - | No |
| `--environment-id <n>` | Only this environment of the project (an ID) | - | No |

### `analytics funnels`

Show funnel conversion metrics for all funnels

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `-p, --project <project>` | Project slug or ID | - | No |
| `--period <period>` | Time period: today, <n>h, <n>d, <n>m (e.g. 1h, 6h, 48h, 7d, 30d, 3m) | `7d` | No |
| `--json` | Output in JSON format | - | No |
| `--environment-id <n>` | Only this environment of the project (an ID) | - | No |
| `--country-code <value>` | Only visitors from this country (ISO code, e.g. DE) | - | No |

### `analytics performance` (alias: `speed`)

Show real-user Web Vitals and optional dimension breakdowns

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `-p, --project <project>` | Project slug or ID | - | No |
| `--period <period>` | Time period: today, <n>h, <n>d, <n>m (ignored with --start-date/--end-date) | `7d` | No |
| `--start-date <date>` | Explicit window start (RFC 3339; requires --end-date) | - | No |
| `--end-date <date>` | Explicit window end (RFC 3339; requires --start-date) | - | No |
| `--environment-id <id>` | Restrict samples to one environment ID | - | No |
| `--deployment-id <id>` | Restrict samples to one deployment ID | - | No |
| `--device <device>` | Device filter: desktop or mobile | - | No |
| `--include-bots` | Include crawler and datacenter bot samples | - | No |
| `--group-by <dimension>` | Break down by path, country, region, city, device_type, browser, or operating_system | - | No |
| `--path <path>` | Restrict samples to one page pathname | - | No |
| `--country <country>` | Restrict samples to one country | - | No |
| `--region <region>` | Restrict samples to one region | - | No |
| `--city <city>` | Restrict samples to one city | - | No |
| `--browser <browser>` | Restrict samples to one browser | - | No |
| `--os <operating-system>` | Restrict samples to one operating system | - | No |
| `--json` | Output in JSON format | - | No |

### `analytics ai-agents`

Show AI crawler / provider breakdown (web /analytics/ai-agents)

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `-p, --project <project>` | Project slug or ID | - | No |
| `--period <period>` | Time period: today, <n>h, <n>d, <n>m (e.g. 24h, 7d, 30d) | `24h` | No |
| `--limit <n>` | Number of rows to fetch (default: 20, max: 100) | - | No |
| `--group-by <mode>` | Group rows by "agent" (default) or "provider" | `agent` | No |
| `--path <path>` | Restrict to one URL path (e.g. /docs) | - | No |
| `--json` | Output in JSON format | - | No |
| `--environment-id <n>` | Only this environment of the project (an ID) | - | No |

### `analytics ai-pages`

Show pages crawled by AI agents, with distinct-agent counts

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `-p, --project <project>` | Project slug or ID | - | No |
| `--period <period>` | Time period: today, <n>h, <n>d, <n>m (e.g. 24h, 7d, 30d) | `24h` | No |
| `--limit <n>` | Number of pages to fetch (default: 20, max: 100) | - | No |
| `--path <path>` | Restrict to one URL path (returns just that row) | - | No |
| `--with-agents` | Also fetch and render the per-agent split for each page (slower) | - | No |
| `--json` | Output in JSON format | - | No |
| `--environment-id <n>` | Only this environment of the project (an ID) | - | No |

### `analytics ai-page <path>`

Show which agents/providers crawled a single page (e.g. /docs)

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `-p, --project <project>` | Project slug or ID | - | No |
| `--period <period>` | Time period: today, <n>h, <n>d, <n>m (e.g. 24h, 7d, 30d) | `24h` | No |
| `--limit <n>` | Number of rows to fetch (default: 50, max: 100) | - | No |
| `--group-by <mode>` | Group rows by "agent" (default) or "provider" | `agent` | No |
| `--json` | Output in JSON format | - | No |
| `--environment-id <n>` | Only this environment of the project (an ID) | - | No |

### `analytics api-overview`

Show API traffic timeseries (requests, errors, latency) from /api-analytics/timeseries

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `-p, --project <project>` | Project slug or ID | - | No |
| `--environment-id <id>` | Restrict traffic to one environment ID | - | No |
| `--period <period>` | Time period: today, <n>h, <n>d, <n>m (e.g. 1h, 6h, 48h, 7d, 30d, 3m) | `24h` | No |
| `--json` | Output in JSON format | - | No |

### `analytics api-routes`

Show top API routes by request count from /api-analytics/routes

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `-p, --project <project>` | Project slug or ID | - | No |
| `--environment-id <id>` | Restrict traffic to one environment ID | - | No |
| `--period <period>` | Time period: today, <n>h, <n>d, <n>m (e.g. 1h, 6h, 48h, 7d, 30d, 3m) | `24h` | No |
| `--limit <n>` | Number of routes to return (default: 20, max: 100) | - | No |
| `--offset <n>` | Number of ranked routes to skip (default: 0) | - | No |
| `--sort-by <metric>` | Sort by requests, latency_avg, or error_rate | `requests` | No |
| `--order <direction>` | Sort direction: asc or desc | `desc` | No |
| `--include-synthetic` | Include Temps status-monitor checks | - | No |
| `--json` | Output in JSON format | - | No |

### `analytics api-callers`

Show top API callers by client IP from /api-analytics/callers

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `-p, --project <project>` | Project slug or ID | - | No |
| `--environment-id <id>` | Restrict traffic to one environment ID | - | No |
| `--period <period>` | Time period: today, <n>h, <n>d, <n>m (e.g. 1h, 6h, 48h, 7d, 30d, 3m) | `24h` | No |
| `--limit <n>` | Number of callers to return (default: 20, max: 100) | - | No |
| `--offset <n>` | Number of ranked callers to skip (default: 0) | - | No |
| `--sort-by <metric>` | Sort by requests or error_rate | `requests` | No |
| `--order <direction>` | Sort direction: asc or desc | `desc` | No |
| `--include-synthetic` | Include Temps status-monitor checks | - | No |
| `--json` | Output in JSON format | - | No |

### `analytics api-ip <ip>`

Show routes called by one client IP with latency and error analytics

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `-p, --project <project>` | Project slug or ID | - | No |
| `--environment-id <id>` | Restrict traffic to one environment ID | - | No |
| `--period <period>` | Time period (e.g. 1h, 24h, 7d, 30d) | `24h` | No |
| `--limit <n>` | Rows per page (default: 20, max: 100) | - | No |
| `--page <n>` | Page number | `1` | No |
| `--sort-by <metric>` | Sort by requests, latency_avg, or error_rate | `requests` | No |
| `--order <direction>` | Sort direction: asc or desc | `desc` | No |
| `--include-synthetic` | Include Temps status-monitor checks | - | No |
| `--json` | Output in JSON format | - | No |

### `analytics api-path <path>`

Show client IPs calling one path with latency and error analytics

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `-p, --project <project>` | Project slug or ID | - | No |
| `--environment-id <id>` | Restrict traffic to one environment ID | - | No |
| `--period <period>` | Time period (e.g. 1h, 24h, 7d, 30d) | `24h` | No |
| `--limit <n>` | Rows per page (default: 20, max: 100) | - | No |
| `--page <n>` | Page number | `1` | No |
| `--sort-by <metric>` | Sort by requests or error_rate | `requests` | No |
| `--order <direction>` | Sort direction: asc or desc | `desc` | No |
| `--include-synthetic` | Include Temps status-monitor checks | - | No |
| `--json` | Output in JSON format | - | No |

### `analytics api-query`

Run a typed multi-dimensional API traffic aggregation

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--group-by <dimensions>` | Comma-separated dimensions (omit for one overall rollup) | - | No |
| `--metrics <metrics>` | Comma-separated metrics (e.g. requests,error_rate,latency_p95) | - | Yes |
| `--filter <dimension:operator:value>` | Repeatable filter (operators: eq, not_eq, contains, starts_with, in) | `` | No |
| `--sort-by <field>` | Requested dimension or metric to sort by | - | No |
| `--order <direction>` | Sort direction: asc or desc | `desc` | No |
| `-p, --project <project>` | Project slug or ID | - | No |
| `--environment-id <id>` | Restrict traffic to one environment ID | - | No |
| `--period <period>` | Time period (e.g. 1h, 24h, 7d, 30d) | `24h` | No |
| `--page <n>` | Page number | `1` | No |
| `--limit <n>` | Rows per page (default: 20, max: 100) | - | No |
| `--include-synthetic` | Include Temps status-monitor checks | - | No |
| `--json` | Output in JSON format | - | No |

### `analytics api-summary`

Show an AI-generated summary of API traffic from /api-analytics/summary (requires AI Assistance to be configured and enabled on the project)

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `-p, --project <project>` | Project slug or ID | - | No |
| `--environment-id <id>` | Restrict traffic to one environment ID | - | No |
| `--period <period>` | Time period: today, <n>h, <n>d, <n>m (e.g. 1h, 6h, 48h, 7d, 30d, 3m) | `24h` | No |
| `--refresh` | Generate a fresh summary instead of the cached one | - | No |
| `--json` | Output in JSON format | - | No |

### `analytics enrich <visitor-id>`

Attach identity or attributes to a visitor (merges into custom_data; a null value removes a key)

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `-d, --data <json>` | JSON object to merge, e.g. '{"user_id":"user_123"}' | - | No |
| `-f, --file <path>` | Read the JSON object to merge from a file | - | No |
| `--set <key=value>` | Set one key to a string value (repeatable; use --data for numbers, booleans, or nested values) | `` | No |
| `--unset <key>` | Remove one top-level key (repeatable; sends null) | `` | No |
| `--json` | Output in JSON format | - | No |

### `analytics identify <visitor-id>`

Label a visitor with your app's user id, as your backend would (browser identify cannot replace it)

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `-p, --project <project>` | Project slug or ID | - | No |
| `--user-id <id>` | Your app's id for this person (at most 256 characters) | - | Yes |
| `-d, --data <json>` | Traits as a JSON object, e.g. '{"plan":"pro"}' | - | No |
| `--set <key=value>` | Set one trait to a string value (repeatable) | `` | No |
| `--unset <key>` | Remove one trait (repeatable; sends null) | `` | No |
| `--json` | Output in JSON format | - | No |

## `plugin`

Add a plugin from its image, approve its updates and manage its permissions; create a plugin project

**Subcommands:**

- `add` - Deploy a plugin's image as a service and add it as a plugin, in one step; for a plugin that is already added, deploy the image as an update that waits for approval. The image comes from a registry (--image), from your Docker (--local-image) or from a Dockerfile built here (--build)
- `grants` - Inspect or replace a plugin's host API permissions and AI limits
- `services` - List the plugins, the service each runs as and whether it is running; also lists plugins that no longer run, with the reason
- `reserve-service` - Set a service aside for a plugin before its image is first deployed, so the service's deployment token opens nothing from the plugin's first start on; temps plugin add does this itself
- `release-service` - Give back a service that was set aside for a plugin and did not become one, for example after its image failed to deploy; its deployment tokens work again. A service that runs a plugin is given back with temps plugin remove
- `add-service` - Make a deployed service a plugin; it starts with no permissions
- `remove` - Remove a plugin and revoke its permissions; its service and the files it stored are kept
- `update` - Show the build a plugin is pinned to and the update that waits for approval, with what it asks for
- `approve-update` - Approve the update of a plugin that waits; an update is never applied without this, and it allows no new permissions
- `disable` - Cut a plugin off from Temps at once: no requests, no events, no calls from it; its service, permissions and approved build are kept
- `enable` - Let a disabled plugin connect again, with the permissions it had
- `limits` - Show the memory and CPU a plugin's container is limited to: the limits of its service
- `dev` - Run a plugin with a local simulated host, UI preview, and events (no Temps server)
- `init` - Create a plugin project (TypeScript, or Rust with --rust) with its Dockerfile and the workflow that publishes its image
- `build` - Compile a TypeScript plugin into an executable for plugin dev; --all compiles every supported platform
- `publish` - Removed: a plugin is published as an image

### `plugin add`

Deploy a plugin's image as a service and add it as a plugin, in one step; for a plugin that is already added, deploy the image as an update that waits for approval. The image comes from a registry (--image), from your Docker (--local-image) or from a Dockerfile built here (--build)

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--image <image>` | Image of the plugin in a registry the server pulls from, by digest or tag (e.g. registry.example.com/acme/reports:1.2.0) | - | No |
| `--local-image <image>` | Image of the plugin in your Docker; it is uploaded to the server, no registry needed | - | No |
| `--build` | Build the plugin's Dockerfile here, then upload the image to the server | - | No |
| `--dockerfile <path>` | Dockerfile that --build builds (default: Dockerfile in the context) | - | No |
| `--context <path>` | Directory that --build builds from (default: the current directory) | - | No |
| `-p, --project <project>` | Slug or id of an existing service to deploy the image to; without it a new service is created | - | No |
| `--name <name>` | Name of the service to create (default: taken from the image, or from the directory that is built) | - | No |
| `-e, --environment <env>` | Environment name | `production` | No |
| `--port <port>` | Port the plugin listens on, for a service that is created | `8080` | No |
| `--health-check-path <path>` | Path the deployment is checked on; a plugin answers /health unless its manifest says otherwise | `/health` | No |
| `--timeout <seconds>` | Seconds to wait for the deployment to be live | `300` | No |

### `plugin grants`

Inspect or replace a plugin's host API permissions and AI limits

**Subcommands:**

- `get` - Show what a plugin asks for, what it is allowed, and what it can reach
- `set` - Replace a plugin's grants; --api and --limit alone keep the rest, and --clear revokes everything immediately

#### `plugin grants get <name>`

Show what a plugin asks for, what it is allowed, and what it can reach

#### `plugin grants set <name>`

Replace a plugin's grants; --api and --limit alone keep the rest, and --clear revokes everything immediately

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--grant <permissions...>` | Complete list of permissions to grant | - | No |
| `--api <permissions...>` | Complete list of platform permissions to read with, each for every service or for some: vulnerability_scans:read=7,9. Omitted: as they are | - | No |
| `--limit <permissions...>` | Complete list of host permissions limited to some services: deployments_read=7,9. Omitted: as they are | - | No |
| `--ai-daily-calls <count>` | Daily AI call limit (0–10000) | - | No |
| `--ai-max-tokens <count>` | Maximum AI output tokens per call (1–4096) | - | No |
| `--write <areas...>` | With api_write: what may change (projects, environments, deployments). Omitted: nothing | - | No |
| `--write-project <ids...>` | With api_write: the only services that may change. Omitted: every service | - | No |
| `--clear` | Revoke everything the plugin was granted | - | No |

### `plugin services`

List the plugins, the service each runs as and whether it is running; also lists plugins that no longer run, with the reason

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--page <page>` | Page of the list to show (default: 1) | - | No |
| `--page-size <size>` | Plugins per page, at most 100 (default: 20) | - | No |
| `--name <name>` | Only the plugin with this name | - | No |

### `plugin reserve-service`

Set a service aside for a plugin before its image is first deployed, so the service's deployment token opens nothing from the plugin's first start on; temps plugin add does this itself

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--project <id>` | Id of the service the plugin will run as | - | Yes |

### `plugin release-service`

Give back a service that was set aside for a plugin and did not become one, for example after its image failed to deploy; its deployment tokens work again. A service that runs a plugin is given back with temps plugin remove

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--project <id>` | Id of the service to give back | - | Yes |

### `plugin add-service`

Make a deployed service a plugin; it starts with no permissions

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--project <id>` | Id of the service the plugin runs as | - | Yes |
| `--environment <id>` | Id of the environment whose deployment is the plugin | - | Yes |

### `plugin remove <name>`

Remove a plugin and revoke its permissions; its service and the files it stored are kept

### `plugin update <name>`

Show the build a plugin is pinned to and the update that waits for approval, with what it asks for

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--json` | Output as JSON | - | No |

### `plugin approve-update <name>`

Approve the update of a plugin that waits; an update is never applied without this, and it allows no new permissions

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--deployment <id>` | Id of the deployment you reviewed, as shown by temps plugin update | - | Yes |
| `--review <review>` | The review you were shown by temps plugin update: it names the build and what it asks for | - | Yes |

### `plugin disable <name>`

Cut a plugin off from Temps at once: no requests, no events, no calls from it; its service, permissions and approved build are kept

### `plugin enable <name>`

Let a disabled plugin connect again, with the permissions it had

### `plugin limits <name>`

Show the memory and CPU a plugin's container is limited to: the limits of its service

### `plugin dev [binary] [args...]`

Run a plugin with a local simulated host, UI preview, and events (no Temps server)

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--session <name>` | Local session name | `default` | No |
| `--exec <command>` | Run a command with arguments after -- | - | No |
| `--port <port>` | Loopback port (0 selects a free port) | `0` | No |
| `--data-dir <path>` | Persistent plugin data directory | - | No |
| `--grant <permission...>` | Explicit host grants; defaults to none or saved session grants | - | No |
| `--fixtures <file>` | Version-1 JSON host fixtures and mock AI settings | - | No |
| `--role <role>` | Synthetic preview role: admin or reader | `admin` | No |
| `--startup-timeout <ms>` | Handshake deadline | `10000` | No |

**Subcommands:**

- `events` - List host event fixtures and example payloads
- `status` - Show local plugin state
- `logs` - Show the last 200 redacted simulator records
- `emit` - Deliver an event; sent does not mean handler completed
- `grants` - Change simulated host permissions immediately

#### `plugin dev events`

List host event fixtures and example payloads

#### `plugin dev status`

Show local plugin state

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--session <name>` | Running session | - | No |
| `--json` | Machine-readable output | - | No |

#### `plugin dev logs`

Show the last 200 redacted simulator records

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--session <name>` | Running session | - | No |
| `--json` | Machine-readable output | - | No |

#### `plugin dev emit [type]`

Deliver an event; sent does not mean handler completed

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--session <name>` | Running session | - | No |
| `--file <path>` | Full JSON event envelope with a stable ID | - | No |
| `--project-id <id>` | Project ID | `1` | No |
| `--environment-id <id>` | Environment ID | `1` | No |
| `--deployment-id <id>` | Deployment ID | `42` | No |
| `--environment <name>` | Environment | `production` | No |
| `--url <url>` | Deployment URL | - | No |
| `--repeat <n>` | Repeat the same event ID, up to 1000 | - | No |
| `--count <n>` | Deliver distinct IDs, up to 1000 | - | No |
| `--transport <transport>` | auto or http | `auto` | No |
| `--json` | Machine-readable receipts and envelope | - | No |

#### `plugin dev grants`

Change simulated host permissions immediately

**Subcommands:**

- `set` - Replace all grants or revoke all with --clear

##### `plugin dev grants set`

Replace all grants or revoke all with --clear

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--session <name>` | Running session | - | No |
| `--grant <permission...>` | Complete replacement grant set | - | No |
| `--clear` | Revoke every grant | - | No |

### `plugin init <directory>`

Create a plugin project (TypeScript, or Rust with --rust) with its Dockerfile and the workflow that publishes its image

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--name <name>` | Plugin name, e.g. my-plugin; a scoped npm name such as @your-scope/my-plugin also names the TypeScript package | - | Yes |
| `--rust` | Write a Rust project instead of a TypeScript one | - | No |

### `plugin build`

Compile a TypeScript plugin into an executable for plugin dev; --all compiles every supported platform

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--all` | Build all supported targets | - | No |

### `plugin publish`

Removed: a plugin is published as an image

## `sandbox`

Manage standalone sandboxes (/v1/sandbox API)

**Subcommands:**

- `create` - Create a new sandbox
- `list` (`ls`) - List your sandboxes
- `nodes` - List nodes that can run sandboxes and control which ones take new sandboxes
- `show` - Show a sandbox: status, image, node, expiry, preview access and outbound policy
- `rm` (`stop`, `destroy`) - Remove a sandbox permanently (aliases: stop, destroy)
- `pause` - Pause a running sandbox (non-destructive — resume later with `sandbox resume`)
- `resume` - Resume a paused sandbox
- `restart` - Restart a running sandbox (preserves filesystem)
- `clone` - Clone a git repo or extract a tarball into a running sandbox
- `shell` (`attach`) - Open an interactive terminal in a sandbox. Detach with Ctrl-P Ctrl-Q to leave the program running; `exit` ends it. Reattach with the same --tab
- `extend` - Extend a sandbox's idle timeout
- `exec` - Run a command inside a sandbox, print its output and exit with its exit code. Put `--` before the command: `exec ID -- ls -la`
- `logs` - Print the output of a job started with `exec --detach`, following it until the job ends
- `domain` - Resolve the preview URL for a port inside a sandbox
- `password` - Generate, rotate, or clear the preview-URL password for a sandbox
- `preview-access` - Show or set who may open the preview URLs: Temps login (default), the preview password, or anyone, optionally from listed networks only
- `egress` - Show or set where the sandbox may connect to: the internet, nothing, or only listed hosts and CIDRs. Private, loopback and metadata addresses are always refused
- `recording` - Show or set whether the sandbox records its outbound connections (destination, outcome, bytes; never headers or bodies)
- `outbound` - List the outbound connections a recording sandbox made, newest first
- `attach-project` - Attach a project to a sandbox created without one, so it gets the project's databases and services. Once attached, it can't be moved to another project
- `public-access` - Show or set which ports and paths of the previews anyone may open without signing in. Every other path follows preview access, and the IP allow-list still applies
- `pull` - Apply the changes made in this directory's sandbox (from `temps run`) to the local checkout
- `fs` - Filesystem operations inside a sandbox
- `snapshots` - Manage sandbox snapshots (ADR-037)
- `snapshot` - Take a snapshot of a sandbox

### `sandbox create`

Create a new sandbox

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--image <image>` | Docker image override (uses platform default when omitted) | - | No |
| `--name <name>` | Display name for the sandbox | - | No |
| `--timeout <seconds>` | Idle timeout in seconds (clamped to [60, 86400]) | - | No |
| `-e, --env <KEY=VAL>` | Env var baked into the container (repeatable) | - | No |
| `--cpu-limit <cpu>` | CPU limit (e.g., 0.5 for half a core) | - | No |
| `--memory-mb <mb>` | Memory limit in megabytes | - | No |
| `--pids-limit <n>` | Maximum number of processes (default 512) | - | No |
| `--creation-id <id>` | Your own id for this create (8-64 letters, digits, - or _), to follow its steps with `sandbox get-creation` | - | No |
| `--git-url <url>` | Git repo URL to clone into the work dir | - | No |
| `--git-rev <revision>` | Git revision to check out (requires --git-url) | - | No |
| `--git-depth <n>` | Shallow clone depth (requires --git-url) | - | No |
| `--git-connection <id>` | ID of a stored git provider connection; temps injects the token server-side | - | No |
| `--git-username <user>` | HTTP Basic username for private repo clone (requires --git-password) | - | No |
| `--git-password <token>` | HTTP Basic password/token (paired with --git-username; injected via GIT_ASKPASS) | - | No |
| `--tarball-url <url>` | Tarball URL to download and extract | - | No |
| `--workspace` | Create a persistent workspace: suspends when idle, wakes automatically on the next command, and is never destroyed for you | - | No |
| `--project <slug>` | Seed from a temps project's connected repo (and attribute the sandbox to it). Defaults to the linked project in .temps/config.json | - | No |
| `--repo <owner/name>` | Seed from a repo on one of your git connections that has no temps project | - | No |
| `--branch <ref>` | Branch, tag, or SHA to check out (alias of --git-rev) | - | No |
| `--new-branch <name>` | Create and switch to a new branch after cloning, based on whatever was checked out | - | No |
| `--preview-password` | Generate a random preview-URL password and print it once on stdout | - | No |
| `--preview-password-length <n>` | Length of the generated preview password (8..=256, default 24) | - | No |
| `--egress-allow <host\|cidr[:ports]>` | Restrict outbound traffic to this destination (repeatable; no ports = 80 and 443). IPv6 with ports: [addr/prefix]:port | - | No |
| `--egress-deny-all` | Allow no outbound traffic at all | - | No |
| `--from-snapshot <snap-id>` | Create sandbox from a snapshot (mutually exclusive with --image) | - | No |
| `--node <name\|id>` | Node to run the sandbox on (name, id, or 'control-plane'). Omit to let Temps place it; see `sandbox nodes` | - | No |
| `--backend <backend>` | Isolation backend: docker, firecracker, microsandbox. Omit for the host default. An unavailable backend fails instead of downgrading | - | No |
| `--allow-docker` | Allow installing/running Docker inside microsandbox; relaxes guest privilege restrictions. Requires --backend microsandbox | - | No |
| `--json` | Output as JSON | - | No |
| `--git-password-file <path>` | Read the Git HTTP password or token from a file (- reads stdin) instead of --git-password | - | No |
| `--git-password-stdin` | Read the Git HTTP password or token from stdin instead of --git-password | - | No |
| `--trim-trailing-newline` | Drop exactly one trailing newline (\n or \r\n) from a value read from a file or stdin (kept byte-for-byte by default) | - | No |

### `sandbox list` (alias: `ls`)

List your sandboxes

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--page <n>` | Page (1-indexed) | - | No |
| `--page-size <n>` | Items per page (default 20, max 100) | - | No |
| `--workspace` | Show only persistent workspaces | - | No |
| `--lifecycle <class>` | Filter by lifecycle class: ephemeral \| workspace | - | No |
| `--project <slug>` | Show only sandboxes created from this project | - | No |
| `--json` | Output as JSON | - | No |

### `sandbox nodes`

List nodes that can run sandboxes and control which ones take new sandboxes

**Subcommands:**

- `list` - List nodes with their sandbox placement state (the default)
- `show` - Show a node's placement state and every live sandbox on it, from all users (name, id, or 'control-plane'). Admin only
- `set` - Allow exactly these nodes to run new sandboxes, replacing the list (names, ids, or 'control-plane'). Admin only
- `allow` - Add nodes to the list allowed to run new sandboxes. Admin only
- `deny` - Stop nodes from taking new sandboxes (existing ones keep running). Admin only
- `allow-all` - Allow every node, including the control plane, to run sandboxes (the default). Admin only
- `deny-all` - Stop every node from taking new sandboxes (existing ones keep running). Admin only
- `evict` - Destroy every sandbox on a worker node, from all users, so the node can be removed. Works on a node that is offline for good. Admin only

#### `sandbox nodes list`

List nodes with their sandbox placement state (the default)

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--json` | Output as JSON | - | No |

#### `sandbox nodes show <node>`

Show a node's placement state and every live sandbox on it, from all users (name, id, or 'control-plane'). Admin only

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--page <n>` | Page number (default 1) | - | No |
| `--page-size <n>` | Items per page (default 20, max 100) | - | No |
| `--json` | Output as JSON | - | No |

#### `sandbox nodes set <nodes...>`

Allow exactly these nodes to run new sandboxes, replacing the list (names, ids, or 'control-plane'). Admin only

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--json` | Output as JSON | - | No |

#### `sandbox nodes allow <nodes...>`

Add nodes to the list allowed to run new sandboxes. Admin only

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--json` | Output as JSON | - | No |

#### `sandbox nodes deny <nodes...>`

Stop nodes from taking new sandboxes (existing ones keep running). Admin only

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--json` | Output as JSON | - | No |

#### `sandbox nodes allow-all`

Allow every node, including the control plane, to run sandboxes (the default). Admin only

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--json` | Output as JSON | - | No |

#### `sandbox nodes deny-all`

Stop every node from taking new sandboxes (existing ones keep running). Admin only

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--json` | Output as JSON | - | No |

#### `sandbox nodes evict <node>`

Destroy every sandbox on a worker node, from all users, so the node can be removed. Works on a node that is offline for good. Admin only

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `-f, --force` | Skip confirmation prompt | - | No |
| `--json` | Output as JSON | - | No |

### `sandbox show <id>`

Show a sandbox: status, image, node, expiry, preview access and outbound policy

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--json` | Output as JSON | - | No |

### `sandbox rm <id>` (alias: `stop`, `destroy`)

Remove a sandbox permanently (aliases: stop, destroy)

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `-f, --force` | Skip confirmation prompt | - | No |

### `sandbox pause <id>`

Pause a running sandbox (non-destructive — resume later with `sandbox resume`)

### `sandbox resume <id>`

Resume a paused sandbox

### `sandbox restart <id>`

Restart a running sandbox (preserves filesystem)

### `sandbox clone <id>`

Clone a git repo or extract a tarball into a running sandbox

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--git-url <url>` | Git repo URL to clone | - | No |
| `--git-rev <revision>` | Git revision (branch/tag/SHA) to check out | - | No |
| `--git-depth <n>` | Shallow clone depth | - | No |
| `--git-connection <id>` | ID of a stored git provider connection; temps injects the token server-side | - | No |
| `--git-username <user>` | HTTP Basic username (pairs with --git-password) | - | No |
| `--git-password <token>` | HTTP Basic password/token (injected via GIT_ASKPASS) | - | No |
| `--tarball-url <url>` | Tarball URL to download and extract | - | No |
| `--strip-git-metadata` | Remove the .git directory after cloning | - | No |
| `--git-password-file <path>` | Read the Git HTTP password or token from a file (- reads stdin) instead of --git-password | - | No |
| `--git-password-stdin` | Read the Git HTTP password or token from stdin instead of --git-password | - | No |
| `--trim-trailing-newline` | Drop exactly one trailing newline (\n or \r\n) from a value read from a file or stdin (kept byte-for-byte by default) | - | No |

### `sandbox shell <id>` (alias: `attach`)

Open an interactive terminal in a sandbox. Detach with Ctrl-P Ctrl-Q to leave the program running; `exit` ends it. Reattach with the same --tab

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--tab <name>` | Tab to attach to; reusing a name reattaches to the program already running in it | `main` | No |
| `--cmd <command>` | Program to start when the tab is created, e.g. "claude" (default: login shell) | - | No |

### `sandbox extend <id>`

Extend a sandbox's idle timeout

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--secs <seconds>` | Extra seconds to add to the current expiry | - | Yes |

### `sandbox exec <id> [args...]`

Run a command inside a sandbox, print its output and exit with its exit code. Put `--` before the command: `exec ID -- ls -la`

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--detach` | Start in background and print a job ID instead of waiting | - | No |
| `--cwd <path>` | Working directory inside the sandbox | - | No |
| `-e, --env <KEY=VAL>` | Env var for this exec (repeatable) | - | No |

### `sandbox logs <id> <jobId>`

Print the output of a job started with `exec --detach`, following it until the job ends

### `sandbox domain <id>`

Resolve the preview URL for a port inside a sandbox

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--port <port>` | Port inside the sandbox (1..=65535) | - | Yes |

### `sandbox password <id>`

Generate, rotate, or clear the preview-URL password for a sandbox

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--rotate` | Generate a new random password and set it (default when no flag is given) | - | No |
| `--length <n>` | Length of the generated password (8..=256, default 24) | - | No |
| `--clear` | Remove the preview password — preview URLs become open again | - | No |

### `sandbox preview-access <id>`

Show or set who may open the preview URLs: Temps login (default), the preview password, or anyone, optionally from listed networks only

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--access <mode>` | temps_login (alias 'login'), password, or public. 'password' needs a preview password first (`sandbox password`) | - | No |
| `--allow-ip <ip\|cidr>` | Only these client networks may open previews, in every mode (repeatable; replaces the list) | - | No |
| `--any-ip` | Clear the allow-list: any client address may open previews | - | No |
| `--json` | Output as JSON | - | No |

### `sandbox egress <id>`

Show or set where the sandbox may connect to: the internet, nothing, or only listed hosts and CIDRs. Private, loopback and metadata addresses are always refused

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--internet` | Remove the restriction | - | No |
| `--deny-all` | Allow no outbound traffic at all | - | No |
| `--allow <host\|cidr[:ports]>` | Allow only these destinations (repeatable; replaces the policy; no ports = 80 and 443). IPv6 with ports: [addr/prefix]:port | - | No |
| `--json` | Output as JSON | - | No |

### `sandbox recording <id>`

Show or set whether the sandbox records its outbound connections (destination, outcome, bytes; never headers or bodies)

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--on` | Record its outbound connections | - | No |
| `--off` | Stop recording | - | No |
| `--json` | Output as JSON | - | No |

### `sandbox outbound <id>`

List the outbound connections a recording sandbox made, newest first

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--page <n>` | Page number (default 1) | - | No |
| `--per-page <n>` | Records per page (default 20, max 100) | - | No |
| `--outcome <outcome>` | Only allowed, refused or failed connections | - | No |
| `--json` | Output as JSON | - | No |

### `sandbox attach-project <id>`

Attach a project to a sandbox created without one, so it gets the project's databases and services. Once attached, it can't be moved to another project

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `-p, --project <slug-or-id>` | Project to attach (default: the linked project) | - | No |
| `--json` | Output as JSON | - | No |

### `sandbox public-access <id>`

Show or set which ports and paths of the previews anyone may open without signing in. Every other path follows preview access, and the IP allow-list still applies

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--port <n>` | Make this port public: the whole port, or only the --path entries | - | No |
| `--path <path>` | Only this path on --port is public: exact ('/api/hook') or a prefix ('/api/events/*'). Repeatable; replaces the port's paths | - | No |
| `--remove <n>` | Remove this port's rule; its paths follow preview access again | - | No |
| `--clear` | Remove every rule; every path follows preview access again | - | No |
| `--json` | Output as JSON | - | No |

### `sandbox pull`

Apply the changes made in this directory's sandbox (from `temps run`) to the local checkout

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--sandbox <id>` | Pull from this sandbox instead of the one linked to this directory | - | No |
| `--mark-synced` | Apply nothing; record the sandbox's current state as synced (after resolving a conflict by hand). After a sync that stopped while applying, record only that sync; later sandbox changes still pull | - | No |

### `sandbox fs`

Filesystem operations inside a sandbox

**Subcommands:**

- `read` - Read a file from the sandbox
- `write` - Write a file to the sandbox
- `stat` - Stat a path inside the sandbox
- `mkdir` - Create a directory inside the sandbox (mkdir -p)

#### `sandbox fs read <id>`

Read a file from the sandbox

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--path <path>` | Absolute file path inside the sandbox | - | Yes |
| `--out <localPath>` | Write to this local file (stdout when omitted) | - | No |

#### `sandbox fs write <id>`

Write a file to the sandbox

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--path <path>` | Absolute target path inside the sandbox | - | Yes |
| `--file <localPath>` | Local source file to upload (mutually exclusive with --content) | - | No |
| `--content <string>` | Inline string content to write | - | No |
| `--mode <octal>` | Unix permission mask (default: 0644) | - | No |

#### `sandbox fs stat <id>`

Stat a path inside the sandbox

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--path <path>` | Absolute path inside the sandbox | - | Yes |
| `--json` | Output as JSON | - | No |

#### `sandbox fs mkdir <id>`

Create a directory inside the sandbox (mkdir -p)

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--path <path>` | Absolute path inside the sandbox | - | Yes |

### `sandbox snapshots`

Manage sandbox snapshots (ADR-037)

**Subcommands:**

- `list` (`ls`) - List your snapshots
- `show` - Show details for a snapshot
- `delete` (`rm`) - Delete a snapshot permanently
- `storage` - Show snapshot storage usage and quota

#### `sandbox snapshots list` (alias: `ls`)

List your snapshots

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--project <id>` | Filter by project ID | - | No |
| `--status <status>` | Filter by status: creating \| ready \| failed \| deleted | - | No |
| `--page <n>` | Page number (1-indexed) | - | No |
| `--page-size <n>` | Items per page (default 20, max 100) | - | No |
| `--json` | Output as JSON | - | No |

#### `sandbox snapshots show <snapId>`

Show details for a snapshot

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--json` | Output as JSON | - | No |

#### `sandbox snapshots delete <snapId>` (alias: `rm`)

Delete a snapshot permanently

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `-f, --force` | Skip confirmation prompt | - | No |

#### `sandbox snapshots storage`

Show snapshot storage usage and quota

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--json` | Output as JSON | - | No |

### `sandbox snapshot <id>`

Take a snapshot of a sandbox

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--label <label>` | Human-readable label for the snapshot | - | No |
| `--wait` | Wait until the snapshot reaches ready or failed status | - | No |
| `--json` | Output as JSON | - | No |

## `run <agent> [args...]`

Run a coding agent (claude, codex, …) in this directory's sandbox as if it were local

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--sandbox <id>` | Use this sandbox instead of the one linked to this directory | - | No |
| `--new` | Create a fresh sandbox for this directory | - | No |
| `--no-upload` | Do not upload the working tree when creating the sandbox | - | No |
| `--no-bypass` | Keep the agent's own approval prompts (also kept when its arguments choose an approval mode) | - | No |
| `--no-pull` | Do not apply the sandbox's changes locally when the agent exits | - | No |
| `-e, --env <NAME[=VALUE]>` | Extra variable for the agent (repeatable) | - | No |
| `--image <image>` | Image for a new sandbox | - | No |
| `--backend <backend>` | Backend for a new sandbox | - | No |
| `--tab <tab>` | Terminal tab id (reattaches if it is still running) | - | No |
| `--workspace <dir>` | Local directory to run in (default: the current directory) | - | No |
| `--sync-every <seconds>` | Also apply the sandbox's changes locally every N seconds while the agent runs | - | No |
| `--no-path-map` | In piped mode, do not translate between local and sandbox paths | - | No |
| `--allow-plaintext` | Send the agent's credentials even over a plain http:// API URL to another host | - | No |


---

## Examples

### Basic Workflow

```bash
# Login to Temps
bunx @temps-sdk/cli login

# Create a new project
bunx @temps-sdk/cli projects create --name my-app

# Deploy to production
bunx @temps-sdk/cli deploy --project my-app --environment production

# View deployment logs
bunx @temps-sdk/cli logs --project my-app --follow

# Stream runtime container logs
bunx @temps-sdk/cli runtime-logs --project my-app

# List containers
bunx @temps-sdk/cli containers list --project-id 1 --environment-id 1
```

### Managing Environments

```bash
# List environments
bunx @temps-sdk/cli environments list --project my-app

# Set environment variables
bunx @temps-sdk/cli environments vars set --project my-app --key DATABASE_URL --value "postgres://..."

# View environment variables
bunx @temps-sdk/cli environments vars list --project my-app
```

### Managing Domains

```bash
# Add a custom domain
bunx @temps-sdk/cli domains add --project my-app --domain app.example.com

# List domains
bunx @temps-sdk/cli domains list --project my-app

# Remove a domain
bunx @temps-sdk/cli domains remove --project my-app --domain app.example.com
```

## Environment Variables

The CLI respects the following environment variables:

| Variable | Description |
|----------|-------------|
| `TEMPS_API_URL` | API endpoint URL |
| `TEMPS_API_TOKEN` | API authentication token |
| `TEMPS_API_KEY` | API key (alternative to token) |
| `NO_COLOR` | Disable colored output |

## Configuration

Configuration is stored in:
- **Config file**: `~/.temps/config.json`
- **Credentials**: Stored securely in `~/.temps/` with restricted file permissions

Use `bunx @temps-sdk/cli configure show` to view current configuration.

## Support

- Documentation: https://temps.dev/docs
- Issues: https://github.com/kfs/temps/issues
