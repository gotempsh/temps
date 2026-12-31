#!/usr/bin/env python3
# SPDX-FileCopyrightText: 2024-2026 Temps Contributors
# SPDX-License-Identifier: MIT OR Apache-2.0

"""Tests for scripts/outbound_addresses.py."""

from __future__ import annotations

import sys
import tempfile
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))

import outbound_addresses as check  # noqa: E402


def names(source: str) -> set[str]:
    return {host for _, content in check.literals(source) for host in check.hosts_in(content)}


def entry(**changes) -> dict:
    return {
        "id": "lookup",
        "trigger": "automatic",
        "hosts": ["api.vendor.io"],
        "stopped_by_private_server": True,
        "crates": ["temps-a"],
        **changes,
    }


class Hosts(unittest.TestCase):
    def test_urls_in_strings_count_and_comments_do_not(self):
        source = '''
            // see https://docs.vendor.io/a
            /* https://old.vendor.io */
            const A: &str = "https://api.vendor.io/v1";
            const B: &str = r#"curl "https://get.vendor.io" | sh"#;
            const C: char = '"'; // https://quoted.vendor.io
            let d = format!("wss://{}@live.vendor.io:8443/x", token);
        '''
        self.assertEqual(names(source), {"api.vendor.io", "get.vendor.io", "live.vendor.io"})

    def test_images_are_found_without_a_scheme(self):
        self.assertEqual(names('"ghcr.io/org/app:1"'), {"ghcr.io"})
        self.assertEqual(names('"public.ecr.aws/org/app"'), {"public.ecr.aws"})
        self.assertEqual(names('"docker.io"'), set())

    def test_an_image_name_is_not_a_url_of_its_registry(self):
        self.assertEqual(check.url_hosts("ghcr.io/org/app:1"), set())
        self.assertEqual(check.url_hosts("https://ghcr.io/v2/"), {"ghcr.io"})

    def test_hosts_that_are_not_on_the_internet_are_ignored(self):
        source = '"https://app.example.com" "http://db.temps.local:80" "http://10.0.0.1/" "https://{host}/x"'
        self.assertEqual(names(source), set())


class Scan(unittest.TestCase):
    def test_test_code_is_left_out_and_permits_are_collected(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            crate = root / "crates" / "temps-a"
            (crate / "src").mkdir(parents=True)
            (crate / "tests").mkdir()
            (crate / "Cargo.toml").write_text('[package]\nname = "temps-a"\n')
            (crate / "src" / "lib.rs").write_text(
                'const A: &str = "https://api.vendor.io";\n'
                "fn go() { let _ = temps_core::outbound::permit(\n"
                "    temps_core::outbound::OutboundCall::Lookup); }\n"
                "// permit(OutboundCall::Commented)\n"
                'const IMAGE: &str = "ghcr.io/org/app:1";\n'
                'const LOG: &str = "permit(OutboundCall::Quoted)";\n'
                "#[cfg(test)]\nmod tests {\n"
                '    const B: &str = "https://fixture.vendor.io";\n'
                "    fn t() { let _ = permit(OutboundCall::OnlyTested); }\n}\n"
            )
            (crate / "tests" / "it.rs").write_text('const C: &str = "https://it.vendor.io";\n')
            found, contacted, permitted = check.scan(root)
        self.assertEqual(set(found), {"api.vendor.io", "ghcr.io"})
        self.assertEqual(contacted, {"api.vendor.io": {"temps-a"}})
        self.assertEqual(found["api.vendor.io"]["temps-a"], ["crates/temps-a/src/lib.rs:1"])
        self.assertEqual(permitted, {"Lookup"})


class Problems(unittest.TestCase):
    FOUND = {"api.vendor.io": {"temps-a": ["crates/temps-a/src/lib.rs:1"]}}
    CALLS = {"Lookup": "lookup"}

    def run_check(self, destinations=None, references=None, found=None, contacted=None, calls=None, permitted=None):
        found = self.FOUND if found is None else found
        return check.problems(
            {
                "destinations": [entry()] if destinations is None else destinations,
                "references": references or {},
            },
            found,
            {host: set(crates) for host, crates in found.items()} if contacted is None else contacted,
            self.CALLS if calls is None else calls,
            {"Lookup"} if permitted is None else permitted,
        )

    def test_a_consistent_list_passes(self):
        self.assertEqual(self.run_check(), [])

    def test_an_undeclared_host_fails_and_says_where_it_is(self):
        found = {**self.FOUND, "new.vendor.io": {"temps-b": ["crates/temps-b/src/x.rs:7"]}}
        self.assertEqual(
            self.run_check(found=found),
            ["crates/temps-b/src/x.rs:7: new.vendor.io is not declared"],
        )

    def test_a_known_host_contacted_from_another_crate_fails(self):
        found = {"api.vendor.io": {**self.FOUND["api.vendor.io"], "temps-b": ["crates/temps-b/src/x.rs:7"]}}
        (message,) = self.run_check(found=found)
        self.assertIn("declared for other crates only", message)

    def test_any_crate_may_name_an_image_from_a_declared_registry(self):
        registry = [entry(), entry(id="images", trigger="configured", hosts=["ghcr.io"], stopped_by_private_server=False)]
        found = {
            **self.FOUND,
            "ghcr.io": {"temps-a": ["crates/temps-a/src/lib.rs:3"], "temps-b": ["crates/temps-b/src/x.rs:7"]},
        }
        contacted = {"api.vendor.io": {"temps-a"}}
        self.assertEqual(self.run_check(registry, found=found, contacted=contacted), [])
        # The registry itself still has to be declared.
        (message,) = self.run_check(
            found={**self.FOUND, "quay.io": {"temps-b": ["crates/temps-b/src/x.rs:7"]}}, contacted=contacted
        )
        self.assertIn("quay.io is not declared", message)
        # A URL of it is a call by that crate.
        (message,) = self.run_check(registry, found=found, contacted={**contacted, "ghcr.io": {"temps-b"}})
        self.assertIn("declared for other crates only", message)

    def test_a_reference_host_may_appear_anywhere(self):
        found = {**self.FOUND, "docs.vendor.io": {"temps-b": ["crates/temps-b/src/x.rs:7"]}}
        self.assertEqual(self.run_check(found=found, references={"docs.vendor.io": "A link"}), [])

    def test_leftovers_fail(self):
        messages = self.run_check(
            destinations=[entry(crates=["temps-a", "temps-gone"])],
            references={"gone.vendor.io": "A link"},
        )
        self.assertEqual(len(messages), 2, messages)

    def test_a_call_nobody_guards_fails(self):
        (message,) = self.run_check(permitted=set())
        self.assertIn("nothing calls permit(OutboundCall::Lookup)", message)

    def test_an_automatic_call_the_setting_does_not_stop_fails(self):
        (message,) = self.run_check(
            destinations=[entry(stopped_by_private_server=False)], calls={}, permitted=set()
        )
        self.assertIn("must stop it", message)

    def test_a_claim_without_a_call_fails(self):
        (message,) = self.run_check(calls={}, permitted=set())
        self.assertIn("nothing stops it", message)

    def test_call_names_are_read_from_the_source(self):
        root = Path(__file__).resolve().parent.parent
        calls = check.declared_calls((root / check.CALLS).read_text(encoding="utf-8"))
        self.assertEqual(calls["UpdateCheck"], "update_check")


if __name__ == "__main__":
    unittest.main()
