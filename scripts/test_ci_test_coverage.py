#!/usr/bin/env python3
# SPDX-FileCopyrightText: 2024-2026 Temps Contributors
# SPDX-License-Identifier: MIT OR Apache-2.0

"""Regression tests for ci_test_coverage.py."""

from __future__ import annotations

import re
import sys
import tempfile
import textwrap
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))

import ci_test_coverage as coverage  # noqa: E402

LIB = coverage.TestBinary("temps-a", "temps_a", "lib")
IT = coverage.TestBinary("temps-a", "it_one", "test")


def workflow(*groups: str) -> str:
    body = "\n".join(textwrap.indent(textwrap.dedent(group), " " * 10) for group in groups)
    return f"jobs:\n  unit:\n    strategy:\n      matrix:\n        include:\n{body}\n    steps:\n      - run: echo\n"


class Workspace:
    """A workspace on disk, with the metadata `cargo metadata` would report."""

    def __init__(self, root: Path) -> None:
        self.root = root
        self.packages: list[dict] = []
        (root / ".github/workflows").mkdir(parents=True)
        (root / "scripts").mkdir()
        self.write_allowlist("")

    def write_workflow(self, text: str, name: str = "rust-tests.yml") -> None:
        (self.root / ".github/workflows" / name).write_text(text, encoding="utf-8")

    def write_allowlist(self, text: str) -> None:
        (self.root / coverage.ALLOWLIST).write_text(textwrap.dedent(text), encoding="utf-8")

    def add_package(self, name: str, targets: list[tuple[str, str, str]]) -> None:
        """Each target is (kind, target name, Rust source)."""
        crate = self.root / "crates" / name
        entries = []
        for kind, target, source in targets:
            relative = {"lib": "src/lib.rs", "bin": "src/main.rs"}.get(kind, f"{kind}s/{target}.rs")
            path = crate / relative
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_text(textwrap.dedent(source), encoding="utf-8")
            entries.append({"kind": [kind], "name": target, "src_path": str(path), "test": kind != "example"})
        self.packages.append({"id": name, "name": name, "targets": entries})

    def check(self) -> list[str]:
        metadata = {"packages": self.packages, "workspace_members": [package["id"] for package in self.packages]}
        return coverage.check(self.root, metadata)


TEST_SOURCE = "#[test]\nfn works() {}\n"


class FiltersetTests(unittest.TestCase):
    def test_package_kind_and_binary_predicates(self) -> None:
        selection = coverage.Filterset("(package(temps-a) or package(temps-b)) and kind(=lib)")
        self.assertIs(selection.evaluate(LIB), True)
        self.assertIs(selection.evaluate(IT), False)
        self.assertIs(coverage.Filterset("binary(it_one)").evaluate(IT), True)
        self.assertIs(coverage.Filterset("binary_id(=temps-a::it_one)").evaluate(IT), True)

    def test_a_test_predicate_may_match_until_a_name_is_known(self) -> None:
        selection = coverage.Filterset("package(temps-a) and not test(/_real_api$/)")
        self.assertIsNone(selection.evaluate(LIB))
        self.assertIs(selection.evaluate(LIB, "calls_real_api"), False)
        self.assertIs(selection.evaluate(LIB, "calls_mock"), True)

    def test_an_unknown_test_cannot_rescue_the_wrong_package(self) -> None:
        self.assertIs(coverage.Filterset("package(other) and test(x)").evaluate(LIB), False)
        self.assertIs(coverage.Filterset("package(temps-a) or test(x)").evaluate(LIB), True)

    def test_matcher_prefixes_and_defaults(self) -> None:
        self.assertIs(coverage.Filterset("package(temps-*)").evaluate(LIB), True)
        self.assertIs(coverage.Filterset("package(=temps-)").evaluate(LIB), False)
        self.assertIs(coverage.Filterset("package(~mps-a)").evaluate(LIB), True)
        self.assertIs(coverage.Filterset("test(bc)").evaluate(LIB, "abcd"), True)
        self.assertIs(coverage.Filterset("test(=bc)").evaluate(LIB, "abcd"), False)

    def test_operator_spellings_and_precedence(self) -> None:
        self.assertIs(coverage.Filterset("package(temps-a) & !kind(=test)").evaluate(LIB), True)
        self.assertIs(coverage.Filterset("package(temps-a) - kind(=lib)").evaluate(LIB), False)
        self.assertIs(coverage.Filterset("none() and none() or all()").evaluate(LIB), True)

    def test_a_malformed_filterset_is_an_error_not_an_empty_selection(self) -> None:
        for text in ("package(x", "package(x) and", "(package(x)", "frobnicate(x)"):
            with self.assertRaises(coverage.CoverageError, msg=text):
                coverage.Filterset(text).evaluate(LIB)


class BinaryLevelTests(unittest.TestCase):
    """The filterset an archive is packed with must not lose a binary."""

    def test_a_narrowing_test_predicate_keeps_the_binary(self) -> None:
        level = coverage.Filterset("package(temps-a) and test(/^query::/)").binary_level()
        self.assertEqual(level, "(package(temps-a) and all())")
        self.assertIs(coverage.Filterset(level).evaluate(LIB), True)

    def test_an_excluding_test_predicate_removes_nothing(self) -> None:
        for text in (
            "package(temps-a) and not test(slow)",
            "package(temps-a) - test(slow)",
            "package(temps-a) and not (kind(=lib) and test(slow))",
            "not (not package(temps-a) or test(slow))",
        ):
            level = coverage.Filterset(text).binary_level()
            self.assertNotIn("test(", level)
            self.assertIs(coverage.Filterset(level).evaluate(LIB), True, level)

    def test_a_binary_exclusion_still_excludes(self) -> None:
        level = coverage.Filterset("package(temps-a) and not binary(it_one) and not test(slow)").binary_level()
        self.assertIs(coverage.Filterset(level).evaluate(IT), False)
        self.assertIs(coverage.Filterset(level).evaluate(LIB), True)

    def test_a_chain_of_one_operator_is_written_flat(self) -> None:
        level = coverage.Filterset("package(a) or package(b) or package(c) or package(d)").binary_level()
        self.assertEqual(level, "(package(a) or package(b) or package(c) or package(d))")

    def test_every_group_archive_holds_what_the_group_can_select(self) -> None:
        """Against the real workflow: no reader can select a binary its archive lacks."""
        text = (coverage.REPO_ROOT / coverage.RUST_TESTS_WORKFLOW).read_text(encoding="utf-8")
        groups = coverage._matrix_entries(text)
        self.assertGreater(len(groups), 5)
        kinds = {"lib": "{crate}", "test": "it_one", "bin": "{package}", "example": "demo", "bench": "speed"}
        for group in groups:
            reader = coverage.Filterset(group["filter"])
            archive = coverage.Filterset(coverage.archive_filterset(coverage.REPO_ROOT, group.get("archive", "default")))
            names = {name.lstrip("=#~").rstrip("*") for name in reader.named("package")} | {"temps-unlisted"}
            binaries = [
                coverage.TestBinary(package, target.format(crate=package.replace("-", "_"), package=package), kind)
                for package in names
                for kind, target in kinds.items()
            ]
            binaries += [
                coverage.TestBinary(package, binary.lstrip("=#~"), "test")
                for package in names
                for binary in reader.named("binary")
            ]
            for binary in binaries:
                if reader.evaluate(binary) is not False:
                    self.assertIs(archive.evaluate(binary), True, f"{group['group']} can select {binary.binary_id}")


class ArchiveFiltersetTests(unittest.TestCase):
    def setUp(self) -> None:
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.workspace = Workspace(Path(self.temp.name))
        self.workspace.write_workflow(
            workflow(
                """                - group: unit-a
                  archive: unit-a
                  filter: package(temps-a) and kind(=lib) and not test(slow)
                - group: docker-deployments
                  filter: package(temps-b)
                - group: migrations
                  filter: package(temps-c) and binary(migration_tests)
                - group: docker-providers
                  archive: docker-tests
                  filter: package(temps-d)
                """
            )
        )

    def test_an_archive_holds_the_binaries_of_every_group_reading_it(self) -> None:
        root = Path(self.temp.name)
        self.assertEqual(
            coverage.archive_filterset(root, "unit-a"),
            "(package(temps-a) and kind(=lib) and not (none()))",
        )
        self.assertEqual(
            coverage.archive_filterset(root, "default"),
            "package(temps-b) or (package(temps-c) and binary(migration_tests))",
        )

    def test_a_reader_the_workflow_does_not_show_is_added(self) -> None:
        text = coverage.archive_filterset(Path(self.temp.name), "unit-a", ["package(=temps-e) and test(sdk)"])
        self.assertTrue(text.endswith(" or (package(=temps-e) and all())"), text)

    def test_an_archive_nobody_reads_is_an_error(self) -> None:
        with self.assertRaises(coverage.CoverageError):
            coverage.archive_filterset(Path(self.temp.name), "unit-z")

    def test_the_build_packs_and_uploads_every_archive_a_group_reads(self) -> None:
        text = (coverage.REPO_ROOT / coverage.RUST_TESTS_WORKFLOW).read_text(encoding="utf-8")
        read = {group.get("archive", "default") for group in coverage._matrix_entries(text)} - {"docker-tests"}
        # The archives the required groups read are always packed; the one
        # only label-gated suites read is added when a label asks for them.
        always = re.search(r"^\s+archives=\(([a-z -]+)\)$", text, re.MULTILINE)
        self.assertIsNotNone(always, "the build no longer lists the archives it packs")
        on_request = re.findall(r"then archives\+=\(([a-z-]+)\); fi$", text, re.MULTILINE)
        self.assertIn('for archive in "${archives[@]}"; do', text)
        self.assertEqual(set(always.group(1).split()) | set(on_request), read)
        required = {
            group["archive"]
            for group in coverage._matrix_entries(text)
            if group["group"].startswith("unit-")
        }
        self.assertEqual(set(always.group(1).split()), required)
        uploaded = set(re.findall(r"^\s+path: test-binaries-([a-z-]+)\.tar\.zst$", text, re.MULTILINE))
        self.assertEqual(uploaded - {"docker-tests"}, read)
        # A unit job downloads and runs the archive its own `env` names.
        self.assertIn("name: test-binaries-${{ env.NEXTEST_ARCHIVE }}", text)
        self.assertIn("--archive-file test-binaries-${{ env.NEXTEST_ARCHIVE }}.tar.zst", text)


class WorkflowParsingTests(unittest.TestCase):
    def test_folded_filters_and_archives_are_read(self) -> None:
        text = workflow(
            """\
            - group: unit-a
              # A comment naming package(nothing).
              filter: >-
                (package(temps-a) or
                package(temps-b))
                and kind(=lib)
              test_threads: "2"
            - group: docker
              archive: docker-tests
              filter: package(temps-c) and kind(=lib)
            """
        )
        entries = coverage._matrix_entries(text)
        self.assertEqual([entry["group"] for entry in entries], ["unit-a", "docker"])
        self.assertEqual(entries[0]["filter"], "(package(temps-a) or package(temps-b)) and kind(=lib)")
        self.assertEqual(entries[1]["archive"], "docker-tests")

    def test_groups_written_as_job_env_are_read(self) -> None:
        text = workflow(
            """\
            unit-a:
              name: Unit Tests (unit-a)
              env:
                NEXTEST_GROUP: unit-a
                # A comment naming package(nothing).
                NEXTEST_FILTER: >-
                  (package(temps-a) or
                  package(temps-b))
                  and kind(=lib)
              steps: &steps
                - name: Run
                  run: echo filter: not-a-filter
            unit-b:
              env:
                NEXTEST_GROUP: unit-b
                NEXTEST_ARCHIVE: docker-tests
                NEXTEST_FILTER: package(temps-c) and kind(=lib)
              steps: *steps
            other:
              strategy:
                matrix:
                  include:
                    - group: docker
                      filter: package(temps-d)
            """
        )
        entries = coverage._matrix_entries(text)
        self.assertEqual([entry["group"] for entry in entries], ["unit-a", "unit-b", "docker"])
        self.assertEqual(entries[0]["filter"], "(package(temps-a) or package(temps-b)) and kind(=lib)")
        self.assertEqual(
            entries[1],
            {"group": "unit-b", "job": "true", "archive": "docker-tests", "filter": "package(temps-c) and kind(=lib)"},
        )
        self.assertEqual(entries[2]["filter"], "package(temps-d)")

    def test_a_job_env_group_does_not_take_a_matrix_key_for_its_filter(self) -> None:
        # `filter:` belongs to matrix entries; under a job's env it is some
        # other setting, and the group must be reported as having no filter.
        text = workflow(
            """\
            unit-a:
              env:
                NEXTEST_GROUP: unit-a
                filter: package(temps-a)
            """
        )
        self.assertEqual(coverage._matrix_entries(text), [{"group": "unit-a", "job": "true"}])

    def test_cargo_test_lines_become_selections(self) -> None:
        text = textwrap.dedent(
            """\
            # cargo test -p from-a-comment
            run: cargo test -p temps-a --lib
            run: cargo test --locked -p temps-b --test it_one -- --nocapture
            run: TEMPS_ONLY="$x" cargo test -p temps-c --test starters -- --ignored
            run: cargo test --no-run --workspace --all-targets
            run: cargo test --no-run --package temps-d
            """
        )
        self.assertEqual(
            coverage._cargo_test_runs(text),
            [
                ("package(=temps-a) and kind(=lib)", False),
                ("package(=temps-b) and (binary(=it_one))", False),
                ("package(=temps-c) and (binary(=starters))", True),
            ],
        )

    def test_only_literal_nextest_filters_are_read(self) -> None:
        text = textwrap.dedent(
            """\
            cargo nextest run --archive-file a.tar.zst -E '(${{ matrix.filter }}) and (x)'
            bash -lc 'cargo nextest run -E "package(temps-a) and test(pitr)" --test-threads=1'
            """
        )
        self.assertEqual(coverage._inline_nextest_runs(text), [("package(temps-a) and test(pitr)", False)])


class ScanTests(unittest.TestCase):
    def setUp(self) -> None:
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name)

    def write(self, relative: str, text: str) -> Path:
        path = self.root / relative
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(text, encoding="utf-8")
        return path

    def test_tests_are_found_through_the_module_tree(self) -> None:
        lib = self.write("src/lib.rs", "pub mod service;\n")
        self.write("src/service/mod.rs", "#[cfg(test)]\nmod tests;\n")
        self.write("src/service/tests.rs", "#[tokio::test]\nasync fn works() {}\n")
        self.assertTrue(coverage.has_tests(lib))

    def test_a_sibling_outside_the_module_tree_does_not_count(self) -> None:
        lib = self.write("src/lib.rs", "pub fn a() {}\n")
        self.write("src/main.rs", TEST_SOURCE)
        self.assertFalse(coverage.has_tests(lib))

    def test_a_path_attribute_and_a_module_inside_an_inline_module_are_followed(self) -> None:
        lib = self.write("src/lib.rs", '#[path = "odd/place.rs"]\nmod place;\nmod outer { mod nested; }\n')
        self.write("src/odd/place.rs", "fn a() {}\n")
        self.write("src/outer/nested.rs", TEST_SOURCE)
        self.assertTrue(coverage.has_tests(lib))

    def test_plain_code_mentioning_test_is_not_a_test(self) -> None:
        lib = self.write("src/lib.rs", 'fn test() { let _ = "test"; }\n#[derive(Debug)]\nstruct Test;\n')
        self.assertFalse(coverage.has_tests(lib))


class CheckTests(unittest.TestCase):
    def setUp(self) -> None:
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.workspace = Workspace(Path(temp.name))
        self.workspace.add_package("temps-a", [("lib", "temps-a", TEST_SOURCE), ("test", "it_one", TEST_SOURCE)])

    def use_filter(self, text: str) -> None:
        self.workspace.write_workflow(workflow(f"- group: unit\n  filter: {text}\n"))

    def test_every_binary_selected_passes(self) -> None:
        self.use_filter("package(temps-a)")
        self.assertEqual(self.workspace.check(), [])

    def test_a_binary_no_group_selects_fails_and_says_which(self) -> None:
        self.use_filter("package(temps-a) and kind(=lib)")
        problems = self.workspace.check()
        self.assertEqual(len(problems), 1)
        self.assertIn("temps-a::it_one is run by no CI group", problems[0])

    def test_a_library_without_tests_needs_no_group(self) -> None:
        self.workspace.add_package("temps-b", [("lib", "temps-b", "pub fn a() {}\n")])
        self.use_filter("package(temps-a)")
        self.assertEqual(self.workspace.check(), [])

    def test_a_group_excluding_some_tests_by_name_still_covers_the_binary(self) -> None:
        self.use_filter("package(temps-a) and not test(/_real_api$/)")
        self.assertEqual(self.workspace.check(), [])

    def test_a_run_in_another_workflow_counts(self) -> None:
        self.use_filter("package(temps-a) and kind(=lib)")
        self.workspace.write_workflow("run: cargo test -p temps-a --test it_one\n", "other.yml")
        self.assertEqual(self.workspace.check(), [])

    def test_a_docker_tests_gated_file_needs_the_docker_tests_archive(self) -> None:
        self.workspace.add_package("temps-c", [("test", "it_gated", '#![cfg(feature = "docker-tests")]\n' + TEST_SOURCE)])
        self.use_filter("package(temps-a) or package(temps-c)")
        self.assertIn("temps-c::it_gated is run by no CI group", self.workspace.check()[0])
        self.workspace.write_workflow(
            workflow(
                "- group: unit\n  filter: package(temps-a)\n",
                "- group: docker\n  archive: docker-tests\n  filter: package(temps-c)\n",
            )
        )
        self.assertEqual(self.workspace.check(), [])

    def test_an_allow_listed_binary_passes(self) -> None:
        self.use_filter("package(temps-a) and kind(=lib)")
        self.workspace.write_allowlist(
            """\
            [[binary]]
            id = "temps-a::it_one"
            reason = "needs a live service"
            """
        )
        self.assertEqual(self.workspace.check(), [])

    def test_an_allow_list_entry_without_a_reason_fails(self) -> None:
        self.use_filter("package(temps-a) and kind(=lib)")
        self.workspace.write_allowlist('[[binary]]\nid = "temps-a::it_one"\nreason = " "\n')
        self.assertIn("allow-list entry temps-a::it_one has no reason", self.workspace.check())

    def test_an_allow_list_entry_for_a_covered_binary_fails(self) -> None:
        self.use_filter("package(temps-a)")
        self.workspace.write_allowlist('[[binary]]\nid = "temps-a::it_one"\nreason = "stale"\n')
        self.assertIn("allow-list entry temps-a::it_one is run by a CI group now; remove it", self.workspace.check())

    def test_an_allow_list_entry_for_a_missing_binary_fails(self) -> None:
        self.use_filter("package(temps-a)")
        self.workspace.write_allowlist('[[binary]]\nid = "temps-gone::it"\nreason = "stale"\n')
        self.assertIn("allow-list entry temps-gone::it names no test binary with tests; remove it", self.workspace.check())

    def test_a_filter_naming_a_missing_package_or_binary_fails(self) -> None:
        self.use_filter("package(temps-a) or package(temps-renamed) or binary(it_gone)")
        problems = self.workspace.check()
        self.assertIn("unit: package(temps-renamed) matches no workspace package", problems)
        self.assertIn("unit: binary(it_gone) matches no target", problems)

    def test_a_group_that_selects_nothing_fails(self) -> None:
        self.workspace.write_workflow(
            workflow(
                "- group: unit\n  filter: package(temps-a)\n",
                "- group: empty\n  filter: package(temps-a) and kind(=bin)\n",
            )
        )
        self.assertIn("empty: selects no test binary, so it would never start", self.workspace.check())

    def test_a_group_without_a_filter_fails_closed(self) -> None:
        self.workspace.write_workflow(workflow("- group: unit\n  test_threads: 2\n"))
        with self.assertRaisesRegex(coverage.CoverageError, "group unit .* has no filter"):
            self.workspace.check()

    def test_a_workflow_with_no_groups_fails_closed(self) -> None:
        self.workspace.write_workflow("jobs: {}\n")
        with self.assertRaisesRegex(coverage.CoverageError, "no test groups"):
            self.workspace.check()

    def test_an_unreadable_allow_list_fails_closed(self) -> None:
        self.use_filter("package(temps-a)")
        self.workspace.write_allowlist("[[binary]\n")
        with self.assertRaisesRegex(coverage.CoverageError, "cannot parse"):
            self.workspace.check()


class OnRequestTests(unittest.TestCase):
    """Which binaries a pull request runs only when a label asks."""

    JOB_GROUP = """\
        jobs:
          unit-a:
            env:
              NEXTEST_GROUP: unit-a
              NEXTEST_FILTER: {unit}
          integration:
            strategy:
              matrix:
                include:
                  - group: docker
                    filter: {docker}
        """

    def setUp(self) -> None:
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.workspace = Workspace(Path(temp.name))
        self.workspace.add_package("temps-a", [("lib", "temps-a", TEST_SOURCE), ("test", "it_one", TEST_SOURCE)])
        self.workspace.add_package("temps-b", [("lib", "temps-b", TEST_SOURCE)])

    def on_request(self, unit: str, docker: str) -> dict[str, list[str]]:
        self.workspace.write_workflow(textwrap.dedent(self.JOB_GROUP).format(unit=unit, docker=docker))
        metadata = {
            "packages": self.workspace.packages,
            "workspace_members": [package["id"] for package in self.workspace.packages],
        }
        found, total = coverage.on_request(self.workspace.root, metadata)
        self.assertEqual(total, 3)
        return found

    def test_a_binary_only_a_matrix_group_selects_needs_a_label(self) -> None:
        found = self.on_request("package(temps-a) and kind(=lib)", "package(temps-a) or package(temps-b)")
        self.assertEqual(found, {"temps-a::it_one": ["docker"], "temps-b": ["docker"]})

    def test_a_binary_a_required_group_may_select_needs_none(self) -> None:
        # Some of its tests may run only in the other group, but it runs.
        found = self.on_request("package(temps-a) or package(temps-b)", "package(temps-a)")
        self.assertEqual(found, {})

    def test_a_run_in_another_workflow_is_not_behind_a_label(self) -> None:
        self.workspace.write_workflow("run: cargo test -p temps-b --lib\n", "other.yml")
        found = self.on_request("package(temps-a) and kind(=lib)", "package(temps-a) or package(temps-b)")
        self.assertEqual(found, {"temps-a::it_one": ["docker"]})

    def test_an_inline_run_of_rust_tests_is_behind_a_label(self) -> None:
        self.workspace.write_workflow(
            textwrap.dedent(self.JOB_GROUP).format(unit="package(temps-a)", docker="package(temps-a)")
            + "    steps:\n      - run: cargo nextest run --archive-file a.tar.zst -E 'package(temps-b)'\n"
        )
        metadata = {
            "packages": self.workspace.packages,
            "workspace_members": [package["id"] for package in self.workspace.packages],
        }
        found, _ = coverage.on_request(self.workspace.root, metadata)
        self.assertEqual(found, {"temps-b": ["rust-tests: package(temps-b)"]})

    def test_the_report_names_the_labels_and_every_binary(self) -> None:
        text = coverage.format_on_request({"temps-b": ["docker"], "temps-a::it_one": ["docker", "serial"]}, 9)
        first, *rest = text.splitlines()
        self.assertEqual(
            first,
            "2 of 9 test binaries run on a pull request only with the `ci-integration` or `ci-full` label, "
            "and on every push to main:",
        )
        self.assertEqual(rest, ["  temps-a::it_one  (docker, serial)", "  temps-b  (docker)"])

    def test_the_labels_named_are_the_ones_ci_reads(self) -> None:
        classifier = (coverage.REPO_ROOT / ".github/scripts/classify-ci-changes.py").read_text(encoding="utf-8")
        for label in coverage.ON_REQUEST_LABELS:
            with self.subTest(label=label):
                self.assertIn(f'"{label}": ', classifier)

    def test_the_golden_container_create_tests_run_once_and_unasked(self) -> None:
        # They need no Docker daemon, and as an on-request suite they let a
        # changed container-create request merge with stale fixtures.
        groups = [selection for selection in coverage.selections(coverage.REPO_ROOT) if ":" not in selection.name]
        for package in ("temps-deployer", "temps-node-agent", "temps-providers", "temps-sandbox-providers"):
            binary = coverage.TestBinary(package, "golden_container_create", "test")
            with self.subTest(package=package):
                self.assertEqual(
                    [selection.name for selection in groups if coverage.may_select(selection, binary)],
                    ["unit-integration"],
                )

    def test_the_required_groups_of_the_real_workflow_are_the_unit_groups(self) -> None:
        # Everything else rust-tests.yml selects waits for a label on a pull
        # request; test-classify-ci-changes.py pins the jobs to that.
        ours = [
            selection
            for selection in coverage.selections(coverage.REPO_ROOT)
            if ":" not in selection.name or selection.name.startswith("rust-tests:")
        ]
        self.assertEqual(
            {selection.name for selection in ours if not selection.on_request},
            {"unit-a", "unit-b", "unit-integration"},
        )
        self.assertEqual(
            {selection.name for selection in ours if selection.on_request and ":" not in selection.name},
            {"docker-providers", "docker-serial", "docker-deployments", "migrations", "otel-clickhouse"},
        )


class MeasureTests(unittest.TestCase):
    @staticmethod
    def suite(tests: dict[str, bool]) -> dict:
        return {
            "temps-a": {
                "package-name": "temps-a",
                "binary-name": "temps_a",
                "kind": "lib",
                "testcases": {name: {"ignored": ignored} for name, ignored in tests.items()},
            }
        }

    def test_a_test_excluded_by_name_is_not_covered(self) -> None:
        selection = coverage.Selection("unit", coverage.Filterset("package(temps-a) and not test(live)"))
        [row] = coverage.measure([selection], {"default": self.suite({"mock": False, "live": False})})
        self.assertEqual(row.covered, 1)
        self.assertEqual(row.uncovered, ["live"])

    def test_an_ignored_test_needs_a_selection_asking_for_ignored_tests(self) -> None:
        plain = coverage.Selection("unit", coverage.Filterset("package(temps-a)"))
        [row] = coverage.measure([plain], {"default": self.suite({"slow": True})})
        self.assertEqual((row.covered, row.uncovered), (0, ["slow"]))
        ignored = coverage.Selection("slow-job", coverage.Filterset("package(temps-a)"), ignored=True)
        [row] = coverage.measure([plain, ignored], {"default": self.suite({"slow": True})})
        self.assertEqual((row.covered, row.uncovered), (1, []))

    def test_a_group_archive_is_measured_against_the_default_build(self) -> None:
        unit = coverage.Selection("unit-a", coverage.Filterset("package(temps-a)"), "unit-a")
        [row] = coverage.measure([unit], {"default": self.suite({"plain": False})})
        self.assertEqual((row.covered, row.uncovered), (1, []))

    def test_a_selection_only_sees_the_archive_it_runs(self) -> None:
        docker = coverage.Selection("docker", coverage.Filterset("package(temps-a)"), "docker-tests")
        lists = {"default": self.suite({"plain": False}), "docker-tests": self.suite({"plain": False, "gated": False})}
        [row] = coverage.measure([docker], lists)
        self.assertEqual(row.uncovered, [])
        self.assertEqual(sorted(row.tests), ["gated", "plain"])
        [row] = coverage.measure([docker], {"default": self.suite({"plain": False})})
        self.assertEqual(row.uncovered, ["plain"])


def pull_request_branches(workflow_text: str) -> list[str] | None:
    """The workflow's `on.pull_request.branches`, or None when it has no filter."""
    lines = [line.split(" #")[0].rstrip() for line in workflow_text.splitlines()]
    lines = [line for line in lines if line.strip() and not line.lstrip().startswith("#")]
    start = lines.index("on:") + 1
    event_indent: int | None = None
    in_pull_request = False
    for index in range(start, len(lines)):
        line = lines[index]
        indent = len(line) - len(line.lstrip())
        if indent == 0:
            break
        event_indent = event_indent if event_indent is not None else indent
        if indent == event_indent:
            if in_pull_request:
                break
            in_pull_request = line.strip().rstrip(":") == "pull_request"
        elif in_pull_request and line.strip().startswith("branches:"):
            value = line.split(":", 1)[1].strip()
            if value:
                return [item.strip().strip("'\"") for item in value.strip("[]").split(",")]
            items = []
            for item in lines[index + 1 :]:
                if not item.strip().startswith("- "):
                    break
                items.append(item.strip()[2:].strip().strip("'\""))
            return items
    return None


def branch_accepted(branch: str, patterns: list[str] | None) -> bool:
    """GitHub's branch filter: `*` stops at a slash, `**` does not."""
    if patterns is None:
        return True
    return any(
        re.fullmatch(
            "".join(
                ".*" if part == "**" else "[^/]*" if part == "*" else re.escape(part)
                for part in re.split(r"(\*\*|\*)", pattern)
            ),
            branch,
        )
        for pattern in patterns
    )


class PullRequestFilterTests(unittest.TestCase):
    """Rust Tests must run on pull requests into main, and no others."""

    ACCEPTED = ("main",)
    REJECTED = ("develop", "refactor/crates-refactor-wave3", "main-backup")

    def assert_filter_is_right(self, patterns: list[str] | None) -> None:
        for branch in self.ACCEPTED:
            self.assertTrue(branch_accepted(branch, patterns), f"{branch} rejected by {patterns}")
        for branch in self.REJECTED:
            self.assertFalse(branch_accepted(branch, patterns), f"{branch} accepted by {patterns}")

    def test_rust_tests_runs_on_the_right_pull_requests(self) -> None:
        text = (coverage.REPO_ROOT / coverage.WORKFLOWS_DIR / "rust-tests.yml").read_text(encoding="utf-8")
        self.assert_filter_is_right(pull_request_branches(text))

    def test_a_filter_wider_than_main_is_caught(self) -> None:
        with self.assertRaises(AssertionError):
            self.assert_filter_is_right(["main", "refactor/*"])

    def test_no_filter_is_caught(self) -> None:
        with self.assertRaises(AssertionError):
            self.assert_filter_is_right(None)

    def test_the_filter_is_read_in_every_yaml_form(self) -> None:
        flow = "on:\n  push:\n    branches: [other]\n  pull_request:\n    # note\n    branches: [main, 'a/*']\n"
        self.assertEqual(pull_request_branches(flow), ["main", "a/*"])
        block = "on:\n  pull_request:\n    branches:\n      - main\n      - 'a/*'\n  push:\n"
        self.assertEqual(pull_request_branches(block), ["main", "a/*"])
        self.assertIsNone(pull_request_branches("on:\n  pull_request:\n  push:\n    branches: [main]\njobs:\n"))


class DatabaseGuardTests(unittest.TestCase):
    def test_no_test_skips_on_an_empty_database_url(self) -> None:
        """The migrations group empties this variable, and `is_ok()` calls empty "set"."""
        guard = re.compile(r'var\("TEMPS_TEST_DATABASE_URL"\)\s*\.is_ok\(\)')
        offenders = [
            str(path.relative_to(coverage.REPO_ROOT))
            for path in sorted((coverage.REPO_ROOT / "crates").rglob("*.rs"))
            if guard.search(path.read_text(encoding="utf-8"))
        ]
        self.assertEqual(offenders, [])


if __name__ == "__main__":
    unittest.main()
