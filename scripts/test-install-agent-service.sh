#!/usr/bin/env bash
# SPDX-FileCopyrightText: 2024-2026 Temps Contributors
# SPDX-License-Identifier: MIT OR Apache-2.0

set -Eeuo pipefail

script_dir="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
installer="${script_dir}/install-agent-service.sh"
fixture_root="$(mktemp -d)"
trap 'rm -rf "${fixture_root}"' EXIT

unit=""

# Report which assertion failed, and the unit it ran against, before exiting.
fail_assertion() {
  printf 'FAIL: %s\n' "$1" >&2
  if [[ -n "${unit}" ]]; then
    printf -- '--- generated unit ---\n%s\n--- end of unit ---\n' "${unit}" >&2
  fi
  exit 1
}

assert_line() {
  grep -Fqx -- "$1" <<<"${unit}" || fail_assertion "unit has no line '$1'"
}

assert_contains() {
  grep -Fq -- "$1" <<<"${unit}" || fail_assertion "unit does not contain '$1'"
}

assert_absent() {
  if grep -Fq -- "$1" <<<"${unit}"; then
    fail_assertion "unit must not contain '$1'"
  fi
}

# The same escaping the installer applies to values in the unit file.
systemd_escape() {
  local value="$1"
  value="${value//\\/\\\\}"
  value="${value//\"/\\\"}"
  value="${value//\%/%%}"
  printf '%s' "${value}"
}

data_dir="${fixture_root}/agent data%node"
mkdir -p "${data_dir}"
printf '{}\n' >"${data_dir}/agent.json"

# A fake Temps binary owned by the test, reached through a symlink, so the
# expected ExecStart path never depends on how the host lays out its own
# executables (on some distributions /bin/echo resolves into a multicall
# coreutils binary rather than /usr/bin/echo).
fake_bin_dir="${fixture_root}/bin"
mkdir -p "${fake_bin_dir}"
fake_binary="${fake_bin_dir}/temps-real"
printf '#!/bin/sh\nexit 0\n' >"${fake_binary}"
chmod 0755 "${fake_binary}"
ln -s "${fake_binary}" "${fake_bin_dir}/temps"

# The installer resolves --binary with `readlink -f`; the unit must reference
# that resolved absolute path, not the symlink it was given.
expected_binary="$(readlink -f "${fake_binary}")"
[[ "${expected_binary}" == /* ]] ||
  fail_assertion "readlink -f did not resolve the fake binary to an absolute path: '${expected_binary}'"

if ! unit="$("${installer}" install --dry-run --binary "${fake_bin_dir}/temps" --data-dir "${data_dir}")"; then
  fail_assertion "installer dry run exited non-zero for a joined data directory"
fi

assert_line '# Managed by Temps. Do not edit by hand.'
assert_line "ExecStart=\"$(systemd_escape "${expected_binary}")\" agent"
assert_absent "ExecStart=\"${fake_bin_dir}/temps\" agent"
assert_line 'Restart=on-failure'
assert_line 'UMask=0077'
assert_contains 'agent data%%node'
assert_absent 'TEMPS_AGENT_TOKEN'

unit=""
mkdir -p "${fixture_root}/not-joined"
if "${installer}" install --dry-run --binary "${fake_bin_dir}/temps" \
  --data-dir "${fixture_root}/not-joined" >/dev/null 2>&1; then
  fail_assertion "installer unexpectedly accepted a missing agent.json"
fi

# Without --binary, a temps found outside the system bin directories (as
# ~/.temps/bin is) runs from /usr/local/bin: systemd may not execute programs
# in a home directory (SELinux labels /root admin_home_t, so the unit would
# fail with status=203/EXEC).
home_bin="${fixture_root}/home/.temps/bin"
mkdir -p "${home_bin}"
cp "${fake_binary}" "${home_bin}/temps"
relocation_notes="${fixture_root}/relocation-notes"
if ! unit="$(PATH="${home_bin}:${PATH}" "${installer}" install --dry-run \
  --data-dir "${data_dir}" 2>"${relocation_notes}")"; then
  fail_assertion "installer dry run without --binary exited non-zero"
fi
assert_line 'ExecStart="/usr/local/bin/temps" agent'
grep -Fq "Would copy $(readlink -f "${home_bin}/temps") to /usr/local/bin/temps" \
  "${relocation_notes}" || fail_assertion "dry run did not say it would copy the binary"
[[ -f "${home_bin}/temps" && ! -L "${home_bin}/temps" ]] ||
  fail_assertion "dry run changed ${home_bin}/temps"

# The start check, run against canned `systemctl show` output: its functions
# are loaded on their own, with systemctl, journalctl, sleep and the SELinux
# probes replaced.
unit=""
start_check="$(sed -n -e '/^show_property() {/,/^}/p' -e '/^report_not_running() {/,/^}/p' \
  -e '/^verify_started() {/,/^}/p' "${installer}")"
[[ -n "${start_check}" ]] || fail_assertion "could not load the start check functions"

# Run verify_started against SHOW (a `systemctl show` reply) with SELinux
# ENFORCE ("1", or "" for none); prints its stderr, returns its status.
run_start_check() {
  (
    set +e
    SHOW="$1" ENFORCE="$2"
    SERVICE_NAME="temps-agent.service"
    SYSTEM_BINARY="/usr/local/bin/temps"
    TEMPS_BINARY="/root/.temps/bin/temps"
    STAY_UP_SECONDS=2
    fail() { printf 'Error: %s\n' "$*" >&2; exit 1; }
    systemctl() { printf '%s\n' "${SHOW}"; }
    journalctl() { printf 'systemd[1]: temps-agent.service: Main process exited, code=exited, status=203/EXEC\n'; }
    stat() { printf 'unconfined_u:object_r:admin_home_t:s0\n'; }
    cat() {
      if [[ "$1" == /sys/fs/selinux/enforce && -n "${ENFORCE}" ]]; then
        printf '%s\n' "${ENFORCE}"
      elif [[ "$1" == /sys/fs/selinux/enforce ]]; then
        return 1
      else
        command cat "$@"
      fi
    }
    # Advance bash's clock instead of waiting.
    sleep() { SECONDS=$((SECONDS + 1)); }
    eval "${start_check}"
    verify_started
  ) 2>&1
}

running=$'ActiveState=active\nSubState=running\nNRestarts=0\nExecMainCode=0\nExecMainStatus=0'
exec_loop=$'ActiveState=activating\nSubState=auto-restart\nNRestarts=2\nExecMainCode=1\nExecMainStatus=203'
exited=$'ActiveState=failed\nSubState=failed\nNRestarts=0\nExecMainCode=1\nExecMainStatus=1'

run_start_check "${running}" "" >/dev/null || fail_assertion "a running unit failed the start check"

if output="$(run_start_check "${exec_loop}" 1)"; then
  fail_assertion "a unit looping on 203/EXEC passed the start check"
fi
for expected in "is not running: activating (auto-restart), restarted 2 time(s)" \
  "status=203/EXEC): SELinux is enforcing" "admin_home_t" \
  "sudo install -m 0755 /root/.temps/bin/temps /usr/local/bin/temps" \
  "Last log lines (journalctl -u temps-agent.service -n 20):" \
  "  systemd[1]: temps-agent.service: Main process exited"; do
  grep -Fq -- "${expected}" <<<"${output}" ||
    fail_assertion "203/EXEC report lacks '${expected}': ${output}"
done

output="$(run_start_check "${exec_loop}" "")" || true
grep -Fq "mounted noexec" <<<"${output}" ||
  fail_assertion "203/EXEC without SELinux does not name the other causes: ${output}"
if grep -Fq "SELinux" <<<"${output}"; then
  fail_assertion "203/EXEC without SELinux blames SELinux: ${output}"
fi

output="$(run_start_check "${exited}" "")" || true
grep -Fq "log lines below say why" <<<"${output}" ||
  fail_assertion "an agent that exited is not reported with its logs: ${output}"

"${installer}" --help >/dev/null || fail_assertion "installer --help exited non-zero"
echo "agent service installer tests passed"
