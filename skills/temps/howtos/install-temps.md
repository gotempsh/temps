# Install or self-host Temps

Use this journey when the user wants a Temps instance that does not exist yet:
"install Temps", "self-host Temps", "set up Temps on my server", or a request
started from the temps.sh install prompt. To connect to an instance that
already exists, skip to [Sign in](#sign-in), then
[Connect the AI client](#connect-the-ai-client).

These pages follow the newest release on the beta channel, the one they install.
On an older version, a command can be missing: check its `--help`.

This page holds the rules and the steps every install shares. Each target has a
page of its own. Follow one row, in order, and open no other target's page:

| Target | Then read | Then | Finally |
|---|---|---|---|
| This computer | [install-local.md](install-local.md) (`https://temps.sh/agent/guide/local`) | [Verify](#verify) | [first-project.md](first-project.md) (`https://temps.sh/agent/guide/project`) |
| An existing Linux server | [install-server.md](install-server.md) (`https://temps.sh/agent/guide/server`) | [Hand over the password](#hand-over-the-password), [Sign in](#sign-in), [Verify](#verify) | [first-project.md](first-project.md) (`https://temps.sh/agent/guide/project`) |
| A new server, at any cloud provider | [install-new-server.md](install-new-server.md) (`https://temps.sh/agent/guide/new-server`) | As an existing Linux server, from its page on | |

If you fetched this from `temps.sh/agent/guide`, fetch each page with
`curl -fsSL <url>`, read it in full, and follow it over the copy in an
installed Temps skill, which can be older. If a page cannot be fetched, tell
the user and stop.

## Rules

| Rule | Why |
|---|---|
| Run the commands yourself, one step at a time: a sentence before, the result in a line or two after. No plan up front. | The user follows along. |
| Leave to the user what handles a password, signs them in or destroys something: give them the command, and say why. | Those are theirs to run. |
| Replace every `<placeholder>`, and write each command out in full. | Shell variables do not survive between your commands, and zsh does not split one (`$ssh_opts`) into words. |
| Read the whole output of `drop` and `install.sh`. Never pipe them into `tail`, `head` or `grep`. | The line you need may be the one cut off. |
| Never read, print or copy a password, database URL or API key, and never have the user print one here. | It would stay in this conversation. |
| Never pipe a download into a shell. Never skip TLS verification. | |
| Confirm once before a step that changes a server or costs money, and for nothing else this guide does not ask about. | |
| Never stop, replace or delete a service that already runs without the user's yes. | |
| If a step's output is not the one given, stop and show the user the output and what you suggest. | |

"A terminal window of their own" means one outside the app you run in. A
terminal panel, a Run button, the `!` prefix or a shell tab inside a coding
agent, an editor with one, or a desktop chat app is **not** that: what is run
there can reach this conversation. Say so when you hand over such a command.

Write CLI commands as `bunx @temps-sdk/cli@beta ...` (or `npx`), also where the
CLI's own output suggests `temps ...`: there may be no `temps` command on the
user's computer.

## Ask once, at the start

The first message asks, together, for what the user has not already said, with
your multiple-choice question tool if you have one:

1. Where: **this computer** (to try Temps; apps are reachable only from it), **an
   existing Linux server** they can SSH into (ask for `user@host` or an SSH
   alias), or **a new server**, which you help them create at a cloud provider
   (Hetzner, DigitalOcean, OVHcloud, AWS, Google Cloud, Azure or another), and
   which that provider bills. Who may reach a server (anyone on the internet,
   only their devices on Tailscale, only a private network they have, or what
   they describe) is asked at its go-ahead; keep what they already said.
2. The email of their Temps admin account. Never invent one.

Everything else waits for the step that needs it: the server's address (its one
go-ahead question), a new server's provider and price, values a project needs.
Add no questions about observability, Git providers or backups.

| Answer | Must match |
|---|---|
| Email | `name@host`, no spaces or quotes, not starting with `-` |
| SSH destination | `^([A-Za-z_][A-Za-z0-9_-]*@)?[A-Za-z0-9][A-Za-z0-9.-]*$` |
| SSH port, key file | Digits; a path. They go on every `ssh` command as `-p`, `-i` |
| Domain | `^[a-z0-9][a-z0-9.-]*\.[a-z]{2,}$` |

## Hand over the password

The user needs the first password to approve the sign-in. Give them one command
that copies it to their clipboard, with the same `-p` and `-i` you used, to run
in a [terminal window of their own](#rules):

```sh
# a server (with `sudo cat` when the user is not root):
ssh -p <port> -i <key file> <destination> cat /root/.temps/admin-password | tr -d '\n' | pbcopy
# this computer (`bun -p` without Node.js):
node -p 'require(os.homedir() + "/.temps/local/state.json").adminPassword' | tr -d '\n' | pbcopy
```

Leave out `-p` or `-i` only when you connected without it. `pbcopy` is macOS:
use `wl-copy` or `xclip -selection clipboard` on Linux and `clip.exe` on WSL. On
a server, tell them to change it in the console once they are in; the file then
no longer holds their password.

## Sign in

`start` on this computer signs in by itself, as the context `local`. For a
server the user signs in: it prints an approval link, and approving it creates a
key with their whole role, so neither belongs in this session.

Name the context after the console's host with dashes for dots
(`console-203-0-113-7-sslip-io`), never a generic name such as `production`: that
may be another server's. First see which exist (this prints no key):

```bash
bunx @temps-sdk/cli@beta context list --json
```

| A context | Do |
|---|---|
| With this console's `url` (ignore a final `/api`) | Check it with `whoami`. It answers: use it, and skip the sign-in. Key rejected (a rebuilt server): the user signs in again under that same name. |
| With your name, but another `url` | Signing in would replace it. Pick another name. Never remove, rename or switch their contexts. |
| Neither | The user signs in under your name. |

Give them this, with the console URL and the name filled in (`http://` on a
private install or a private network), to run in a
[terminal window of their own](#rules), in the same message as the password
command when they need both:

**The user runs:**

```bash person-runs
bunx @temps-sdk/cli@beta login https://console.example.com --context console-example-com
```

It opens their browser; where there is none it prints the link there. They check
that the code on the approval page is the one in their terminal, then approve.
When they say it is done, check with `whoami` as in [Verify](#verify): what they
say is a cue to check, not proof. Never run `login` yourself, never ask for the
link, a code, an API key or a password, and never read `~/.temps`.

## Verify

```bash
bunx @temps-sdk/cli@beta --target-context <context> whoami
```

Report the identity and the console URL, and request that URL (HTTPS; HTTP for
`local` and a private address). On a server also check what apps will be called:

```bash
bunx @temps-sdk/cli@beta --target-context <context> settings fields preview_domain
bunx @temps-sdk/cli@beta --target-context <context> settings fields external_url
```

They must be `<domain>` and the console URL. If one differs, tell the user both
values and ask before correcting it with `settings set-preview-domain` or
`settings set-external-url`.

## Connect the AI client

Only when the user asked for this or accepted the offer at the end of
[first-project.md](first-project.md): it changes the instance and restarts the
client. Enable MCP once per instance (admin), then see what the client has:

```bash
bunx @temps-sdk/cli@beta --target-context <context> mcp enable
bunx @temps-sdk/cli@beta --target-context <context> mcp status
```

`configured` there means an entry exists, not that its key works, and not that
it is this instance. For Claude Code, `claude mcp list` shows the entry's
address and whether it connects. Never open a client's config file, and never
run `claude mcp get`: both can show the key.

| The client's `temps` entry | Do |
|---|---|
| None | Add it. |
| This instance's URL, connected | Nothing: it already works. |
| This instance's URL, not connected (a rejected key, usual after a rebuild) | Say so, and ask to replace it. The user removes it; then add and check. |
| Another instance's URL, or unknown | Say what it would replace, and ask. The user removes it; then add and check. |

Only to replace an entry:

**The user runs:**

```bash person-runs
bunx @temps-sdk/cli@beta --target-context <context> mcp remove claude-code
```

Then:

```bash
bunx @temps-sdk/cli@beta --target-context <context> mcp add claude-code -y
claude mcp list
```

Without `-y`, `mcp add` stops at a prompt your shell cannot answer. Its exit code
does not prove the connection works: for Claude Code `claude mcp list` must show
`temps` as connected, and any other client shows it after its restart, so say it
is not verified yet. "Already configured" means it kept the old entry: unless the
check says connected, the user removes it and you add it again.

Clients: `claude-code`, `claude-desktop`, `codex`, `cursor`, `vscode`,
`windsurf`, `zed`. **Codex**: `mcp add codex` prints the new key, so never run
it here. The user runs it in a [terminal window of their own](#rules) and follows
what it says about the key. For Claude Desktop, the Temps extension
(`temps.mcpb` on each release of gotempsh/temps) is an alternative: the user
enters the console URL and a key in its settings, never in the chat.

The key is scoped and read-only unless the user asks for write tools. Tell them
to restart the client. See
[the mcp reference](../references/commands/mcp.md).
