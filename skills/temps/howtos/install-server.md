# Install Temps on a Linux server

Part of [Install Temps](install-temps.md), whose rules apply here. For this
computer, read [install-local.md](install-local.md) instead.

Install it yourself over SSH, in the seven steps below. Every script can be run
again. Do not use the npm CLI's `setup --ssh`: it can only install QuickStart,
takes no domain or TLS choice, and reports a failure without the reason.

## How to run a script on the server

`<ssh>` below stands for this, written out in full each time, with `-p <port>` and
`-i <key file>` only if the user gave them. Never edit their `~/.ssh/config`.

```sh
ssh -o BatchMode=yes -p <port> -i <key file> <destination>
```

Send each script on standard input, so nothing needs quoting twice. Leave out
`sudo -n` when the user is root. A script's values go after `env`, as in step 5;
without any, leave out `env` too:

```sh
<ssh> 'sudo -n env domain=<domain> bash -c "$(cat)"' <<'TEMPS'
...the script, exactly as written here...
TEMPS
```

If your shell cannot reach the user's SSH key (a sandboxed shell, as in a desktop
chat app), say so and suggest running the install from a coding agent in a
terminal instead of handing them the commands.

## 1. Check the server (changes nothing)

Run with `<ssh> 'bash -c "$(cat)"'`, without `sudo`: the script finds out whether
it can use it.

```sh
blockers=0
blocker() { blockers=$((blockers + 1)); echo "blocker=$*"; }
warning() { echo "warning=$*"; }
root=
if [ "$(id -u)" != 0 ]; then
  root="sudo -n"
  $root true 2>/dev/null || blocker "needs root or passwordless sudo"
fi
echo "os=$(. /etc/os-release 2>/dev/null; echo "${PRETTY_NAME:-unknown}")"
case "$(uname -s)/$(uname -m)" in
  Linux/x86_64 | Linux/aarch64 | Linux/arm64) ;;
  *) blocker "unsupported system $(uname -s)/$(uname -m)" ;;
esac
glibc=$(getconf GNU_LIBC_VERSION 2>/dev/null | awk '{print $2}')
[ "$(printf '%s\n' 2.35 "${glibc:-0}" | sort -V | head -n 1)" = 2.35 ] || blocker "glibc ${glibc:-missing}, needs 2.35"
command -v systemctl >/dev/null || blocker "no systemd"
for tool in curl openssl; do command -v "$tool" >/dev/null || warning "$tool is not installed; install it before step 2"; done
cpus=$(nproc); echo "cpus=$cpus"; [ "$cpus" -ge 2 ] || blocker "$cpus CPU, needs 2"
# A 4 GB plan reports 3,700 to 4,000 MB.
mem=$(awk '/^MemTotal:/ {print int($2 / 1024)}' /proc/meminfo); echo "memory_mb=$mem"
[ "$mem" -ge 3500 ] || blocker "$mem MB of memory, needs a 4 GB plan (3500)"
disk=$(df -Pm /var | awk 'NR == 2 {print $4}'); echo "disk_free_mb=$disk"
if [ "$disk" -lt 10000 ]; then blocker "$disk MB free, needs 10000"
elif [ "$disk" -lt 20000 ]; then warning "$disk MB free, 20000 is recommended"; fi
service=$(systemctl is-active temps 2>/dev/null); echo "temps_service=${service:-unknown}"
for port in 80 443 8081; do
  used=$($root ss -ltnpH "sport = :$port" 2>/dev/null | awk '{print $4, $6}' | sort -u | paste -sd ' ' -)
  echo "port_$port=${used:-free}"
  if [ -n "$used" ] && [ "$service" != active ]; then blocker "port $port is used by $used"; fi
done
docker=$($root docker version --format '{{.Server.Version}}' 2>/dev/null); echo "docker=${docker:-none}"
compose=$($root docker compose version --short 2>/dev/null); echo "compose=${compose:-none}"
found=
for path in /etc/systemd/system/temps.service /etc/temps/temps.env /root/.temps/data/encryption_key /root/.temps/bin/temps; do
  if $root test -e "$path" 2>/dev/null; then found="$found $path"; fi
done
for name in temps-timescaledb temps-clickhouse; do
  if [ -n "$($root docker ps -aq --filter "name=^$name$" 2>/dev/null)" ]; then found="$found $name"; fi
done
echo "earlier_install=${found:- none}"
address=$(ip -4 route get 1.1.1.1 2>/dev/null | sed -n 's/.* src \([0-9.]*\).*/\1/p'); echo "address=${address:-unknown}"
case "$address" in
  10.* | 192.168.* | 172.1[6-9].* | 172.2[0-9].* | 172.3[01].* | 100.6[4-9].* | 100.[7-9][0-9].* | 100.1[01][0-9].* | 100.12[0-7].*)
    echo "address_kind=private" ;;
  *) echo "address_kind=public" ;;
esac
tailnet=$(tailscale ip -4 2>/dev/null | head -n 1); echo "tailscale=${tailnet:-none}"
if [ "$blockers" = 0 ]; then echo "ok=true"; else echo "ok=false"; fi
```

| Result | Do |
|---|---|
| `ok=true` | Go on. Tell the user each `warning`; install a missing `curl` or `openssl` at the start of step 2. |
| `blocker=` | Tell the user which, and stop. Do not work around one. |
| `temps_service=active` | Temps already runs. Never reinstall or change it: [sign in](install-temps.md#sign-in) and go on to [the project](first-project.md). If `console.<address-with-dashes>.sslip.io` is not its console, ask for the address. If `port_8081` is not on `127.0.0.1`, the console also answers there over plain HTTP: offer, as a change of its own, to set `--console-address=127.0.0.1:8081` in its unit and restart it. |
| `earlier_install` is not `none`, service not active | Pieces of a failed attempt. Say what was found, propose to reuse them (every step below keeps the database and its volume), and go on once the user agrees. When `temps-timescaledb` was found without `temps-clickhouse`, say that request logs, analytics and traces an earlier Temps kept in that database stop showing once ClickHouse is added (they are kept, not deleted), and ask whether to keep TimescaleDB only; install ClickHouse only if they choose it. To start over instead, they run `undeploy.sh --purge-data` themselves on the server (downloaded to a file, never piped). Tell them first that it deletes the database and everything deployed there for good, and that only they can know whether any of it is worth a backup. Never run it for them. |
| `address_kind=private` | If the SSH destination is, or resolves to, a public address, that is `<server ip>` (cloud NAT). Otherwise this is a private install: see the go-ahead. |
| `address_kind=public` | `<server ip>` is `address`. |

| SSH fails with | Do |
|---|---|
| Permission denied | The user sets up key login. Wait. |
| Host key verification failed, host not known | The user connects once in their own terminal and compares the fingerprint with the one in the provider's console. Wait. |
| `REMOTE HOST IDENTIFICATION HAS CHANGED` | Expected when the server was rebuilt or its IP was someone else's; otherwise someone may be in between. Ask which. Give them the fingerprint and key type from the warning; they run `ssh-keygen -lf /etc/ssh/ssh_host_<type>_key.pub` in the provider's web console. **Same**: they run `ssh-keygen -R <host>` (or `'[<host>]:<port>'`) and connect once. **Different**: stop. |

Never accept, add or remove a host key yourself. `ssh-keyscan` verifies nothing.

**The go-ahead.** In one message: the check in a line, what you will install
(Docker or its Compose plugin if missing, a TimescaleDB container, a ClickHouse
container for request logs, analytics and traces, the Temps binary, a `temps`
service), and one question: go ahead, reachable by whom and at
which address? Offer the choices below that fit, and take what the user says
over them. Say in the same message that ClickHouse is optional: with
TimescaleDB only, Temps keeps request logs, analytics and traces there, one
container less. Install ClickHouse unless the user asks for TimescaleDB only,
then or before.

| Who reaches it | Address | Means |
|---|---|---|
| Anyone on the internet | `<server-ip-with-dashes>.sslip.io`, nothing to set up; or their own domain, with two DNS A records to the server's IP, `<domain>` and `*.<domain>`, both resolving before step 5 | Inbound TCP 80 and 443 open in the provider's firewall; HTTPS with Let's Encrypt. |
| Only their devices on Tailscale | `<private-ip-with-dashes>.sslip.io`, or their domain with both A records on `<private ip>` | You install Tailscale and they sign it in. See [Only on a private network](#only-on-a-private-network). |
| Only a private network they already have (their LAN, WireGuard, NetBird…) | The same, with the server's address on that network | See [Only on a private network](#only-on-a-private-network). |

Offer the private choices when they ask for no open ports, a private instance
or a VPN, or name one. Say what each means:

- **The internet**: inbound TCP 80 and 443 must be open in the provider's
  firewall. On a private install (step 1 found no public address, not even
  through cloud NAT) this choice does not exist: Let's Encrypt cannot reach the
  server.
- **A private network**: only devices on it open Temps, everything uses plain
  `http://` (the network encrypts the traffic, or it is their LAN), Temps
  listens only on that address, and at the end they can close every public port
  the server has.

When they want something else (for example apps public and the console only on
their tailnet), say which choice comes closest, what would differ and that this
guide does not set that up, and ask. Do not improvise listeners or firewall
rules it does not have. Choosing is the go-ahead; do not ask again. If they
decline, change nothing. If they ask something or the reply is unclear, answer
first.

## Only on a private network

Only when the user chose Tailscale or another private network at the go-ahead;
otherwise go on with step 2. Temps then listens only on the server's address on
that network, `<private ip>`, and the user can close every public port at the
end. When step 1 found no public address, ask the user whether the server has
one at its provider anyway (cloud NAT, a floating IP): you may be reaching it
over a private network. Only when they say it has none, skip
[Close the public ports](#close-the-public-ports). Otherwise its ports get
closed as on any other server.

First see what SSH really connects to, which an SSH alias can change (with
`-p <port>` only if the user gave it; this reads their config and changes
nothing):

```sh
ssh -G -p <port> <destination> | grep -E '^(user|hostname|hostkeyalias|port|identityfile|certificatefile|proxyjump|userknownhostsfile) '
```

In this section and in [Close the public ports](#close-the-public-ports),
`user` is `<user>`, `hostname` is `<ssh host>` and `port` is `<port>`.
`<public address>` is the server's public address: `<ssh host>` when that is
public, otherwise the one the user named above. Keep the `identityfile` and
`certificatefile` lines for [SSH over the private network](#ssh-over-the-private-network).
A `proxyjump` means the alias reaches the server through another host: ask the
user whether the private address needs it too, and if so add `-J <jump>` to
every later command, yours and the user's.

**Another private network.** It is already up: Temps does not install it. Show
the user the server's addresses (`<ssh> 'ip -4 -br addr'`) and ask which one is
on that network; it must be private (RFC 1918, or `100.64.0.0/10`). That is
`<private ip>`; go on with **Its address** below.

**Tailscale.** When step 1 printed a `tailscale=` address, Tailscale already
runs there: that address is `<private ip>`; go on with **Its address**.
Otherwise add Tailscale's package repository (Debian and Ubuntu) and install it
from there. On another system, stop and point the user to
`https://tailscale.com/download`.

```sh
set -eu
. /etc/os-release
case "$ID" in
  debian | ubuntu) ;;
  *) echo "tailscale=failed no Tailscale repository for $ID here"; exit 1 ;;
esac
apt-get update
command -v curl >/dev/null || apt-get install -y ca-certificates curl
keyring=/usr/share/keyrings/tailscale-archive-keyring.gpg
curl -fsSL "https://pkgs.tailscale.com/stable/$ID/$VERSION_CODENAME.noarmor.gpg" -o "$keyring"
chmod a+r "$keyring"
echo "deb [signed-by=$keyring] https://pkgs.tailscale.com/stable/$ID $VERSION_CODENAME main" > /etc/apt/sources.list.d/tailscale.list
apt-get update
apt-get install -y tailscale
systemctl enable --now tailscaled
tailscale version | head -n 1
```

**The user signs it in**, in a [terminal window of their own](install-temps.md#rules)
(leave out `sudo` when the user is root). It prints a link that adds the server
to their tailnet. Never run `tailscale up` yourself, never use an auth key, and
never ask for the link.

**The user runs:**

```bash person-runs
ssh -t -p <port> -i <key file> <destination> sudo tailscale up
```

When they say it is done, run `<ssh> 'tailscale ip -4'`. The `100.x.y.z`
address it prints is `<private ip>`; no answer means it is not signed in yet.

**Its address.** Check that this computer reaches it (when the private address
needs the jump host, skip this: the first connection below over `-J <jump>` is
the test):

```sh
nc -z -w 5 <private ip> <port>
```

If that fails, first see whether SSH listens there:
`<ssh> "ss -ltnH 'sport = :<port>'"`. When it lists only addresses other than
`<private ip>`, `0.0.0.0` and `[::]`, SSH is limited to those: say so and stop.
Changing where SSH listens is the user's, since a mistake locks them out.
Otherwise this computer is not on that network: for Tailscale the user installs
it here and signs in to the same account. Wait.

### SSH over the private network

When `<ssh host>` already is `<private ip>`, you already connect over the
private network: keep `<destination>` as it is, alias and all, so its keys and
settings stay in use, and go on to the table below. Otherwise the new name has
none of an alias's settings. See which keys SSH would use for it:

```sh
ssh -G -p <port> <user>@<private ip> | grep -E '^(identityfile|certificatefile) '
```

Each `identityfile` or `certificatefile` line printed for `<destination>` above
but not here is the alias's own: it goes on every later command, yours and the
user's, as `-i <file>` or `-o CertificateFile=<file>`, as does `-i <key file>`
where you used it.

It is the same server with the same host key, under a new name. Show the user
the fingerprint they accepted with `ssh-keygen -lF <host key name>`, adding
`-f <file>` for each `userknownhostsfile` printed above when the alias set one
other than SSH's own (`~/.ssh/known_hosts`, `~/.ssh/known_hosts2`). When
`hostkeyalias` was printed above, SSH stored the key under that name exactly as
written, whatever the port: it is `<host key name>`. Otherwise it is
`<ssh host>`, or `'[<ssh host>]:<port>'` for a port other than 22. They connect
once in their own terminal, accept only that fingerprint, and tell you:

**The user runs:**

```bash person-runs
ssh -p <port> -i <key file> <user>@<private ip>
```

From then on, everywhere in this guide and in
[Hand over the password](install-temps.md#hand-over-the-password):

| Placeholder | Is |
|---|---|
| `<destination>` | `<user>@<private ip>`, with the options above; unchanged when you already connected over the private network |
| `<server ip>` | `<private ip>` |
| The address | `<private-ip-with-dashes>.sslip.io`, or their domain with both A records on `<private ip>` |
| Step 5 | `scheme=http` |
| Step 6 | `listen=<private ip>` |
| Step 7 | Skip it; do [Close the public ports](#close-the-public-ports) instead. |

## 2. Docker and Compose

Temps needs Docker with the Compose plugin v2.35.0 or newer, from Docker's own
packages: `docker.io` from the distribution comes without it.

| Step 1 said | Do |
|---|---|
| `compose` 2.35.0 or newer | Nothing. |
| `docker=none` | Run the address-pool script below first, then on the server `curl -fsSL https://get.docker.com -o /root/get-docker.sh`, `sh /root/get-docker.sh`, `systemctl enable --now docker`. It installs Compose too. |
| Docker, but `compose` older or `none` | Keep their Docker, which may run other things, and add only the plugin (Debian and Ubuntu) with the script below. |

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

Expect `docker compose version` to show v2.35.0 or newer. Otherwise stop.

**Address pools.** Every sandbox and workspace gets a Docker network, and
Docker's built-in pools hold only about 31. Before installing Docker
(`docker=none`), give it room for 1024 networks, so it starts with them and
never needs a restart. The script never replaces an existing file:

```sh
set -eu
mkdir -p /etc/docker
if [ -e /etc/docker/daemon.json ]; then
  echo "pools=later /etc/docker/daemon.json exists; temps setup adds the pool to it"
else
  printf '%s\n' '{' '  "default-address-pools": [{ "base": "10.204.0.0/14", "size": 24 }]' '}' > /etc/docker/daemon.json
  echo "pools=set"
fi
```

Only `pools=set` means Docker starts with the pool. On `pools=later`, or when
Docker was already there, `temps setup` (step 5) adds the pool to
`daemon.json`, keeping every other setting and a backup, but does not restart
Docker: the database container from step 3 is already running, and a restart
stops every container on the host. Those with a restart policy come back;
those without one (Docker's default, `no`) stay stopped until someone starts
them. So on those hosts, after step 6, run
`<ssh> 'sudo -n temps doctor docker-pools'` and act on its line:

- `PASS`: nothing to do.
- `WARN` saying Docker uses its built-in address pools, or that `daemon.json`
  already sets the pool and Docker applies it when it restarts: tell the user
  the restart stops every container on the host and that any without a
  restart policy stay stopped until started again. Show them which, from each
  running container's name and policy:

  ```sh
  <ssh> 'sudo -n sh -c "docker ps -q | xargs -r docker inspect -f \"{{.Name}} {{.HostConfig.RestartPolicy.Name}}\""'
  ```

  Only once they agree, run
  `<ssh> 'sudo -n temps doctor docker-pools --fix --yes --restart-docker'`.
- `WARN` saying the address pools are nearly full, on a pool already
  configured: `--fix` never changes a pool someone configured. Report it;
  enlarging that pool or removing unused networks is the user's decision, each
  with its own approval.

## 3. Database

The password is made on the server and only ever lands in `/etc/temps/temps.env`.

```sh
set -eu; umask 077; mkdir -p /etc/temps
name=temps-timescaledb
if [ -n "$(docker ps -aq --filter "name=^$name$")" ]; then
  docker start "$name" >/dev/null
  if [ ! -s /etc/temps/temps.env ]; then
    pw=$(docker inspect -f '{{range .Config.Env}}{{println .}}{{end}}' "$name" | sed -n 's/^POSTGRES_PASSWORD=//p')
    port=$(docker inspect -f '{{(index (index .HostConfig.PortBindings "5432/tcp") 0).HostPort}}' "$name")
  fi
elif [ -s /etc/temps/temps.env ] || docker volume inspect temps-db-data >/dev/null 2>&1; then
  echo "database=failed an earlier temps.env or temps-db-data volume exists without its container"; exit 1
else
  pw=$(openssl rand -hex 24)
  port=5432
  while ss -ltnH "sport = :$port" | grep -q .; do
    port=$((port + 1))
    if [ "$port" -gt 5452 ]; then echo "database=failed ports 5432 to 5452 are taken"; exit 1; fi
  done
  docker run -d --name "$name" --restart unless-stopped --shm-size=2g \
    -e POSTGRES_USER=temps -e POSTGRES_PASSWORD="$pw" -e POSTGRES_DB=temps \
    -p "127.0.0.1:$port:5432" -v temps-db-data:/home/postgres/pgdata/data \
    timescale/timescaledb-ha:pg18 >/dev/null
fi
if [ ! -s /etc/temps/temps.env ]; then
  printf 'TEMPS_DATABASE_URL="%s://%s:%s@127.0.0.1:%s/temps?sslmode=disable"\n' \
    postgresql temps "$pw" "$port" > /etc/temps/temps.env
  chmod 600 /etc/temps/temps.env
fi
for i in $(seq 1 60); do
  if docker exec "$name" pg_isready -h 127.0.0.1 -U temps >/dev/null 2>&1; then echo "database=ready"; exit 0; fi
  sleep 2
done
echo "database=failed not ready after two minutes"; exit 1
```

Expect `database=ready`. If an earlier piece is in the way, tell the user as in
step 1; never delete it yourself.

Then ClickHouse, which every install gets unless the user asked for TimescaleDB
only: Temps keeps request logs, analytics and traces there instead of in
PostgreSQL. With TimescaleDB only, skip this script; Temps keeps them in
TimescaleDB. If a reused `/etc/temps/temps.env` already has `TEMPS_CLICKHOUSE_`
lines, Temps would still use that ClickHouse: tell the user that the earlier
attempt set it up and may have kept logs there, which stop showing once Temps
uses TimescaleDB (they stay in the `temps-clickhouse-data` volume, not
deleted). Only with their approval remove those lines and stop the container,
keeping it and its volume:
`sed -i '/^TEMPS_CLICKHOUSE_/d' /etc/temps/temps.env; docker stop temps-clickhouse 2>/dev/null || true`.
Its settings go
in the same `/etc/temps/temps.env`. The image is pinned: a newer one can change
the wire compression Temps reads.

```sh
set -eu; umask 077
name=temps-clickhouse env=/etc/temps/temps.env
image=clickhouse/clickhouse-server:26.8.36.3-alpine
if [ -n "$(docker ps -aq --filter "name=^$name$")" ]; then
  docker start "$name" >/dev/null
  if ! grep -q '^TEMPS_CLICKHOUSE_URL=' "$env"; then
    pw=$(docker inspect -f '{{range .Config.Env}}{{println .}}{{end}}' "$name" | sed -n 's/^CLICKHOUSE_PASSWORD=//p')
    port=$(docker inspect -f '{{(index (index .HostConfig.PortBindings "8123/tcp") 0).HostPort}}' "$name")
  fi
elif grep -q '^TEMPS_CLICKHOUSE_URL=' "$env" || docker volume inspect temps-clickhouse-data >/dev/null 2>&1; then
  echo "clickhouse=failed an earlier ClickHouse setting or temps-clickhouse-data volume exists without its container"; exit 1
else
  pw=$(openssl rand -hex 24)
  port=8123
  while ss -ltnH "sport = :$port" | grep -q .; do
    port=$((port + 1))
    if [ "$port" -gt 8143 ]; then echo "clickhouse=failed ports 8123 to 8143 are taken"; exit 1; fi
  done
  CLICKHOUSE_PASSWORD=$pw docker run -d --name "$name" --restart unless-stopped \
    --ulimit nofile=262144:262144 \
    -e CLICKHOUSE_USER=temps -e CLICKHOUSE_PASSWORD -e CLICKHOUSE_DB=temps \
    -p "127.0.0.1:$port:8123" -v temps-clickhouse-data:/var/lib/clickhouse \
    "$image" >/dev/null
fi
if ! grep -q '^TEMPS_CLICKHOUSE_URL=' "$env"; then
  if [ -z "${pw:-}" ] || [ -z "${port:-}" ]; then
    echo "clickhouse=failed could not read the password or port of $name"; exit 1
  fi
  printf 'TEMPS_CLICKHOUSE_URL="http://127.0.0.1:%s"\nTEMPS_CLICKHOUSE_DATABASE="temps"\nTEMPS_CLICKHOUSE_USER="temps"\nTEMPS_CLICKHOUSE_PASSWORD="%s"\n' \
    "$port" "$pw" >> "$env"
fi
url=$(sed -n 's/^TEMPS_CLICKHOUSE_URL="\(.*\)"$/\1/p' "$env")
key=$(sed -n 's/^TEMPS_CLICKHOUSE_PASSWORD="\(.*\)"$/\1/p' "$env")
for i in $(seq 1 60); do
  # Over HTTP on the published port, as Temps connects: a first start runs a
  # temporary server inside the container that answers before this port does.
  # The password reaches curl on stdin, never on its command line.
  if printf 'X-ClickHouse-User: temps\nX-ClickHouse-Key: %s\n' "$key" |
    curl -sf -m 3 -H @- "$url/?database=temps&query=SELECT%201" 2>/dev/null | grep -qx 1; then
    echo "clickhouse=ready"; exit 0
  fi
  sleep 2
done
echo "clickhouse=failed not ready after two minutes"; exit 1
```

Expect `clickhouse=ready`. If an earlier piece is in the way, tell the user as
in step 1. Otherwise show the user `docker logs --tail 40 temps-clickhouse` and
stop: do not go on without ClickHouse unless they ask to. If they do, remove
its four settings, which the script has already written, keeping the
database's, and stop the container:
`sed -i '/^TEMPS_CLICKHOUSE_/d' /etc/temps/temps.env; docker stop temps-clickhouse 2>/dev/null || true`.
Leave the container and its volume for them to remove.

## 4. Binary

Run with `channel=beta`, or `version=<tag>` when the user named a version (the
`stable` channel currently resolves to an old release). `install.sh` checks the
download's checksum; the pinned `cosign` here also has it check that Temps'
release workflow published it.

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
if [ -n "${version:-}" ]; then set -- "$version"; else set -- --channel "${channel:-beta}"; fi
PATH="$dir:$PATH" HOME=/root bash "$dir/install.sh" "$@" </dev/null
ln -sf /root/.temps/bin/temps /usr/local/bin/temps
temps --version
```

Expect `Signature verified (cosign)` and the version you asked for. Without both,
show the user what it printed and ask. A binary an earlier attempt left on
another channel makes step 5 fail with exit code 2.

## 5. Configure

Run with `domain=<domain> admin_email=<email> server_ip=<server ip> scheme=https`
(`scheme=http` on a private install or a private network: it is the scheme of
every app's URL). The
output of `setup` stays on the server; the script prints only the result.

```sh
set -eu; umask 077; export HOME=/root
set -a; . /etc/temps/temps.env; set +a
mkdir -p /root/.temps/data
[ -s /root/.temps/admin-password ] || openssl rand -base64 18 > /root/.temps/admin-password
log=/root/.temps/setup.log
if temps setup --auto --admin-email "$admin_email" --admin-password-file /root/.temps/admin-password \
  --wildcard-domain "*.$domain" --external-url "$scheme://console.$domain" \
  --server-ip "$server_ip" --letsencrypt-email "$admin_email" --data-dir /root/.temps/data \
  </dev/null >"$log" 2>&1; then
  echo "setup=ok"
else
  echo "setup=failed exit=$?"
  # What failed, without anything that could be a secret.
  grep -iE 'error|fail|panic|caused|invalid|denied|refused' "$log" | tail -n 20 |
    sed -E 's#://[^@/ ]+@#://***@#g; s/tk_[A-Za-z0-9_-]+/tk_***/g; s/((password|secret|token|key)[^:=]*[:=]).*/\1 ***/I' || true
  exit 1
fi
```

Expect `setup=ok`. Otherwise show the user the lines it printed. Never read
`setup.log` itself.

## 6. Service

Keep 8081 on `127.0.0.1`: the console is served through ports 80 and 443, and on
any other address it would also answer there over plain HTTP. `upgrade.sh` and
`undeploy.sh` rely on these paths. Run with `listen=<private ip>` when the user
chose a private network, so ports 80 and 443 answer only there; without it they
listen on every address. Ready means the console answers and both ports accept
connections on that address.

```sh
set -eu
listen=${listen:-0.0.0.0}
case "$listen" in
  0.0.0.0) wait=docker.service ;;
  "" | *[!0-9.]*) echo "service=failed listen=$listen is not an IPv4 address"; exit 1 ;;
  *) wait=docker.service
     # Tailscale's address exists only once tailscaled is up.
     if systemctl cat tailscaled >/dev/null 2>&1; then wait="$wait tailscaled.service"; fi ;;
esac
cat > /etc/systemd/system/temps.service <<UNIT
[Unit]
Description=Temps Platform Server
After=network.target $wait
Wants=$wait

[Service]
# Type=notify + NotifyAccess=main let a one-click update hand ports 80/443 to
# the new version instead of closing them (ADR-130). TimeoutStartSec leaves
# room for migrations before readiness is reported.
Type=notify
NotifyAccess=main
TimeoutStartSec=600
User=root
WorkingDirectory=/root/.temps
EnvironmentFile=/etc/temps/temps.env
ExecStart=/root/.temps/bin/temps serve --address=$listen:80 --tls-address=$listen:443 --data-dir=/root/.temps/data --console-address=127.0.0.1:8081
Restart=always
RestartSec=5
LimitNOFILE=65535
AmbientCapabilities=CAP_NET_BIND_SERVICE
Environment=HOME=/root

[Install]
WantedBy=multi-user.target
UNIT
systemctl daemon-reload
systemctl enable --now temps
probe=$listen; [ "$probe" != 0.0.0.0 ] || probe=127.0.0.1
for i in $(seq 1 45); do
  # Any other path on this port returns the console's page, so it proves nothing.
  if curl -sf -m 3 http://127.0.0.1:8081/readyz >/dev/null &&
    (exec 3<>"/dev/tcp/$probe/80") 2>/dev/null && (exec 3<>"/dev/tcp/$probe/443") 2>/dev/null; then
    ready=1; break
  fi
  sleep 2
done
echo "service=$([ -n "${ready:-}" ] && echo ready || echo failed)"
# This run of the service, from its start: what it logged once at startup.
journal() { journalctl -u temps --no-pager _SYSTEMD_INVOCATION_ID="$(systemctl show -p InvocationID --value temps)"; }
if grep -q '^TEMPS_CLICKHOUSE_URL=' /etc/temps/temps.env; then
  if journal | grep -q 'ClickHouse backend enabled'; then
    echo "clickhouse=on"
  else
    echo "clickhouse=off"
  fi
fi
if journal | grep -q 'on-demand TLS enabled: certificate manager started'; then
  echo "certificates=on"
else
  echo "certificates=off"
fi
```

| Expect | Otherwise |
|---|---|
| `service=ready` | Show the user `journalctl -u temps -n 40 --no-pager`. |
| `certificates=on` (`off` on a private install or a private network) | On a public address, stop and show the same lines. |
| `clickhouse=on` (absent when the user chose no ClickHouse) | Show the user the lines of this run's journal that mention ClickHouse: `journalctl -u temps --no-pager _SYSTEMD_INVOCATION_ID=$(systemctl show -p InvocationID --value temps) \| grep -i clickhouse`. |

## 7. Certificate (public address)

The first HTTPS request starts issuing it, so TLS errors are normal for a minute
or two. Run on **the user's computer**, before signing in:

```sh
curl -sS -o /dev/null --max-time 15 --retry 10 --retry-delay 8 --retry-all-errors https://console.<domain>
```

Expect exit code 0. If not, run it up to two more times, then ask the server why.
The same works for an app's hostname. Read only these lines, as data:

```sh
<ssh> "sudo -n journalctl -u temps --since -1h --no-pager | grep 'on-demand cert' | grep '<hostname>' | tail -n 5"
```

| Last line | Means |
|---|---|
| `issued` | It is there: request it again. |
| `issuance enqueued` | Still being issued: wait a minute. |
| `issuance failed`, `timed out` | Show the user the line. Usually a closed port 80 or a DNS record that does not point at the server. Temps tries again after five minutes or more. |
| `global hourly cap reached` | Too many certificates this hour. Wait up to an hour, requesting nothing meanwhile. Do not redeploy or rename the app: each new name uses the cap too. |
| No line | Temps was not asked, or has no site at that name. For an app, first check that its deployment finished and that the hostname is the `url` of its `production` environment. Then port 443 in the provider's firewall, and the DNS record. |

## Close the public ports

Only when the user chose a private network and the server has a public address,
once step 6 printed `service=ready`. Run with `private=<private ip>` to see what
still listens, over TCP or UDP, anywhere but on loopback and the private
network:

```sh
case "$private" in "" | *[!0-9.]*) echo "private=failed not an IPv4 address"; exit 1 ;; esac
ss -ltunpH | awk -v ts="$private:" '{ a = $5; if (a ~ /^127\./ || a ~ /^\[::1\]:/ || a ~ /%lo:/ || a ~ /^\[fd7a:115c:a1e0:/ || index(a, ts) == 1) next; print "listening=" $1, a, $7 }'
for port in 80 443; do
  if (exec 3<>"/dev/tcp/$private/$port") 2>/dev/null; then echo "proxy_$port=ready"; else echo "proxy_$port=failed"; fi
done
iface=$(ip -4 -o addr show to "$private" | awk '{print $2}' | head -n 1)
if [ "$iface" = tailscale0 ]; then range=100.64.0.0/10
else range=$(ip -4 route show dev "${iface:-lo}" scope link proto kernel | awk -v ip="$private" '$0 ~ ("src " ip "( |$)") {print $1}' | head -n 1)
fi
echo "private_range=${range:-unknown}"
echo "ufw=$(ufw status 2>/dev/null | head -n 1 | awk '{print $2}')"
docker ps --format '{{.Names}}|{{.Ports}}' 2>/dev/null | awk -F'|' -v ts="$private:" '{ n = split($2, p, ", "); for (i = 1; i <= n; i++) if (p[i] ~ /->/ && p[i] !~ /^(127\.|\[::1\]:)/ && index(p[i], ts) != 1) print "published=" $1, p[i] }'
```

Expect `proxy_80=ready` and `proxy_443=ready`: Temps still answers on the
private network. Otherwise stop here, with the public ports still open, and show
the user `journalctl -u temps -n 40 --no-pager`.

With `ufw=` empty, ufw is not installed: install it with `apt-get install -y ufw`
(it stays off until the user turns it on), then go on as for `ufw=inactive`.

Expect `listening=` lines only for `sshd` (tcp, on `<port>`), the private
network's own port (udp; `tailscaled` for Tailscale) and a DHCP client (udp,
port 68). Any other one answers from the internet
unless a firewall blocks it, and the outside check below cannot see UDP: show
the user each one, and ask whether to stop that service or close its port. A
port closes the way SSH does below: its rule at the provider's firewall goes,
or, on a server without one, the same `ufw prepend deny` rule as SSH, with its
port and protocol in place of `<port>` and `tcp`, before the `ufw enable` of
those commands (a ufw rule does nothing while ufw is off). Add each such `tcp`
port to the checks below with the published ones.

`published=` lines are containers Docker publishes on a public address (Temps
publishes its own on loopback only). Docker routes their traffic before ufw sees
it, so the ufw rules below do not close them; a provider firewall does. Show the
user each one: without a provider firewall the way to close it is to publish
that container on `127.0.0.1` or `<private ip>` instead, a change to their
container that is theirs to make. Add the host port of each one published over
`tcp` to the checks below as `<published tcp ports>`. A `udp` one the check
cannot test: the provider's rule for it must go too, and the user confirms that
themselves.

Then check from this computer, before anything is closed:

```sh
for port in <port> 80 443 <published tcp ports>; do nc -z -w 5 <public address> "$port" && echo "port_$port=open" || echo "port_$port=closed"; done
nc -z -w 5 <private ip> <port> && echo "private=reachable"
```

With a jump host, the last line cannot reach the private address from here:
`<ssh> true && echo "private=reachable"` checks it instead.

Expect `port_<port>=open`: it proves this computer reaches the public address,
so a `closed` afterwards means closed, not unreachable. If it says `closed`
already, say that the check below cannot tell the user anything, and let them
check from another network.

The user closes the public ports, never you: a mistake locks them out, and only
they see their provider's console. Tell them to do it only now that SSH over the
private network works:

| The server has | They do |
|---|---|
| A firewall at the provider | Remove its inbound rules for TCP `<port>`, 80 and 443 (a server from [install-new-server.md](install-new-server.md) has exactly these), and those for the ports of the `published=` lines, `udp` ones included. Tailscale needs no inbound port; another private network may need its own (WireGuard's UDP port), which stays. |
| None | Block SSH on the server itself, over the private network: the first command below with `ufw=inactive`, the second with `ufw=active`. Both keep the rules ufw already has, and put two in front of them: let in everything from `<private range>`, then deny SSH from anywhere else, on every interface, so it holds behind cloud NAT and on a server with several interfaces. With `private_range=unknown`, stop and ask the user for their network's range. |

**The user runs:**

```bash person-runs
# ufw=inactive
ssh -t -p <port> -i <key file> <destination> "sudo sh -c 'ufw default allow incoming && ufw prepend deny in to any port <port> proto tcp && ufw prepend allow in from <private range> && ufw enable'"
# ufw=active
ssh -t -p <port> -i <key file> <destination> "sudo sh -c 'ufw prepend deny in to any port <port> proto tcp && ufw prepend allow in from <private range>'"
```

`<private range>` is the one printed above. ufw applies the first rule that
matches, and each `prepend` goes to the top, so the allow, added last, comes
first. `default allow incoming` keeps the traffic between Docker's networks and
the server, which a default deny would block. When they say it is done, run the
same check again. Expect every port `closed` and `private=reachable`; it tests
TCP only, so ask them to confirm the rules for any published `udp` port are gone
too. Tell the user
that every device on that network can open Temps (on Tailscale they can narrow
it with its access controls), and that to make an app public later without
opening a port there are [tunnels](../references/commands/tunnels.md), which
need a DNS zone Temps manages.

## Then

The console is `https://console.<domain>` and apps are at
`https://<app>.<domain>` (`http://` for both on a private install or a private
network, reachable only from that network). Go on with
[Hand over the password](install-temps.md#hand-over-the-password),
[Sign in](install-temps.md#sign-in) and [Verify](install-temps.md#verify), then
[first-project.md](first-project.md).
