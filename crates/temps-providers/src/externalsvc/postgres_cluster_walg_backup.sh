# SPDX-FileCopyrightText: 2024-2026 Temps Contributors
# SPDX-License-Identifier: MIT OR Apache-2.0
#
# A self-contained WAL-G base backup of an HA cluster member, run with `sh`
# inside the member's container (see postgres_cluster_walg_backup.rs).
#
# pg_auto_failover runs the members with archive_mode off, so nothing ships
# the WAL a base backup needs to reach a consistent state, and restoring a
# bare `backup-push` fails with "could not locate required checkpoint record".
# This script:
#
# 1. Opens one database session and creates a TEMPORARY physical replication
#    slot in it, reserving WAL from now on. The slot lives as long as the
#    session: however the script ends (killed included), PostgreSQL drops it,
#    so it can never hold WAL on the member forever.
# 2. Runs `wal-g backup-push`.
# 3. Pushes every completed WAL segment from the slot's start up to the
#    segment being written now (backup stop switches segments, so the
#    backup's last one is complete), plus the timeline's history file, with
#    `wal-g wal-push`, into the same repository.
# 4. Prints `temps-wal-range: <first> <last> <count>`.
#
# Inputs (environment): PGDATA, the libpq PG* variables, WAL-G's settings,
# TEMPS_BACKUP_SLOT (the slot's name) and TEMPS_BACKUP_PIDFILE (where this
# shell's pid is written, so a cancelled backup can be stopped: TERM ends the
# running WAL-G and the session, and removes the file). The running WAL-G's
# pid is in "$TEMPS_BACKUP_PIDFILE.child", for a stop that has to kill.
#
# No child gets the session's descriptor (3): closing it in this shell ends
# the session, and with it the slot, whatever a child is doing.

set -u
work=$(mktemp -d /tmp/temps-walg-backup.XXXXXX) || exit 70
session_in="$work/session"
session_out="$work/session.out"
child=""
session=""
cleanup() {
  status=$?
  # Closing the descriptor ends the session, which drops the slot.
  exec 3>&- 2>/dev/null
  if [ -n "$child" ]; then
    kill "$child" 2>/dev/null
    # A WAL-G that ignores TERM is killed after 10 seconds. Polled here, not
    # by a background killer: nothing this script starts may outlive it, or
    # the container's init reaps it (a postmaster run as PID 1 takes a
    # signalled stray for a crashed backend and restarts).
    tries=0
    while kill -0 "$child" 2>/dev/null && [ "$tries" -lt 100 ]; do
      sleep 0.1
      tries=$((tries + 1))
    done
    kill -KILL "$child" 2>/dev/null
    wait "$child" 2>/dev/null
  fi
  if [ -n "$session" ]; then
    wait "$session" 2>/dev/null
  fi
  rm -rf "$work"
  rm -f "$TEMPS_BACKUP_PIDFILE" "$TEMPS_BACKUP_PIDFILE.child"
  exit "$status"
}
trap cleanup EXIT
trap 'exit 143' TERM INT HUP
echo "$$" > "$TEMPS_BACKUP_PIDFILE"
mkfifo "$session_in" || exit 70
psql -X -At -v ON_ERROR_STOP=1 <"$session_in" >"$session_out" 2>&1 &
session=$!
exec 3>"$session_in"

# run_child COMMAND...: run COMMAND, stoppable, without the session's
# descriptor; returns its status.
run_child() {
  "$@" 3>&- &
  child=$!
  echo "$child" > "$TEMPS_BACKUP_PIDFILE.child"
  wait "$child"
  ran=$?
  child=""
  rm -f "$TEMPS_BACKUP_PIDFILE.child"
  return "$ran"
}

# ask TAG SQL: run SQL (one value) in the held session and print its answer.
ask() {
  printf "SELECT '%s:' || (%s);\n" "$1" "$2" >&3
  waited=0
  while ! grep -q "^$1:" "$session_out"; do
    if grep -q -e '^psql:' -e 'ERROR:' -e 'FATAL:' "$session_out" \
      || ! kill -0 "$session" 2>/dev/null; then
      echo "temps: the database session that holds the backup's WAL failed: $(tail -n 5 "$session_out")" >&2
      exit 71
    fi
    waited=$((waited + 1))
    if [ "$waited" -gt 300 ]; then
      echo "temps: no answer from the database to '$1' within 30 seconds: $(tail -n 5 "$session_out")" >&2
      exit 71
    fi
    sleep 0.1
  done
  grep "^$1:" "$session_out" | tail -n 1 | cut -d: -f2-
}

start=$(ask start "SELECT file_name FROM pg_walfile_name_offset((SELECT lsn FROM pg_create_physical_replication_slot('$TEMPS_BACKUP_SLOT', true, true)))") || exit $?

run_child wal-g backup-push "$PGDATA" || exit $?

end=$(ask end "SELECT file_name FROM pg_walfile_name_offset(pg_current_wal_lsn())") || exit $?
timeline=$(printf '%s' "$start" | cut -c1-8)
if [ "$(printf '%s' "$end" | cut -c1-8)" != "$timeline" ]; then
  echo "temps: the primary moved from timeline $timeline to $(printf '%s' "$end" | cut -c1-8) during the backup (a failover); this backup is not usable" >&2
  exit 72
fi
# Concatenating "" makes awk compare names as strings, never as numbers.
ls "$PGDATA/pg_wal" | awk -v s="$start" -v e="$end" \
  'length($0) == 24 && $0 ~ /^[0-9A-F]+$/ && ($0 "") >= (s "") && ($0 "") < (e "")' \
  > "$work/segments"
count=$(wc -l < "$work/segments" | tr -d ' ')
first=$(head -n 1 "$work/segments")
last=$(tail -n 1 "$work/segments")
if [ "$count" -eq 0 ] || [ "$first" != "$start" ]; then
  echo "temps: the WAL from $start to before $end is not all in $PGDATA/pg_wal (found $count segments, the first '$first'); this backup is not usable" >&2
  exit 73
fi
if [ "$timeline" != "00000001" ] && [ -f "$PGDATA/pg_wal/$timeline.history" ]; then
  run_child wal-g wal-push "$PGDATA/pg_wal/$timeline.history" || exit $?
fi
while read -r segment; do
  run_child wal-g wal-push "$PGDATA/pg_wal/$segment" || exit $?
done < "$work/segments"
echo "temps-wal-range: $start $last $count"
