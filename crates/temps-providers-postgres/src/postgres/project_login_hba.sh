# SPDX-FileCopyrightText: 2024-2026 Temps Contributors
# SPDX-License-Identifier: MIT OR Apache-2.0

# Install a deny-only block before enabling the login. Keep the existing
# authentication rules for allowed databases, including TLS and address rules.
set -eu
unset PGSERVICE
export PGCONNECT_TIMEOUT=5 PGOPTIONS='-c statement_timeout=5s -c lock_timeout=2s'

# These rules open a login. The replay of a dump removes them and rewrites the
# roles they are for, so it holds this lock for as long as it runs. Held here
# until the rules are written: a replay can then not start in between either.
if [ -n "$TEMPS_PROJECT_ROLE" ]; then
    project_login_open_replay_lock
    if ! flock -s -n 8; then
        echo 'A restore may still be writing into this database, so project logins stay closed until it ended' >&2
        exit 1
    fi
    # Set when the rules come from what the server held a moment ago.
    if [ "${TEMPS_PROJECT_REPLAYS-$(project_login_replays_so_far)}" != "$(project_login_replays_so_far)" ]; then
        echo 'Another restore wrote into this database meanwhile, so project logins stay closed until their access is read again' >&2
        exit 1
    fi
fi
q() { psql -X -At -v ON_ERROR_STOP=1 -d postgres "$@"; }

# The HA switchover uses this same lock when changing pg_hba.conf.
exec 9>>/tmp/temps-fence.lock
attempt=0
until flock -n 9; do
    attempt=$((attempt + 1))
    if [ "$attempt" -ge 60 ]; then
        echo 'Timed out waiting to write PostgreSQL connection restrictions' >&2
        exit 1
    fi
    sleep 0.25
done
version=$(q -c 'SHOW server_version_num')
if [ "$version" -lt 160000 ]; then
    if [ "${TEMPS_RESTORE_HAS_PROJECT_LOGINS:-}" = 1 ]; then
        echo 'A dump that contains project logins, or too many roles to tell, requires PostgreSQL 16 or newer' >&2
        exit 1
    fi
    if [ -z "$TEMPS_PROJECT_ROLE" ]; then exit 0; fi
    echo 'Project logins require PostgreSQL 16 or newer' >&2
    exit 1
fi
if [ -n "${TEMPS_PROJECT_POSTGRES_IDENTITY:-}" ]; then
    identity=$(q -c "SELECT system_identifier::text || ':' || (EXTRACT(EPOCH FROM pg_catalog.pg_postmaster_start_time()) * 1000000)::bigint::text FROM pg_catalog.pg_control_system()")
    case "$TEMPS_PROJECT_POSTGRES_IDENTITY" in
        *:*) observed=$identity ;;
        *) observed=${identity%:*} ;;
    esac
    if [ "$observed" != "$TEMPS_PROJECT_POSTGRES_IDENTITY" ]; then
        echo 'The PostgreSQL data directory changed during project login provisioning' >&2
        exit 1
    fi
fi
hba=$(q -c 'SHOW hba_file')
begin="# temps-project-login $TEMPS_PROJECT_ROLE begin"
end="# temps-project-login $TEMPS_PROJECT_ROLE end"

backup=$(mktemp "$hba.temps-project-backup.XXXXXX")
next=$(mktemp "$hba.temps-project-next.XXXXXX")
blocks=$(mktemp "$hba.temps-project-blocks.XXXXXX")
trap 'rm -f -- "$next" "$backup" "$blocks"' EXIT
cat "$hba" > "$backup"
if [ "${TEMPS_RESET_PROJECT_HBA:-}" = 1 ]; then
    project_login_operator_hba "$backup" > "$blocks"
else
    {
        if [ -n "$TEMPS_PROJECT_ROLE" ]; then
            printf '%s\n' "$begin" "$TEMPS_PROJECT_HBA_RULES" "$end"
        fi
        awk -v begin="$begin" -v end="$end" '
            $0 == begin { skip = 1; next }
            $0 == end { skip = 0; next }
            !skip { print }
            END { if (skip) exit 1 }
        ' "$backup"
    } > "$blocks"
fi
project_login_guarded_hba "$blocks" > "$next"
mv -f -- "$next" "$hba"

if [ "$(q -c 'SELECT count(*) FROM pg_hba_file_rules WHERE error IS NOT NULL')" != 0 ]; then
    mv -f -- "$backup" "$hba"
    echo 'PostgreSQL rejected the project login rules in pg_hba.conf' >&2
    exit 1
fi

loaded=$(q -c 'SELECT pg_conf_load_time()')
[ "$(q -c 'SELECT pg_reload_conf()')" = t ]
for _attempt in 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16 17 18 19 20; do
    if [ "$(q -c "SELECT pg_conf_load_time() > '$loaded'::timestamptz")" = t ]; then
        if [ "${TEMPS_KEEP_PROJECT_HBA:-}" = 1 ]; then
            data=$(q -c 'SHOW data_directory')
            retained=$(mktemp "$data/../.temps-project-hba.XXXXXX")
            if ! project_login_hba_blocks "$hba" > "$retained" ||
               ! mv -f -- "$retained" "$data/../.temps-project-hba"; then
                rm -f -- "$retained"
                exit 1
            fi
        fi
        exit 0
    fi
    sleep 0.25
done
echo 'PostgreSQL did not confirm the project login rules reload' >&2
exit 1
