<!-- Generated from skills/temps-cli/references/COMMANDS.md. Do not edit manually. -->

# `approvals` command reference

Apply [the CLI runtime and safety contract](../cli-runtime.md) before executing a command. Runtime `--help` is authoritative.

## `approvals`

Changes waiting for a second person, and the approval settings

**Subcommands:**

- `status` - Whether approvals are on, and what waits
- `list` (`ls`) - List approval requests, newest first
- `show` - Show one approval request
- `cancel` - Cancel a request you made that is still waiting
- `settings` - Show the approval settings

### `approvals status`

Whether approvals are on, and what waits

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--json` | Output in JSON format | - | No |

### `approvals list` (alias: `ls`)

List approval requests, newest first

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--status <status>` | pending, decided or all | `pending` | No |
| `--project-id <id>` | Only requests about this project | - | No |
| `--page <n>` | Page number | `1` | No |
| `--page-size <n>` | Requests per page (at most 100) | `20` | No |
| `--json` | Output in JSON format | - | No |

### `approvals show`

Show one approval request

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--id <id>` | Approval request ID | - | Yes |
| `--json` | Output in JSON format | - | No |

### `approvals cancel`

Cancel a request you made that is still waiting

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--id <id>` | Approval request ID | - | Yes |
| `--json` | Output in JSON format | - | No |

### `approvals settings`

Show the approval settings

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--json` | Output in JSON format | - | No |

**Subcommands:**

- `set` - Change the approval settings; while approvals are on, the change itself waits for approval

#### `approvals settings set`

Change the approval settings; while approvals are on, the change itself waits for approval

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--enabled <bool>` | true or false | - | No |
| `--approver-mfa-min-age-hours <n>` | How long an approver must have had a second factor and the administrator role | - | No |
| `--request-ttl-hours <n>` | How long a request waits before it expires | - | No |
| `--json` | Output in JSON format | - | No |
