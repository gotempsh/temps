<!-- Generated from skills/temps-cli/references/COMMANDS.md. Do not edit manually. -->

# `image-policy` command reference

Apply [the CLI runtime and safety contract](../cli-runtime.md) before executing a command. Runtime `--help` is authoritative.

## `image-policy`

Which images may be deployed, on the whole server or in one environment

**Subcommands:**

- `show` - Show the image policy of the server, or of an environment
- `set` - Change the image policy of the server (instance administrators), or of an environment

### `image-policy show`

Show the image policy of the server, or of an environment

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `-e, --environment <environment>` | Environment name or slug (default: the whole server) | - | No |
| `-p, --project <project>` | Project slug or ID of the environment | - | No |
| `--json` | Output in JSON format | - | No |

### `image-policy set`

Change the image policy of the server (instance administrators), or of an environment

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--require-digest <on\|off>` | Refuse a registry image that is not pinned as name@sha256:... | - | Yes |
| `-e, --environment <environment>` | Environment name or slug (default: the whole server) | - | No |
| `-p, --project <project>` | Project slug or ID of the environment | - | No |
| `--json` | Output in JSON format | - | No |
