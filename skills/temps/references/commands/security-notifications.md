<!-- Generated from skills/temps-cli/references/COMMANDS.md. Do not edit manually. -->

# `security-notifications` command reference

Apply [the CLI runtime and safety contract](../cli-runtime.md) before executing a command. Runtime `--help` is authoritative.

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

### `security-notifications enable`

Send the given security notifications (keys from `show`)

**Usage:** `security-notifications enable <keys...>`

### `security-notifications disable`

Stop sending the given security notifications (keys from `show`)

**Usage:** `security-notifications disable <keys...>`

### `security-notifications approve`

Send security notifications to the given destinations (keys from `show`)

**Usage:** `security-notifications approve <destinations...>`

### `security-notifications remove`

Stop sending security notifications to the given destinations (keys from `show`)

**Run by the person, not the agent.** It removes, overwrites, revokes or reverts something. Follow the rules for destructive operations: the person names the exact target and runs it in their own terminal. Never add a flag that skips a confirmation.

**Usage:** `security-notifications remove <destinations...>`
