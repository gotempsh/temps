# SPDX-FileCopyrightText: 2024-2026 Temps Contributors
# SPDX-License-Identifier: MIT OR Apache-2.0

# Read the operator's rules and the complete project login blocks from $1.
# Write the complete configuration to stdout. $2 is the PostgreSQL major
# version. A credential replayed from WAL cannot be used until this server
# has a block for that role.
project_login_guarded_hba() {
    project_login_hba_blocks "$1" || return 1
    printf '%s\n' '# temps-project-login guard begin'
    if [ "$2" -ge 16 ]; then
        admitted=$(awk '
            /^# temps-project-login temps_project_[a-f0-9]+ end$/ {
                sub(/^temps_project_/, "", $3)
                if (length($3) == 32) printf "%s%s", separator, $3
                separator = "|"
            }
        ' "$1") || return 1
        if [ -n "$admitted" ]; then
            denied="^temps_project_(?!($admitted)\$)[a-f0-9]{32}\$"
        else
            denied='^temps_project_[a-f0-9]{32}$'
        fi
        selector="\"/$denied\""
    else
        # PostgreSQL 15 cannot match a login name with a regex. Its project
        # logins join this role before they can log in.
        selector='+temps_project_login_guard'
    fi
    printf '%s\n' "local all $selector reject" "host all $selector all reject" \
        "local replication $selector reject" "host replication $selector all reject" \
        '# temps-project-login guard end'
    project_login_operator_hba "$1"
}

project_login_operator_hba() {
    awk '
        /^# temps-project-login (temps_project_[a-f0-9]+|guard) begin$/ { skip = 1 }
        !skip { print }
        /^# temps-project-login (temps_project_[a-f0-9]+|guard) end$/ { skip = 0 }
        END { if (skip) exit 1 }
    ' "$1"
}

project_login_hba_blocks() {
    awk '
        /^# temps-project-login temps_project_[a-f0-9]+ begin$/ {
            if (role != "" || length($3) != 46) exit 1
            role = $3
            local_db = host_db = local_repl = host_repl = 0
        }
        /^# temps-project-login temps_project_[a-f0-9]+ end$/ {
            if (role != $3 || !local_db || !host_db || !local_repl || !host_repl) exit 1
            print
            role = ""
            next
        }
        role != "" {
            if ($1 == "local" && $(NF - 1) == role && $NF == "reject") {
                if ($2 == "replication") local_repl = 1
                else local_db = 1
            }
            if ($1 == "host" && $(NF - 2) == role && $(NF - 1) == "all" && $NF == "reject") {
                if ($2 == "replication") host_repl = 1
                else host_db = 1
            }
            print
        }
        END { if (role != "") exit 1 }
    ' "$1"
}

# At HA startup retain the rules already applied on this member when a
# rejoin gives it an older HBA file. Preserve clone rules for other projects.
project_login_merge_hba_blocks() {
    project_login_hba_blocks "$1" || return 1
    awk '
        FNR == NR {
            if (/^# temps-project-login temps_project_[a-f0-9]+ begin$/) known[$3] = 1
            next
        }
        /^# temps-project-login temps_project_[a-f0-9]+ begin$/ { skip = ($3 in known) }
        !skip { print }
        /^# temps-project-login temps_project_[a-f0-9]+ end$/ { skip = 0 }
        END { if (skip) exit 1 }
    ' "$1" "$2"
}
