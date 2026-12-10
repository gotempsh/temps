#!/usr/bin/env python3
# SPDX-FileCopyrightText: 2024-2026 Temps Contributors
# SPDX-License-Identifier: MIT OR Apache-2.0

"""Run the server install guide's scripts, as the guide prints them, against stubs.

The agent copies these blocks verbatim onto a user's server, so the text in
install-server.md is what is tested: the unit step 6 writes, what the port check
before closing the public ports reports, and the order of the ufw rules the user
is given, and how step 3 sets up ClickHouse.
"""

import json
import os
import re
import stat
import subprocess
import tempfile
import unittest
from pathlib import Path

GUIDE = Path(__file__).resolve().parents[1] / "howtos" / "install-server.md"
FENCE = re.compile(r"^```([^\n]*)\n(.*?)^```", re.MULTILINE | re.DOTALL)
UNIT_PATH = "/etc/systemd/system/temps.service"


def section(title: str) -> str:
    text = GUIDE.read_text()
    start = text.index(f"\n## {title}\n")
    end = text.find("\n## ", start + 1)
    return text[start : end if end != -1 else len(text)]


def blocks(text: str, info: str) -> list[str]:
    return [m.group(2) for m in FENCE.finditer(text) if m.group(1).strip() == info]


def write_stub(directory: Path, name: str, body: str) -> None:
    path = directory / name
    path.write_text("#!/bin/sh\n" + body)
    path.chmod(path.stat().st_mode | stat.S_IXUSR | stat.S_IXGRP | stat.S_IXOTH)


class Sandbox:
    """A temporary directory with stub commands first on PATH."""

    def __init__(self) -> None:
        self._directory = tempfile.TemporaryDirectory()
        self.root = Path(self._directory.name)
        self.bin = self.root / "bin"
        self.bin.mkdir()

    def close(self) -> None:
        self._directory.cleanup()

    def file(self, name: str, content: str) -> Path:
        path = self.root / name
        path.write_text(content)
        return path

    def run(self, script: str, **env: str) -> subprocess.CompletedProcess:
        environment = {"PATH": f"{self.bin}{os.pathsep}{os.environ.get('PATH', '')}"}
        environment.update(env)
        return subprocess.run(
            ["bash", "-c", script],
            env=environment,
            capture_output=True,
            text=True,
            timeout=60,
        )


class DockerAddressPoolTests(unittest.TestCase):
    """Step 2: the address pool written before Docker is installed."""

    def setUp(self) -> None:
        self.sandbox = Sandbox()
        self.addCleanup(self.sandbox.close)
        (body,) = [
            block
            for block in blocks(section("2. Docker and Compose"), "sh")
            if "default-address-pools" in block
        ]
        self.directory = self.sandbox.root / "etc-docker"
        self.config = self.directory / "daemon.json"
        self.script = body.replace("/etc/docker", str(self.directory))

    def test_a_host_without_daemon_json_gets_the_pool(self):
        result = self.sandbox.run(self.script)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn("pools=set", result.stdout)
        self.assertEqual(
            json.loads(self.config.read_text()),
            {"default-address-pools": [{"base": "10.204.0.0/14", "size": 24}]},
        )

    def test_an_existing_daemon_json_is_never_replaced(self):
        self.directory.mkdir()
        original = '{"log-driver": "journald"}\n'
        self.config.write_text(original)
        result = self.sandbox.run(self.script)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn("pools=later", result.stdout)
        self.assertEqual(self.config.read_text(), original)


class ServiceUnitTests(unittest.TestCase):
    """Step 6: where the proxy listens and what the unit waits for."""

    def setUp(self) -> None:
        self.sandbox = Sandbox()
        self.addCleanup(self.sandbox.close)
        body = blocks(section("6. Service"), "sh")[0]
        self.assertIn(UNIT_PATH, body)
        # Up to the end of the heredoc: what follows starts the service.
        end = body.index("\nUNIT\n") + len("\nUNIT\n")
        self.unit = self.sandbox.root / "temps.service"
        self.script = body[:end].replace(UNIT_PATH, str(self.unit))
        # `systemctl cat tailscaled` succeeds only when TAILSCALED=1.
        write_stub(
            self.sandbox.bin,
            "systemctl",
            '[ "$1 $2" = "cat tailscaled" ] && [ "${TAILSCALED:-0}" = 1 ] && exit 0\nexit 1\n',
        )

    def write_unit(self, **env: str) -> str:
        result = self.sandbox.run(self.script, **env)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        return self.unit.read_text()

    def test_without_listen_the_proxy_listens_on_every_address(self):
        unit = self.write_unit()
        self.assertIn("--address=0.0.0.0:80 --tls-address=0.0.0.0:443", unit)
        self.assertIn("--console-address=127.0.0.1:8081", unit)
        self.assertIn("After=network.target docker.service\n", unit)
        self.assertIn("Wants=docker.service\n", unit)

    def test_a_tailnet_address_binds_the_proxy_there_and_waits_for_tailscaled(self):
        unit = self.write_unit(listen="100.101.102.103", TAILSCALED="1")
        self.assertIn("--address=100.101.102.103:80 --tls-address=100.101.102.103:443", unit)
        self.assertNotIn("0.0.0.0", unit)
        self.assertIn("After=network.target docker.service tailscaled.service\n", unit)
        self.assertIn("Wants=docker.service tailscaled.service\n", unit)
        self.assertIn("--console-address=127.0.0.1:8081", unit)

    def test_another_private_network_does_not_wait_for_tailscaled(self):
        unit = self.write_unit(listen="10.0.0.5")
        self.assertIn("--address=10.0.0.5:80 --tls-address=10.0.0.5:443", unit)
        self.assertNotIn("tailscaled", unit)

    def test_a_listen_value_that_is_not_an_address_is_refused(self):
        for value in ("10.0.0.5;touch injected", "eth0", "10.0.0.5 "):
            with self.subTest(value=value):
                result = self.sandbox.run(self.script, listen=value)
                self.assertNotEqual(result.returncode, 0)
                self.assertIn("service=failed", result.stdout)
                self.assertFalse(self.unit.exists(), "nothing may be written")
                self.assertFalse((self.sandbox.root / "injected").exists())


SS_SHARED_INTERFACE = """\
tcp LISTEN 0 4096 0.0.0.0:22 0.0.0.0:* users:(("sshd",pid=1,fd=3))
tcp LISTEN 0 4096 [::]:22 [::]:* users:(("sshd",pid=1,fd=4))
tcp LISTEN 0 4096 10.0.0.5:80 0.0.0.0:* users:(("temps",pid=3,fd=10))
tcp LISTEN 0 4096 10.0.0.5:443 0.0.0.0:* users:(("temps",pid=3,fd=11))
tcp LISTEN 0 4096 10.0.0.50:8080 0.0.0.0:* users:(("other",pid=9,fd=5))
tcp LISTEN 0 4096 127.0.0.1:8081 0.0.0.0:* users:(("temps",pid=3,fd=9))
udp UNCONN 0 0 127.0.0.53%lo:53 0.0.0.0:* users:(("systemd-resolve",pid=2,fd=13))
udp UNCONN 0 0 0.0.0.0:51820 0.0.0.0:*
udp UNCONN 0 0 [::1]:323 [::]:* users:(("chronyd",pid=7,fd=6))
"""

SS_TAILNET = """\
tcp LISTEN 0 4096 0.0.0.0:22 0.0.0.0:* users:(("sshd",pid=1,fd=3))
tcp LISTEN 0 4096 100.101.102.103:80 0.0.0.0:* users:(("temps",pid=3,fd=10))
tcp LISTEN 0 4096 [fd7a:115c:a1e0::1]:443 [::]:* users:(("tailscaled",pid=4,fd=8))
udp UNCONN 0 0 0.0.0.0:41641 0.0.0.0:* users:(("tailscaled",pid=4,fd=5))
"""


class ClosePublicPortsCheckTests(unittest.TestCase):
    """What the check before closing the public ports reports."""

    def setUp(self) -> None:
        self.sandbox = Sandbox()
        self.addCleanup(self.sandbox.close)
        script = blocks(section("Close the public ports"), "sh")[0]
        self.assertIn('/dev/tcp/$private/', script)
        # The proxy probe dials the private address; point it at loopback
        # (through a variable) so an unroutable test address cannot hang. Only
        # the output format is asserted for it.
        self.script = script.replace('/dev/tcp/$private/', '/dev/tcp/$probe_host/')
        write_stub(self.sandbox.bin, "ss", 'cat "$SS_OUTPUT"\n')
        write_stub(
            self.sandbox.bin,
            "ip",
            'case "$*" in\n'
            '  *"addr show"*) cat "$IP_ADDR" ;;\n'
            '  *"route show"*) cat "$IP_ROUTE" ;;\n'
            "esac\n",
        )
        write_stub(
            self.sandbox.bin,
            "ufw",
            '[ -n "$UFW_STATUS" ] || exit 127\necho "Status: $UFW_STATUS"\n',
        )
        write_stub(self.sandbox.bin, "docker", 'cat "$DOCKER_PS"\n')

    def check(
        self,
        private: str,
        ss: str,
        addr: str,
        route: str,
        ufw: str = "inactive",
        docker: str = "",
    ):
        result = self.sandbox.run(
            self.script,
            private=private,
            probe_host="127.0.0.1",
            SS_OUTPUT=str(self.sandbox.file("ss.txt", ss)),
            IP_ADDR=str(self.sandbox.file("addr.txt", addr)),
            IP_ROUTE=str(self.sandbox.file("route.txt", route)),
            UFW_STATUS=ufw,
            DOCKER_PS=str(self.sandbox.file("docker.txt", docker)),
        )
        values: dict[str, list[str]] = {}
        for line in result.stdout.splitlines():
            key, _, value = line.partition("=")
            values.setdefault(key, []).append(value)
        return result, values

    def test_a_private_address_on_the_public_interface(self):
        result, values = self.check(
            "10.0.0.5",
            SS_SHARED_INTERFACE,
            "2: eth0    inet 10.0.0.5/24 brd 10.0.0.255 scope global eth0\n",
            "10.0.1.0/24 proto kernel scope link src 10.0.1.9\n"
            "10.0.0.0/24 proto kernel scope link src 10.0.0.5 \n",
        )
        self.assertEqual(result.returncode, 0, result.stderr)
        listening = values["listening"]
        # Loopback and the private address are dropped; a longer address that
        # starts the same and every public listener are kept.
        self.assertEqual(
            listening,
            [
                'tcp 0.0.0.0:22 users:(("sshd",pid=1,fd=3))',
                'tcp [::]:22 users:(("sshd",pid=1,fd=4))',
                'tcp 10.0.0.50:8080 users:(("other",pid=9,fd=5))',
                "udp 0.0.0.0:51820 ",
            ],
        )
        self.assertEqual(values["private_range"], ["10.0.0.0/24"])
        self.assertEqual(values["ufw"], ["inactive"])
        for port in ("80", "443"):
            self.assertRegex(values[f"proxy_{port}"][0], r"^(ready|failed)$")

    def test_containers_published_on_a_public_address_are_listed(self):
        # Docker routes these before ufw, so they must be named to the user.
        result, values = self.check(
            "10.0.0.5",
            SS_SHARED_INTERFACE,
            "2: eth0    inet 10.0.0.5/24 brd 10.0.0.255 scope global eth0\n",
            "10.0.0.0/24 proto kernel scope link src 10.0.0.5\n",
            docker="temps-timescaledb|127.0.0.1:5432->5432/tcp\n"
            "web|0.0.0.0:8080->80/tcp, [::]:8080->80/tcp\n"
            "cache|10.0.0.5:6379->6379/tcp, [::1]:6380->6379/tcp\n"
            "worker|\n",
        )
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(
            values["published"],
            ["web 0.0.0.0:8080->80/tcp", "web [::]:8080->80/tcp"],
        )

    def test_tailscale_admits_the_whole_tailnet_range(self):
        result, values = self.check(
            "100.101.102.103",
            SS_TAILNET,
            "4: tailscale0    inet 100.101.102.103/32 scope global tailscale0\n",
            "",
            ufw="active",
        )
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(
            values["listening"],
            [
                'tcp 0.0.0.0:22 users:(("sshd",pid=1,fd=3))',
                'udp 0.0.0.0:41641 users:(("tailscaled",pid=4,fd=5))',
            ],
        )
        self.assertEqual(values["private_range"], ["100.64.0.0/10"])
        self.assertEqual(values["ufw"], ["active"])

    def test_an_unknown_range_and_a_missing_ufw_are_reported(self):
        result, values = self.check(
            "10.0.0.5",
            SS_SHARED_INTERFACE,
            "2: eth0    inet 10.0.0.5/24 brd 10.0.0.255 scope global eth0\n",
            "10.0.1.0/24 proto kernel scope link src 10.0.1.9\n",
            ufw="",
        )
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(values["private_range"], ["unknown"])
        self.assertEqual(values["ufw"], [""])

    def test_a_private_value_that_is_not_an_address_is_refused(self):
        result, values = self.check("10.0.0.5;id", SS_SHARED_INTERFACE, "", "")
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("failed", values["private"][0])
        self.assertNotIn("listening", values)


class ClosePublicPortsUfwTests(unittest.TestCase):
    """The ufw rules the user runs: the private range must win over the deny."""

    def setUp(self) -> None:
        person = blocks(section("Close the public ports"), "bash person-runs")
        self.assertEqual(len(person), 1)
        self.commands: dict[str, list[str]] = {}
        self.lines: list[str] = []
        state = None
        for line in person[0].splitlines():
            if line.startswith("# ufw="):
                state = line.removeprefix("# ufw=")
            elif line.strip():
                self.lines.append(line)
                inner = re.search(r"sudo sh -c '([^']*)'", line)
                self.assertIsNotNone(inner, line)
                self.commands[state] = [part.strip() for part in inner.group(1).split("&&")]
        self.assertEqual(set(self.commands), {"inactive", "active"})

    def test_the_user_connects_through_the_destination_in_use(self):
        # <destination> keeps an alias, and its keys, when the alias already
        # points at the private address; a bare user@address would drop them.
        for line in self.lines:
            self.assertRegex(line, r"^ssh -t -p <port> -i <key file> <destination> ", line)

    def test_no_rule_is_tied_to_one_interface(self):
        # The public address can arrive on any interface (several NICs, cloud
        # NAT), and may share one with the private network.
        for rules in self.commands.values():
            for rule in rules:
                self.assertNotRegex(rule, r"\bon\b", rule)

    def test_inactive_ufw_puts_both_rules_before_the_ones_it_keeps(self):
        # An inactive ufw keeps its rules, and an older "allow 22" among them
        # would otherwise match public SSH before the deny.
        self.assertEqual(
            self.commands["inactive"],
            [
                "ufw default allow incoming",
                "ufw prepend deny in to any port <port> proto tcp",
                "ufw prepend allow in from <private range>",
                "ufw enable",
            ],
        )

    def test_active_ufw_ends_with_the_private_range_first(self):
        rules = self.commands["active"]
        # Each prepend goes to the top, so the one run last is matched first.
        self.assertEqual(
            rules,
            [
                "ufw prepend deny in to any port <port> proto tcp",
                "ufw prepend allow in from <private range>",
            ],
        )


ENV_PATH = "/etc/temps/temps.env"

# A stand-in for docker that keeps the one container it knows in files:
# `state/container` (its id), `state/password` and `state/port`. `docker run`
# records its arguments and the CLICKHOUSE_PASSWORD it was given in its
# environment.
FAKE_DOCKER = r"""
state="$STATE"
case "$1" in
  ps) [ -f "$state/container" ] && cat "$state/container"; exit 0 ;;
  start) echo "$*" >> "$state/calls"; exit 0 ;;
  volume) [ -f "$state/volume" ]; exit ;;
  inspect)
    case "$3" in
      *Config.Env*) printf 'PATH=/usr/bin\nCLICKHOUSE_USER=temps\nCLICKHOUSE_PASSWORD=%s\n' "$(cat "$state/password")" ;;
      *PortBindings*) cat "$state/port" ;;
    esac
    exit 0 ;;
  run)
    echo "$*" >> "$state/run"
    printf '%s' "${CLICKHOUSE_PASSWORD:-}" > "$state/password"
    for arg in "$@"; do
      case "$arg" in 127.0.0.1:*:8123) echo "$arg" | cut -d: -f2 > "$state/port" ;; esac
    done
    echo c0ffee > "$state/container"; touch "$state/volume"; exit 0 ;;
esac
exit 1
"""

# A stand-in for curl that answers ClickHouse's HTTP port the container
# publishes: `1` for the user and password it was started with, read from the
# headers on stdin, and nothing (exit 22) while READY=0 or for anything else.
# It records its arguments in `state/curl`.
FAKE_CURL = r"""
state="$STATE"
echo "$*" >> "$state/curl"
headers=$(cat)
[ "${READY:-1}" = 1 ] || exit 22
url="http://127.0.0.1:$(cat "$state/port")/?database=temps&query=SELECT%201"
for arg in "$@"; do last=$arg; done
[ "$last" = "$url" ] || exit 22
printf '%s\n' "$headers" | grep -qx 'X-ClickHouse-User: temps' || exit 22
printf '%s\n' "$headers" | grep -qx "X-ClickHouse-Key: $(cat "$state/password")" || exit 22
echo 1
"""


class ClickHouseTests(unittest.TestCase):
    """Step 3: the ClickHouse container every install gets."""

    def setUp(self) -> None:
        self.sandbox = Sandbox()
        self.addCleanup(self.sandbox.close)
        (body,) = [
            block
            for block in blocks(section("3. Database"), "sh")
            if "temps-clickhouse" in block
        ]
        self.state = self.sandbox.root / "state"
        self.state.mkdir()
        self.env = self.sandbox.file("temps.env", 'TEMPS_DATABASE_URL="postgresql://x"\n')
        self.script = body.replace(ENV_PATH, str(self.env))
        write_stub(self.sandbox.bin, "docker", FAKE_DOCKER)
        write_stub(self.sandbox.bin, "curl", FAKE_CURL)
        # `ss` lists a listener on every port named in BUSY.
        write_stub(
            self.sandbox.bin,
            "ss",
            'port=${2#sport = :}\nfor busy in ${BUSY:-}; do [ "$busy" = "$port" ] && echo "LISTEN 0 4096 0.0.0.0:$port"; done\nexit 0\n',
        )
        write_stub(self.sandbox.bin, "openssl", "echo 0123abcd\n")
        write_stub(self.sandbox.bin, "sleep", "exit 0\n")

    def run_step(self, **env: str) -> subprocess.CompletedProcess:
        return self.sandbox.run(self.script, STATE=str(self.state), **env)

    def settings(self) -> dict[str, str]:
        lines = self.env.read_text().splitlines()
        pairs = (line.split("=", 1) for line in lines if line.startswith("TEMPS_CLICKHOUSE_"))
        return {key: value.strip('"') for key, value in pairs}

    def test_a_fresh_server_gets_a_loopback_container_and_its_settings(self):
        result = self.run_step()
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn("clickhouse=ready", result.stdout)
        run = (self.state / "run").read_text()
        self.assertIn("-p 127.0.0.1:8123:8123", run)
        self.assertIn("-v temps-clickhouse-data:/var/lib/clickhouse", run)
        self.assertIn("clickhouse/clickhouse-server:26.8.36.3-alpine", run)
        # The password reaches docker through its environment, never its arguments.
        self.assertEqual((self.state / "password").read_text(), "0123abcd")
        self.assertNotIn("0123abcd", run)
        self.assertEqual(
            self.settings(),
            {
                "TEMPS_CLICKHOUSE_URL": "http://127.0.0.1:8123",
                "TEMPS_CLICKHOUSE_DATABASE": "temps",
                "TEMPS_CLICKHOUSE_USER": "temps",
                "TEMPS_CLICKHOUSE_PASSWORD": "0123abcd",
            },
        )
        # The database URL written before it is kept.
        self.assertTrue(self.env.read_text().startswith('TEMPS_DATABASE_URL="postgresql://x"\n'))
        # Readiness is asked of the published port with the password on
        # stdin, never on curl's command line.
        self.assertNotIn("0123abcd", (self.state / "curl").read_text())

    def test_a_taken_port_moves_to_the_next_free_one(self):
        result = self.run_step(BUSY="8123 8124")
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn("-p 127.0.0.1:8125:8123", (self.state / "run").read_text())
        self.assertEqual(self.settings()["TEMPS_CLICKHOUSE_URL"], "http://127.0.0.1:8125")

    def test_an_earlier_container_is_reused_with_its_own_password_and_port(self):
        (self.state / "container").write_text("c0ffee\n")
        (self.state / "password").write_text("from-the-container")
        (self.state / "port").write_text("8130\n")
        result = self.run_step()
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertFalse((self.state / "run").exists())
        self.assertIn("start temps-clickhouse", (self.state / "calls").read_text())
        self.assertEqual(self.settings()["TEMPS_CLICKHOUSE_PASSWORD"], "from-the-container")
        self.assertEqual(self.settings()["TEMPS_CLICKHOUSE_URL"], "http://127.0.0.1:8130")
        self.assertIn("clickhouse=ready", result.stdout)

    def test_settings_already_written_are_not_written_twice(self):
        self.assertEqual(self.run_step().returncode, 0)
        written = self.env.read_text()
        result = self.run_step()
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertEqual(self.env.read_text(), written)

    def test_a_volume_without_its_container_stops_the_install(self):
        (self.state / "volume").touch()
        before = self.env.read_text()
        result = self.run_step()
        self.assertEqual(result.returncode, 1)
        self.assertIn("clickhouse=failed", result.stdout)
        self.assertFalse((self.state / "run").exists())
        self.assertEqual(self.env.read_text(), before)

    def test_a_container_that_never_answers_fails(self):
        result = self.run_step(READY="0")
        self.assertEqual(result.returncode, 1)
        self.assertIn("clickhouse=failed not ready after two minutes", result.stdout)


class ClickHouseServiceCheckTests(unittest.TestCase):
    """Step 6: whether the service uses the ClickHouse step 3 set up."""

    def setUp(self) -> None:
        self.sandbox = Sandbox()
        self.addCleanup(self.sandbox.close)
        body = blocks(section("6. Service"), "sh")[0]
        start = body.index("journal() {")
        check = body.index("if grep -q '^TEMPS_CLICKHOUSE_URL='", start)
        end = body.index("\nfi\n", check) + len("\nfi\n")
        self.env = self.sandbox.root / "temps.env"
        self.script = body[start:end].replace(ENV_PATH, str(self.env))
        write_stub(
            self.sandbox.bin,
            "systemctl",
            '[ "$*" = "show -p InvocationID --value temps" ] && echo 5eed; exit 0\n',
        )
        # Only this run of the service is searched, from its start: LOG for
        # this invocation's id, OLD for anything else (an earlier run).
        write_stub(
            self.sandbox.bin,
            "journalctl",
            'case " $* " in *" -n "*) echo "journalctl: limited" >&2; exit 2 ;; esac\n'
            'case " $* " in *" _SYSTEMD_INVOCATION_ID=5eed "*) printf "%s\\n" "$LOG" ;; *) printf "%s\\n" "${OLD:-}" ;; esac\n',
        )

    def check(self, env_text: str, log: str, old: str = "") -> str:
        self.env.write_text(env_text)
        result = self.sandbox.run(self.script, LOG=log, OLD=old)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        return result.stdout

    def test_the_backend_log_line_means_on(self):
        out = self.check(
            'TEMPS_CLICKHOUSE_URL="http://127.0.0.1:8123"\n',
            "Proxy/request logs: ClickHouse backend enabled (TEMPS_CLICKHOUSE_* configured)",
        )
        self.assertEqual(out, "clickhouse=on\n")

    def test_configured_but_not_in_use_is_off(self):
        out = self.check(
            'TEMPS_CLICKHOUSE_URL="http://127.0.0.1:8123"\n',
            "Proxy/request logs: TimescaleDB backend (default)",
        )
        self.assertEqual(out, "clickhouse=off\n")

    def test_an_earlier_run_of_the_service_does_not_count(self):
        out = self.check(
            'TEMPS_CLICKHOUSE_URL="http://127.0.0.1:8123"\n',
            "Proxy/request logs: TimescaleDB backend (default)",
            old="Proxy/request logs: ClickHouse backend enabled (TEMPS_CLICKHOUSE_* configured)",
        )
        self.assertEqual(out, "clickhouse=off\n")

    def test_without_clickhouse_nothing_is_said(self):
        self.assertEqual(self.check('TEMPS_DATABASE_URL="x"\n', ""), "")


if __name__ == "__main__":
    unittest.main()
