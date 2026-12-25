<!-- Generated from skills/temps-cli/references/COMMANDS.md. Do not edit manually. -->

# `users` command reference

Apply [the CLI runtime and safety contract](../cli-runtime.md) before executing a command. Runtime `--help` is authoritative.

## Contents

- [`users get`](#users-get)
- [`users list`](#users-list-alias-ls)
- [`users create`](#users-create-alias-add)
- [`users me`](#users-me)
- [`users remove`](#users-remove-alias-rm)
- [`users restore`](#users-restore)
- [`users reset-password`](#users-reset-password)
- [`users reset-mfa`](#users-reset-mfa)
- [`users role`](#users-role)
- [`users update-self`](#users-update-self)
- [`users disable-mfa`](#users-disable-mfa)
- [`users setup-mfa`](#users-setup-mfa)
- [`users verify-and-enable-mfa`](#users-verify-and-enable-mfa)
- [`users change-password-self`](#users-change-password-self)
- [`users update`](#users-update)
- [`users sessions`](#users-sessions)
- [`users sso-link`](#users-sso-link)
- [`users role-requests`](#users-role-requests)

## `users`

Manage platform users

**Subcommands:**

- `get` - Show one platform user
- `list` (`ls`) - List all users
- `create` (`add`) - Create a new user
- `me` - Show current user info
- `remove` (`rm`) - Remove a user
- `restore` - Restore a deleted user
- `reset-password` - Reset another user's password to a generated temporary one. The user is signed out of every browser session and must choose a new password at next sign-in
- `reset-mfa` - Remove another user's MFA (authenticator and recovery codes) after they lost both. The user is signed out of every session. Password sign-in is blocked when require_mfa_for_admins applies; arrange SSO access or a temporary policy change before resetting MFA. Otherwise, sign in with a password to enroll again
- `role` - Manage user roles
- `update-self` - Update current user's information
- `disable-mfa` - Disable mfa
- `setup-mfa` - Setup mfa
- `verify-and-enable-mfa` - Verify and enable mfa
- `change-password-self` - Change password self
- `update` - Update user information (admin only)
- `sessions` - Sessions commands
- `sso-link` - Sso link commands
- `role-requests` - Role requests commands

### `users get`

Show one platform user

**Usage:** `users get <user-id> [options]`

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--json` | Output in JSON format | - | No |

### `users list` (alias: `ls`)

List all users

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--json` | Output in JSON format | - | No |

### `users create` (alias: `add`)

Create a new user

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `-u, --username <username>` | Username | - | No |
| `-e, --email <email>` | Email address | - | No |
| `-p, --password <password>` | Password (if not provided, invite email will be sent) (a secret: agents use `--password-file` or `--password-stdin`, never this flag) | - | No |
| `-r, --roles <roles>` | Comma-separated roles (admin, user) | - | No |
| `--must-change-password` | Make the user choose a new password at first sign-in | - | No |
| `-y, --yes` | Skip confirmation prompts (for automation) | - | No |
| `--password-file <path>` | Read the password from a file (- reads stdin) instead of --password | - | No |
| `--password-stdin` | Read the password from stdin instead of --password | - | No |
| `--trim-trailing-newline` | Drop exactly one trailing newline (\n or \r\n) from a value read from a file or stdin (kept byte-for-byte by default) | - | No |

### `users me`

Show current user info

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--json` | Output in JSON format | - | No |

### `users remove` (alias: `rm`)

Remove a user

**Run by the person, not the agent.** It removes, overwrites, revokes or reverts something. Follow the rules for destructive operations: the person names the exact target and runs it in their own terminal. Never add a flag that skips a confirmation.

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--id <id>` | User ID | - | Yes |
| `-f, --force` | Skip confirmation | - | No |
| `-y, --yes` | Skip confirmation prompts (alias for --force) | - | No |

### `users restore`

Restore a deleted user

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--id <id>` | User ID | - | Yes |

### `users reset-password`

Reset another user's password to a generated temporary one. The user is signed out of every browser session and must choose a new password at next sign-in

**Run by the person, not the agent.** It removes, overwrites, revokes or reverts something. Follow the rules for destructive operations: the person names the exact target and runs it in their own terminal. Never add a flag that skips a confirmation.

**Run by the person, not the agent.** It prints a credential, or a link that leads to one, which belongs in their own terminal and never in an agent session.

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--id <id>` | User ID | - | Yes |
| `--json` | Output in JSON format | - | No |
| `-y, --yes` | Skip confirmation prompt (for automation) | - | No |

### `users reset-mfa`

Remove another user's MFA (authenticator and recovery codes) after they lost both. The user is signed out of every session. Password sign-in is blocked when require_mfa_for_admins applies; arrange SSO access or a temporary policy change before resetting MFA. Otherwise, sign in with a password to enroll again

**Run by the person, not the agent.** It removes, overwrites, revokes or reverts something. Follow the rules for destructive operations: the person names the exact target and runs it in their own terminal. Never add a flag that skips a confirmation.

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--id <id>` | User ID | - | Yes |
| `--json` | Output in JSON format | - | No |
| `-y, --yes` | Skip confirmation prompt (for automation) | - | No |

### `users role`

Manage user roles

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--id <id>` | User ID | - | Yes |
| `--add <role>` | Add a role to user | - | No |
| `--remove <role>` | Remove a role from user | - | No |
| `--set <role>` | Make this the only role of the user, in one step | - | No |

### `users update-self`

Update current user's information

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--email <value>` | Body field email | - | No |
| `--name <value>` | Body field name | - | No |
| `--from-file <path>` | Start the request body from a JSON file (- for stdin); flags override it | - | No |
| `--set <field=value>` | Set a body field by path, e.g. limits.memory=512 (repeatable) | - | No |
| `--json` | Output in JSON format | - | No |

### `users disable-mfa`

Disable mfa

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--code <value>` | Body field code [required] | - | No |
| `--from-file <path>` | Start the request body from a JSON file (- for stdin); flags override it | - | No |
| `--set <field=value>` | Set a body field by path, e.g. limits.memory=512 (repeatable) | - | No |
| `-y, --yes` | Do not ask for confirmation | - | No |
| `--json` | Output in JSON format | - | No |

### `users setup-mfa`

Setup mfa

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--current-password-stdin` | Required to enroll MFA on an account that has a password set (read from stdin) | - | No |
| `--current-password-file <path>` | Required to enroll MFA on an account that has a password set (read from a file) | - | No |
| `--from-file <path>` | Start the request body from a JSON file (- for stdin); flags override it | - | No |
| `--set <field=value>` | Set a body field by path, e.g. limits.memory=512 (repeatable) | - | No |
| `--json` | Output in JSON format | - | No |

### `users verify-and-enable-mfa`

Verify and enable mfa

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--code <value>` | Body field code [required] | - | No |
| `--from-file <path>` | Start the request body from a JSON file (- for stdin); flags override it | - | No |
| `--set <field=value>` | Set a body field by path, e.g. limits.memory=512 (repeatable) | - | No |
| `--json` | Output in JSON format | - | No |

### `users change-password-self`

Change password self

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--current-password-stdin` | Body field current_password [required] (read from stdin) | - | No |
| `--current-password-file <path>` | Body field current_password [required] (read from a file) | - | No |
| `--mfa-code <value>` | TOTP code (or recovery code) | - | No |
| `--new-password-stdin` | Body field new_password [required] (read from stdin) | - | No |
| `--new-password-file <path>` | Body field new_password [required] (read from a file) | - | No |
| `--revoke-other-sessions` | When true, every session OTHER than the one making this request is revoked | - | No |
| `--no-revoke-other-sessions` | Set revoke_other_sessions to false | - | No |
| `--from-file <path>` | Start the request body from a JSON file (- for stdin); flags override it | - | No |
| `--set <field=value>` | Set a body field by path, e.g. limits.memory=512 (repeatable) | - | No |
| `--json` | Output in JSON format | - | No |

### `users update`

Update user information (admin only)

**Usage:** `users update <user-id> [options]`

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--email <value>` | Body field email | - | No |
| `--name <value>` | Deprecated: the old name of 'username', still accepted | - | No |
| `--username <value>` | The new username, as in 'CreateUserRequest' | - | No |
| `--from-file <path>` | Start the request body from a JSON file (- for stdin); flags override it | - | No |
| `--set <field=value>` | Set a body field by path, e.g. limits.memory=512 (repeatable) | - | No |
| `--json` | Output in JSON format | - | No |

### `users sessions`

Sessions commands

**Subcommands:**

- `revoke` - Sign a user out everywhere: end every console session they have and any pending role request (admin only; their password, second factor, roles and API keys are kept)

#### `users sessions revoke`

Sign a user out everywhere: end every console session they have and any pending role request (admin only; their password, second factor, roles and API keys are kept)

**Run by the person, not the agent.** It removes, overwrites, revokes or reverts something. Follow the rules for destructive operations: the person names the exact target and runs it in their own terminal. Never add a flag that skips a confirmation.

**Usage:** `users sessions revoke <user-id> [options]`

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `-y, --yes` | Do not ask for confirmation | - | No |
| `--json` | Output in JSON format | - | No |

### `users sso-link`

Sso link commands

**Subcommands:**

- `reset` - Unlink the identity a user signs in with at one provider and end their sessions and any pending role request, so their next sign-in through that provider links an identity again (admin only; `settings oidc list-providers` shows the ids). The next sign-in must come within an hour to link an admin account through a provider that confirms admin access, so reset when the user is ready to sign in

#### `users sso-link reset`

Unlink the identity a user signs in with at one provider and end their sessions and any pending role request, so their next sign-in through that provider links an identity again (admin only; `settings oidc list-providers` shows the ids). The next sign-in must come within an hour to link an admin account through a provider that confirms admin access, so reset when the user is ready to sign in

**Run by the person, not the agent.** It removes, overwrites, revokes or reverts something. Follow the rules for destructive operations: the person names the exact target and runs it in their own terminal. Never add a flag that skips a confirmation.

**Usage:** `users sso-link reset <user-id> <provider-id> [options]`

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `-y, --yes` | Do not ask for confirmation | - | No |
| `--json` | Output in JSON format | - | No |

### `users role-requests`

Role requests commands

**Subcommands:**

- `list` - List privileged roles single sign-on asked for and is holding for an administrator to confirm
- `confirm` - Grant the privileged role a user's single sign-on asked for. It replaces the user's roles: every other role they hold is removed, any change to their roles revokes their ingress login grants, and a newly granted role signs them out of every session so their next sign-in meets the requirements for it. Give the request_id from `role-requests list`: a request that was replaced since is refused (409)
- `dismiss` - Dismiss a user's pending role request; they keep the role they hold. Give the request_id from `role-requests list`: a request that was replaced since is refused (409)

#### `users role-requests list`

List privileged roles single sign-on asked for and is holding for an administrator to confirm

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--page <n>` | Query parameter page | - | No |
| `--page-size <n>` | Query parameter page_size | - | No |
| `--json` | Output in JSON format | - | No |

#### `users role-requests confirm`

Grant the privileged role a user's single sign-on asked for. It replaces the user's roles: every other role they hold is removed, any change to their roles revokes their ingress login grants, and a newly granted role signs them out of every session so their next sign-in meets the requirements for it. Give the request_id from `role-requests list`: a request that was replaced since is refused (409)

**Run by the person, not the agent.** It removes, overwrites, revokes or reverts something. Follow the rules for destructive operations: the person names the exact target and runs it in their own terminal. Never add a flag that skips a confirmation.

**Usage:** `users role-requests confirm <user-id> <request-id> [options]`

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `-y, --yes` | Do not ask for confirmation | - | No |
| `--json` | Output in JSON format | - | No |

#### `users role-requests dismiss`

Dismiss a user's pending role request; they keep the role they hold. Give the request_id from `role-requests list`: a request that was replaced since is refused (409)

**Usage:** `users role-requests dismiss <user-id> <request-id> [options]`

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--json` | Output in JSON format | - | No |
