<!-- Generated from skills/temps-cli/references/COMMANDS.md. Do not edit manually. -->

# `env:push` command reference

Apply [the CLI runtime and safety contract](../cli-runtime.md) before executing a command. Runtime `--help` is authoritative.

## `env:push`

Push environment variables from a .env file

**With `--overwrite`, run by the person, not the agent.** It then removes or overwrites what is there. Follow the rules for destructive operations, and never add a flag that skips a confirmation.

**Usage:** `env:push [file] [options]`

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `-e, --environment <names>` | Comma-separated environment names | - | No |
| `-p, --project <project>` | Project slug | - | No |
| `--overwrite` | Overwrite existing variables | - | No |
