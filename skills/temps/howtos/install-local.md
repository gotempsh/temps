# Install Temps on this computer

Part of [Install Temps](install-temps.md), whose rules apply here. For an
install on a server, read [install-server.md](install-server.md) instead.

Needs macOS or Linux on x86-64 or ARM64, Docker running (Docker Desktop, OrbStack
or Colima), and Bun or Node.js. The user choosing this computer is the go-ahead.
First tell them it pulls container images, runs a PostgreSQL and a ClickHouse
container (ClickHouse keeps request logs, analytics and traces), creates their
Docker volumes and starts a background process.

| # | Command | Expect | Otherwise |
|---|---|---|---|
| 1 | `docker info --format '{{.ServerVersion}}'` | A version | Ask the user to start or install Docker, and wait. |
| 2 | `bunx @temps-sdk/cli@beta --version` | 0.2.0-beta.3 or newer | Stop and tell the user: an older one ignores their email. |
| 3 | `bunx @temps-sdk/cli@beta start --email <email> --json` | JSON with the console URL and `credentials_file` | Show the error it prints. |

Always pass `--json` to `start`: the plain output prints the password. Never open
`credentials_file`. Running `start` again only starts what is stopped; `--email`
applies to a fresh install only. An install made before `start` ran ClickHouse
keeps its logs, analytics and traces in PostgreSQL, where its history is.

It signs the CLI in as the context `local` and installs the Temps skill. The
console and the apps use `http://`. Its options are in
[the start reference](../references/commands/start.md).

Go on with [Verify](install-temps.md#verify), then
[first-project.md](first-project.md).
