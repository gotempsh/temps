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
# Docker is wanted, not required: the agent also starts on a host that only has
# Kiri or Podman, and still stops and restarts with Docker where that runs.
assert_line 'Wants=network-online.target docker.service'
assert_line 'After=network-online.target docker.service kiri.service podman.socket'
assert_line 'PartOf=docker.service'
assert_absent 'Requires='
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

# The relocation, run on its own against a fixture tree standing in for
# /usr/local/bin and a home directory (`mv -T` needs GNU coreutils, which the
# Linux hosts this installer supports have).
relocation="$(sed -n -e '/^executable_file() {/,/^}/p' -e '/^root_only() {/,/^}/p' -e '/^publish_executable() {/,/^}/p' \
  -e '/^relocate_guest_agents() {/,/^}/p' -e '/^in_system_bin_dir() {/,/^}/p' \
  -e '/^unit_runs_system_binary() {/,/^}/p' -e '/^relocate_binary() {/,/^}/p' "${installer}")"
[[ -n "${relocation}" ]] || fail_assertion "could not load the relocation functions"

# Ownership is faked by path: anything under an `untrusted` directory is
# someone else's, the rest root's (the fixture lives under /tmp, which root
# does not trust, so the real check would refuse everything).
# Relocate SOURCE to SYSTEM; prints its output, then the binary the unit
# would run, and returns its status.
run_relocation() {
  (
    set +e
    TEMPS_BINARY="$1" SYSTEM_BINARY="$2"
    UNIT_PATH="${fixture_root}/no-unit.service"
    MANAGED_MARKER="# Managed by Temps. Do not edit by hand."
    BINARY_EXPLICIT=false DRY_RUN=false
    GUEST_AGENTS=(temps-vm-agent temps-pty-agent)
    fail() { printf 'Error: %s\n' "$*" >&2; exit 1; }
    restorecon() { :; }
    eval "${relocation}"
    root_only() { [[ "$1" != */untrusted/* ]]; }
    relocate_binary || exit
    printf 'runs %s\n' "${TEMPS_BINARY}"
  ) 2>&1
}

# The ownership check itself, against a fake `stat` (uid gid mode by path).
check_root_only() {
  (
    set +e
    eval "$(sed -n '/^root_only() {/,/^}/p' "${installer}")"
    stat() {
      case "${@: -1}" in
        /) echo "0 0 755" ;;
        /usr | /usr/local | /usr/local/bin) echo "0 0 755" ;;
        /usr/local/bin/agent) echo "0 0 755" ;;
        /usr/local/bin/group-root) echo "0 0 775" ;;
        /usr/local/bin/group-staff) echo "0 50 775" ;;
        /usr/local/bin/everyone) echo "0 0 757" ;;
        /usr/local/bin/theirs) echo "1000 1000 755" ;;
        /home | /home/dev) echo "1000 1000 755" ;;
        /home/dev/agent) echo "0 0 755" ;;
        *) return 1 ;;
      esac
    }
    root_only "$1"
  )
}
for path in /usr/local/bin/agent /usr/local/bin/group-root; do
  check_root_only "${path}" || fail_assertion "root_only refused ${path}"
done
for path in /usr/local/bin/group-staff /usr/local/bin/everyone /usr/local/bin/theirs \
  /home/dev/agent /usr/local/bin/missing; do
  if check_root_only "${path}"; then
    fail_assertion "root_only trusted ${path}"
  fi
done

if [[ "$(uname -s)" == Linux ]]; then
  relocation_root="${fixture_root}/relocation"
  source_dir="${relocation_root}/home/.temps/bin"
  system_dir="${relocation_root}/usr/local/bin"
  mkdir -p "${source_dir}" "${system_dir}"
  source_binary="${source_dir}/temps"
  system_binary="${system_dir}/temps"
  printf '#!/bin/sh\necho relocated temps\n' >"${source_binary}"
  chmod 0755 "${source_binary}"
  printf 'guest agent\n' >"${source_dir}/temps-vm-agent"
  printf 'older guest agent\n' >"${system_dir}/temps-vm-agent"
  # Left by an earlier install that linked the other way round.
  ln -s "${source_binary}" "${system_binary}"

  output="$(run_relocation "${source_binary}" "${system_binary}")" ||
    fail_assertion "relocation over a link to the source failed: ${output}"
  [[ -f "${system_binary}" && ! -L "${system_binary}" ]] ||
    fail_assertion "a link to the source was kept instead of a real copy: ${output}"
  [[ "$(readlink "${source_binary}")" == "${system_binary}" ]] ||
    fail_assertion "the source does not link to the copy: ${output}"
  [[ "$("${source_binary}")" == "relocated temps" ]] ||
    fail_assertion "the old path no longer runs Temps: ${output}"
  cmp -s "${source_dir}/temps-vm-agent" "${system_dir}/temps-vm-agent" ||
    fail_assertion "the guest agent was not brought along: ${output}"

  # An identical copy that is not executable is replaced, not kept.
  rm -f "${source_binary}"
  printf '#!/bin/sh\necho relocated temps\n' >"${source_binary}"
  chmod 0755 "${source_binary}"
  cp "${source_binary}" "${system_binary}"
  chmod 0644 "${system_binary}"
  output="$(run_relocation "${source_binary}" "${system_binary}")" ||
    fail_assertion "relocation over a non-executable copy failed: ${output}"
  [[ -n "$(find "${system_binary}" -maxdepth 0 -perm -0111)" ]] ||
    fail_assertion "a non-executable copy was kept: ${output}"

  # A directory where the binary goes is refused, not filled.
  rm -f "${source_binary}"
  printf '#!/bin/sh\necho relocated temps\n' >"${source_binary}"
  chmod 0755 "${source_binary}"
  rm -f "${system_binary}"
  mkdir "${system_binary}"
  # Even where the installed unit runs that path.
  printf '%s\nExecStart="%s" agent\n' "# Managed by Temps. Do not edit by hand." \
    "${system_binary}" >"${fixture_root}/no-unit.service"
  if output="$(run_relocation "${source_binary}" "${system_binary}")"; then
    fail_assertion "relocation into a directory succeeded: ${output}"
  fi
  grep -Fq "it is a directory" <<<"${output}" ||
    fail_assertion "relocation into a directory does not say why: ${output}"
  [[ -f "${source_binary}" && ! -L "${source_binary}" ]] ||
    fail_assertion "a refused relocation changed the source: ${output}"
  # A guest agent that links to a file someone else can change is not
  # copied, and the older copy goes, so sandbox setup fetches the release's.
  mkdir -p "${relocation_root}/untrusted"
  printf 'their agent\n' >"${relocation_root}/untrusted/agent"
  rm -f "${source_dir}/temps-pty-agent"
  ln -s "${relocation_root}/untrusted/agent" "${source_dir}/temps-pty-agent"
  printf 'older guest agent\n' >"${system_dir}/temps-pty-agent"
  rmdir "${system_binary}"
  output="$(run_relocation "${source_binary}" "${system_binary}")" ||
    fail_assertion "relocation with an untrusted guest agent failed: ${output}"
  [[ ! -e "${system_dir}/temps-pty-agent" ]] ||
    fail_assertion "an untrusted guest agent was copied or an older one kept: ${output}"
  grep -Fq "did not copy ${relocation_root}/untrusted/agent" <<<"${output}" ||
    fail_assertion "an untrusted guest agent was skipped silently: ${output}"

  # /usr/local/bin linking to the source's directory: run it in place.
  linked_root="${fixture_root}/linked"
  mkdir -p "${linked_root}/opt/temps/bin"
  printf '#!/bin/sh\necho in place\n' >"${linked_root}/opt/temps/bin/temps"
  chmod 0755 "${linked_root}/opt/temps/bin/temps"
  ln -s "${linked_root}/opt/temps/bin" "${linked_root}/local-bin"
  output="$(run_relocation "${linked_root}/opt/temps/bin/temps" "${linked_root}/local-bin/temps")" ||
    fail_assertion "relocation through a linked target directory failed: ${output}"
  [[ -f "${linked_root}/opt/temps/bin/temps" && ! -L "${linked_root}/opt/temps/bin/temps" ]] ||
    fail_assertion "the source was replaced with a link to itself: ${output}"
  grep -Fqx "runs ${linked_root}/opt/temps/bin/temps" <<<"${output}" ||
    fail_assertion "the unit does not run the source in place: ${output}"
else
  echo "relocation tests need GNU coreutils (Linux); skipped on $(uname -s)"
fi

# The start check, run against canned `systemctl show` output: its functions
# are loaded on their own, with systemctl, journalctl, timeout, sleep and the
# SELinux probes replaced.
unit=""
start_check="$(sed -n -e '/^show_property() {/,/^}/p' -e '/^report_not_running() {/,/^}/p' \
  -e '/^verify_started() {/,/^}/p' "${installer}")"
[[ -n "${start_check}" ]] || fail_assertion "could not load the start check functions"

# Run verify_started against SHOW (a `systemctl show` reply) with SELinux
# ENFORCE ("1", or "" for none) for the unit running BINARY (default: one in
# /root); prints its stderr, returns its status.
run_start_check() {
  (
    set +e
    SHOW="$1" ENFORCE="$2"
    SERVICE_NAME="temps-agent.service"
    SYSTEM_BINARY="/usr/local/bin/temps"
    TEMPS_BINARY="${3:-/root/.temps/bin/temps}"
    DATA_DIR="/srv/worker data"
    STAY_UP_SECONDS=2 SAMPLE_TIMEOUT=3 JOURNAL_TIMEOUT=10
    fail() { printf 'Error: %s\n' "$*" >&2; exit 1; }
    # Run the bounded command itself; the bound is what is under test in
    # the installer, not here.
    timeout() { shift; "$@"; }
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
    sleep() { :; }
    eval "${start_check}"
    verify_started
  ) 2>&1
}

running=$'ActiveState=active\nSubState=running\nNRestarts=0\nExecMainCode=0\nExecMainStatus=0'
active_exited=$'ActiveState=active\nSubState=exited\nNRestarts=0\nExecMainCode=1\nExecMainStatus=0'
exec_loop=$'ActiveState=activating\nSubState=auto-restart\nNRestarts=2\nExecMainCode=1\nExecMainStatus=203'
exited=$'ActiveState=failed\nSubState=failed\nNRestarts=0\nExecMainCode=1\nExecMainStatus=1'

run_start_check "${running}" "" >/dev/null || fail_assertion "a running unit failed the start check"

if output="$(run_start_check "${exec_loop}" 1)"; then
  fail_assertion "a unit looping on 203/EXEC passed the start check"
fi
for expected in "is not running: activating (auto-restart), restarted 2 time(s)" \
  "status=203/EXEC): SELinux is enforcing" "admin_home_t" \
  "sudo install -m 0755 /root/.temps/bin/temps /usr/local/bin/temps" \
  "--data-dir /srv/worker\ data" \
  "Last log lines (journalctl -u temps-agent.service -n 20):" \
  "  systemd[1]: temps-agent.service: Main process exited"; do
  grep -Fq -- "${expected}" <<<"${output}" ||
    fail_assertion "203/EXEC report lacks '${expected}': ${output}"
done

# The binary already at the system path: only its label can be wrong, and
# copying it onto itself would fail.
if output="$(run_start_check "${exec_loop}" 1 /usr/local/bin/temps)"; then
  fail_assertion "a system binary looping on 203/EXEC passed the start check"
fi
grep -Fq "sudo restorecon -v /usr/local/bin/temps && sudo systemctl restart temps-agent.service" \
  <<<"${output}" || fail_assertion "203/EXEC of the system binary does not relabel it: ${output}"
if grep -Fq "sudo install -m 0755" <<<"${output}"; then
  fail_assertion "203/EXEC of the system binary copies it onto itself: ${output}"
fi

if output="$(run_start_check "${exec_loop}" "")"; then
  fail_assertion "a unit looping on 203/EXEC without SELinux passed the start check"
fi
grep -Fq "mounted noexec" <<<"${output}" ||
  fail_assertion "203/EXEC without SELinux does not name the other causes: ${output}"
if grep -Fq "SELinux" <<<"${output}"; then
  fail_assertion "203/EXEC without SELinux blames SELinux: ${output}"
fi

if output="$(run_start_check "${exited}" "")"; then
  fail_assertion "an agent that exited passed the start check"
fi
grep -Fq "log lines below say why" <<<"${output}" ||
  fail_assertion "an agent that exited is not reported with its logs: ${output}"

# RemainAfterExit=yes keeps a unit whose process ended active: not running.
if output="$(run_start_check "${active_exited}" "")"; then
  fail_assertion "an active (exited) unit passed the start check"
fi
grep -Fq "is not running: active (exited)" <<<"${output}" ||
  fail_assertion "an active (exited) unit is not reported as down: ${output}"

if output="$(run_start_check "" "")"; then
  fail_assertion "a reply without the unit state passed the start check"
fi
grep -Fq "returned no state" <<<"${output}" ||
  fail_assertion "a reply without the unit state is not called unreadable: ${output}"

"${installer}" --help >/dev/null || fail_assertion "installer --help exited non-zero"
echo "agent service installer tests passed"
