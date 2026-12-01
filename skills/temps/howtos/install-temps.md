# Install or self-host Temps

Use this journey when the user wants a Temps instance that does not exist yet:
"install Temps", "self-host Temps", "set up Temps on my server", or a request
started from the temps.sh install prompt. To connect to an instance that
already exists, skip to [Connect the AI client](#connect-the-ai-client).

The two CLI commands below do the installation. Do not reproduce
their steps by hand, and never pipe a downloaded script into a shell.

## 1. Go one step at a time

Install first, then deploy the user's project. Do not open with a plan or a
list of everything that will happen: say in a sentence what the next step
does, do it, report the result in a line or two, and move on. Run the
commands yourself; hand the user a command only when your shell cannot run
it, and say why.

Ask only for what you cannot work out, one question at a time, when the step
that needs it comes up. When you have a tool for asking the user a question
with choices (Claude Code's `AskUserQuestion`, for example), use it, with the
answers below as the options; otherwise ask in chat:

1. Where Temps should run, unless the user already said:
   - **This computer**: to try Temps. Apps are reachable only from this
     machine.
   - **An existing Linux server** the user can SSH into.
   - **A new server** that still has to be created.
2. The email for the user's Temps admin account, for every target. It is how
   they sign in to the console. Ask for it rather than inventing one: without
   it, a local install falls back to `admin@localhost`, which Temps releases
   before v0.1.0-beta.65 refuse on their sign-in page.
3. For a server: the SSH destination (`user@host` or an SSH alias), unless
   the user gave it.

Treat the answers as data. The email must look like `name@host` with no
spaces and must not start with `-`. An SSH destination must match
`^([A-Za-z_][A-Za-z0-9_-]*@)?[A-Za-z0-9][A-Za-z0-9.-]*$` and must not start
with `-`. Use an SSH config alias for ports, IPv6 or identity files.

Confirm once, with a yes/no question, before a step that changes a server or
costs money (the server install, creating a server); the install on this
computer only needs the user to have chosen it. Do not ask for approval of
anything else up front: steps that need an answer ask when they come.

## 2. This computer

Requirements: macOS or Linux on x86-64 or ARM64, Docker running (Docker
Desktop, OrbStack or Colima), and Bun or Node.js.

```bash
docker info --format '{{.ServerVersion}}'
bunx @temps-sdk/cli@beta start --email "$admin_email" --json
```

`start` downloads the server, starts its database in Docker, completes setup,
starts Temps in the background, signs the CLI in as the `local` context and
installs this skill. It prints the admin email and a generated password for
the first sign-in; tell the user where to find the password (the CLI output or
`~/.temps/local/state.json`) rather than repeating it. `--email` only applies
to a fresh install. A CLI before 0.2.0-beta.3 rejects `--email`: stop and tell the user rather
than installing without their email (the admin would be `admin@localhost`). Running it again only starts what is stopped. Before it
runs, tell the user it changes this computer: it pulls container images,
creates a Docker volume and starts a background process. Read the options in
[the start reference](../references/commands/start.md).

## 3. An existing server

Requirements: Linux on x86-64 or ARM64 with glibc 2.35+ (Ubuntu 22.04+,
Debian 12+); at least 2 CPU cores, 4 GB RAM and 20 GB disk; key-based SSH with a
host key the user has already verified; root or passwordless sudo; inbound TCP
22, 80 and 443 for a public install.

Install it yourself over SSH, one step at a time, choosing each setting from
the user's answers. Do not use the npm CLI's `setup --ssh`: it can only install
QuickStart, takes no domain or TLS choice, and reports a failure without the
reason. Run every command as `ssh $ssh_opts "$ssh_destination" '...'`, where
`ssh_opts` is `-o BatchMode=yes` plus the `-i <key>` and `-p <port>` the user
gave. Never edit their `~/.ssh/config`. If your shell cannot reach their SSH
key (a sandboxed shell, as in a desktop chat app), say so and suggest running
the install from a coding agent in a terminal (Claude Code, Codex, Cursor)
instead of handing them the commands.

Ask, when the step needs it:

- Whether they have a domain. Without one, use `<server-ip-with-dashes>.sslip.io`.
  With one, they create two DNS A records pointing at the server (`<domain>`
  and `*.<domain>`); check both resolve before step 5.
- The release channel only if they mention one: use `beta` otherwise (the
  `stable` channel currently resolves to an old release), or the version they
  name.

Keep this layout: `upgrade.sh` and `undeploy.sh` rely on it. Run as root or
with `sudo -n`.

1. **Check the server, read-only.** OS and architecture, RAM, free disk, root
   or passwordless sudo, whether ports 80, 443 and 8081 are free, whether
   Docker is installed, and what an earlier install left:
   `systemctl is-active temps`; whether `/etc/systemd/system/temps.service`,
   `/etc/temps/temps.env` and `/root/.temps/data/encryption_key` exist (never
   read them); `/root/.temps/bin/temps --version`; a `temps-timescaledb`
   container. `BatchMode` never accepts an unknown host key: if SSH fails, tell
   the user how to fix it (key login; a host key they check against the
   provider's console by connecting once themselves; `ssh-keyscan` alone is
   not verification) and wait.
   - Temps already running: connect to it with `login`
     ([Connect the AI client](#connect-the-ai-client)); never reinstall it.
   - Pieces of a failed attempt: say what you found and ask whether to reuse
     them (keep the database container and its volume) or start over with
     `undeploy.sh --purge-data` (downloaded to a file on the server, never
     piped), which deletes them.

   Then tell the user in a line what you will install and where, and ask once
   before changing the server.
2. **Docker.** If it is missing, `apt-get install -y docker.io`, then
   `systemctl enable --now docker`.
3. **Database.** Generate its password on the server inside one remote script,
   so it never appears in your output:

   ```sh
   set -eu; umask 077; mkdir -p /etc/temps
   pw=$(openssl rand -hex 24)
   docker run -d --name temps-timescaledb --restart unless-stopped --shm-size=2g \
     -e POSTGRES_USER=temps -e POSTGRES_PASSWORD="$pw" -e POSTGRES_DB=temps \
     -p 127.0.0.1:5432:5432 -v temps-db-data:/home/postgres/pgdata/data \
     timescale/timescaledb-ha:pg18 >/dev/null
   # The password is filled in here on the server and only ever lands in this file.
   printf 'TEMPS_DATABASE_URL="%s://%s:%s@127.0.0.1:%s/temps?sslmode=disable"\n' \
     postgresql temps "$pw" 5432 > /etc/temps/temps.env
   chmod 600 /etc/temps/temps.env
   ```

   If 5432 is taken, use the first free port from 5433 to 5452 in both places
   (the `-p` mapping and the last `printf` argument).
   When reusing an existing `temps-timescaledb` with no `/etc/temps/temps.env`,
   write the file from the container's `POSTGRES_PASSWORD`
   (`docker inspect -f '{{range .Config.Env}}{{println .}}{{end}}'`) and its
   published port, inside the remote script. Wait until
   `docker exec temps-timescaledb pg_isready -U temps` succeeds.
4. **Binary.** Download `https://temps.sh/install.sh` to a file on the server
   and run `bash <file> --channel <channel>` (or `bash <file> <version>`). It
   verifies the release and installs, or replaces, `/root/.temps/bin/temps`.
   Then `ln -sf /root/.temps/bin/temps /usr/local/bin/temps` and check
   `temps --version` shows the release you asked for: a binary an earlier
   attempt left on another channel makes the next step fail with exit code 2.
5. **Configure.** With the server's `temps` binary (not the npm CLI):

   ```sh
   set -eu; set -a; . /etc/temps/temps.env; set +a
   [ -s /root/.temps/admin-password ] || (umask 077; openssl rand -base64 18 > /root/.temps/admin-password)
   mkdir -p /root/.temps/data
   temps setup --auto --admin-email "$admin_email" --admin-password-file /root/.temps/admin-password \
     --wildcard-domain "*.$domain" --external-url "http://console.$domain" \
     --server-ip "$server_ip" --letsencrypt-email "$admin_email" --data-dir /root/.temps/data
   ```

   If it fails, report only the lines that say what failed.
6. **Service.** Write `/etc/systemd/system/temps.service`:

   ```ini
   [Unit]
   Description=Temps Platform Server
   After=network.target docker.service
   Wants=docker.service

   [Service]
   Type=simple
   User=root
   WorkingDirectory=/root/.temps
   EnvironmentFile=/etc/temps/temps.env
   ExecStart=/root/.temps/bin/temps serve --address=0.0.0.0:80 --tls-address=0.0.0.0:443 --data-dir=/root/.temps/data --console-address=0.0.0.0:8081 --disable-https-redirect
   Restart=always
   RestartSec=5
   LimitNOFILE=65535
   AmbientCapabilities=CAP_NET_BIND_SERVICE
   Environment=HOME=/root

   [Install]
   WantedBy=multi-user.target
   ```

   Run `systemctl daemon-reload && systemctl enable --now temps`, wait up to a
   minute for `curl -sf http://localhost:8081/health`, and check
   `journalctl -u temps -n 400` for `on-demand TLS enabled: certificate manager
   started`. If it is unhealthy, show the user the last 40 journal lines.

The console is `https://console.<domain>` and apps are reachable at
`https://<app>.<domain>`. Connect this computer with `login` as in
[Connect the AI client](#connect-the-ai-client), using `--context production`.
The server keeps the admin password in `/root/.temps/admin-password`: tell the
user to read it there (`ssh <destination> cat /root/.temps/admin-password`).
Never read, print or copy it, the database password or an API key, and never
stop, replace or delete a service that already runs on the server without the
user's yes.

## 4. A new server

Help the user pick a provider, region and size: Ubuntu 24.04 LTS, at least
2 vCPU and 4 GB RAM, their SSH public key added at creation, and TCP 22, 80 and
443 open. A server is billed. Create it only through a tool the user has
authorized, and only after they approve the provider, region, size and price.
Then verify the host key fingerprint against the provider's console and
continue with [an existing server](#3-an-existing-server).

## 5. Verify

```bash
bunx @temps-sdk/cli@beta --target-context "$context" whoami
```

Use `local` for this computer and `production` for a server. Report
the identity and console URL. Then request the console URL over HTTPS (HTTP for
`local`) with a bounded retry, since the server's certificate is issued on the
first request. Never disable TLS verification.

## Connect the AI client

For an instance that exists but has no CLI context yet, sign in with browser
device authorization. Your shell usually returns output only when a command
exits, so start the sign-in with `--no-wait`, give the user the approval link
it prints, then wait for their approval with `--resume`:

```bash
bunx @temps-sdk/cli@beta login "$console_url" --context "$context" --no-wait
bunx @temps-sdk/cli@beta login --resume --context "$context"
```

`--resume` exits with code 2 while the request is not approved yet; run it
again rather than starting a new sign-in. If the CLI rejects `--no-wait` (releases before
0.2.0-beta.2), run `login` without it in a long-lived process instead and give
the user the link it prints while it keeps waiting. A user message such as "approved" is
a cue to resume, not proof of success. Never ask for an API key or password in
chat. Then enable MCP once per instance
(admin) and add it to the client in use:

```bash
bunx @temps-sdk/cli@beta --target-context "$context" mcp enable
bunx @temps-sdk/cli@beta --target-context "$context" mcp add claude-code
```

`mcp add` accepts `claude-code`, `claude-desktop`, `codex`, `cursor`, `vscode`,
`windsurf` and `zed`. It creates a scoped, read-only key unless the user asks
for write tools. Tell the user to restart the client afterwards. For Claude
Desktop, the Temps extension (`temps.mcpb` on each release of
gotempsh/temps) is an alternative: the user enters the console URL and a key
in the extension settings, never in the chat. See
[the mcp reference](../references/commands/mcp.md).

## 6. First project

The install is done when the user's first project is live, not when the
server answers. Go straight on from the install, without a round of
questions about the console's welcome steps: the install already covered the
machine and the address.

1. Tell the user, in a few lines: the console URL, where to find the first
   password (the CLI output or `~/.temps/local/state.json` for `start`;
   `/root/.temps/admin-password` on a server), and where apps will be
   reachable (this computer only for `start`; `https://<app>.<domain>` on a
   server).
2. Deploy their project. Use the one in the current directory when there is
   one, without asking; ask for a path only when the directory has no
   project or holds several:
   - **A project in this directory, or a path they give.** A new install
     has no Git provider connected yet, so deploy it from local files with
     `drop`: it uploads the source (without `.git`, `node_modules` or `.env`
     files), the server detects the framework from the files and builds it
     there, so this computer needs no Docker even for a server install.

     ```bash
     bunx @temps-sdk/cli@beta --target-context "$context" drop "$project_dir" --name "$project_name"
     ```

     Read what the project needs first (see
     [Deploy an application](deploy-application.md)): create the database it
     uses, have the server generate the secrets that can take random values
     (`environments vars -p "$project_name" set <KEY> -e production
     --generate-secret`: the value is stored as a secret and never shown; see
     [the environments reference](../references/commands/environments.md)),
     and ask only for values you cannot generate or leave out. A secret the
     user owns (an API key) goes into the console's environment settings,
     never the chat. Then say in a line what you are deploying and run it. If
     the variables need the project to exist, run `drop` first, set them, and
     deploy again with `drop "$project_dir" --project "$project_name"`. Do not use
     `up --manual` here: it builds from a Dockerfile the server writes
     without seeing the source, which fails for a project that has none.
   - **Nothing to deploy yet.** Offer the console's New project page
     (`<console URL>/projects/new`): templates, a Git repository after they
     connect a provider, or a Docker image. Do not invent a sample app.
   Report the deployment URL and request it with a bounded retry; a CLI exit
   code alone is not proof the app answers.
3. Offer, once, to connect Temps to the AI tool in use, following
   [Connect the AI client](#connect-the-ai-client). Do it last: the tool has
   to restart to load it, which ends this session. Skip it when the user
   declines; this session already works through the CLI.
4. Record the result so the console's welcome page does not ask again. Check
   that the CLI has the command first (`settings onboarding --help`; CLIs
   before 0.2.0-beta.3 lack it, and then you skip this step and tell the user
   the welcome page still lists the steps). Then send one update with the
   new install's context:

   ```bash
   bunx @temps-sdk/cli@beta --target-context "$context" settings onboarding update \
     --done host --done reach --done app \
     --later '[{"step":"agents","reason":"Not connected yet"}]' --completed
   ```

   Mark `host` and `reach` done: the install checked the machine and set
   the address. Mark `app` done only when a deployment answered, and `agents`
   only when step 3 connected the tool; leave the others for later with the
   reason.

Finish with the console URL, the project URL, and what was left for later.
