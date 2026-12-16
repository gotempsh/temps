# Install Temps on this computer

Part of [Install Temps](install-temps.md), whose rules apply here. For an
install on a server, read [install-server.md](install-server.md) instead.

Needs macOS or Linux on x86-64 or ARM64, Docker running (Docker Desktop, OrbStack
or Colima), and Bun or Node.js. The user choosing this computer is the go-ahead.
First tell them it pulls container images, runs a PostgreSQL and a ClickHouse
container (ClickHouse keeps request logs, analytics and traces), creates their
Docker volumes and starts a background process. ClickHouse is optional: with
TimescaleDB only, Temps keeps them in its PostgreSQL (TimescaleDB), one
container less. Keep ClickHouse unless the user asks for TimescaleDB only; then
add `--no-clickhouse` to step 3. When `bunx @temps-sdk/cli@beta start --help`
does not list `--no-clickhouse`, that CLI predates ClickHouse in `start`: it
runs none and keeps everything in TimescaleDB. Leave the flag out, and if the
user wanted ClickHouse, tell them this CLI release does not run it yet.

| # | Command | Expect | Otherwise |
|---|---|---|---|
| 1 | `docker info --format '{{.ServerVersion}}'` | A version | Ask the user to start or install Docker, and wait. |
| 2 | `bunx @temps-sdk/cli@beta --version` | 0.2.0-beta.3 or newer | Stop and tell the user: an older one ignores their email. |
| 3 | `bunx @temps-sdk/cli@beta start --email <email> --json` | JSON with the console URL and `credentials_file` | Show the error it prints. |

Always pass `--json` to `start`: the plain output prints the password. Never open
`credentials_file`. Running `start` again only starts what is stopped; `--email`
and `--no-clickhouse` apply to a fresh install only. Its JSON says where logs,
analytics and traces are kept, `telemetry_store`: `clickhouse` or `timescaledb`.
An install made before `start` ran ClickHouse keeps them in TimescaleDB, where
its history is; so does one whose JSON has no `telemetry_store`. When the user
asked for TimescaleDB only and it says `clickhouse`, this computer already had
an install with ClickHouse, which keeps its logs there: tell them. Only
`temps stop --delete-data`, which deletes that install's apps and data, gives a
fresh install that honours `--no-clickhouse`; never run it for them.

It signs the CLI in as the context `local` and installs the Temps skill. The
console and the apps use `http://`. Its options are in
[the start reference](../references/commands/start.md).

Go on with [Verify](install-temps.md#verify), then
[first-project.md](first-project.md).
