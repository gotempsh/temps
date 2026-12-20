<!-- Generated from skills/temps-cli/references/COMMANDS.md. Do not edit manually. -->

# `email-inbound` command reference

Apply [the CLI runtime and safety contract](../cli-runtime.md) before executing a command. Runtime `--help` is authoritative.

## `email-inbound` (alias: `inbound`)

Receive email through AWS SES: domains, addresses and received mail

**Subcommands:**

- `status` - Whether receiving is set up, and what is missing if not
- `plan` - Show what setting up receiving on an email domain would change in AWS, without changing it
- `setup` - Set up receiving on an email domain: shows the plan, then applies it once confirmed
- `domains` - Domains that receive mail
- `addresses` - Addresses that deliver mail to a project
- `messages` - Received mail
- `stats` - How much mail arrived and how much failed spam, virus, SPF, DKIM or DMARC checks

### `email-inbound status`

Whether receiving is set up, and what is missing if not

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--json` | Output in JSON format | - | No |

### `email-inbound plan`

Show what setting up receiving on an email domain would change in AWS, without changing it

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--email-domain-id <id>` | Verified SES email domain ID | - | Yes |
| `--json` | Output in JSON format | - | No |

### `email-inbound setup`

Set up receiving on an email domain: shows the plan, then applies it once confirmed

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--email-domain-id <id>` | Verified SES email domain ID | - | Yes |
| `--retention-days <days>` | Days raw mail is kept in your S3 bucket (default 30) | - | No |
| `-y, --yes` | Apply without asking | - | No |

### `email-inbound domains`

Domains that receive mail

**Subcommands:**

- `list` (`ls`) - List receiving domains
- `show` - Show a receiving domain, with the rule to add if its rule set is yours
- `recheck` - Check the AWS side again (after adding a rule yourself) and repair what Temps owns
- `retention` - Change how many days raw mail is kept in the S3 bucket
- `remove` (`rm`) - Stop receiving on a domain and delete its addresses and received mail from Temps; reports what stays in AWS
- `health` - Check MX, the receipt rule, the SNS subscription and the bucket
- `test` - Send a test message to the domain through SES and wait for it to arrive
- `unrouted` - Mail for addresses that do not exist (kept 7 days, metadata only)

#### `email-inbound domains list` (alias: `ls`)

List receiving domains

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--json` | Output in JSON format | - | No |

#### `email-inbound domains show`

Show a receiving domain, with the rule to add if its rule set is yours

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--id <id>` | Receiving domain ID | - | Yes |
| `--json` | Output in JSON format | - | No |

#### `email-inbound domains recheck`

Check the AWS side again (after adding a rule yourself) and repair what Temps owns

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--id <id>` | Receiving domain ID | - | Yes |

#### `email-inbound domains retention`

Change how many days raw mail is kept in the S3 bucket

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--id <id>` | Receiving domain ID | - | Yes |
| `--days <days>` | Days to keep raw mail (1-365) | - | Yes |

#### `email-inbound domains remove` (alias: `rm`)

Stop receiving on a domain and delete its addresses and received mail from Temps; reports what stays in AWS

**Run by the person, not the agent.** It removes, overwrites, revokes or reverts something. Follow the rules for destructive operations: the person names the exact target and runs it in their own terminal. Never add a flag that skips a confirmation.

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--id <id>` | Receiving domain ID | - | Yes |
| `-y, --yes` | Skip confirmation | - | No |

#### `email-inbound domains health`

Check MX, the receipt rule, the SNS subscription and the bucket

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--id <id>` | Receiving domain ID | - | Yes |
| `--refresh` | Run the checks now instead of using the last result | - | No |
| `--json` | Output in JSON format | - | No |

#### `email-inbound domains test`

Send a test message to the domain through SES and wait for it to arrive

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--id <id>` | Receiving domain ID | - | Yes |
| `--probe-id <id>` | Show an earlier test instead of sending a new one | - | No |
| `--no-wait` | Print the test ID and return without waiting | - | No |
| `--json` | Output in JSON format | - | No |

#### `email-inbound domains unrouted`

Mail for addresses that do not exist (kept 7 days, metadata only)

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--id <id>` | Receiving domain ID | - | Yes |
| `--page <n>` | Page number | `1` | No |
| `--page-size <n>` | Results per page (max 100) | `20` | No |
| `--json` | Output in JSON format | - | No |

### `email-inbound addresses`

Addresses that deliver mail to a project

**Subcommands:**

- `list` (`ls`) - List receiving addresses
- `add` - Route an address (local part @ receiving domain) to a project
- `update` - Rename an address or change whether suspicious mail sends the email.received webhook
- `remove` (`rm`) - Stop receiving on an address; received mail is kept

#### `email-inbound addresses list` (alias: `ls`)

List receiving addresses

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--domain-id <id>` | Only this receiving domain | - | No |
| `--project-id <id>` | Only this project | - | No |
| `--page <n>` | Page number | `1` | No |
| `--page-size <n>` | Results per page (max 100) | `20` | No |
| `--json` | Output in JSON format | - | No |

#### `email-inbound addresses add`

Route an address (local part @ receiving domain) to a project

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--domain-id <id>` | Receiving domain ID | - | Yes |
| `--local-part <name>` | The part before @, e.g. support | - | Yes |
| `--project-id <id>` | Project that receives the mail | - | Yes |
| `--name <name>` | A label for the address | - | No |
| `--deliver-suspicious` | Also send the email.received webhook for mail that fails the spam or DMARC check (all mail is stored; mail failing the virus scan never sends it) | - | No |

#### `email-inbound addresses update`

Rename an address or change whether suspicious mail sends the email.received webhook

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--id <id>` | Address ID | - | Yes |
| `--name <name>` | A label for the address | - | No |
| `--deliver-suspicious` | Send the email.received webhook for mail that fails the spam or DMARC check (never for mail failing the virus scan) | - | No |
| `--no-deliver-suspicious` | Store mail that fails the spam or DMARC check without sending the webhook | - | No |

#### `email-inbound addresses remove` (alias: `rm`)

Stop receiving on an address; received mail is kept

**Run by the person, not the agent.** It removes, overwrites, revokes or reverts something. Follow the rules for destructive operations: the person names the exact target and runs it in their own terminal. Never add a flag that skips a confirmation.

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--id <id>` | Address ID | - | Yes |
| `-y, --yes` | Skip confirmation | - | No |

### `email-inbound messages`

Received mail

**Subcommands:**

- `list` (`ls`) - List received mail, newest first
- `show` - Show a message, its verdicts, text body and attachments
- `attachment` - Save an attachment of a message to a file

#### `email-inbound messages list` (alias: `ls`)

List received mail, newest first

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--project-id <id>` | Only this project | - | No |
| `--domain-id <id>` | Only this receiving domain | - | No |
| `--address-id <id>` | Only this address | - | No |
| `--from <text>` | Sender address contains this text | - | No |
| `--after <message-id>` | Only mail stored after this message, oldest first (catch up from the last one you handled) | - | No |
| `--verdict <verdict>` | Only mail with this SES verdict: suspicious, clean, spam, virus, dmarc_fail, spf_fail or dkim_fail | - | No |
| `--page <n>` | Page number | `1` | No |
| `--page-size <n>` | Results per page (max 100) | `20` | No |
| `--json` | Output in JSON format | - | No |

#### `email-inbound messages show`

Show a message, its verdicts, text body and attachments

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--id <id>` | Message ID | - | Yes |
| `--json` | Output in JSON format (includes the HTML body) | - | No |

#### `email-inbound messages attachment`

Save an attachment of a message to a file

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--id <id>` | Message ID | - | Yes |
| `--attachment-id <id>` | Attachment ID | - | Yes |
| `-o, --output <path>` | File to write (default: the attachment name) | - | No |
| `-f, --force` | Overwrite the file if it exists | - | No |

### `email-inbound stats`

How much mail arrived and how much failed spam, virus, SPF, DKIM or DMARC checks

**Options:**

| Flag | Description | Default | Required |
|------|-------------|---------|----------|
| `--project-id <id>` | Only this project | - | No |
| `--domain-id <id>` | Only this receiving domain | - | No |
| `--address-id <id>` | Only this address | - | No |
| `--days <n>` | Days to cover, ending today (max 90) | `30` | No |
| `--json` | Output in JSON format | - | No |
