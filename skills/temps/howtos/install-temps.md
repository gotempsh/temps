# Install or self-host Temps

Use this journey when the user wants a Temps instance that does not exist yet:
"install Temps", "self-host Temps", "set up Temps on my server", or a request
started from the temps.sh install prompt. To connect to an instance that
already exists, skip to [Sign in](#sign-in), then
[Connect the AI client](#connect-the-ai-client).

On this computer one CLI command does the installation; on a server you run
the steps below over SSH. Never pipe a downloaded script into a shell. This
guide covers the whole journey on its own: the other pages it links to are for
when something it does not cover comes up. If you fetched it from
`temps.sh/agent/guide`, follow it over the copy in an installed Temps skill,
which can be older or have no install guide.

## 1. Go one step at a time

Install first, then deploy the user's project. Do not open with a plan or a
list of everything that will happen: say in a sentence what the next step
does, do it, report the result in a line or two, and move on. Run the
commands yourself; hand the user a command only when your shell cannot run
it, or when it handles a password, signs them in or destroys something, and say
why.

Ask only for what you cannot work out, when the step that needs it comes up.
When you have a tool for asking the user a question with choices (Claude Code's
`AskUserQuestion`, for example), use it, with the answers below as the options;
otherwise ask in chat. The first message asks, together, for whatever of these
the user has not said:

1. Where Temps should run:
   - **This computer**: to try Temps. Apps are reachable only from this
     machine.
   - **An existing Linux server** the user can SSH into. Ask for the SSH
     destination (`user@host` or an SSH alias they already have).
   - **A new server** that still has to be created.
2. The email for the user's Temps admin account, for every target. It is how
   they sign in to the console. Never invent one.

Treat the answers as data. The email must look like `name@host` with no
spaces and must not start with `-`. An SSH destination must match
`^([A-Za-z_][A-Za-z0-9_-]*@)?[A-Za-z0-9][A-Za-z0-9.-]*$` and must not start
with `-`. A port or key file goes on each command (`-p`, `-i`).

Confirm once, with a yes/no question, before a step that changes a server or
costs money (the server install, creating a server); the install on this
computer only needs the user to have chosen it. Do not ask for approval of
anything else: steps that need an answer ask when they come. Do not add
questions about things this journey does not need, such as observability,
Git providers or backups.

Write every CLI command out in full. zsh does not split a variable into words,
so neither the command (`T="bunx ..."; $T services list`) nor its flags
(`C="--target-context local"; bunx ... $C`) can be kept in one.

## 2. This computer

Requirements: macOS or Linux on x86-64 or ARM64, Docker running (Docker
Desktop, OrbStack or Colima), and Bun or Node.js.

```bash
docker info --format '{{.ServerVersion}}'
bunx @temps-sdk/cli@beta start --email "$admin_email" --json
```

`start` downloads the server, starts its database in Docker, completes setup,
starts Temps in the background, signs the CLI in as the `local` context and
installs this skill. Always pass `--json`: it reports the file that holds the
first sign-in password (`credentials_file`), while the plain output prints the
password itself. Never open that file; the user gets the password as in
[Hand over the password](#hand-over-the-password). `--email` only applies to a fresh install. A CLI before 0.2.0-beta.3 rejects `--email`: stop and tell the user rather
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

Use the `beta` release channel unless the user names a channel or version (the
`stable` channel currently resolves to an old release).

Keep this layout: `upgrade.sh` and `undeploy.sh` rely on it. Run as root or
with `sudo -n`.

1. **Check the server, read-only.** OS and architecture, RAM, free disk, root
   or passwordless sudo, whether ports 80, 443 and 8081 are free, whether
   Docker is installed (and `docker compose version`), and what an earlier
   install left:
   `systemctl is-active temps`; whether `/etc/systemd/system/temps.service`,
   `/etc/temps/temps.env` and `/root/.temps/data/encryption_key` exist (never
   read them); `/root/.temps/bin/temps --version`; a `temps-timescaledb`
   container. If SSH fails, tell the user how to fix it and wait. Never accept,
   add or remove a host key yourself; `ssh-keyscan` alone is not verification.
   - Login refused: they set up key login.
   - Unknown host key: they connect once themselves and compare the fingerprint
     with the one in the provider's console.
   - `REMOTE HOST IDENTIFICATION HAS CHANGED`: expected when the server was
     rebuilt or its IP belonged to another one, and otherwise a sign that
     someone is in between. Ask which. Give them the fingerprint and key type
     from the warning, and have them run
     `ssh-keygen -lf /etc/ssh/ssh_host_<type>_key.pub` in the provider's web
     console. Only if both match do they run `ssh-keygen -R <host>` (or
     `ssh-keygen -R '[<host>]:<port>'`) and connect once. If they differ, stop.
   - Temps already running: never reinstall it or change it. [Sign in](#sign-in)
     and go on to the [first project](#6-first-project). If
     `console.<server-ip-with-dashes>.sslip.io` is not its console, ask the user
     for the address. If `ss -ltn` shows port 8081 on an address other than
     `127.0.0.1`, tell them the console also answers there over plain HTTP, and
     offer, as a change of its own, to set `--console-address=127.0.0.1:8081` in
     its unit and restart it.
   - Pieces of a failed attempt: say what you found, propose to reuse them (keep
     the database container and its volume), and go on once the user agrees. If
     they want to start over instead, they run `undeploy.sh --purge-data`
     themselves on the server (downloaded to a file, never piped). Tell them first
     that it deletes the database and everything deployed there for good, and that
     only they can know whether any of it is worth a backup. Never run it for them.

   Also note the server's public IP, and whether the address it will be reached
   at is private (`10.*`, `172.16-31.*`, `192.168.*`, `100.64-127.*`).

   Then, in one message, report the check in a line, say what you will install
   (Docker or its Compose plugin if missing, a TimescaleDB container, the Temps binary and a `temps`
   service), and ask once: go ahead, with which address? Offer:
   - **`<server-ip-with-dashes>.sslip.io`**: nothing to set up.
   - **Their own domain**: they create two DNS A records pointing at the server
     (`<domain>` and `*.<domain>`). Check both resolve before step 5.

   Choosing an address is the go-ahead; do not ask again. Change nothing if they
   decline, or if the reply is a question or unclear: answer it first. Mention that inbound TCP 80
   and 443 must be open in the provider's firewall. On a private address say
   instead that Let's Encrypt cannot issue certificates for it, so the console
   and apps use plain `http://` and work only from that network.
2. **Docker and Compose.** Temps needs Docker with the Compose plugin v2.35.0
   or newer. Use Docker's own packages: `docker.io` from the distribution comes
   without Compose, and Debian has no Compose that is new enough.
   - No Docker: download `https://get.docker.com` to a file on the server, run
     `sh <file>` (it installs Compose too), then `systemctl enable --now docker`.
   - Docker without Compose, or with an older one: keep their Docker, which may
     be running other things, and add only the plugin from Docker's repository
     (Debian and Ubuntu):

     ```sh
     set -e
     . /etc/os-release
     apt-get update
     if [ -z "$(apt-cache madison docker-compose-plugin)" ]; then
       if apt-get update --print-uris | grep -q "//download[.]docker[.]com/"; then
         echo "The Docker repository configured in /etc/apt could not be reached or does not offer docker-compose-plugin for this system." >&2
         exit 1
       fi
       apt-get install -y ca-certificates curl
       install -m 0755 -d /etc/apt/keyrings
       curl -fsSL "https://download.docker.com/linux/$ID/gpg" -o /etc/apt/keyrings/docker.asc
       chmod a+r /etc/apt/keyrings/docker.asc
       echo "deb [signed-by=/etc/apt/keyrings/docker.asc] https://download.docker.com/linux/$ID $VERSION_CODENAME stable" > /etc/apt/sources.list.d/docker.list
       apt-get update
     fi
     # "package-" removes it in the same step that installs the plugin.
     old=
     for p in docker-compose docker-compose-v2; do
       if dpkg -s "$p" >/dev/null 2>&1; then old="$old $p-"; fi
     done
     apt-get install -y --no-install-recommends docker-compose-plugin $old
     ```

   Go on only when `docker compose version` shows v2.35.0 or newer.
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
4. **Binary.** `install.sh` installs, or replaces, `/root/.temps/bin/temps`.
   Without `cosign` it checks only the download's checksum; with it, also that
   Temps' release workflow published it. This script gives it a pinned `cosign`
   for this step only (use `<version>` in place of `--channel <channel>` for a
   version the user named):

   ```sh
   set -eu
   case "$(uname -m)" in
     x86_64) arch=amd64 sum=424e2c97d0b45fd7a6b608a87f090f35633f4c23ece5f092d48bba11aaf4bbfa ;;
     *) arch=arm64 sum=ade83b7aac62e131cacfe96d958948b2150cc9efec46a570a2649b8e27dedad2 ;;
   esac
   dir=$(mktemp -d); trap 'rm -rf "$dir"' EXIT
   curl -fsSL "https://github.com/sigstore/cosign/releases/download/v3.1.4/cosign-linux-$arch" -o "$dir/cosign"
   echo "$sum  $dir/cosign" | sha256sum -c -
   chmod +x "$dir/cosign"
   curl -fsSL https://temps.sh/install.sh -o "$dir/install.sh"
   PATH="$dir:$PATH" bash "$dir/install.sh" --channel <channel>
   ```

   Go on only if it printed `Signature verified (cosign)`; if it did not, show
   the user what it printed and ask. Then `ln -sf /root/.temps/bin/temps /usr/local/bin/temps` and check
   `temps --version` shows the release you asked for: a binary an earlier
   attempt left on another channel makes the next step fail with exit code 2.
5. **Configure.** With the server's `temps` binary (not the npm CLI):

   ```sh
   set -eu; set -a; . /etc/temps/temps.env; set +a
   [ -s /root/.temps/admin-password ] || (umask 077; openssl rand -base64 18 > /root/.temps/admin-password)
   mkdir -p /root/.temps/data
   temps setup --auto --admin-email "$admin_email" --admin-password-file /root/.temps/admin-password \
     --wildcard-domain "*.$domain" --external-url "https://console.$domain" \
     --server-ip "$server_ip" --letsencrypt-email "$admin_email" --data-dir /root/.temps/data
   ```

   On a private address use `http://console.$domain` as the external URL: its
   scheme is the one Temps gives every app's URL. If it fails, report only the
   lines that say what failed.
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
   ExecStart=/root/.temps/bin/temps serve --address=0.0.0.0:80 --tls-address=0.0.0.0:443 --data-dir=/root/.temps/data --console-address=127.0.0.1:8081
   Restart=always
   RestartSec=5
   LimitNOFILE=65535
   AmbientCapabilities=CAP_NET_BIND_SERVICE
   Environment=HOME=/root

   [Install]
   WantedBy=multi-user.target
   ```

   Keep 8081 on `127.0.0.1`: the console is served through ports 80 and 443, and
   on any other address it would also answer there over plain HTTP. Run
   `systemctl daemon-reload && systemctl enable --now temps` and wait up to a
   minute for `curl -sf http://127.0.0.1:8081/readyz` to answer `ready` (other
   paths on that port return the console's page for any URL, so they prove
   nothing). On a public address also check `journalctl -u temps -n 400` for
   `on-demand TLS enabled: certificate manager started`. If it is unhealthy,
   show the user the last 40 journal lines.

7. **Certificate** (public address). The first HTTPS request starts issuing it,
   so TLS handshake errors are normal for the first minute or two. Wait before
   signing in; run it on the user's computer:

   ```sh
   curl -sS -o /dev/null --retry 30 --retry-delay 5 --retry-all-errors https://console.<domain>
   ```

   If that never succeeds, the usual cause is a firewall closing 80 or 443, or a
   DNS record not pointing at the server; show the user what
   `journalctl -u temps` says about the certificate. Never disable TLS
   verification.

The console is `https://console.<domain>` and apps are reachable at
`https://<app>.<domain>` (`http://` for both on a private address).
[Hand over the password](#hand-over-the-password), then have the user connect this
computer as in [Sign in](#sign-in), using `--context production`. Never read, print or copy
the admin password, the database password or an API key, and never stop, replace
or delete a service that already runs on the server without the user's yes.

### Hand over the password

The user needs the first password to approve the sign-in. Printing it here, or
in a terminal you can read, puts it in this session, so give them one command
that copies it to their clipboard, to run in a terminal window of their own (not
here, and not with this tool's `!` prefix):

```sh
# a server (with `sudo cat` when the user is not root):
ssh <destination> cat /root/.temps/admin-password | tr -d '\n' | pbcopy
# this computer (`bun -p` without Node.js):
node -p 'require(os.homedir() + "/.temps/local/state.json").adminPassword' | tr -d '\n' | pbcopy
```

`pbcopy` is macOS: use `wl-copy` or `xclip -selection clipboard` on Linux and
`clip.exe` on WSL. On a server, tell them to change it in the console once they
are in; the file then no longer holds their password.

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
`local` and a private address).

On a server also check what Temps will call apps:

```bash
bunx @temps-sdk/cli@beta --target-context production settings fields preview_domain
bunx @temps-sdk/cli@beta --target-context production settings fields external_url
```

They must be `<domain>` and the console URL. If one differs, tell the user both
values and ask before correcting it with `settings set-preview-domain` or
`settings set-external-url`.

## Sign in

For an instance that exists but has no CLI context yet, the user signs in: it
prints an approval link, and approving it creates a key with their whole role, so
neither belongs in this session.

First run `context list --json`. If `$context` is there with another `url`, stop
and tell the user, since signing in under that name would replace it: agree on
another name, and never remove or switch their contexts. Then give them this, with
the address and the name filled in, to run in a terminal window of their own (not
here, and not with this tool's `!` prefix), in the same message as the password
command when they need both:

**The user runs:**

```bash person-runs
bunx @temps-sdk/cli@beta login https://console.example.com --context production
```

It opens their browser; where there is none it prints the link there. They check
that the code on the approval page is the one in their terminal, then approve.
When they say it is done, check with `whoami` as in [Verify](#5-verify): what they
say is a cue to check, not proof. Never run `login` yourself, never ask for the
link, a code, an API key or a password, and never read `~/.temps`.

## Connect the AI client

Only when the user asked for this or accepted the offer at the end of the
[first project](#6-first-project): it changes the instance and restarts the
client. Enable MCP once per instance (admin) and see which clients already have
a `temps` connection:

```bash
bunx @temps-sdk/cli@beta --target-context "$context" mcp enable
bunx @temps-sdk/cli@beta --target-context "$context" mcp status
```

If the client in use is already configured, its connection may be to another
Temps instance, and most clients replace it without asking. Tell the user (for
Claude Code, `claude mcp list` shows its address; never open another client's
config file, which holds its key) and go on only if they agree to replace it.
Then add it:

```bash
bunx @temps-sdk/cli@beta --target-context "$context" mcp add claude-code -y
```

Without `-y` it stops at a prompt your shell cannot answer. A zero exit code
does not prove the connection works:

- **"already configured"**: the client kept the key of an earlier install. A
  newer CLI replaces one the server rejects and says so; with an older one, or
  when it says the key was not checked and the client cannot connect, run
  `mcp remove claude-code`, then `mcp add` again.
- **Claude Code or Codex already has a `temps` server for another instance**: it
  exits with an error. Once the user agreed to replace it, `mcp remove` it and
  add it again.
- **Check it.** For Claude Code, `claude mcp list` must show `temps` as
  connected (not `claude mcp get`, which can print the key). Any other client
  shows it after the restart: say it is not verified yet.
- **Codex**: `mcp add codex` prints the new key, so the user runs it in a
  terminal window of their own and follows what it says about the key.

`mcp add` accepts
`claude-code`, `claude-desktop`, `codex`, `cursor`, `vscode`, `windsurf` and
`zed`. It creates a scoped, read-only key unless the user asks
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

1. Tell the user, in a few lines: the console URL, how to copy the first
   password ([Hand over the password](#hand-over-the-password)), and where apps will be
   reachable (this computer only for `start`; `https://<app>.<domain>` on a
   server, `http://` on a private address).
2. Deploy their project. Use the one in the current directory when there is
   one, without asking; ask for a path only when the directory has no
   project or holds several:
   - **A project in this directory, or a path they give.** A new install
     has no Git provider connected yet, so deploy it from local files with
     `drop`: it uploads the source (without `.git`, `node_modules` or `.env`
     files), the server detects the framework from the files and builds it
     there, so this computer needs no Docker even for a server install, only
     the `zip` command.

     ```bash
     bunx @temps-sdk/cli@beta --target-context "$context" drop "$project_dir" --name "$project_name"
     ```

     When it needs no variables, that one command is enough. Otherwise set
     everything up first, so the first deployment does not crash for want of it.
     Read the code and `.env.example` to see what it needs, say in a line what
     you are deploying, and find its `<port>`. Temps sends requests to that port
     and sets `PORT` to it, whatever the image's `EXPOSE` says, and without
     `--port` it is 3000. Use 3000 for an app that listens on `PORT`; otherwise
     the port it always listens on, from its code, start command or Dockerfile
     (with no port there, the base image's, such as 80 for nginx). Then (with
     `--target-context "$context"` on each):

     ```bash
     bunx @temps-sdk/cli@beta --target-context "$context" projects create --name "$project_name" --manual --port <port> -y
     bunx @temps-sdk/cli@beta --target-context "$context" projects source --project "$project_name" --type uploaded_source
     # Repeat these three for each service the app uses, with its own <type>:
     bunx @temps-sdk/cli@beta --target-context "$context" services create -t <type> -n "$project_name-<type>" -y
     bunx @temps-sdk/cli@beta --target-context "$context" services list --json   # its id, and status "running"
     bunx @temps-sdk/cli@beta --target-context "$context" services link --id <id> -p "$project_name" --env-alias <APP_NAME>=<INJECTED_NAME>
     # For each secret that can take a random value (stored, never shown):
     bunx @temps-sdk/cli@beta --target-context "$context" environments vars -p "$project_name" set <KEY> -e production --generate-secret
     bunx @temps-sdk/cli@beta --target-context "$context" drop "$project_dir" --project "$project_name"
     ```

     | `<type>` | Injects | Alias, for an app that reads another name |
     |----------|---------|--------------------------------------------|
     | `postgres` | `POSTGRES_URL` | `DATABASE_URL=POSTGRES_URL` |
     | `mongodb` | `MONGODB_URL` | `MONGO_URI=MONGODB_URL` |
     | `redis` | `REDIS_URL` | `KV_URL=REDIS_URL` |
     | `s3` | `S3_ENDPOINT`, `S3_ACCESS_KEY`, `S3_SECRET_KEY`, `S3_REGION` | one `--env-alias` per name |

     Leave `--env-alias` out when the app already reads the injected name.
     `services env --id <id> -p "$project_name" --json` lists every name a
     service injects. Ask only for
     values you cannot generate or leave out. A secret the user owns (an API
     key) goes into the console's environment settings, never the chat.

     Deploy the project as it is: do not add observability, change its
     dependencies or edit its code. If it cannot deploy without a change, show
     why and ask. If a build fails, read its log
     (`deployments logs -p "$project_name"`) and report the cause. Do not use
     `up --manual` here: it builds from a Dockerfile the server writes
     without seeing the source, which fails for a project that has none.
   - **Nothing to deploy yet.** Offer the console's New project page
     (`<console URL>/projects/new`): templates, a Git repository after they
     connect a provider, or a Docker image. Do not invent a sample app.
   Request the URL `drop` prints as `Domain` with the same retries as the
   console's certificate: a new app's first HTTPS requests can fail the TLS
   handshake while its own is issued. On a public address use and report
   `https://` even if `drop` printed `http://`.
   A CLI exit code alone is not proof the app answers. A host with no deployment
   can answer 200 with the Temps console, so check the body is the app's own
   page (not `<title>Temps</title>`).
3. Offer, once, to connect Temps to the AI tool in use, following
   [Connect the AI client](#connect-the-ai-client). Do it last: the tool has
   to restart to load it, which ends this session. Skip it when the user
   declines; this session already works through the CLI. In the same step
   install the Temps skill, or update an older copy of it
   (`npx skills add gotempsh/temps --skill temps -g -y`, instruction files only),
   so the next session knows how to deploy to this instance.
4. Once the user has answered step 3, record the result so the console's
   welcome page does not ask again. Check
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
