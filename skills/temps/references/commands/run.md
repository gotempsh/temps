<!-- Generated from skills/temps-cli/references/COMMANDS.md. Do not edit manually. -->

# `run` command reference

Apply [the CLI runtime and safety contract](../cli-runtime.md) before executing a command. Runtime `--help` is authoritative.

## `run`

Run a coding agent (claude, codex, …) in this directory's sandbox as if it were local

**Usage:** `run <agent> [args...] [options]`

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--sandbox <id>` | Use this sandbox instead of the one linked to this directory | - | No |
| `--new` | Create a fresh sandbox for this directory | - | No |
| `--no-upload` | Do not upload the working tree when creating the sandbox | - | No |
| `--no-bypass` | Keep the agent's own approval prompts (also kept when its arguments choose an approval mode) | - | No |
| `--no-pull` | Do not apply the sandbox's changes locally when the agent exits | - | No |
| `-e, --env <NAME[=VALUE]>` | Extra variable for the agent (repeatable) | - | No |
| `--image <image>` | Image for a new sandbox | - | No |
| `--backend <backend>` | Backend for a new sandbox | - | No |
| `--tab <tab>` | Terminal tab id (reattaches if it is still running) | - | No |
| `--workspace <dir>` | Local directory to run in (default: the current directory) | - | No |
| `--sync-every <seconds>` | Also apply the sandbox's changes locally every N seconds while the agent runs | - | No |
| `--no-path-map` | In piped mode, do not translate between local and sandbox paths | - | No |
| `--allow-plaintext` | Send the agent's credentials even over a plain http:// API URL to another host | - | No |
