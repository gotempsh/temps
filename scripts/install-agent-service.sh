#!/usr/bin/env bash
# SPDX-FileCopyrightText: 2024-2026 Temps Contributors
# SPDX-License-Identifier: MIT OR Apache-2.0

set -Eeuo pipefail

SERVICE_NAME="temps-agent.service"
UNIT_PATH="/etc/systemd/system/${SERVICE_NAME}"
MANAGED_MARKER="# Managed by Temps. Do not edit by hand."
ACTION="install"
DATA_DIR="${TEMPS_DATA_DIR:-}"
TEMPS_BINARY=""
BINARY_EXPLICIT=false
DRY_RUN=false
# Where the unit runs Temps from when the binary lives elsewhere: systemd may
# not execute programs in a home directory (SELinux labels /root admin_home_t,
# so the unit fails with status=203/EXEC), while files created in
# /usr/local/bin are bin_t.
SYSTEM_BINARY="/usr/local/bin/temps"
# How long the started unit must stay up; it is sampled every half second.
STAY_UP_SECONDS=4
# How long one `systemctl show` sample may take, and the journal read.
SAMPLE_TIMEOUT=3
JOURNAL_TIMEOUT=10
# Guest agents sandbox setup looks for beside the Temps binary; a relocation
# brings them along.
GUEST_AGENTS=(temps-vm-agent temps-pty-agent)

usage() {
  cat <<'EOF'
Install and manage the Temps worker agent as a systemd service.

Usage:
  sudo ./scripts/install-agent-service.sh install [options]
  sudo ./scripts/install-agent-service.sh run [options]
  sudo ./scripts/install-agent-service.sh uninstall
  ./scripts/install-agent-service.sh status
  ./scripts/install-agent-service.sh logs

Options:
  --binary PATH    Temps binary to execute (default: command -v temps, copied
                   to /usr/local/bin/temps when it lives outside the system
                   bin directories, where systemd may not execute it)
  --data-dir PATH  Directory containing agent.json and node certificates
  --dry-run        Print the generated unit without changing the machine
  -h, --help       Show this help

Run `temps join` before installing the service. The enrollment token and mTLS
private key remain in the owner-only agent data directory; they are never
copied into the systemd unit.
EOF
}

fail() {
  printf 'Error: %s\n' "$*" >&2
  exit 1
}

while (($# > 0)); do
  case "$1" in
    install|run|uninstall|status|logs)
      ACTION="$1"
      shift
      ;;
    --binary)
      (($# >= 2)) || fail "--binary requires a path"
      TEMPS_BINARY="$2"
      BINARY_EXPLICIT=true
      shift 2
      ;;
    --data-dir)
      (($# >= 2)) || fail "--data-dir requires a path"
      DATA_DIR="$2"
      shift 2
      ;;
    --dry-run)
      DRY_RUN=true
      shift
      ;;
    -h|--help)
      usage
      exit 0
      ;;
    *)
      fail "unknown argument '$1' (use --help)"
      ;;
  esac
done

require_root() {
  [[ ${EUID} -eq 0 ]] || fail "${ACTION} requires root; rerun with sudo"
}

require_systemd() {
  [[ "$(uname -s)" == "Linux" ]] || fail "systemd service installation supports Linux only"
  command -v systemctl >/dev/null 2>&1 || fail "systemctl was not found"
  [[ -d /run/systemd/system ]] || fail "this machine is not running systemd"
}

resolve_data_dir() {
  if [[ -n "${DATA_DIR}" ]]; then
    return
  fi

  # Root-operated workers are the common case because the agent manages
  # Docker, VXLAN, routes, and firewall state. Prefer its joined config.
  if [[ -s /root/.temps/agent.json ]]; then
    DATA_DIR=/root/.temps
    return
  fi

  # Also support `temps join` as an ordinary user followed by this script via
  # sudo. Do not assume sudo preserved HOME.
  if [[ -n "${SUDO_USER:-}" && "${SUDO_USER}" != "root" ]]; then
    local sudo_home
    sudo_home="$(getent passwd "${SUDO_USER}" 2>/dev/null | cut -d: -f6 || true)"
    if [[ -n "${sudo_home}" && -s "${sudo_home}/.temps/agent.json" ]]; then
      DATA_DIR="${sudo_home}/.temps"
      return
    fi
  fi

  if [[ -s "${HOME}/.temps/agent.json" ]]; then
    DATA_DIR="${HOME}/.temps"
    return
  fi

  fail "agent.json was not found; run 'temps join' first or pass --data-dir"
}

normalize_data_dir() {
  [[ -d "${DATA_DIR}" ]] || fail "agent data directory '${DATA_DIR}' does not exist"
  if command -v realpath >/dev/null 2>&1; then
    DATA_DIR="$(realpath "${DATA_DIR}")"
  fi
  [[ "${DATA_DIR}" == /* ]] || fail "could not resolve an absolute agent data directory"
}

resolve_binary() {
  if [[ -z "${TEMPS_BINARY}" ]]; then
    TEMPS_BINARY="$(command -v temps || true)"
  fi
  [[ -n "${TEMPS_BINARY}" ]] || fail "temps was not found in PATH; pass --binary"
  [[ -x "${TEMPS_BINARY}" ]] || fail "Temps binary '${TEMPS_BINARY}' is not executable"

  # readlink -f is present on the Linux hosts supported by this installer.
  if command -v readlink >/dev/null 2>&1; then
    TEMPS_BINARY="$(readlink -f "${TEMPS_BINARY}")"
  fi
  [[ "${TEMPS_BINARY}" == /* ]] || fail "could not resolve an absolute Temps binary path"
}

in_system_bin_dir() {
  case "$(dirname "$1")" in
    /usr/bin|/usr/sbin|/usr/local/bin|/usr/local/sbin|/bin|/sbin) return 0 ;;
    *) return 1 ;;
  esac
}

# Whether the Temps-managed unit already runs SYSTEM_BINARY (an earlier
# relocation), so replacing it updates our own copy.
unit_runs_system_binary() {
  [[ -f "${UNIT_PATH}" ]] \
    && grep -Fqx "${MANAGED_MARKER}" "${UNIT_PATH}" \
    && grep -Fqx "ExecStart=\"${SYSTEM_BINARY}\" agent" "${UNIT_PATH}"
}

# Whether $1 is a regular file (not a symlink) everyone may execute.
executable_file() {
  [[ -f "$1" && ! -L "$1" && -n "$(find "$1" -maxdepth 0 -perm -0111 2>/dev/null)" ]]
}

# Whether only root can change $1 (a resolved path): it and every directory
# above it are owned by root and writable by no one else (a group-writable
# entry is fine when the group is root's), as `temps agent service install`
# requires of what a root service runs.
root_only() {
  local path="$1" owner group mode
  while :; do
    read -r owner group mode < <(stat -L -c '%u %g %a' "${path}" 2>/dev/null) || return 1
    [[ "${owner}" == 0 ]] || return 1
    (((8#${mode} & 8#002) == 0)) || return 1
    (((8#${mode} & 8#020) == 0 || group == 0)) || return 1
    [[ "${path}" != / ]] || return 0
    path="$(dirname "${path}")"
  done
}

# Copy $1 over $2 atomically, mode 0755, replacing exactly that path.
publish_executable() {
  local staged="$2.install.$$"
  install -m 0755 "$1" "${staged}" || { rm -f "${staged}"; return 1; }
  mv -fT "${staged}" "$2" || { rm -f "${staged}"; return 1; }
}

# Bring the guest agents beside the source (in directory $1) along to
# SYSTEM_BINARY's directory. Sandbox setup uses one it finds there instead of
# the release's and runs it as root in a guest, so only one only root can
# change is copied (or kept), and one that is not copied must not leave an
# older one behind.
relocate_guest_agents() {
  local source_dir="$1" target_dir name sibling target
  target_dir="$(dirname "${SYSTEM_BINARY}")"
  for name in "${GUEST_AGENTS[@]}"; do
    sibling="${source_dir}/${name}"
    target="${target_dir}/${name}"
    [[ -f "${sibling}" ]] || continue
    # What is copied is what a symlink points at, so that is what is checked.
    sibling="$(readlink -f "${sibling}")"
    if executable_file "${target}" && root_only "${target}" && cmp -s "${sibling}" "${target}"; then
      continue
    fi
    if ! root_only "${sibling}"; then
      rm -f "${target}"
      printf 'Warning: did not copy %s: someone other than root can change it or a directory above it; sandbox setup fetches it from the release instead.\n' \
        "${sibling}" >&2
    elif ! publish_executable "${sibling}" "${target}"; then
      rm -f "${target}"
      printf 'Warning: could not copy %s to %s; sandbox setup fetches it from the release instead.\n' \
        "${sibling}" "${target}" >&2
    fi
  done
}

# Run a binary from a home directory as a copy in SYSTEM_BINARY, and leave a
# symlink behind so `temps upgrade` through the old path replaces the binary
# the service runs. An explicit --binary is the operator's choice.
relocate_binary() {
  [[ "${BINARY_EXPLICIT}" == false ]] || return 0
  in_system_bin_dir "${TEMPS_BINARY}" && return 0
  local source="${TEMPS_BINARY}" target_dir
  # Through a linked directory (/usr/local/bin -> the source's), the target
  # is the source itself: run it in place rather than link it to itself.
  target_dir="$(readlink -f "$(dirname "${SYSTEM_BINARY}")" 2>/dev/null || true)"
  if [[ -n "${target_dir}" && "${target_dir}/$(basename "${SYSTEM_BINARY}")" == "${source}" ]]; then
    return 0
  fi

  if [[ "${DRY_RUN}" == true ]]; then
    printf 'Would copy %s to %s and replace %s with a link to it.\n' \
      "${source}" "${SYSTEM_BINARY}" "${source}" >&2
    TEMPS_BINARY="${SYSTEM_BINARY}"
    return
  fi

  if [[ -d "${SYSTEM_BINARY}" && ! -L "${SYSTEM_BINARY}" ]]; then
    fail "refusing to install ${SYSTEM_BINARY}: it is a directory"
  fi

  if [[ -e "${SYSTEM_BINARY}" || -L "${SYSTEM_BINARY}" ]] \
    && ! cmp -s "${source}" "${SYSTEM_BINARY}" \
    && [[ "$(readlink -f "${SYSTEM_BINARY}")" != "${source}" ]] \
    && ! unit_runs_system_binary; then
    fail "refusing to replace ${SYSTEM_BINARY}: it is a different program from ${source} and the agent service does not run it. Install this build there yourself (sudo install -m 0755 ${source} ${SYSTEM_BINARY}) and rerun, or pass --binary with a path systemd can execute"
  fi

  # Keep only a real, executable file only root can change, with the same
  # bytes. A symlink (say to the source, left by an earlier install) is
  # replaced with a copy: linking the source back to it would make a loop.
  if ! executable_file "${SYSTEM_BINARY}" || ! root_only "${SYSTEM_BINARY}" \
    || ! cmp -s "${source}" "${SYSTEM_BINARY}"; then
    publish_executable "${source}" "${SYSTEM_BINARY}" \
      || fail "could not copy ${source} to ${SYSTEM_BINARY}"
    printf 'Copied %s to %s: systemd may not execute programs in a home directory.\n' \
      "${source}" "${SYSTEM_BINARY}"
  fi
  if [[ -r /sys/fs/selinux/enforce ]] && command -v restorecon >/dev/null 2>&1; then
    restorecon "${SYSTEM_BINARY}" || printf 'Warning: restorecon %s failed\n' "${SYSTEM_BINARY}" >&2
  fi
  relocate_guest_agents "$(dirname "${source}")"

  local link="${source}.link.$$"
  if ln -s "${SYSTEM_BINARY}" "${link}" && mv -fT "${link}" "${source}"; then
    printf '%s now links to %s, so `temps upgrade` replaces the binary the service runs.\n' \
      "${source}" "${SYSTEM_BINARY}"
  else
    rm -f "${link}"
    printf 'Warning: could not link %s to %s; upgrade the service binary with `sudo %s upgrade`.\n' \
      "${source}" "${SYSTEM_BINARY}" "${SYSTEM_BINARY}" >&2
  fi
  TEMPS_BINARY="${SYSTEM_BINARY}"
}

show_property() {
  sed -n "s/^$1=//p" <<<"$2"
}

# The unit is not running: say why, with its last log lines, and exit 1.
report_not_running() {
  local state="$1" sub="$2" restarts="$3" code="$4" status="$5"
  printf 'Error: %s is not running: %s (%s), restarted %s time(s).\n' \
    "${SERVICE_NAME}" "${state:-unknown}" "${sub:-unknown}" "${restarts:-0}" >&2
  if [[ "${status}" == 203 && "${code}" == 1 ]]; then
    if [[ "$(cat /sys/fs/selinux/enforce 2>/dev/null)" == 1 ]]; then
      printf 'systemd could not execute %s (status=203/EXEC): SELinux is enforcing and the binary is labelled %s. systemd may not execute files under /root or /home. Fix:\n' \
        "${TEMPS_BINARY}" "$(stat -c %C "${TEMPS_BINARY}" 2>/dev/null || echo unknown)" >&2
      if [[ "${TEMPS_BINARY}" == "${SYSTEM_BINARY}" ]]; then
        # Already at the system path: only its label is wrong.
        printf '  sudo restorecon -v %q && sudo systemctl restart %q\n' \
          "${SYSTEM_BINARY}" "${SERVICE_NAME}" >&2
      else
        printf '  sudo install -m 0755 %q %q && sudo %q install --binary %q --data-dir %q\n' \
          "${TEMPS_BINARY}" "${SYSTEM_BINARY}" "$0" "${SYSTEM_BINARY}" "${DATA_DIR}" >&2
      fi
    else
      printf 'systemd could not execute %s (status=203/EXEC): check that it exists, is executable, is built for this CPU, and is not on a filesystem mounted noexec.\n' \
        "${TEMPS_BINARY}" >&2
    fi
  else
    printf 'The agent exits on its own; its log lines below say why.\n' >&2
  fi
  printf 'Last log lines (journalctl -u %s -n 20):\n' "${SERVICE_NAME}" >&2
  timeout "${JOURNAL_TIMEOUT}" journalctl -u "${SERVICE_NAME}" -n 20 --no-pager 2>&1 \
    | sed 's/^/  /' >&2 || true
  exit 1
}

# `systemctl restart` returns once systemd has forked, before the binary
# runs: only a unit seen running for STAY_UP_SECONDS counts as started. The
# window is counted in half-second samples rather than by SECONDS, whose
# one-second resolution could end it a second early; each sample is bounded
# by SAMPLE_TIMEOUT, and one that times out or lacks the state is a failure.
verify_started() {
  local samples=$((STAY_UP_SECONDS * 2)) sample baseline="" show
  local state sub restarts code status
  for ((sample = 0; sample <= samples; sample++)); do
    ((sample == 0)) || sleep 0.5
    show="$(timeout "${SAMPLE_TIMEOUT}" systemctl show "${SERVICE_NAME}" -p ActiveState \
      -p SubState -p NRestarts -p ExecMainCode -p ExecMainStatus)" \
      || fail "${SERVICE_NAME} was started, but its state could not be read; check systemctl status ${SERVICE_NAME}"
    state="$(show_property ActiveState "${show}")"
    sub="$(show_property SubState "${show}")"
    [[ -n "${state}" && -n "${sub}" ]] \
      || fail "${SERVICE_NAME} was started, but systemctl show returned no state; check systemctl status ${SERVICE_NAME}"
    restarts="$(show_property NRestarts "${show}")"
    [[ "${restarts}" =~ ^[0-9]+$ ]] || restarts=0
    code="$(show_property ExecMainCode "${show}")"
    status="$(show_property ExecMainStatus "${show}")"
    [[ -n "${baseline}" ]] || baseline="${restarts}"
    if [[ "${state}" =~ ^(failed|inactive|deactivating)$ || "${sub}" == auto-restart ]] \
      || ((restarts > baseline)); then
      report_not_running "${state}" "${sub}" "${restarts}" "${code}" "${status}"
    fi
  done
  # `active (exited)` is not running: with RemainAfterExit=yes a unit whose
  # process ended stays active.
  [[ "${state}" == active && "${sub}" == running ]] \
    || report_not_running "${state}" "${sub}" "${restarts}" "${code}" "${status}"
}

escape_systemd_value() {
  local value="$1"
  [[ "${value}" != *$'\n'* && "${value}" != *$'\r'* ]] || fail "paths cannot contain newlines"
  value="${value//\\/\\\\}"
  value="${value//\"/\\\"}"
  value="${value//\%/%%}"
  printf '%s' "${value}"
}

render_unit() {
  local escaped_binary escaped_data_dir
  escaped_binary="$(escape_systemd_value "${TEMPS_BINARY}")"
  escaped_data_dir="$(escape_systemd_value "${DATA_DIR}")"

  cat <<EOF
${MANAGED_MARKER}
[Unit]
Description=Temps worker agent
Documentation=https://temps.sh/docs/multi-node
Wants=network-online.target docker.service
After=network-online.target docker.service kiri.service podman.socket
PartOf=docker.service

[Service]
Type=simple
Environment="TEMPS_DATA_DIR=${escaped_data_dir}"
ExecStart="${escaped_binary}" agent
Restart=on-failure
RestartSec=5s
TimeoutStopSec=30s
KillSignal=SIGTERM
UMask=0077

[Install]
WantedBy=multi-user.target
EOF
}

refuse_foreign_unit() {
  if [[ -e "${UNIT_PATH}" ]] && ! grep -Fqx "${MANAGED_MARKER}" "${UNIT_PATH}"; then
    fail "refusing to replace ${UNIT_PATH}: it is not managed by Temps"
  fi
}

install_service() {
  resolve_data_dir
  normalize_data_dir
  [[ -s "${DATA_DIR}/agent.json" ]] || fail "${DATA_DIR}/agent.json is missing or empty"
  resolve_binary

  if [[ "${DRY_RUN}" == true ]]; then
    relocate_binary
    render_unit
    return
  fi

  require_root
  require_systemd
  refuse_foreign_unit
  relocate_binary

  local temporary
  temporary="$(mktemp /etc/systemd/system/.temps-agent.service.XXXXXX)"
  trap 'rm -f "${temporary:-}"' EXIT
  render_unit >"${temporary}"
  chmod 0644 "${temporary}"
  mv -f "${temporary}" "${UNIT_PATH}"
  trap - EXIT

  systemctl daemon-reload
  systemctl enable "${SERVICE_NAME}"
  systemctl restart "${SERVICE_NAME}"
  printf 'Started %s; checking that it stays up for %ss...\n' "${SERVICE_NAME}" "${STAY_UP_SECONDS}"
  verify_started

  printf 'Installed and started %s (running %s).\n' "${SERVICE_NAME}" "${TEMPS_BINARY}"
  printf '  Status: %s status\n' "$0"
  printf '  Logs:  %s logs\n' "$0"
}

run_foreground() {
  require_root
  resolve_data_dir
  normalize_data_dir
  [[ -s "${DATA_DIR}/agent.json" ]] || fail "${DATA_DIR}/agent.json is missing or empty"
  resolve_binary
  exec env TEMPS_DATA_DIR="${DATA_DIR}" "${TEMPS_BINARY}" agent
}

uninstall_service() {
  require_root
  require_systemd
  if [[ ! -e "${UNIT_PATH}" ]]; then
    printf '%s is not installed.\n' "${SERVICE_NAME}"
    return
  fi
  refuse_foreign_unit
  systemctl disable --now "${SERVICE_NAME}" || true
  rm -f "${UNIT_PATH}"
  systemctl daemon-reload
  printf 'Removed %s. Agent data and certificates were preserved.\n' "${SERVICE_NAME}"
}

case "${ACTION}" in
  install)
    install_service
    ;;
  run)
    run_foreground
    ;;
  uninstall)
    uninstall_service
    ;;
  status)
    require_systemd
    systemctl status --no-pager --full "${SERVICE_NAME}"
    ;;
  logs)
    require_systemd
    journalctl -u "${SERVICE_NAME}" -f
    ;;
esac
