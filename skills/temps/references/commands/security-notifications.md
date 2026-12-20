<!-- Generated from skills/temps-cli/references/COMMANDS.md. Do not edit manually. -->

# `security-notifications` command reference

Apply [the CLI runtime and safety contract](../cli-runtime.md) before executing a command. Runtime `--help` is authoritative.

## `security-notifications` (alias: `security-alerts`)

Notify administrators when security-relevant changes happen

**Subcommands:**

- `show` (`get`) - List security notifications, whether each is sent and whether they can be delivered
- `enable` - Send the given security notifications (keys from `show`)
- `disable` - Stop sending the given security notifications (keys from `show`)

### `security-notifications show` (alias: `get`)

List security notifications, whether each is sent and whether they can be delivered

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
