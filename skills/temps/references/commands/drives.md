<!-- Generated from skills/temps-cli/references/COMMANDS.md. Do not edit manually. -->

# `drives` command reference

Apply [the CLI runtime and safety contract](../cli-runtime.md) before executing a command. Runtime `--help` is authoritative.

## `drives`

Directories backed by S3 that several sandboxes mount at once

**Subcommands:**

- `list` - List your drives
- `create` - Create a drive in an S3 source's bucket
- `show` - Show a drive and the sandboxes that attach it
- `delete` - Delete a drive's record; its files stay in the bucket
- `capability` - Whether drives can be used here, and what is missing when not

### `drives list`

List your drives

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--page <n>` | Page number (default: 1) | - | No |
| `--page-size <n>` | Drives per page (default: 20, max: 100) | - | No |
| `--json` | Output in JSON format | - | No |

### `drives create`

Create a drive in an S3 source's bucket

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--name <value>` | 2-64 characters of a-z, 0-9, '_', '.', '-'; sandboxes attach the drive by this name [required] | - | No |
| `--s3-source-id <n>` | S3 source that holds the files; optional with one source or a default one | - | No |
| `--from-file <path>` | Start the request body from a JSON file (- for stdin); flags override it | - | No |
| `--set <field=value>` | Set a body field by path, e.g. limits.memory=512 (repeatable) | - | No |
| `--json` | Output in JSON format | - | No |

### `drives show`

Show a drive and the sandboxes that attach it

**Usage:** `drives show <drive> [options]`

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--json` | Output in JSON format | - | No |

### `drives delete`

Delete a drive's record; its files stay in the bucket

**Run by the person, not the agent.** It removes, overwrites, revokes or reverts something. Follow the rules for destructive operations: the person names the exact target and runs it in their own terminal. Never add a flag that skips a confirmation.

**Usage:** `drives delete <drive> [options]`

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `-y, --yes` | Do not ask for confirmation | - | No |
| `--json` | Output in JSON format | - | No |

### `drives capability`

Whether drives can be used here, and what is missing when not

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--node-id <n>` | Worker node to ask about (default: the control plane) | - | No |
| `--json` | Output in JSON format | - | No |
