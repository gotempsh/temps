# SPDX-FileCopyrightText: 2024-2026 Temps Contributors
# SPDX-License-Identifier: MIT OR Apache-2.0

# Install a deny-only block before enabling the login. Keep the existing
# authentication rules for allowed databases, including TLS and address rules.
set -eu
unset PGSERVICE
export PGCONNECT_TIMEOUT=5 PGOPTIONS='-c statement_timeout=5s -c lock_timeout=2s'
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

# PostgreSQL 15 has no regex selectors. Reproduce the original allowed
# database rules for this login before rejecting the rest. The parsed view
# loses whether special tokens were quoted, so refuse that ambiguity and
# external lists before using it. Other login roles keep the original rules.
if [ "$version" -lt 160000 ] && [ -n "$TEMPS_PROJECT_ROLE" ]; then
    operators_rules=$(awk '
        /^# temps-project-login [a-z0-9_]+ begin$/ { skip = 1 }
        !skip && !/^[[:space:]]*(#|$)/ { printf "%s%s", NR, "," }
        /^# temps-project-login [a-z0-9_]+ end$/ { skip = 0 }
        END { if (skip) exit 1 }
    ' "$hba")
    if awk '
        /^# temps-project-login (temps_project_[a-z0-9_]+|guard) begin$/ { skip = 1 }
        !skip { sub(/#.*/, ""); print }
        /^# temps-project-login (temps_project_[a-z0-9_]+|guard) end$/ { skip = 0 }
    ' "$hba" | grep -Eq '"(all|sameuser|samerole|samegroup|replication)"|"\+|@'; then
        echo 'Cannot derive PostgreSQL 15 project login rules from quoted selectors or external lists' >&2
        exit 1
    fi
    TEMPS_PROJECT_HBA_RULES=$(q -v role="$TEMPS_PROJECT_ROLE" -v dbs="$TEMPS_PROJECT_DATABASES" \
        -v operators_rules="${operators_rules%,}" <<'SQL'
WITH application_databases AS (
    SELECT name FROM unnest(string_to_array(:'dbs', ',')) AS names(name)
)
SELECT concat_ws(' ', r.type, scoped.names, :'role', r.address, r.netmask,
    CASE
        WHEN r.auth_method IN ('trust', 'peer', 'password') AND r.options IS NULL
            THEN 'scram-sha-256'
        WHEN r.auth_method IN ('scram-sha-256', 'md5', 'reject')
            THEN concat_ws(' ', r.auth_method, array_to_string(r.options, ' '))
        ELSE 'reject'
    END)
FROM pg_hba_file_rules r
CROSS JOIN LATERAL (
    SELECT string_agg(format('"%s"', name), ',' ORDER BY name) AS names
    FROM application_databases
    WHERE name <> 'replication'
        AND (
            'all' = ANY(r.database) OR name = ANY(r.database)
            OR ('sameuser' = ANY(r.database) AND name = :'role')
            OR (
                r.database && ARRAY['samerole', 'samegroup']
                AND EXISTS (
                    SELECT 1 FROM pg_catalog.pg_roles g
                    WHERE g.rolname = name
                        AND (g.rolname = 'temps_project_login_guard' OR pg_catalog.pg_has_role(:'role', g.oid, 'MEMBER'))
                )
            )
        )
) scoped
WHERE (
        'all' = ANY(r.user_name) OR :'role' = ANY(r.user_name)
        OR '+temps_project_login_guard' = ANY(r.user_name)
        OR EXISTS (
            SELECT 1 FROM pg_catalog.pg_roles g
            WHERE ('+' || g.rolname) = ANY(r.user_name)
                AND pg_catalog.pg_has_role(:'role', g.oid, 'MEMBER')
        )
    )
    AND scoped.names IS NOT NULL AND r.error IS NULL
    AND r.line_number = ANY(string_to_array(:'operators_rules', ',')::integer[])
ORDER BY r.line_number;
SQL
)
    TEMPS_PROJECT_HBA_RULES=$(printf '%s\n' "$TEMPS_PROJECT_HBA_RULES" \
        "local all $TEMPS_PROJECT_ROLE reject" "host all $TEMPS_PROJECT_ROLE all reject" \
        "local replication $TEMPS_PROJECT_ROLE reject" "host replication $TEMPS_PROJECT_ROLE all reject")
fi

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
project_login_guarded_hba "$blocks" "$((version / 10000))" > "$next"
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
