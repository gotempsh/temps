# SPDX-FileCopyrightText: 2024-2026 Temps Contributors
# SPDX-License-Identifier: MIT OR Apache-2.0

# Opened for reading, because its creator can be another user: Linux lets nobody
# else open a file in /tmp for creation (`fs.protected_regular`).
project_login_open_replay_lock() {
    if [ ! -e /tmp/temps-replay.lock ]; then
        (umask 022; : >>/tmp/temps-replay.lock) 2>/dev/null || true
    fi
    exec 8</tmp/temps-replay.lock
}
