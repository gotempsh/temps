<!-- Generated from skills/temps-cli/references/COMMANDS.md. Do not edit manually. -->

# `platform` command reference

Apply [the CLI runtime and safety contract](../cli-runtime.md) before executing a command. Runtime `--help` is authoritative.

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

### `platform geo`

Look up the location of an IP address in the server's geolocation database

**Usage:** `platform geo <ip> [options]`

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--json` | Output in JSON format | - | No |

### `platform file`

Print a file from the server's static directory (or save it with -o)

**Usage:** `platform file <path> [options]`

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

#### `platform update channel`

Show or set the release channel: stable, beta, nightly, or "auto" to follow the installed version

**Usage:** `platform update channel [channel] [options]`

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

#### `platform alert-rules set`

Retune, enable, or disable an alert rule on this node

**Usage:** `platform alert-rules set <rule-id> [options]`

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
