# SPDX-FileCopyrightText: 2024-2026 Temps Contributors
# SPDX-License-Identifier: MIT OR Apache-2.0

# pg_autoctl can start a member from an old base backup before it returns
# control to its caller. Guard the file before pg_ctl starts the postmaster.
set -eu
start=0
data=${PGDATA:-}
previous=
for arg in "$@"; do
    case "$previous" in -D|--pgdata) data=$arg ;; esac
    case "$arg" in
        start|restart) start=1 ;;
        --pgdata=*) data=${arg#--pgdata=} ;;
        -D?*) data=${arg#-D} ;;
    esac
    previous=$arg
done
if [ "$start" = 1 ] && [ -n "$data" ] && [ -f "$data/PG_VERSION" ] && [ -f "$data/pg_hba.conf" ] && [ "$(cat "$data/PG_VERSION")" -ge 16 ]; then
    (
        exec 9>>/tmp/temps-fence.lock
        flock 9
        next=$(mktemp "$data/.temps-project-hba.XXXXXX")
        combined=$(mktemp "$data/.temps-project-combined.XXXXXX")
        trap 'rm -f -- "$next" "$combined"' EXIT
        if [ -s "$data/../.temps-project-hba" ]; then
            project_login_merge_hba_blocks "$data/../.temps-project-hba" "$data/pg_hba.conf" > "$combined"
        else
            cat "$data/pg_hba.conf" > "$combined"
        fi
        project_login_guarded_hba "$combined" > "$next"
        mv -f -- "$next" "$data/pg_hba.conf"
    )
fi
exec "$0.temps-project-real" "$@"
