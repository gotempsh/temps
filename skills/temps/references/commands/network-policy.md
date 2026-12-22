<!-- Generated from skills/temps-cli/references/COMMANDS.md. Do not edit manually. -->

# `network-policy` command reference

Apply [the CLI runtime and safety contract](../cli-runtime.md) before executing a command. Runtime `--help` is authoritative.

## `network-policy` (alias: `netpol`)

Manage network policy for workloads: rules, egress/ingress profiles and the effective policy

**Subcommands:**

- `rules` - Manage network policy rules
- `effective` - Show the policy in force for a workload: profile, rules, inbound links and where it is enforced. <kind> is one of deployment, sandbox, service, function, job; <id> is the environment id for a deployment
- `profile` - Manage a workload's egress and ingress profile
- `environment` - Show an environment's egress and ingress profile, its rules and whether the nodes it runs on enforce them (readable with access to the project)
- `settings` - Instance-wide network policy settings
- `isolation` - Keep workloads of different projects from reaching each other on the nodes
- `list-node-modes` - List node modes
- `set-node-mode` - Set node mode

### `network-policy rules`

Manage network policy rules

**Subcommands:**

- `list` (`ls`) - List network policy rules
- `show` - Show one network policy rule
- `create` (`add`) - Create a network policy rule
- `rm` (`remove`) - Delete a network policy rule (link rules are removed by unlinking instead)

#### `network-policy rules list` (alias: `ls`)

List network policy rules

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--subject-kind <kind>` | Only rules for this kind (deployment, sandbox, service, function, job) | - | No |
| `--subject-id <id>` | Only rules for this subject (environment id for deployments) | - | No |
| `--origin <origin>` | Only rules of this origin (link, operator, system) | - | No |
| `--page <n>` | Page number (default 1) | - | No |
| `--page-size <n>` | Rules per page (default 20, max 100) | - | No |
| `--json` | Output in JSON format | - | No |

#### `network-policy rules show`

Show one network policy rule

**Usage:** `network-policy rules show <ruleId> [options]`

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--json` | Output in JSON format | - | No |

#### `network-policy rules create` (alias: `add`)

Create a network policy rule

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--subject-kind <kind>` | Workload kind (deployment, sandbox, service, function, job) | - | Yes |
| `--subject-id <id>` | Environment id for a deployment; the row id for other kinds | - | Yes |
| `--direction <direction>` | Traffic direction (egress, ingress) | - | Yes |
| `--peer-kind <kind>` | Peer type: service (by id), workload (<kind>/<id>) or cidr. host rules are refused until a node runs the shared egress proxy | - | Yes |
| `--peer <ref>` | Peer reference: a service id, <kind>/<id>, or a CIDR | - | Yes |
| `--action <action>` | What to do with matching traffic (allow, deny) | - | Yes |
| `--protocol <protocol>` | tcp, udp, any (default tcp) | - | No |
| `--port <port>` | Port, or the start of a range. Omit for every port | - | No |
| `--port-end <port>` | End of the port range (needs --port) | - | No |
| `--description <text>` | Why this rule exists | - | No |
| `--json` | Output the created rule in JSON format | - | No |

#### `network-policy rules rm` (alias: `remove`)

Delete a network policy rule (link rules are removed by unlinking instead)

**Run by the person, not the agent.** It removes, overwrites, revokes or reverts something. Follow the rules for destructive operations: the person names the exact target and runs it in their own terminal. Never add a flag that skips a confirmation.

**Usage:** `network-policy rules rm <ruleId> [options]`

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `-f, --force` | Skip confirmation | - | No |
| `-y, --yes` | Skip confirmation (alias for --force) | - | No |

### `network-policy effective`

Show the policy in force for a workload: profile, rules, inbound links and where it is enforced. <kind> is one of deployment, sandbox, service, function, job; <id> is the environment id for a deployment

**Usage:** `network-policy effective <kind> <id> [options]`

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--json` | Output in JSON format | - | No |

### `network-policy profile`

Manage a workload's egress and ingress profile

**Subcommands:**

- `set` - Set a workload's profile. Each direction is open, restricted, none; a direction left out is reset to the kind's default

#### `network-policy profile set`

Set a workload's profile. Each direction is open, restricted, none; a direction left out is reset to the kind's default

**Usage:** `network-policy profile set <kind> <id> [options]`

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--egress <profile>` | Outbound profile (open, restricted, none). Omit for the kind's default | - | No |
| `--ingress <profile>` | Inbound profile (open, restricted, none). Omit for the kind's default | - | No |
| `--json` | Output in JSON format | - | No |

### `network-policy environment`

Show an environment's egress and ingress profile, its rules and whether the nodes it runs on enforce them (readable with access to the project)

**Usage:** `network-policy environment <projectId> <environmentId> [options]`

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--json` | Output in JSON format | - | No |

### `network-policy settings`

Instance-wide network policy settings

**Subcommands:**

- `show` - Show the egress profile new environments start with, and whether every node enforces it
- `set` - Set the egress profile new environments start with; existing environments keep theirs

#### `network-policy settings show`

Show the egress profile new environments start with, and whether every node enforces it

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--json` | Output in JSON format | - | No |

#### `network-policy settings set`

Set the egress profile new environments start with; existing environments keep theirs

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--default-environment-egress <profile>` | Egress profile of a newly created environment (open, restricted) | - | Yes |
| `--json` | Output in JSON format | - | No |

### `network-policy isolation`

Keep workloads of different projects from reaching each other on the nodes

**Subcommands:**

- `show` - Show the setting, what each node confirmed, and recent traffic between projects
- `set` - Set project isolation: off, observe (list traffic between projects, block nothing) or enforce (block it unless a rule allows it)

#### `network-policy isolation show`

Show the setting, what each node confirmed, and recent traffic between projects

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--json` | Output in JSON format | - | No |

#### `network-policy isolation set`

Set project isolation: off, observe (list traffic between projects, block nothing) or enforce (block it unless a rule allows it)

**Usage:** `network-policy isolation set <mode> [options]`

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `-f, --force` | Skip confirmation | - | No |
| `-y, --yes` | Skip confirmation (alias for --force) | - | No |
| `--json` | Output in JSON format | - | No |

### `network-policy list-node-modes`

List node modes

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--json` | Output in JSON format | - | No |

### `network-policy set-node-mode`

Set node mode

**Usage:** `network-policy set-node-mode <node-id> [options]`

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--mode <value>` | Body field mode [required] | - | No |
| `--from-file <path>` | Start the request body from a JSON file (- for stdin); flags override it | - | No |
| `--set <field=value>` | Set a body field by path, e.g. limits.memory=512 (repeatable) | - | No |
| `--json` | Output in JSON format | - | No |
