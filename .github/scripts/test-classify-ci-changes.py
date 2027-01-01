#!/usr/bin/env python3
# SPDX-FileCopyrightText: 2024-2026 Temps Contributors
# SPDX-License-Identifier: MIT OR Apache-2.0

"""Tests for classify-ci-changes.py, which decides what rust-tests.yml skips.

A classifier that calls code "documentation", or a Rust input "frontend",
lets an untested change merge with every required check green, so most of
these tests pin the fail-closed cases. WorkflowWiringTests then evaluate
rust-tests.yml's job conditions for each kind of change and check that the
right jobs run and every required check still reports. The last group is a
contract over the repository itself: a script under `scripts/` or `.github/`
that reads a page under `docs/` makes that page test input, and it must then
be listed in TEST_INPUT_DOCS so editing it still runs the jobs that read it.
"""

from __future__ import annotations

import contextlib
import importlib.util
import io
import json
import os
import re
import subprocess
import tempfile
import unittest
from pathlib import Path

SCRIPTS = Path(__file__).resolve().parent
REPO_ROOT = SCRIPTS.parent.parent
CLASSIFIER = SCRIPTS / "classify-ci-changes.py"

spec = importlib.util.spec_from_file_location("classify_ci_changes", CLASSIFIER)
assert spec is not None and spec.loader is not None
classify = importlib.util.module_from_spec(spec)
spec.loader.exec_module(classify)

affected_spec = importlib.util.spec_from_file_location(
    "ci_affected_crates", SCRIPTS / "ci-affected-crates.py"
)
assert affected_spec is not None and affected_spec.loader is not None
affected = importlib.util.module_from_spec(affected_spec)
affected_spec.loader.exec_module(affected)

# Everything the `changes` job exports: both scripts' outputs, plus `release`,
# which the classify step sets itself ("false" on every pull request).
ALL_OUTPUTS = classify.OUTPUTS + affected.OUTPUTS + ("release",)


def git(cwd: Path, *args: str) -> str:
    return subprocess.run(
        ["git", *args], cwd=cwd, check=True, capture_output=True, text=True
    ).stdout


class ClassificationTests(unittest.TestCase):
    def test_docs_and_root_markdown_are_documentation(self) -> None:
        self.assertIsNone(
            classify.first_code_path(
                ["docs/concepts/page.mdx", "docs/images/diagram.png", "README.md", "CHANGELOG.md"]
            )
        )

    def test_any_non_documentation_file_requires_full_ci(self) -> None:
        self.assertEqual(
            classify.first_code_path(["docs/concepts/page.mdx", "crates/temps-core/src/lib.rs"]),
            "crates/temps-core/src/lib.rs",
        )

    def test_nested_markdown_is_not_documentation(self) -> None:
        # Embedded into the binary via include_dir!, and fixtures carry READMEs.
        for path in (
            "crates/temps-presets/templates/README.md",
            "crates/temps-deployments/tests/fixtures/simple-nodejs/README.md",
            "skills/temps/SKILL.md",
        ):
            with self.subTest(path=path):
                self.assertEqual(classify.first_code_path([path]), path)

    def test_pages_read_by_ci_require_full_ci(self) -> None:
        for path in sorted(classify.TEST_INPUT_DOCS):
            with self.subTest(path=path):
                self.assertEqual(classify.first_code_path([path]), path)

    def test_paths_that_only_resemble_docs_require_full_ci(self) -> None:
        for path in ("docs", "docs-site/index.md", "web/docs/design/README.md", "README.md/x"):
            with self.subTest(path=path):
                self.assertEqual(classify.first_code_path([path]), path)

    def test_empty_change_set_requires_full_ci(self) -> None:
        self.assertEqual(classify.first_code_path([]), "<empty diff>")
        self.assertEqual(classify.first_code_path([""]), "<empty diff>")
        self.assertEqual(classify.first_rust_path([]), "<empty diff>")
        self.assertEqual(
            classify.classify([]),
            {
                "code": "true",
                "rust": "true",
                "web": "true",
                "cli": "true",
                "console": "true",
                "protobuf": "true",
                **dict.fromkeys(classify.SUITES, "true"),
                "code_reason": "<empty diff>",
                "rust_reason": "<empty diff>",
            },
        )


class AreaTests(unittest.TestCase):
    def outputs(self, *paths: str) -> dict[str, str]:
        result = classify.classify(paths)
        return {key: result[key] for key in classify.AREAS}

    def test_frontend_areas(self) -> None:
        for path, expected in (
            ("web/src/pages/Projects.tsx", "web"),
            ("web/bun.lock", "web"),
            ("web/e2e/authenticated/projects.spec.ts", "web"),
            ("apps/temps-cli/src/commands/docs.ts", "cli"),
            ("apps/temps-cli/openapi.json", "cli"),
            ("skills/temps/SKILL.md", "skills"),
        ):
            with self.subTest(path=path):
                self.assertEqual(classify.area(path), expected)

    def test_everything_unrecognised_is_rust(self) -> None:
        for path in (
            "crates/temps-cli/build.rs",
            "Cargo.lock",
            "Dockerfile",
            ".github/workflows/rust-tests.yml",
            "scripts/test-compose-security.sh",
            # Built by the scenario E2E suite, not part of any frontend area.
            "packages/api/src/index.ts",
            "sdks/node/packages/node-sdk/src/index.ts",
            "apps/temps-e2e/src/index.ts",
            # Prefixes are whole directories.
            "web-legacy/index.ts",
            "apps/temps-cli-ee/index.ts",
            "skills.json",
            "webapp/x.ts",
            # A docs page CI reads is still test input.
            "docs/upgrade/page.mdx",
        ):
            with self.subTest(path=path):
                self.assertEqual(classify.area(path), "rust")

    def test_web_only_change_skips_rust(self) -> None:
        self.assertEqual(
            self.outputs("web/src/App.tsx", "docs/concepts/page.mdx"),
            {"code": "true", "rust": "false", "web": "true", "cli": "false", "console": "true"},
        )

    def test_cli_only_change_skips_rust(self) -> None:
        self.assertEqual(
            self.outputs("apps/temps-cli/src/index.ts"),
            {"code": "true", "rust": "false", "web": "false", "cli": "true", "console": "false"},
        )

    def test_skills_only_change_skips_everything_but_code(self) -> None:
        self.assertEqual(
            self.outputs("skills/temps/SKILL.md"),
            {"code": "true", "rust": "false", "web": "false", "cli": "false", "console": "false"},
        )

    def test_any_rust_input_sets_every_area(self) -> None:
        # Consumers gate on `web` or `cli` alone; a Rust change must reach them.
        self.assertEqual(
            self.outputs("web/src/App.tsx", "crates/temps-core/src/lib.rs"),
            {"code": "true", "rust": "true", "web": "true", "cli": "true", "console": "true"},
        )

    def test_rust_only_change_skips_the_console_report(self) -> None:
        # `web` stays true so the blocking smoke suite runs; only the
        # non-blocking full report, which tests web/ itself, is skipped.
        self.assertEqual(
            self.outputs("crates/temps-core/src/lib.rs", "Cargo.lock"),
            {"code": "true", "rust": "true", "web": "true", "cli": "true", "console": "false"},
        )

    def test_files_that_run_the_console_report(self) -> None:
        for path in sorted(classify.CONSOLE_SUITE_INPUTS):
            with self.subTest(path=path):
                self.assertEqual(classify.classify([path])["console"], "true")

    def test_console_report_inputs_exist(self) -> None:
        # A renamed workflow or script would silently stop running the report.
        for path in sorted(classify.CONSOLE_SUITE_INPUTS):
            with self.subTest(path=path):
                self.assertTrue((REPO_ROOT / path).is_file(), path)


class ProtobufCheckTests(unittest.TestCase):
    """`protobuf` is set only by what decides how `protoc` is invoked."""

    def test_the_inputs_of_the_protoc_invocation_set_it(self) -> None:
        for path in (
            "crates/temps-otel/build.rs",
            "crates/temps-otel/Cargo.toml",
            "crates/temps-otel/proto/opentelemetry/proto/metrics/v1/metrics.proto",
            "crates/temps-otel/src/lib.rs",
            ".cargo/config.toml",
            *sorted(classify.PROTOBUF_INPUTS),
        ):
            with self.subTest(path=path):
                self.assertTrue(classify.is_protobuf_input(path))
                self.assertEqual(classify.classify([path])["protobuf"], "true")
                self.assertEqual(
                    classify.classify(["crates/temps-core/src/lib.rs", path])["protobuf"], "true"
                )

    def test_nothing_else_sets_it(self) -> None:
        for path in (
            "crates/temps-core/src/lib.rs",
            "crates/temps-proxy/build.rs",
            # Prefixes are whole directories.
            "crates/temps-otel-forward/build.rs",
            "crates/temps-cli/Cargo.toml",
            "Dockerfile",
            ".github/workflows/release.yml",
            "web/src/App.tsx",
            "docs/concepts/page.mdx",
        ):
            with self.subTest(path=path):
                self.assertFalse(classify.is_protobuf_input(path))
                self.assertEqual(classify.classify([path])["protobuf"], "false")

    def test_an_empty_change_set_runs_the_check(self) -> None:
        self.assertEqual(classify.classify([])["protobuf"], "true")

    def test_a_label_never_changes_it(self) -> None:
        for labels in ((), ("ci-full",), None):
            with self.subTest(labels=labels):
                self.assertEqual(
                    classify.classify(["crates/temps-core/src/lib.rs"], labels)["protobuf"], "false"
                )

    def test_the_inputs_exist(self) -> None:
        # A renamed build script or schema directory would silently stop
        # running the check on the pull requests that change it.
        for path in sorted(classify.PROTOBUF_INPUTS):
            with self.subTest(path=path):
                self.assertTrue((REPO_ROOT / path).is_file(), path)
        self.assertTrue((REPO_ROOT / "crates/temps-otel/build.rs").is_file())
        self.assertTrue((REPO_ROOT / "crates/temps-otel/proto").is_dir())
        self.assertIn("crates/temps-otel/", classify.PROTOBUF_INPUT_PREFIXES)

    def test_temps_otel_is_the_only_crate_that_runs_protoc(self) -> None:
        # The check compiles one crate. A second build script that shells out
        # to `protoc` needs its directory in PROTOBUF_INPUT_PREFIXES, and its
        # package in the job's `cargo check`.
        callers = sorted(
            str(path.relative_to(REPO_ROOT))
            for path in REPO_ROOT.glob("crates/*/build.rs")
            if re.search(r"prost_build|tonic_build|tonic_prost_build|protoc", path.read_text(encoding="utf-8"))
        )
        self.assertEqual(callers, ["crates/temps-otel/build.rs"])


class SuiteTests(unittest.TestCase):
    """Labels add suites to a pull request; nothing else about it changes."""

    ALL = dict.fromkeys(classify.SUITES, "true")
    NONE = dict.fromkeys(classify.SUITES, "false")

    def test_a_pull_request_without_labels_runs_no_suite(self) -> None:
        self.assertEqual(classify.suites([]), self.NONE)

    def test_each_label_adds_its_own_suite(self) -> None:
        for label, suite in (
            ("ci-integration", "integration"),
            ("ci-e2e", "e2e"),
            ("ci-scenarios", "scenarios"),
        ):
            with self.subTest(label=label):
                self.assertEqual(classify.suites([label]), {**self.NONE, suite: "true"})

    def test_the_full_label_adds_every_suite(self) -> None:
        self.assertEqual(classify.suites(["ci-full"]), self.ALL)
        self.assertEqual(classify.SUITE_LABELS["ci-full"], classify.SUITES)

    def test_labels_add_up(self) -> None:
        self.assertEqual(
            classify.suites(["bug", "ci-e2e", "ci-scenarios"]),
            {"integration": "false", "e2e": "true", "scenarios": "true"},
        )

    def test_other_labels_add_nothing(self) -> None:
        for label in ("ci", "ci-fullish", "CI-FULL", "skip-changelog", "rust", "integration", ""):
            with self.subTest(label=label):
                self.assertEqual(classify.suites([label]), self.NONE)

    def test_unknown_labels_run_every_suite(self) -> None:
        # Not a pull request, or the lookup failed: never a reason to test less.
        self.assertEqual(classify.suites(None), self.ALL)

    def test_every_suite_has_a_label_of_its_own(self) -> None:
        alone = {suites[0] for suites in classify.SUITE_LABELS.values() if len(suites) == 1}
        self.assertEqual(alone, set(classify.SUITES))
        for label, suites in classify.SUITE_LABELS.items():
            with self.subTest(label=label):
                self.assertLessEqual(set(suites), set(classify.SUITES))
                self.assertRegex(label, r"^ci-[a-z0-9]+$")

    def test_a_label_never_changes_what_a_pull_request_touches(self) -> None:
        # The required checks read only these outputs.
        for paths in (["docs/page.mdx"], ["web/src/App.tsx"], ["crates/temps-core/src/lib.rs"], []):
            unlabelled = classify.classify(paths, [])
            for labels in (None, ["ci-full"], ["ci-e2e"], ["bug"]):
                with self.subTest(paths=paths, labels=labels):
                    labelled = classify.classify(paths, labels)
                    self.assertEqual(
                        {key: labelled[key] for key in classify.AREAS},
                        {key: unlabelled[key] for key in classify.AREAS},
                    )

    def test_outputs_are_the_areas_then_the_checks_then_the_suites(self) -> None:
        self.assertEqual(classify.OUTPUTS, (*classify.AREAS, *classify.CHECKS, *classify.SUITES))
        self.assertEqual(set(classify.AREAS) & set(classify.SUITES), set())
        self.assertEqual(set(classify.CHECKS) & (set(classify.AREAS) | set(classify.SUITES)), set())

    def test_labels_are_read_one_per_line(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / "labels"
            path.write_text("bug\n ci-e2e \n\nneeds decision\n", encoding="utf-8")
            self.assertEqual(classify.read_labels(path), ["bug", "ci-e2e", "needs decision"])
            # A pull request with no labels is known to have none.
            path.write_text("", encoding="utf-8")
            self.assertEqual(classify.read_labels(path), [])

    def test_labels_that_cannot_be_read_are_unknown(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            self.assertIsNone(classify.read_labels(Path(tmp) / "missing"))
            self.assertIsNone(classify.read_labels(Path(tmp)))
            binary = Path(tmp) / "binary"
            binary.write_bytes(b"\xff\xfe\x00")
            self.assertIsNone(classify.read_labels(binary))
        self.assertIsNone(classify.read_labels(None))


class GitDiffTests(unittest.TestCase):
    def setUp(self) -> None:
        self.tmp = tempfile.TemporaryDirectory()
        self.repo = Path(self.tmp.name)
        git(self.repo, "init", "--quiet", "--initial-branch=main")
        git(self.repo, "config", "user.email", "ci@example.test")
        git(self.repo, "config", "user.name", "CI")
        (self.repo / "crates").mkdir()
        (self.repo / "docs").mkdir()
        (self.repo / "crates" / "lib.rs").write_text("pub fn f() {}\n" * 20)
        (self.repo / "docs" / "page.mdx").write_text("# Page\n")
        git(self.repo, "add", ".")
        git(self.repo, "commit", "--quiet", "-m", "base")
        self.base = git(self.repo, "rev-parse", "HEAD").strip()
        self.cwd = Path.cwd()
        os.chdir(self.repo)

    def tearDown(self) -> None:
        os.chdir(self.cwd)
        self.tmp.cleanup()

    def commit(self, message: str) -> str:
        git(self.repo, "add", "--all")
        git(self.repo, "commit", "--quiet", "-m", message)
        return git(self.repo, "rev-parse", "HEAD").strip()

    # What `main` writes after the areas when it is told nothing about labels.
    EVERY_SUITE = "integration=true\ne2e=true\nscenarios=true\n"

    def run_main(self, base: str, head: str, *extra: str) -> tuple[int, str]:
        output = self.repo / "github_output"
        output.write_text("")
        previous = os.environ.get("GITHUB_OUTPUT")
        os.environ["GITHUB_OUTPUT"] = str(output)
        try:
            with contextlib.redirect_stdout(io.StringIO()), contextlib.redirect_stderr(io.StringIO()):
                status = classify.main(["--base", base, "--head", head, *extra])
        finally:
            if previous is None:
                del os.environ["GITHUB_OUTPUT"]
            else:
                os.environ["GITHUB_OUTPUT"] = previous
        return status, output.read_text()

    def test_moving_code_into_docs_still_reports_the_source_file(self) -> None:
        git(self.repo, "mv", "crates/lib.rs", "docs/lib.md")
        head = self.commit("move")
        paths = classify.changed_paths(self.base, head)
        self.assertIn("crates/lib.rs", paths)
        self.assertEqual(classify.first_code_path(paths), "crates/lib.rs")

    def test_docs_only_commit_writes_everything_false(self) -> None:
        (self.repo / "docs" / "page.mdx").write_text("# Page\n\nMore.\n")
        head = self.commit("docs")
        self.assertEqual(
            self.run_main(self.base, head),
            (0, "code=false\nrust=false\nweb=false\ncli=false\nconsole=false\nprotobuf=false\n" + self.EVERY_SUITE),
        )

    def test_web_commit_writes_rust_false(self) -> None:
        (self.repo / "web").mkdir()
        (self.repo / "web" / "App.tsx").write_text("export {}\n")
        head = self.commit("web")
        self.assertEqual(
            self.run_main(self.base, head),
            (0, "code=true\nrust=false\nweb=true\ncli=false\nconsole=true\nprotobuf=false\n" + self.EVERY_SUITE),
        )

    def test_code_commit_writes_everything_true(self) -> None:
        (self.repo / "crates" / "lib.rs").write_text("pub fn g() {}\n")
        head = self.commit("code")
        self.assertEqual(
            self.run_main(self.base, head),
            (0, "code=true\nrust=true\nweb=true\ncli=true\nconsole=false\nprotobuf=false\n" + self.EVERY_SUITE),
        )

    def code_commit(self) -> str:
        (self.repo / "crates" / "lib.rs").write_text("pub fn g() {}\n")
        return self.commit("code")

    def test_a_pull_request_without_suite_labels_writes_every_suite_false(self) -> None:
        head = self.code_commit()
        labels = self.repo / "labels"
        for content in ("", "bug\nskip-changelog\n"):
            labels.write_text(content)
            with self.subTest(labels=content):
                self.assertEqual(
                    self.run_main(self.base, head, "--labels-file", str(labels)),
                    (
                        0,
                        "code=true\nrust=true\nweb=true\ncli=true\nconsole=false\nprotobuf=false\n"
                        "integration=false\ne2e=false\nscenarios=false\n",
                    ),
                )

    def test_a_suite_label_writes_its_suite_true(self) -> None:
        head = self.code_commit()
        labels = self.repo / "labels"
        labels.write_text("bug\nci-scenarios\n")
        self.assertEqual(
            self.run_main(self.base, head, "--labels-file", str(labels)),
            (
                0,
                "code=true\nrust=true\nweb=true\ncli=true\nconsole=false\nprotobuf=false\n"
                "integration=false\ne2e=false\nscenarios=true\n",
            ),
        )

    def test_a_labels_file_that_is_missing_writes_every_suite_true(self) -> None:
        # The step that reads the labels failed and left no file.
        head = self.code_commit()
        self.assertEqual(
            self.run_main(self.base, head, "--labels-file", str(self.repo / "missing")),
            (0, "code=true\nrust=true\nweb=true\ncli=true\nconsole=false\nprotobuf=false\n" + self.EVERY_SUITE),
        )

    def test_moving_rust_into_web_still_counts_as_rust(self) -> None:
        (self.repo / "web").mkdir()
        git(self.repo, "mv", "crates/lib.rs", "web/lib.rs")
        head = self.commit("move")
        self.assertEqual(
            self.run_main(self.base, head),
            (0, "code=true\nrust=true\nweb=true\ncli=true\nconsole=true\nprotobuf=false\n" + self.EVERY_SUITE),
        )

    def test_unreadable_diff_fails_and_leaves_output_unset(self) -> None:
        # rust-tests.yml runs every job unless an output is exactly "false".
        self.assertEqual(self.run_main(self.base, "no-such-revision"), (1, ""))


class WorkflowWiringTests(unittest.TestCase):
    """rust-tests.yml runs the right jobs, and reports every required check.

    These evaluate each job's `if:` for the outputs `changes` produces on each
    kind of pull request, and for a `changes` job that failed outright.

    A job skipped through `if:` reports success, so skipping is safe for an
    ordinary required job. A matrix job skipped that way is never expanded:
    its checks would never report and branch protection would block the pull
    request forever, which is why the required unit groups are jobs of their
    own. A gated job that a failed classifier skips would let a pull request
    merge with nothing tested.

    Skipping is how a required check reports without taking a runner, so the
    other direction is tested too: a check that passes by being skipped must
    not be skipped when the thing it stands for failed.

    The suites no required check depends on run on a pull request only when a
    label asks for them. The scenarios are evaluated without labels, which is
    the default pull request, and with them; `main` and the merge queue run
    every suite whatever the labels.
    """

    WORKFLOW = REPO_ROOT / ".github" / "workflows" / "rust-tests.yml"
    RUST_GATE = "needs.changes.outputs.rust != 'false'"
    NO_RUST = "needs.changes.outputs.rust == 'false'"
    # The required status checks on `main` that this workflow produces. Keep in
    # step with branch protection; adding a name here only makes the test stricter.
    REQUIRED_CHECKS = {
        "Cargo Check",
        "Formatting",
        "Web TypeScript Check",
        "OpenAPI Spec Format",
        "Unit Tests (unit-a)",
        "Unit Tests (unit-b)",
        "Unit Tests (unit-integration)",
    }
    # Matrix jobs that may be skipped outright when no Rust input changed. None
    # of their checks is required. A new matrix job has to be added here, or
    # be split into one job per check the way the unit groups are.
    SKIPPABLE_MATRIX_JOBS = {"integration-tests"}
    # The required test groups: one job each, never a matrix.
    UNIT_GROUPS = ("unit-a", "unit-b", "unit-integration")
    # Jobs that take a runner only to fail: skipped, and so passing, when
    # everything they report on succeeded.
    VERDICT_JOBS = {"check"}
    # Suites no required check depends on, and the classifier output that a
    # label sets to run each on a pull request. They start after the unit
    # groups.
    SUITE_OF = {
        "integration-tests": "integration",
        "mariadb-pitr-e2e": "integration",
        "sentry-sdk-acceptance": "integration",
        "e2e": "e2e",
        "e2e-ui": "e2e",
        "upgrade-test": "e2e",
        "scenario-e2e": "scenarios",
    }
    AFTER_UNIT_GROUPS = set(SUITE_OF)
    # The steps of the build that exist only for a suite: what they produce is
    # read by no required job.
    BUILD_STEPS_FOR_SUITES = {
        "Archive default-feature test binaries": {"integration"},
        "Upload default-feature archive": {"integration"},
        "Archive docker-tests test binaries": {"integration"},
        "Upload docker-tests archive": {"integration"},
        "Upload debug temps binary": {"e2e", "scenarios"},
    }
    SUITE_OUTPUT = re.compile(r"needs\.changes\.outputs\.(integration|e2e|scenarios)\b")
    # Jobs the organisation may run at once; a pull request that asks for
    # more queues behind itself.
    RUNNER_LIMIT = 20
    RUST_JOBS = {
        "otel-protobuf-compat",
        "check",
        "clippy",
        "build-test-binaries",
        *UNIT_GROUPS,
        "integration-tests",
        "mariadb-pitr-e2e",
        "upgrade-test",
        "compose-security",
    }
    ALWAYS = {"changes", "workflow-contracts", "fmt", "openapi-canonical"}
    # What `changes` outputs for each kind of pull request, from the classifier
    # itself so the scenarios cannot drift from what it really reports.
    SCENARIOS = {
        "docs": ["docs/concepts/page.mdx", "README.md"],
        "web": ["web/src/App.tsx"],
        "cli": ["apps/temps-cli/src/index.ts"],
        "skills": ["skills/temps/SKILL.md"],
        "web+cli": ["web/src/App.tsx", "apps/temps-cli/src/index.ts"],
        "rust": ["crates/temps-core/src/lib.rs"],
        # Reaches neither temps-providers nor temps-backup.
        "rust-leaf": ["crates/temps-proxy/src/lib.rs"],
        # Changes how `protoc` is invoked for the OpenTelemetry schema.
        "rust-protobuf": ["crates/temps-otel/build.rs"],
    }
    # Runs only on a change `protoc` can see (`protobuf`), and on `main`.
    PROTOBUF_JOB = "otel-protobuf-compat"
    # Jobs that need the musl release build, which only the merge queue and
    # `main` compile.
    RELEASE_JOBS = {"build-binary", "compose-security"}
    # What runs on a pull request without labels.
    EXPECTED_RUNNING = {
        "docs": ALWAYS,
        "skills": ALWAYS,
        "web": ALWAYS | {"web-typecheck"},
        "cli": ALWAYS,
        "web+cli": ALWAYS | {"web-typecheck"},
    }
    # And on the same pull requests with `ci-full`.
    EXPECTED_RUNNING_FULL = {
        "docs": ALWAYS,
        "skills": ALWAYS,
        "web": ALWAYS | {"build-binary", "web-typecheck", "e2e", "e2e-ui"},
        "cli": ALWAYS | {"build-binary", "scenario-e2e"},
        "web+cli": ALWAYS | {"build-binary", "web-typecheck", "e2e", "e2e-ui", "scenario-e2e"},
    }
    # A Rust pull request without labels: the required checks, the jobs they
    # wait for, and the cheap checks that need no build.
    LEAN_RUST = ALWAYS | {
        "web-typecheck",
        "workflows-sdk",
        "clippy",
        "build-test-binaries",
        *UNIT_GROUPS,
    }
    LABEL_SETS = ((), ("ci-full",), ("ci-integration",), ("ci-e2e",), ("ci-scenarios",), ("bug",))
    MATRIX_REFERENCE = re.compile(r"\$\{\{\s*matrix\.([A-Za-z0-9_-]+)\s*\}\}")
    TOKEN = re.compile(
        r"\s+|!cancelled\(\)|&&|\|\||==|!=|\(|\)|'[^']*'"
        r"|needs\.[A-Za-z0-9_-]+\.(?:outputs\.[A-Za-z0-9_-]+|result)"
    )

    @classmethod
    def setUpClass(cls) -> None:
        # Ruby's YAML ships on every runner and already parses workflows in
        # test-nightly-release-workflows.sh; Python has no YAML in the stdlib.
        dumped = subprocess.run(
            [
                "ruby",
                "-ryaml",
                "-rjson",
                "-e",
                "puts JSON.generate(YAML.safe_load(File.read(ARGV[0]), aliases: true)['jobs'])",
                str(cls.WORKFLOW),
            ],
            check=True,
            capture_output=True,
            text=True,
        ).stdout
        cls.jobs = json.loads(dumped)

    @staticmethod
    def needs(job: dict) -> list[str]:
        value = job.get("needs", [])
        return [value] if isinstance(value, str) else list(value)

    @staticmethod
    def is_matrix(job: dict) -> bool:
        return "matrix" in job.get("strategy", {})

    @classmethod
    def condition(cls, job: dict) -> str:
        text = str(job.get("if", "")).strip()
        if text.startswith("${{") and text.endswith("}}"):
            text = text[3:-2]
        return " ".join(text.split())

    def evaluate(self, job_id: str, condition: str, outputs: dict[str, str], results: dict[str, str]) -> bool:
        """Evaluate a job condition; fail the test on anything unrecognised."""
        python: list[str] = []
        position = 0
        for match in self.TOKEN.finditer(condition):
            if match.start() != position:
                self.fail(f"{job_id}: cannot evaluate {condition[position:match.start()]!r} in {condition!r}")
            position = match.end()
            token = match.group(0)
            if token.isspace():
                continue
            if token == "!cancelled()":
                python.append("True")
            elif token in ("&&", "||"):
                python.append(" and " if token == "&&" else " or ")
            elif token.startswith("needs."):
                _, dep, rest = token.split(".", 2)
                if rest == "result":
                    python.append(repr(results[dep]))
                else:
                    self.assertEqual(dep, "changes", f"{job_id}: unexpected output {token}")
                    python.append(repr(outputs[rest.removeprefix("outputs.")]))
            else:
                python.append(token)
        if position != len(condition):
            self.fail(f"{job_id}: cannot evaluate {condition[position:]!r} in {condition!r}")
        return bool(eval("".join(python), {"__builtins__": {}}))  # noqa: S307 - tokens are whitelisted

    def outcome(self, outputs: dict[str, str], changes_result: str = "success") -> dict[str, str]:
        """Return "success" or "skipped" for every job, given `changes`' outputs."""
        results: dict[str, str] = {}

        def resolve(job_id: str) -> str:
            if job_id in results:
                return results[job_id]
            if job_id == "changes":
                results[job_id] = changes_result
                return changes_result
            job = self.jobs[job_id]
            deps = {dep: resolve(dep) for dep in self.needs(job)}
            condition = self.condition(job)
            if "cancelled()" not in condition and "always()" not in condition:
                # No status function means an implicit success() in front.
                if any(result != "success" for result in deps.values()):
                    results[job_id] = "skipped"
                    return "skipped"
            runs = self.evaluate(job_id, condition, outputs, results) if condition else True
            results[job_id] = "success" if runs else "skipped"
            return results[job_id]

        for job_id in self.jobs:
            resolve(job_id)
        return results

    @classmethod
    def workspace(cls):
        if not hasattr(cls, "_workspace"):
            cls._workspace = affected.load_workspace(REPO_ROOT)
        return cls._workspace

    def scenario(self, name: str, labels: tuple[str, ...] = ()) -> dict[str, str]:
        """The outputs of `changes` for a pull request with these labels."""
        paths = self.SCENARIOS[name]
        result = classify.classify(paths, labels)
        outputs = {key: result[key] for key in classify.OUTPUTS}
        outputs.update(affected.outputs(self.workspace(), paths))
        outputs["release"] = "false"
        return outputs

    def running(self, outcome: dict[str, str]) -> set[str]:
        return {job_id for job_id, result in outcome.items() if result == "success"}

    def check_names(self, job_id: str) -> list[str]:
        job = self.jobs[job_id]
        name = str(job.get("name", job_id))
        include = job.get("strategy", {}).get("matrix", {}).get("include")
        if not include:
            return [name]
        return [
            self.MATRIX_REFERENCE.sub(lambda m, entry=entry: str(entry[m.group(1)]), name)
            for entry in include
        ]

    def test_changes_job_exports_every_output(self) -> None:
        changes = self.jobs["changes"]
        for key in classify.OUTPUTS:
            with self.subTest(output=key):
                self.assertEqual(changes["outputs"][key], f"${{{{ steps.classify.outputs.{key} }}}}")
        for key in affected.OUTPUTS:
            with self.subTest(output=key):
                self.assertEqual(changes["outputs"][key], f"${{{{ steps.affected.outputs.{key} }}}}")
        self.assertNotIn("needs", changes)

    def test_jobs_reading_changes_survive_a_failed_classifier(self) -> None:
        # A failed `changes` job leaves every output empty. Only `!= 'false'`
        # under `!cancelled()` turns that into "run"; `== 'true'` or the
        # implicit success() would skip the job and report it green.
        for job_id, job in self.jobs.items():
            condition = self.condition(job)
            if "needs.changes" not in condition:
                continue
            with self.subTest(job=job_id):
                self.assertIn("changes", self.needs(job))
                self.assertIn("!cancelled()", condition)
                self.assertNotIn("== 'true'", condition)

    def test_a_failed_classifier_runs_every_job(self) -> None:
        outcome = self.outcome(dict.fromkeys(ALL_OUTPUTS, ""), changes_result="failure")
        skipped = {job for job, result in outcome.items() if result == "skipped"}
        self.assertEqual(skipped, self.VERDICT_JOBS)

    def test_a_rust_change_without_labels_runs_the_lean_set(self) -> None:
        for name in ("rust", "rust-leaf"):
            running = self.running(self.outcome(self.scenario(name)))
            with self.subTest(scenario=name):
                self.assertEqual(running, self.LEAN_RUST)
                self.assertEqual(running & self.AFTER_UNIT_GROUPS, set())
                self.assertLessEqual(len(running), self.RUNNER_LIMIT)
        # Nothing outside the lean set and the suites would run with every
        # label either: the lean set is the full run minus the suites.
        full = self.running(self.outcome(self.scenario("rust", ("ci-full",))))
        self.assertEqual(full - self.AFTER_UNIT_GROUPS, self.LEAN_RUST)

    def test_an_unrelated_label_runs_the_lean_set(self) -> None:
        for labels in (("bug",), ("skip-changelog", "rust"), ("ci",)):
            with self.subTest(labels=labels):
                self.assertEqual(self.running(self.outcome(self.scenario("rust", labels))), self.LEAN_RUST)

    def test_the_full_label_runs_every_job_but_the_release_suites(self) -> None:
        # e2e-ui, the non-blocking console report, runs only when web/ changed.
        outcome = self.outcome(self.scenario("rust", ("ci-full",)))
        self.assertEqual(
            self.running(outcome),
            set(self.jobs) - self.RELEASE_JOBS - self.VERDICT_JOBS - {"e2e-ui", self.PROTOBUF_JOB},
        )

    def test_the_protobuf_check_runs_only_on_a_change_protoc_can_see(self) -> None:
        job = self.jobs[self.PROTOBUF_JOB]
        condition = self.condition(job)
        # `!= 'false'`: an unset output (a failed classifier) runs it.
        self.assertIn("needs.changes.outputs.protobuf != 'false'", condition)
        self.assertIn(self.RUST_GATE, condition)
        self.assertFalse(self.is_matrix(job))
        self.assertNotIn(job["name"], self.REQUIRED_CHECKS)
        for labels in self.LABEL_SETS:
            with self.subTest(labels=labels):
                seen = self.running(self.outcome(self.scenario("rust-protobuf", labels)))
                self.assertIn(self.PROTOBUF_JOB, seen)
                for name in ("rust", "rust-leaf", *self.EXPECTED_RUNNING):
                    unseen = self.running(self.outcome(self.scenario(name, labels)))
                    self.assertNotIn(self.PROTOBUF_JOB, unseen, name)
        # It is the only difference such a change makes.
        self.assertEqual(
            self.running(self.outcome(self.scenario("rust-protobuf"))) - {self.PROTOBUF_JOB},
            self.running(self.outcome(self.scenario("rust"))),
        )
        # Nothing else reads the output.
        for job_id, other in self.jobs.items():
            if job_id not in (self.PROTOBUF_JOB, "changes"):
                with self.subTest(job=job_id):
                    self.assertNotIn("outputs.protobuf", json.dumps(other))

    def test_a_lockfile_or_workflow_change_runs_the_protobuf_check(self) -> None:
        outputs = self.scenario("rust")
        for path in ("Cargo.lock", "Cargo.toml", ".github/workflows/rust-tests.yml"):
            with self.subTest(path=path):
                result = classify.classify([path])
                outputs.update({key: result[key] for key in classify.OUTPUTS})
                self.assertIn(self.PROTOBUF_JOB, self.running(self.outcome(outputs)))

    def test_each_suite_label_adds_only_its_suite(self) -> None:
        for label, suites in classify.SUITE_LABELS.items():
            added = {job for job, suite in self.SUITE_OF.items() if suite in suites} - {"e2e-ui"}
            with self.subTest(label=label):
                running = self.running(self.outcome(self.scenario("rust", (label,))))
                self.assertEqual(running, self.LEAN_RUST | added)
        # Every suite job is reached by some label, and by `ci-full`.
        self.assertEqual(set(self.SUITE_OF.values()), set(classify.SUITES))

    def test_every_suite_job_follows_its_own_label_output(self) -> None:
        for job_id, suite in self.SUITE_OF.items():
            condition = self.condition(self.jobs[job_id])
            with self.subTest(job=job_id):
                self.assertEqual(set(self.SUITE_OUTPUT.findall(condition)), {suite})
                # `!= 'false'`: an unset output (a failed classifier) runs it.
                self.assertIn(f"needs.changes.outputs.{suite} != 'false'", condition)

    def test_no_job_behind_a_required_check_reads_a_label(self) -> None:
        # A label adds suites. It must never decide whether a required check
        # runs, nor a job such a check waits for.
        produced = {check: job_id for job_id in self.jobs for check in self.check_names(job_id)}
        behind: set[str] = set()
        pending = [produced[check] for check in self.REQUIRED_CHECKS]
        while pending:
            job_id = pending.pop()
            if job_id not in behind:
                behind.add(job_id)
                pending.extend(self.needs(self.jobs[job_id]))
        self.assertEqual(behind & (self.AFTER_UNIT_GROUPS | {"build-binary"}), set())
        for job_id in sorted(behind - {"changes"}):
            job = self.jobs[job_id]
            with self.subTest(job=job_id):
                self.assertIsNone(self.SUITE_OUTPUT.search(self.condition(job)))
                reading = {
                    step.get("name"): set(self.SUITE_OUTPUT.findall(json.dumps(step)))
                    for step in job.get("steps", [])
                    if self.SUITE_OUTPUT.search(json.dumps(step))
                }
                expected = self.BUILD_STEPS_FOR_SUITES if job_id == "build-test-binaries" else {}
                self.assertEqual(reading, expected)
        # Outside those jobs, only the suites and the binary reuse that serves
        # them read a label.
        for job_id, job in self.jobs.items():
            if job_id in behind or job_id in self.AFTER_UNIT_GROUPS or job_id == "build-binary":
                continue
            with self.subTest(job=job_id):
                self.assertIsNone(self.SUITE_OUTPUT.search(json.dumps(job)))

    def test_the_build_always_packs_what_the_required_groups_read(self) -> None:
        steps = {step.get("name"): step for step in self.jobs["build-test-binaries"]["steps"]}
        pack = steps["Archive default-feature test binaries"]
        self.assertNotIn("if", pack)
        self.assertEqual(pack["env"]["INTEGRATION_SUITE"], "${{ needs.changes.outputs.integration }}")
        self.assertIn("archives=(unit-a unit-b unit-integration)", pack["run"])
        # Only the archive no required group reads waits for a label.
        self.assertIn('if [[ "$INTEGRATION_SUITE" != false ]]; then archives+=(default); fi', pack["run"])
        for group in self.UNIT_GROUPS:
            with self.subTest(group=group):
                self.assertNotIn("if", steps[f"Upload the {group} archive"])

    def test_the_labels_are_read_when_the_run_starts(self) -> None:
        changes = self.jobs["changes"]
        self.assertEqual(changes["permissions"], {"contents": "read", "pull-requests": "read"})
        names = [step.get("name") for step in changes["steps"]]
        read = changes["steps"][names.index("Read the labels that ask for more suites")]
        classify_step = changes["steps"][names.index("Classify changed files")]
        self.assertLess(names.index(read["name"]), names.index(classify_step["name"]))
        self.assertEqual(read["if"], "github.event_name == 'pull_request'")
        # From the API, so a re-run sees a label added after the push; the
        # event payload of a re-run still lists the labels of the push.
        self.assertIn('"repos/$GITHUB_REPOSITORY/issues/$PULL_REQUEST/labels"', read["run"])
        self.assertNotIn("github.event.pull_request.labels", json.dumps(changes))
        # A failed read leaves no file, and no file runs every suite.
        self.assertIs(read["continue-on-error"], True)
        self.assertIn('> "$RUNNER_TEMP/labels.partial"', read["run"])
        self.assertIn('mv "$RUNNER_TEMP/labels.partial" "$RUNNER_TEMP/pull-request-labels"', read["run"])
        self.assertIn('--labels-file "$RUNNER_TEMP/pull-request-labels"', classify_step["run"])

    def test_main_and_the_merge_queue_run_every_suite(self) -> None:
        step = next(step for step in self.jobs["changes"]["steps"] if step.get("id") == "classify")
        not_a_pull_request, _, pull_request = step["run"].partition("exit 0")
        self.assertIn('"$GITHUB_EVENT_NAME" != "pull_request"', not_a_pull_request)
        for suite in (*classify.SUITES, *classify.CHECKS):
            with self.subTest(output=suite):
                self.assertIn(f"{suite}=true", not_a_pull_request)
        self.assertNotIn("--labels-file", not_a_pull_request)
        self.assertIn("--labels-file", pull_request)

    def test_a_rust_change_that_touches_web_runs_the_console_report(self) -> None:
        outputs = self.scenario("rust", ("ci-e2e",))
        result = classify.classify(["crates/temps-core/src/lib.rs", "web/src/App.tsx"], ("ci-e2e",))
        outputs.update({key: result[key] for key in classify.OUTPUTS})
        running = self.running(self.outcome(outputs))
        self.assertIn("e2e-ui", running)
        self.assertIn("e2e", running)

    def test_the_e2e_label_runs_the_blocking_smoke_suite_on_a_rust_change(self) -> None:
        self.assertIn("e2e", self.running(self.outcome(self.scenario("rust", ("ci-e2e",)))))

    def test_a_dockerfile_change_still_compiles_once(self) -> None:
        outputs = self.scenario("rust")
        for path in ("Dockerfile", "Cargo.lock", ".github/workflows/rust-tests.yml"):
            with self.subTest(path=path):
                result = classify.classify([path])
                outputs.update({key: result[key] for key in classify.OUTPUTS})
                running = self.running(self.outcome(outputs))
                self.assertNotIn("build-binary", running)
                self.assertIn("build-test-binaries", running)

    def test_the_merge_queue_and_main_run_every_job(self) -> None:
        outputs = dict.fromkeys(classify.OUTPUTS, "true")
        outputs.update({"tests": "all()", "docker_tests": "true", "release": "true"})
        self.assertEqual(self.running(self.outcome(outputs)), set(self.jobs) - self.VERDICT_JOBS)

    def test_release_is_false_on_pull_requests_and_true_otherwise(self) -> None:
        self.assertEqual(self.jobs["changes"]["outputs"]["release"], "${{ steps.classify.outputs.release }}")
        step = next(step for step in self.jobs["changes"]["steps"] if step.get("id") == "classify")
        self.assertIn("release=true", step["run"])
        self.assertIn('echo "release=false" >> "$GITHUB_OUTPUT"', step["run"])

    def test_a_change_out_of_reach_of_the_docker_tests_skips_their_e2e(self) -> None:
        outputs = self.scenario("rust-leaf", ("ci-full",))
        self.assertEqual(outputs["docker_tests"], "false")
        self.assertNotIn("package(=temps-providers)", outputs["tests"])
        outcome = self.outcome(outputs)
        self.assertEqual(
            self.running(outcome),
            set(self.jobs)
            - self.RELEASE_JOBS
            - self.VERDICT_JOBS
            - {"mariadb-pitr-e2e", "e2e-ui", self.PROTOBUF_JOB},
        )

    def test_docker_tests_archive_steps_follow_docker_tests(self) -> None:
        steps = {step.get("name"): step for step in self.jobs["build-test-binaries"]["steps"]}
        for name in ("Archive docker-tests test binaries", "Upload docker-tests archive"):
            with self.subTest(step=name):
                self.assertEqual(
                    steps[name].get("if"),
                    "needs.changes.outputs.docker_tests != 'false' && needs.changes.outputs.integration != 'false'",
                )

    def test_every_integration_group_runs_each_of_its_shards_once(self) -> None:
        # The matrix is groups x shards minus `exclude`, and an `include` entry
        # is added to every shard left of its group. A group whose `shards`
        # says 3 while only two survive would silently never run a third of
        # its tests; one with four surviving would run shard 4 of 3.
        job = self.jobs["integration-tests"]
        matrix = job["strategy"]["matrix"]
        entries = {entry["group"]: entry for entry in matrix["include"]}
        self.assertEqual(len(entries), len(matrix["include"]), "a group is described twice")
        self.assertEqual(list(entries), matrix["group"])
        for excluded in matrix["exclude"]:
            self.assertEqual(set(excluded), {"group", "shard"})
            self.assertIn(excluded["group"], entries)
            self.assertIn(excluded["shard"], matrix["shard"])
        for group, entry in entries.items():
            surviving = [
                shard
                for shard in matrix["shard"]
                if {"group": group, "shard": shard} not in matrix["exclude"]
            ]
            with self.subTest(group=group):
                self.assertIsInstance(entry["shards"], int)
                self.assertEqual(surviving, list(range(1, entry["shards"] + 1)))
                # An `include` entry that set `shard` would add a combination
                # of its own instead of describing the ones above.
                self.assertNotIn("shard", entry)
        run = next(step for step in job["steps"] if "cargo nextest run" in str(step.get("run", "")))
        self.assertIn(
            "--partition hash:${{ matrix.shard }}/${{ matrix.shards }}", " ".join(run["run"].split())
        )
        # Shards of one group must not overwrite each other's report.
        suffix = "${{ matrix.shards > 1 && format('-{0}', matrix.shard) || '' }}"
        self.assertEqual(job["env"]["GROUP_SHARD"], suffix)
        upload = next(step for step in job["steps"] if step.get("name") == "Upload JUnit report")
        self.assertEqual(upload["with"]["name"], "nextest-junit-${{ matrix.group }}${{ env.GROUP_SHARD }}")
        self.assertIn("matrix.shard", job["name"])

    def test_integration_groups_skip_every_step_without_their_archive(self) -> None:
        job = self.jobs["integration-tests"]
        self.assertIn("changes", self.needs(job))
        first, *rest = job["steps"]
        self.assertEqual(first["name"], "Decide whether this group runs")
        self.assertEqual(first["env"]["DOCKER_TESTS"], "${{ needs.changes.outputs.docker_tests }}")
        for step in rest:
            with self.subTest(step=step.get("name")):
                self.assertIn("env.GROUP_RUNS == 'true'", str(step.get("if", "")))

    def test_every_test_run_is_narrowed_retried_and_reported(self) -> None:
        for job_id in (*self.UNIT_GROUPS, "integration-tests"):
            steps = self.jobs[job_id]["steps"]
            # A matrix entry's filter, or the job's own (see the unit groups).
            group_filter = "matrix.filter" if self.is_matrix(self.jobs[job_id]) else "env.NEXTEST_FILTER"
            runs = [step for step in steps if "cargo nextest run" in str(step.get("run", ""))]
            names = [step.get("name") for step in steps]
            with self.subTest(job=job_id):
                self.assertEqual(len(runs), 1)
                command = " ".join(str(runs[0]["run"]).split())
                self.assertIn("--profile ci", command)
                self.assertIn("--no-tests=pass", command)
                self.assertIn(
                    f"-E '(${{{{ {group_filter} }}}}) and (${{{{ needs.changes.outputs.tests || 'all()' }}}})'",
                    command,
                )
                run_at = names.index(runs[0]["name"])
                self.assertLess(names.index("Serialise the tests CI has seen flake"), run_at)
                self.assertGreater(names.index("Report flaky tests"), run_at)
                self.assertGreater(names.index("Upload JUnit report"), run_at)
                self.assertEqual(
                    self.jobs[job_id]["permissions"], {"contents": "read", "actions": "read"}
                )

    def test_merge_queue_runs_every_test(self) -> None:
        workflow = self.WORKFLOW.read_text(encoding="utf-8")
        self.assertRegex(workflow, r"(?m)^  merge_group:$")
        affected_step = next(
            step for step in self.jobs["changes"]["steps"] if step.get("id") == "affected"
        )
        # Only pull requests are narrowed; merge_group and main print all().
        self.assertIn('"$GITHUB_EVENT_NAME" != "pull_request"', affected_step["run"])
        self.assertIn("'tests=all()' docker_tests=true", affected_step["run"])

    def test_consumers_never_wait_on_a_skipped_release_build(self) -> None:
        # With build-binary skipped, every binary consumer must still run on
        # the debug binary, and pick that artifact.
        for job_id in ("e2e", "e2e-ui", "scenario-e2e", "upgrade-test"):
            job = self.jobs[job_id]
            with self.subTest(job=job_id):
                self.assertIn("build-test-binaries", self.needs(job))
                self.assertEqual(
                    job["with"]["binary-artifact"],
                    "${{ needs.build-binary.result == 'success' && 'temps-binary-musl-fast' || 'temps-binary-debug' }}",
                )

    def test_changes_without_rust_run_only_the_jobs_that_can_see_them(self) -> None:
        for labels, table in (((), self.EXPECTED_RUNNING), (("ci-full",), self.EXPECTED_RUNNING_FULL)):
            for name, expected in table.items():
                with self.subTest(scenario=name, labels=labels):
                    running = self.running(self.outcome(self.scenario(name, labels)))
                    self.assertEqual(running, expected)
                    self.assertEqual(running & self.RUST_JOBS, set())

    def test_main_binary_is_reused_only_for_a_suite_that_runs(self) -> None:
        # The binary serves the console and CLI suites; without them, looking
        # one up would take a runner for nothing.
        for name, labels, expected in (
            ("web", (), False),
            ("web", ("ci-scenarios",), False),
            ("web", ("ci-e2e",), True),
            ("cli", (), False),
            ("cli", ("ci-e2e",), False),
            ("cli", ("ci-scenarios",), True),
            ("web+cli", ("ci-integration",), False),
            ("web+cli", ("ci-scenarios",), True),
        ):
            with self.subTest(scenario=name, labels=labels):
                running = self.running(self.outcome(self.scenario(name, labels)))
                self.assertEqual("build-binary" in running, expected)

    def test_required_checks_report_in_every_scenario(self) -> None:
        produced = {check: job_id for job_id in self.jobs for check in self.check_names(job_id)}
        for check in sorted(self.REQUIRED_CHECKS):
            self.assertIn(check, produced, f"no job in rust-tests.yml produces {check!r}")
        for name in self.SCENARIOS:
            unlabelled = self.outcome(self.scenario(name))
            for labels in self.LABEL_SETS:
                outcome = self.outcome(self.scenario(name, labels))
                for check in sorted(self.REQUIRED_CHECKS):
                    job_id = produced[check]
                    with self.subTest(scenario=name, labels=labels, check=check):
                        # No label changes what a required check does.
                        self.assertEqual(outcome[job_id], unlabelled[job_id])
                        if not self.is_matrix(self.jobs[job_id]):
                            continue  # skipped through `if:` reports success
                        self.assertEqual(
                            outcome[job_id],
                            "success",
                            f"{job_id} is a matrix job; skipping it means {check!r} never reports",
                        )

    def test_required_unit_groups_report_without_a_runner_when_skipped(self) -> None:
        # Only a job that is not a matrix, with a literal name, reports its
        # check when skipped. The three share one list of steps.
        shared = self.jobs[self.UNIT_GROUPS[0]]["steps"]
        for group in self.UNIT_GROUPS:
            job = self.jobs[group]
            with self.subTest(group=group):
                self.assertFalse(self.is_matrix(job))
                self.assertEqual(job["name"], f"Unit Tests ({group})")
                self.assertIn(job["name"], self.REQUIRED_CHECKS)
                self.assertEqual(self.condition(job), f"!cancelled() && {self.RUST_GATE}")
                self.assertEqual(job["env"]["NEXTEST_GROUP"], group)
                self.assertTrue(job["env"]["NEXTEST_FILTER"].strip())
                self.assertEqual(job["steps"], shared)
        for name in self.EXPECTED_RUNNING:
            outcome = self.outcome(self.scenario(name))
            with self.subTest(scenario=name):
                self.assertEqual({outcome[group] for group in self.UNIT_GROUPS}, {"skipped"})

    def test_a_failed_build_fails_the_required_unit_groups(self) -> None:
        # The groups run whenever Rust changed, whatever the build did: were
        # they skipped after a failed build, the required checks would pass.
        for group in self.UNIT_GROUPS:
            job = self.jobs[group]
            condition = self.condition(job)
            with self.subTest(group=group):
                self.assertIn("build-test-binaries", self.needs(job))
                self.assertNotIn("needs.build-test-binaries.result", condition)
                first = job["steps"][0]
                self.assertEqual(first["name"], "Require the test binaries")
                self.assertNotIn("if", first)
                self.assertEqual(
                    first["env"]["BUILD_TEST_BINARIES"], "${{ needs.build-test-binaries.result }}"
                )
                self.assertIn('"$BUILD_TEST_BINARIES" != success', first["run"])
                self.assertIn("exit 1", first["run"])

    def test_only_the_two_compile_jobs_can_move_to_another_runner(self) -> None:
        # A repository variable names the runner; unset, the job runs on the
        # image it was pinned to. No other job reads a variable for its
        # runner, so setting one cannot move a job nobody meant to move.
        movable = {
            "build-test-binaries": "${{ vars.CI_RUNNER_TEST_BUILD || 'ubuntu-24.04' }}",
            "build-binary": "${{ vars.CI_RUNNER_MUSL_BUILD || 'ubuntu-latest' }}",
        }
        for job_id, job in self.jobs.items():
            with self.subTest(job=job_id):
                if job_id in movable:
                    self.assertEqual(job["runs-on"], movable[job_id])
                    # Its output runs on x86-64 jobs, so a variable naming
                    # another architecture stops the job before it builds.
                    guard = job["steps"][0]
                    self.assertEqual(guard["if"], "runner.arch != 'X64'")
                    self.assertIn("exit 1", guard["run"])
                else:
                    self.assertNotIn("vars.", str(job.get("runs-on", "")))
        # The variable decides where a job runs and nothing else.
        workflow = self.WORKFLOW.read_text(encoding="utf-8")
        for variable in ("CI_RUNNER_TEST_BUILD", "CI_RUNNER_MUSL_BUILD"):
            with self.subTest(variable=variable):
                self.assertEqual(workflow.count(f"vars.{variable}"), 1)

    def test_cargo_check_takes_a_runner_only_to_fail(self) -> None:
        job = self.jobs["check"]
        self.assertEqual(job["name"], "Cargo Check")
        self.assertFalse(self.is_matrix(job))
        self.assertEqual(set(self.needs(job)), {"changes", "build-test-binaries", "clippy"})
        condition = self.condition(job)
        outputs = self.scenario("rust")
        results = {"changes": "success", "build-test-binaries": "success", "clippy": "success"}
        self.assertFalse(self.evaluate("check", condition, outputs, results))
        for failed in ("build-test-binaries", "clippy"):
            for result in ("failure", "cancelled", "skipped"):
                with self.subTest(failed=failed, result=result):
                    self.assertTrue(
                        self.evaluate("check", condition, outputs, {**results, failed: result})
                    )
        # Its one step fails unconditionally: the job has no passing run.
        (step,) = job["steps"]
        self.assertNotIn("if", step)
        self.assertEqual(step["run"].strip().splitlines()[-1].strip(), "exit 1")
        # Nothing to report when no Rust input changed.
        self.assertFalse(
            self.evaluate("check", condition, self.scenario("web"), {**results, "clippy": "skipped"})
        )

    def test_suites_without_a_required_check_start_after_the_unit_groups(self) -> None:
        outputs = dict.fromkeys(classify.OUTPUTS, "true")
        outputs.update({"tests": "all()", "docker_tests": "true", "release": "true"})
        for job_id in sorted(self.AFTER_UNIT_GROUPS):
            job = self.jobs[job_id]
            condition = self.condition(job)
            passed = dict.fromkeys(self.needs(job), "success")
            with self.subTest(job=job_id):
                self.assertNotIn(job.get("name"), self.REQUIRED_CHECKS)
                self.assertLessEqual(set(self.UNIT_GROUPS), set(self.needs(job)))
                self.assertTrue(self.evaluate(job_id, condition, outputs, passed))
                for group in self.UNIT_GROUPS:
                    self.assertFalse(
                        self.evaluate(job_id, condition, outputs, {**passed, group: "failure"}),
                        f"{job_id} must not start when {group} failed",
                    )
                # Skipped is not failed: without Rust changes there are no unit
                # groups to wait for (see EXPECTED_RUNNING for which suites run).
                skipped = {**passed, **dict.fromkeys(self.UNIT_GROUPS, "skipped")}
                self.assertTrue(self.evaluate(job_id, condition, outputs, skipped))
        # Everything else that reads the unit groups would be a new dependency
        # on them; list it above.
        readers = {
            job_id for job_id, job in self.jobs.items() if set(self.UNIT_GROUPS) & set(self.needs(job))
        }
        self.assertEqual(readers, self.AFTER_UNIT_GROUPS)

    def test_matrix_jobs_skipped_without_rust_changes_are_not_required(self) -> None:
        for name in self.EXPECTED_RUNNING:
            outcome = self.outcome(self.scenario(name))
            skipped = {
                job_id
                for job_id, job in self.jobs.items()
                if self.is_matrix(job) and outcome[job_id] == "skipped"
            }
            with self.subTest(scenario=name):
                self.assertEqual(skipped, self.SKIPPABLE_MATRIX_JOBS)

    def test_matrix_jobs_kept_without_rust_changes_skip_every_step(self) -> None:
        # Such a job runs although the builds it consumes were skipped, so any
        # ungated step would try to download an artifact that does not exist.
        for job_id, job in self.jobs.items():
            if not self.is_matrix(job) or self.NO_RUST not in self.condition(job):
                continue
            with self.subTest(job=job_id):
                conditions = [str(step.get("if", "")) for step in job["steps"]]
                self.assertIn(self.NO_RUST, conditions)
                # A step may add to the gate (`!cancelled() && <gate>`), never
                # offer an alternative to it.
                ungated = [
                    step.get("name", "<unnamed>")
                    for step, condition in zip(job["steps"], conditions)
                    if condition not in (self.RUST_GATE, self.NO_RUST)
                    and not (self.RUST_GATE in condition and "||" not in condition)
                ]
                self.assertEqual(ungated, [])

    def test_e2e_serves_the_checkouts_console_when_the_binary_is_reused(self) -> None:
        e2e = self.jobs["e2e"]
        self.assertEqual(
            e2e["with"]["console-from-source"],
            "${{ needs.build-binary.result != 'success' || needs.build-binary.outputs.reused-from != '' }}",
        )
        build = self.jobs["build-binary"]
        self.assertEqual(
            build["outputs"]["reused-from"], "${{ steps.binary-source.outputs.reused-from }}"
        )

    def test_build_binary_compiles_unless_a_binary_was_reused(self) -> None:
        steps = self.jobs["build-binary"]["steps"]
        names = [step.get("name") for step in steps]
        first_build = names.index("Free up disk space")
        upload = names.index("Upload temps binary")
        self.assertLess(names.index("Record binary source"), first_build)
        gate = "steps.binary-source.outputs.reused-from == ''"
        for step in steps[first_build:upload]:
            with self.subTest(step=step.get("name")):
                self.assertTrue(str(step.get("if", "")).startswith(gate))
        # The lookup runs only where reuse is sound: a pull request, no Rust.
        lookup = steps[names.index("Find a reusable main binary")]
        self.assertEqual(
            lookup["if"], "github.event_name == 'pull_request' && " + self.NO_RUST
        )
        self.assertNotIn("if", steps[upload])


class RepositoryContractTests(unittest.TestCase):
    """Pages under docs/ that CI reads must be listed in TEST_INPUT_DOCS."""

    EXCLUDED = {
        ".github/scripts/classify-ci-changes.py",
        ".github/scripts/test-classify-ci-changes.py",
    }
    # Scripts that read docs/ but run only in the `workflow-contracts` job, which
    # runs on every pull request, docs-only ones included (see
    # WorkflowWiringTests.ALWAYS). Editing the pages they read cannot skip them,
    # so those pages stay documentation.
    # test_ungated_readers_run_in_workflow_contracts keeps that true.
    UNGATED_JOB = "workflow-contracts"
    UNGATED_READERS = {
        "scripts/adr_index.py",
        "scripts/test_adr_index.py",
        "scripts/crate_map.py",
        "scripts/test_crate_map.py",
    }
    # A docs/ path not preceded by anything that would make it part of a longer
    # name. URLs are removed first, so temps.sh/docs/... links do not count.
    DOCS_REFERENCE = re.compile(r"(?<![A-Za-z0-9_.-])docs/[A-Za-z0-9_./-]*[A-Za-z0-9_]")
    URL = re.compile(r"https?://\S+")

    def tracked(self) -> list[str]:
        return [p for p in git(REPO_ROOT, "ls-files", "-z").split("\0") if p]

    def docs_read_by_ci(self) -> dict[str, set[str]]:
        tracked = self.tracked()
        docs_files = {p for p in tracked if p.startswith("docs/")}
        readers: dict[str, set[str]] = {}
        for path in tracked:
            if not path.startswith(("scripts/", ".github/")) or path in self.EXCLUDED | self.UNGATED_READERS:
                continue
            try:
                text = (REPO_ROOT / path).read_text(encoding="utf-8")
            except (UnicodeDecodeError, FileNotFoundError):
                continue
            for match in self.DOCS_REFERENCE.finditer(self.URL.sub(" ", text)):
                reference = match.group(0)
                prefix = reference.rstrip("/") + "/"
                for doc in docs_files:
                    if doc == reference or doc.startswith(prefix):
                        readers.setdefault(doc, set()).add(path)
        return readers

    def test_docs_read_by_ci_scripts_are_test_inputs(self) -> None:
        unlisted = {
            doc: sorted(readers)
            for doc, readers in self.docs_read_by_ci().items()
            if classify.is_documentation(doc)
        }
        self.assertEqual(
            unlisted,
            {},
            "these docs pages are read by CI scripts but would let a pull request "
            "skip CI; add them to TEST_INPUT_DOCS in classify-ci-changes.py",
        )

    def test_ungated_readers_run_in_workflow_contracts(self) -> None:
        dumped = subprocess.run(
            [
                "ruby",
                "-ryaml",
                "-rjson",
                "-e",
                "puts JSON.generate(YAML.safe_load(File.read(ARGV[0]), aliases: true)['jobs'])",
                str(WorkflowWiringTests.WORKFLOW),
            ],
            check=True,
            capture_output=True,
            text=True,
        ).stdout
        job = json.loads(dumped)[self.UNGATED_JOB]
        self.assertNotIn("if", job, f"{self.UNGATED_JOB} must run on every pull request")
        self.assertIn(self.UNGATED_JOB, WorkflowWiringTests.ALWAYS)
        commands = "\n".join(str(step.get("run", "")) for step in job.get("steps", []))
        for script in sorted(self.UNGATED_READERS):
            self.assertIn(f"python3 {script}", commands, f"{script} must run in {self.UNGATED_JOB}")

    def test_test_input_docs_exist(self) -> None:
        tracked = set(self.tracked())
        self.assertEqual(sorted(classify.TEST_INPUT_DOCS - tracked), [])


class StartersTriggerTests(unittest.TestCase):
    """Starters runs on a pull request only for a change to what it tests.

    It is not a required check, and the lockfile changes in about a third of
    all pull requests, so a lockfile trigger there spent four runners on
    changes that touch no preset. A dependency bump is still covered after the
    merge (the push to main) and every night.
    """

    WORKFLOW = REPO_ROOT / ".github" / "workflows" / "starters.yml"
    OWN_PATHS = ["crates/temps-presets/**", ".github/workflows/starters.yml"]
    DEPENDENCY_PATHS = ["Cargo.toml", "Cargo.lock"]

    @classmethod
    def setUpClass(cls) -> None:
        # Psych reads the bare key `on` as the boolean true, which JSON writes
        # as the string "true".
        dumped = subprocess.run(
            [
                "ruby",
                "-ryaml",
                "-rjson",
                "-e",
                "puts JSON.generate(YAML.safe_load(File.read(ARGV[0]), aliases: true))",
                str(cls.WORKFLOW),
            ],
            check=True,
            capture_output=True,
            text=True,
        ).stdout
        workflow = json.loads(dumped)
        cls.triggers = workflow.get("on", workflow.get("true"))

    def test_a_pull_request_runs_it_only_for_the_presets_and_the_workflow(self) -> None:
        self.assertEqual(self.triggers["pull_request"]["paths"], self.OWN_PATHS)

    def test_a_dependency_change_still_runs_it_on_main(self) -> None:
        self.assertEqual(self.triggers["push"]["branches"], ["main"])
        self.assertEqual(self.triggers["push"]["paths"], self.DEPENDENCY_PATHS + self.OWN_PATHS)

    def test_it_still_runs_every_night_and_on_request(self) -> None:
        self.assertEqual(len(self.triggers["schedule"]), 1)
        self.assertIn("workflow_dispatch", self.triggers)

    def test_the_paths_it_watches_exist(self) -> None:
        tracked = [p for p in git(REPO_ROOT, "ls-files", "-z").split("\0") if p]
        for pattern in self.DEPENDENCY_PATHS + self.OWN_PATHS:
            prefix = pattern.removesuffix("**")
            self.assertTrue(
                any(path == pattern or (pattern.endswith("**") and path.startswith(prefix)) for path in tracked),
                f"{pattern} matches no tracked file",
            )


if __name__ == "__main__":
    unittest.main()
