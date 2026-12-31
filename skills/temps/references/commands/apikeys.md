<!-- Generated from skills/temps-cli/references/COMMANDS.md. Do not edit manually. -->

# `apikeys` command reference

Apply [the CLI runtime and safety contract](../cli-runtime.md) before executing a command. Runtime `--help` is authoritative.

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
- `get-ai-harness-status` - Whether the caller's external AI harness has connected
- `update-api-key` - Update api key
- `rotate-api-key` - Rotate api key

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

**Run by the person, not the agent.** It prints a credential, or a link that leads to one, which belongs in their own terminal and never in an agent session.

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

**Run by the person, not the agent.** It removes, overwrites, revokes or reverts something. Follow the rules for destructive operations: the person names the exact target and runs it in their own terminal. Never add a flag that skips a confirmation.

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

### `apikeys get-ai-harness-status`

Whether the caller's external AI harness has connected

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--json` | Output in JSON format | - | No |

### `apikeys update-api-key`

Update api key

**Usage:** `apikeys update-api-key <id> [options]`

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--allowed-cidrs <value>` | Body field allowed_cidrs (repeatable) | - | No |
| `--expires-at <value>` | Body field expires_at | - | No |
| `--is-active` | Body field is_active | - | No |
| `--no-is-active` | Set is_active to false | - | No |
| `--name <value>` | Body field name | - | No |
| `--permissions <value>` | Body field permissions (repeatable) | - | No |
| `--from-file <path>` | Start the request body from a JSON file (- for stdin); flags override it | - | No |
| `--set <field=value>` | Set a body field by path, e.g. limits.memory=512 (repeatable) | - | No |
| `--json` | Output in JSON format | - | No |

### `apikeys rotate-api-key`

Rotate api key

**Run by the person, not the agent.** It removes, overwrites, revokes or reverts something. Follow the rules for destructive operations: the person names the exact target and runs it in their own terminal. Never add a flag that skips a confirmation.

**Usage:** `apikeys rotate-api-key <id> [options]`

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `-y, --yes` | Do not ask for confirmation | - | No |
| `--json` | Output in JSON format | - | No |
