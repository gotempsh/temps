# SPDX-FileCopyrightText: 2024-2026 Temps Contributors
# SPDX-License-Identifier: MIT OR Apache-2.0
#
# Stage a WAL-G base backup of an HA cluster for an in-place restore, run with
# `sh` as root in a helper container whose /var/lib/postgresql is a scratch
# volume (see postgres_cluster_walg_restore.rs). Nothing of the cluster being
# restored is touched: this proves the backup can be started before any member
# is removed.
#
# 1. `wal-g backup-fetch` into $PGDATA.
# 2. Start PostgreSQL on it, reachable on a local socket only, in recovery to
#    the end of the backup (`recovery_target = 'immediate'`) with the WAL the
#    backup pushed (`wal-g wal-fetch`), and wait until it promotes.
# 3. Read the system identifier and the databases it serves, then stop it
#    cleanly: the files are then a primary that pg_auto_failover registers
#    as it is, with no recovery left to run.
# 4. Drop the recovery settings and the source's managed-certificate paths
#    (they point outside $PGDATA, at files a new volume does not have).
# 5. Print `temps-restore-staged: <system identifier> <databases as a JSON array>`.
#
# Each step prints `temps-restore-step: <step>` first, so a failure names it.
#
# Inputs (environment): WAL-G's settings, TEMPS_FETCH_MODE (`latest`,
# `snapshot` with TEMPS_FETCH_SNAPSHOT, or `user-data` with
# TEMPS_FETCH_USER_DATA), TEMPS_RECOVERY_WAIT_SECS (how long recovery may
# take).

set -eu
PGDATA=/var/lib/postgresql/pgdata
RUN=/tmp/temps-restore
step() { echo "temps-restore-step: $1"; }
fail() { echo "temps-restore-error: $1" >&2; exit "$2"; }

step prepare
BIN=$(ls -d /usr/lib/postgresql/*/bin 2>/dev/null | sort -V | tail -n 1)
[ -n "$BIN" ] && [ -x "$BIN/pg_ctl" ] || fail "no PostgreSQL binaries under /usr/lib/postgresql/*/bin in the cluster image" 64
if [ -e "$PGDATA" ] && [ -n "$(ls -A "$PGDATA" 2>/dev/null)" ]; then
  fail "the staging volume already holds a data directory at $PGDATA" 65
fi
mkdir -p "$PGDATA" "$RUN"
chown -R postgres:postgres /var/lib/postgresql "$RUN"
chmod 0700 "$PGDATA"

step fetch
case "${TEMPS_FETCH_MODE:-latest}" in
  snapshot) gosu postgres wal-g backup-fetch "$PGDATA" "$TEMPS_FETCH_SNAPSHOT" ;;
  user-data) gosu postgres wal-g backup-fetch "$PGDATA" --target-user-data "$TEMPS_FETCH_USER_DATA" ;;
  latest) gosu postgres wal-g backup-fetch "$PGDATA" LATEST ;;
  *) fail "unknown fetch mode '${TEMPS_FETCH_MODE}'" 64 ;;
esac
[ -f "$PGDATA/PG_VERSION" ] || fail "wal-g backup-fetch left no PostgreSQL data directory in $PGDATA" 66

step recover
rm -f "$PGDATA/standby.signal" "$PGDATA/recovery.signal" "$PGDATA/postmaster.pid"
# A link pg_auto_failover's tooling left to the source member's own
# configuration, which this volume does not have.
if [ -L "$PGDATA/pg_autoctl.cfg" ]; then rm -f "$PGDATA/pg_autoctl.cfg"; fi
# Replaces the source's ALTER SYSTEM settings too: its synchronous standby
# names would make the restored primary wait for standbys that do not exist.
cat > "$PGDATA/postgresql.auto.conf" <<'EOF'
restore_command = 'wal-g wal-fetch "%f" "%p"'
recovery_target = 'immediate'
recovery_target_action = 'promote'
EOF
touch "$PGDATA/recovery.signal"
printf 'local all all trust\n' > "$RUN/pg_hba.conf"
chown -R postgres:postgres "$PGDATA" "$RUN"
if ! gosu postgres "$BIN/pg_ctl" -D "$PGDATA" -l "$RUN/postgres.log" -w -t "${TEMPS_RECOVERY_WAIT_SECS:-1800}" \
  -o "-c listen_addresses='' -c unix_socket_directories=$RUN -c port=5432 -c ssl=off -c archive_mode=off -c hba_file=$RUN/pg_hba.conf -c shared_buffers=128MB -c synchronous_standby_names='' -c hot_standby=on" \
  start; then
  tail -n 30 "$RUN/postgres.log" >&2 || true
  fail "PostgreSQL did not start on the fetched backup (see its log above): the backup cannot be restored" 67
fi
# None of these queries depends on the database it runs in, but a backup
# may have dropped `postgres` or made template1 refuse connections: use the
# first of the two that accepts one, and say so when neither ever does.
DB=
ask() {
  gosu postgres "$BIN/psql" -X -At -h "$RUN" -p 5432 -U postgres -d "$DB" -c "$1"
}
# >>> recovery probe (the unit tests run this block on its own)
waited=0
while :; do
  # `answered` is this round's probe; `DB` the last database that answered.
  recovering=
  answered=
  for candidate in postgres template1; do
    if recovering=$(gosu postgres "$BIN/psql" -X -At -h "$RUN" -p 5432 -U postgres -d "$candidate" \
      -c 'SELECT pg_is_in_recovery()' 2>/dev/null); then
      DB=$candidate
      answered=1
      break
    fi
    recovering=
  done
  [ "$recovering" = "f" ] && break
  waited=$((waited + 1))
  if [ "$waited" -gt "${TEMPS_RECOVERY_WAIT_SECS:-1800}" ]; then
    tail -n 30 "$RUN/postgres.log" >&2 || true
    gosu postgres "$BIN/pg_ctl" -D "$PGDATA" -m immediate -w stop >/dev/null 2>&1 || true
    if [ -z "$DB" ]; then
      fail "PostgreSQL on the fetched backup accepted no connection to the postgres or template1 database within ${waited}s" 68
    fi
    if [ -z "$answered" ]; then
      fail "PostgreSQL on the fetched backup stopped accepting connections while it recovered (it last answered through the $DB database); gave up after ${waited}s" 68
    fi
    fail "PostgreSQL was still recovering the fetched backup after ${waited}s" 68
  fi
  sleep 1
done
# <<< recovery probe

step inspect
sysid=$(ask 'SELECT system_identifier FROM pg_control_system()') || fail "could not read the restored system identifier" 69
# A JSON array, so a name holding a space or a comma reads back intact.
databases=$(ask "SELECT coalesce(json_agg(datname::text ORDER BY datname), '[]'::json) FROM pg_database WHERE datallowconn AND NOT datistemplate") \
  || fail "could not list the restored databases" 69
gosu postgres "$BIN/pg_ctl" -D "$PGDATA" -m fast -w -t 300 stop >/dev/null \
  || fail "PostgreSQL did not stop cleanly after promoting the restored backup" 70

step finish
rm -f "$PGDATA/recovery.signal" "$PGDATA/standby.signal"
cat > "$PGDATA/postgresql.auto.conf" <<'EOF'
# Do not edit this file manually!
# It will be overwritten by the ALTER SYSTEM command.
EOF
# The managed certificate lives beside $PGDATA, not in it, so it is not in
# the backup: fall back to pg_auto_failover's self-signed pair, which
# `pg_autoctl create --ssl-self-signed` installs, until Temps applies the
# managed certificate to the rebuilt member.
for conf in "$PGDATA"/postgresql*.conf; do
  [ -f "$conf" ] || continue
  sed -i -E "/^[[:space:]]*ssl_(cert|key|ca|crl)_file[[:space:]]*=[[:space:]]*'\/var\/lib\/postgresql\/tls/d" "$conf"
done
if [ ! -s "$PGDATA/server.crt" ] || [ ! -s "$PGDATA/server.key" ]; then
  openssl req -new -x509 -days 3650 -nodes -subj "/CN=temps-restored" \
    -keyout "$PGDATA/server.key" -out "$PGDATA/server.crt" >/dev/null 2>&1 \
    || fail "could not create a self-signed certificate for the restored data directory" 71
  chmod 0600 "$PGDATA/server.key"
fi
chown -R postgres:postgres /var/lib/postgresql
echo "temps-restore-staged: $sysid $databases"
