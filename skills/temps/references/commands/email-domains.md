<!-- Generated from skills/temps-cli/references/COMMANDS.md. Do not edit manually. -->

# `email-domains` command reference

Apply [the CLI runtime and safety contract](../cli-runtime.md) before executing a command. Runtime `--help` is authoritative.

## `email-domains` (alias: `edom`)

Manage email domains for transactional email

**Subcommands:**

- `list` (`ls`) - List all email domains
- `create` (`add`) - Create a new email domain
- `import` - Import an existing domain identity that was already provisioned in the provider console. Fetches the current verification state without re-creating the identity.
- `show` - Show email domain details
- `remove` (`rm`) - Remove an email domain
- `by-name` - Look up an email domain by domain name
- `dns-records` - Get DNS records for an email domain
- `setup-dns` - Setup DNS records using a configured DNS provider
- `verify` - Verify an email domain DNS configuration
- `register` - Register a new sender domain for one project and grant it to that project only (works with a project-scoped API key); it sends nothing until verified
- `projects` - List projects authorized to send through an email domain
- `authorize-project` - Authorize a project to send through an email domain
- `revoke-project` - Revoke a project's permission to send through an email domain
- `fallbacks` - List the providers that send a domain's email when its own refuses it, in order
- `add-fallback` - Add a fallback provider to an email domain; it sends nothing until verified
- `verify-fallback` - Verify an email domain at a fallback provider
- `order-fallbacks` - Set the order the fallback providers of an email domain are tried in
- `remove-fallback` - Remove a fallback provider from an email domain

### `email-domains list` (alias: `ls`)

List all email domains

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--json` | Output in JSON format | - | No |

### `email-domains create` (alias: `add`)

Create a new email domain

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `-d, --domain <domain>` | Domain name (e.g., mail.example.com) | - | No |
| `--provider-id <id>` | Email provider ID | - | No |
| `-y, --yes` | Skip confirmation prompts (for automation) | - | No |

### `email-domains import`

Import an existing domain identity that was already provisioned in the provider console. Fetches the current verification state without re-creating the identity.

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `-d, --domain <domain>` | Domain name (e.g., mail.example.com) | - | No |
| `--provider-id <id>` | Email provider ID | - | No |
| `--provider-identity-id <id>` | Provider-internal identity UUID (required for Scaleway; omit for SES) | - | No |
| `-y, --yes` | Skip confirmation prompts (for automation) | - | No |

### `email-domains show`

Show email domain details

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--id <id>` | Email domain ID | - | Yes |
| `--json` | Output in JSON format | - | No |

### `email-domains remove` (alias: `rm`)

Remove an email domain

**Run by the person, not the agent.** It removes, overwrites, revokes or reverts something. Follow the rules for destructive operations: the person names the exact target and runs it in their own terminal. Never add a flag that skips a confirmation.

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--id <id>` | Email domain ID | - | Yes |
| `--delete-from-provider` | Also delete the domain at the email provider (SES, etc.) | - | No |
| `-f, --force` | Skip confirmation | - | No |
| `-y, --yes` | Skip confirmation prompts (alias for --force) | - | No |

### `email-domains by-name`

Look up an email domain by domain name

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `-d, --domain <domain>` | Domain name | - | Yes |
| `--json` | Output in JSON format | - | No |

### `email-domains dns-records`

Get DNS records for an email domain

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--id <id>` | Email domain ID | - | Yes |
| `--json` | Output in JSON format | - | No |

### `email-domains setup-dns`

Setup DNS records using a configured DNS provider

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--id <id>` | Email domain ID | - | Yes |
| `--dns-provider-id <id>` | DNS provider ID to use | - | No |

### `email-domains verify`

Verify an email domain DNS configuration

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--id <id>` | Email domain ID | - | Yes |
| `--project-id <id>` | Verify a domain granted to this project through the project route (works with a project-scoped API key) | - | No |

### `email-domains register`

Register a new sender domain for one project and grant it to that project only (works with a project-scoped API key); it sends nothing until verified

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--project-id <id>` | Project ID | - | Yes |
| `-d, --domain <domain>` | Domain name (e.g., mail.example.com) | - | Yes |
| `--provider-id <id>` | Email provider ID (optional when exactly one active provider exists) | - | No |

### `email-domains projects`

List projects authorized to send through an email domain

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--id <id>` | Email domain ID | - | Yes |
| `--json` | Output in JSON format | - | No |

### `email-domains authorize-project`

Authorize a project to send through an email domain

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--id <id>` | Email domain ID | - | Yes |
| `--project-id <id>` | Project ID | - | Yes |

### `email-domains revoke-project`

Revoke a project's permission to send through an email domain

**Run by the person, not the agent.** It removes, overwrites, revokes or reverts something. Follow the rules for destructive operations: the person names the exact target and runs it in their own terminal. Never add a flag that skips a confirmation.

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--id <id>` | Email domain ID | - | Yes |
| `--project-id <id>` | Project ID | - | Yes |
| `-f, --force` | Skip confirmation | - | No |
| `-y, --yes` | Skip confirmation prompts (alias for --force) | - | No |

### `email-domains fallbacks`

List the providers that send a domain's email when its own refuses it, in order

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--id <id>` | Email domain ID | - | Yes |
| `--json` | Output in JSON format | - | No |

### `email-domains add-fallback`

Add a fallback provider to an email domain; it sends nothing until verified

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--id <id>` | Email domain ID | - | Yes |
| `--provider-id <id>` | Email provider ID | - | Yes |
| `--existing` | The domain is already set up at this provider | - | No |
| `--provider-identity-id <id>` | The provider's ID of that domain (required for Scaleway with --existing) | - | No |

### `email-domains verify-fallback`

Verify an email domain at a fallback provider

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--id <id>` | Email domain ID | - | Yes |
| `--provider-id <id>` | Email provider ID | - | Yes |

### `email-domains order-fallbacks`

Set the order the fallback providers of an email domain are tried in

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--id <id>` | Email domain ID | - | Yes |
| `--provider-ids <ids>` | Every fallback provider ID, first to last (e.g., 4,7) | - | Yes |

### `email-domains remove-fallback`

Remove a fallback provider from an email domain

**Run by the person, not the agent.** It removes, overwrites, revokes or reverts something. Follow the rules for destructive operations: the person names the exact target and runs it in their own terminal. Never add a flag that skips a confirmation.

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--id <id>` | Email domain ID | - | Yes |
| `--provider-id <id>` | Email provider ID | - | Yes |
| `--delete-from-provider` | Also delete the domain at that provider (SES, etc.) | - | No |
| `-f, --force` | Skip confirmation | - | No |
| `-y, --yes` | Skip confirmation prompts (alias for --force) | - | No |
