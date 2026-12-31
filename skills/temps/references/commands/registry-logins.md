<!-- Generated from skills/temps-cli/references/COMMANDS.md. Do not edit manually. -->

# `registry-logins` command reference

Apply [the CLI runtime and safety contract](../cli-runtime.md) before executing a command. Runtime `--help` is authoritative.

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

### `registry-logins show`

Show a registry login, without its password

**Usage:** `registry-logins show <id> [options]`

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--json` | Output in JSON format | - | No |

### `registry-logins add`

Add a login for a registry, such as ghcr.io or docker.io, and try it

**Usage:** `registry-logins add <registry> [options]`

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `-u, --username <username>` | Username at the registry | - | Yes |
| `--password <password>` | Password or access token (prefer --password-stdin) (a secret: agents use `--password-file` or `--password-stdin`, never this flag) | - | No |
| `-n, --name <name>` | Name to recognise it by (default: the registry) | - | No |
| `-p, --project <projects...>` | Only these projects may use it: slugs or IDs (default: every project) | - | No |
| `--expires <date>` | When the password stops working, to be warned a week before | - | No |
| `--json` | Output in JSON format | - | No |
| `--password-file <path>` | Read the registry password from a file (- reads stdin) instead of --password | - | No |
| `--password-stdin` | Read the registry password from stdin instead of --password | - | No |
| `--trim-trailing-newline` | Drop exactly one trailing newline (\n or \r\n) from a value read from a file or stdin (kept byte-for-byte by default) | - | No |

### `registry-logins update`

Change a registry login; what is not given stays as it is

**Usage:** `registry-logins update <id> [options]`

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `-n, --name <name>` | New name | - | No |
| `--registry <registry>` | Move it to another registry (needs the password again) | - | No |
| `-u, --username <username>` | New username | - | No |
| `--password <password>` | New password or access token (prefer --password-stdin) (a secret: agents use `--password-file` or `--password-stdin`, never this flag) | - | No |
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

### `registry-logins check`

Ask the registry whether it accepts a login

**Usage:** `registry-logins check <id> [options]`

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--json` | Output in JSON format | - | No |

### `registry-logins remove` (alias: `rm`)

Delete a registry login; running containers are not touched

**Run by the person, not the agent.** It removes, overwrites, revokes or reverts something. Follow the rules for destructive operations: the person names the exact target and runs it in their own terminal. Never add a flag that skips a confirmation.

**Usage:** `registry-logins remove <id> [options]`

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `-y, --yes` | Skip the confirmation | - | No |
| `--json` | Output in JSON format | - | No |
