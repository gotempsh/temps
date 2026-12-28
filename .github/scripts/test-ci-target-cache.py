#!/usr/bin/env python3
# SPDX-FileCopyrightText: 2024-2026 Temps Contributors
# SPDX-License-Identifier: MIT OR Apache-2.0

"""Tests for ci-target-cache.py against throwaway git repositories."""

from __future__ import annotations

import contextlib
import importlib.util
import io
import json
import os
import re
import shutil
import subprocess
import tempfile
import unittest
from pathlib import Path

SCRIPTS = Path(__file__).resolve().parent
REPOSITORY = SCRIPTS.parent.parent
EMBEDDED_DIRECTORY = re.compile(r'include_dir!\("\$CARGO_MANIFEST_DIR/([^"]+)"\)')

spec = importlib.util.spec_from_file_location("ci_target_cache", SCRIPTS / "ci-target-cache.py")
assert spec is not None and spec.loader is not None
cache = importlib.util.module_from_spec(spec)
spec.loader.exec_module(cache)


def run(root: Path, *args: str) -> str:
    return subprocess.run(
        ["git", "-c", "user.name=Test", "-c", "user.email=test@example.invalid",
         "-c", "core.hooksPath=/dev/null", *args],
        cwd=root, check=True, capture_output=True, text=True,
    ).stdout.strip()


def write(root: Path, path: str, text: str) -> None:
    target = root / path
    target.parent.mkdir(parents=True, exist_ok=True)
    target.write_text(text, encoding="utf-8")


def artifact(name: str, fresh: bool, directory: str | None = None) -> str:
    location = f"path+file:///work/crates/{directory or name}"
    package_id = f"{location}#{name}@0.1.0" if directory else f"{location}#0.1.0"
    return json.dumps({"reason": "compiler-artifact", "package_id": package_id, "fresh": fresh})


class TargetCacheTests(unittest.TestCase):
    def setUp(self) -> None:
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        root = self.root = Path(self.temp.name)
        write(root, "Cargo.toml", '[workspace]\nmembers = ["crates/a", "crates/b"]\n')
        for name in ("a", "b"):
            write(root, f"crates/{name}/Cargo.toml", f'[package]\nname = "{name}"\nversion = "0.1.0"\n')
            write(root, f"crates/{name}/src/lib.rs", "pub fn f() {}\n")
        write(root, "crates/a/fixtures/sample.rs", "// not compiled\n")
        run(root, "init", "-q")
        run(root, "add", ".")
        run(root, "commit", "-qm", "base")
        self.base = run(root, "rev-parse", "HEAD")
        self.target = root / "target"

    def quietly(self, function, *args):
        with contextlib.redirect_stdout(io.StringIO()):
            return function(*args)

    def commit_change(self, path: str) -> None:
        write(self.root, path, "pub fn g() {}\n")
        run(self.root, "commit", "-qam", "change")

    def test_record_then_prepare_restamps_only_changed_files(self) -> None:
        self.quietly(cache.record, self.target, self.root)
        self.assertEqual(cache.recorded_commit(self.target), self.base)
        self.commit_change("crates/a/src/lib.rs")
        self.assertEqual(self.quietly(cache.prepare, self.target, self.root), self.base)
        changed = os.stat(self.root / "crates/a/src/lib.rs").st_mtime
        unchanged = os.stat(self.root / "crates/b/src/lib.rs").st_mtime
        self.assertEqual(unchanged, cache.OLD)
        self.assertGreater(changed, cache.OLD + 10**8)

    def test_prepare_restamps_directories_so_watching_build_scripts_stay_fresh(self) -> None:
        # cargo treats a directory named by `rerun-if-changed` as changed when
        # the directory itself is newer than the last build, and a checkout
        # creates every directory at checkout time.
        write(self.root, "crates/b/proto/v1/schema.proto", "message B {}\n")
        write(self.root, "crates/a/proto/v1/schema.proto", "message A {}\n")
        write(self.root, "crates/a/proto/v1/removed.proto", "message Gone {}\n")
        run(self.root, "add", ".")
        run(self.root, "commit", "-qm", "protos")
        self.quietly(cache.record, self.target, self.root)
        recorded = run(self.root, "rev-parse", "HEAD")
        # One file edited in a nested directory, one deleted, one added.
        write(self.root, "crates/a/src/nested/deep.rs", "pub fn deep() {}\n")
        run(self.root, "rm", "-q", "crates/a/proto/v1/removed.proto")
        run(self.root, "add", ".")
        run(self.root, "commit", "-qm", "change")

        self.assertEqual(self.quietly(cache.prepare, self.target, self.root), recorded)

        def mtime(path: str) -> float:
            return os.stat(self.root / path).st_mtime

        for untouched in ("crates/b", "crates/b/src", "crates/b/proto", "crates/b/proto/v1"):
            with self.subTest(directory=untouched):
                self.assertEqual(mtime(untouched), cache.OLD)
        # A deletion changes no remaining file, only its directory.
        for touched in ("crates", "crates/a", "crates/a/proto", "crates/a/proto/v1",
                        "crates/a/src", "crates/a/src/nested"):
            with self.subTest(directory=touched):
                self.assertGreater(mtime(touched), cache.OLD + 10**8)
        self.assertEqual(mtime("crates/a/proto/v1/schema.proto"), cache.OLD)

    def test_parent_directories_lists_every_level_but_the_root(self) -> None:
        self.assertEqual(
            cache.parent_directories(["a/b/c.rs", "a/d.rs", "top.rs"]),
            {"a", "a/b"},
        )

    def test_no_recorded_commit_leaves_checkout_times(self) -> None:
        before = os.stat(self.root / "crates/b/src/lib.rs").st_mtime
        directory = os.stat(self.root / "crates/b/src").st_mtime
        self.assertIsNone(self.quietly(cache.prepare, self.target, self.root))
        self.assertEqual(os.stat(self.root / "crates/b/src/lib.rs").st_mtime, before)
        self.assertEqual(os.stat(self.root / "crates/b/src").st_mtime, directory)

    def test_a_malformed_or_unknown_commit_leaves_checkout_times(self) -> None:
        self.target.mkdir()
        before = os.stat(self.root / "crates/b/src/lib.rs").st_mtime
        for recorded in ("not-a-sha; rm -rf /", "f" * 40):
            with self.subTest(recorded=recorded):
                (self.target / cache.STAMP).write_text(recorded, encoding="utf-8")
                self.assertIsNone(self.quietly(cache.prepare, self.target, self.root))
                self.assertEqual(os.stat(self.root / "crates/b/src/lib.rs").st_mtime, before)

    def test_rebuilt_packages_reads_both_package_id_forms(self) -> None:
        messages = Path(self.temp.name) / "messages.json"
        messages.write_text(
            "\n".join([
                artifact("a", fresh=False),
                artifact("b", fresh=True, directory="b-dir"),
                json.dumps({"reason": "compiler-artifact", "package_id": "registry+https://x#serde@1.0", "fresh": True}),
                "Compiling a",
            ]),
            encoding="utf-8",
        )
        self.assertEqual(cache.rebuilt_packages([messages]), ({"a"}, {"b"}))

    def test_verify_fails_when_a_changed_crate_was_reused(self) -> None:
        self.commit_change("crates/a/src/lib.rs")
        messages = Path(self.temp.name) / "messages.json"
        messages.write_text("\n".join([artifact("a", True), artifact("b", True)]), encoding="utf-8")
        self.assertEqual(self.quietly(cache.verify, self.base, [messages], self.root), 1)
        messages.write_text("\n".join([artifact("a", False), artifact("b", True)]), encoding="utf-8")
        self.assertEqual(self.quietly(cache.verify, self.base, [messages], self.root), 0)

    def test_verify_ignores_rust_files_cargo_does_not_compile(self) -> None:
        self.commit_change("crates/a/fixtures/sample.rs")
        messages = Path(self.temp.name) / "messages.json"
        messages.write_text("\n".join([artifact("a", True), artifact("b", True)]), encoding="utf-8")
        self.assertEqual(self.quietly(cache.verify, self.base, [messages], self.root), 0)


@unittest.skipUnless(shutil.which("cargo"), "needs cargo to build a throwaway workspace")
class SupersededOutputTests(unittest.TestCase):
    """Output that cargo cannot use again must not stay in target/ next to its
    replacement: that of another version, or of other dependencies."""

    def setUp(self) -> None:
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        # Resolved, because cargo reports real paths (macOS links /var).
        root = self.root = Path(self.temp.name).resolve()
        self.set_version("0.1.0-beta.1")
        # `app-core` starts with another member's name; `outside` stands for a
        # third-party crate, whose output has to stay.
        dependency = '[dependencies]\noutside = { path = "../../outside" }\n'
        for name in ("app", "app-core"):
            write(root, f"crates/{name}/Cargo.toml",
                  f'[package]\nname = "{name}"\nversion.workspace = true\nedition = "2021"\n{dependency}')
            write(root, f"crates/{name}/src/lib.rs", "pub fn f() { outside::f() }\n#[test]\nfn t() {}\n")
        write(root, "outside/Cargo.toml", '[package]\nname = "outside"\nversion = "1.0.0"\nedition = "2021"\n')
        write(root, "outside/src/lib.rs", "pub fn f() {}\n")
        write(root, ".gitignore", "/target\n")
        self.target = root / "target"
        self.build()
        run(root, "init", "-q")
        run(root, "add", ".")
        run(root, "commit", "-qm", "base")
        with contextlib.redirect_stdout(io.StringIO()):
            cache.record(self.target, root)

    def set_version(self, version: str) -> None:
        write(self.root, "Cargo.toml",
              '[workspace]\nresolver = "2"\nmembers = ["crates/*"]\nexclude = ["outside"]\n'
              f'[workspace.package]\nversion = "{version}"\n')

    def build(self) -> None:
        subprocess.run(["cargo", "test", "--no-run", "--workspace", "--all-targets", "--offline", "--quiet",
                        "--target-dir", str(self.target)], cwd=self.root, check=True, capture_output=True,
                       env={**os.environ, "CARGO_INCREMENTAL": "0"})

    def outputs(self, crate: str) -> set[str]:
        """The files built for the crates with this in their name.

        Searched in all of target/, because newer cargo versions arrange it
        differently, and this test runs with whichever one is installed.
        """
        files = {str(path.relative_to(self.target)) for path in self.target.rglob("*") if path.is_file()}
        return {path for path in files if crate in path}

    def prepare(self) -> str:
        printed = io.StringIO()
        with contextlib.redirect_stdout(printed):
            self.assertIsNotNone(cache.prepare(self.target, self.root))
        return printed.getvalue()

    def bump(self) -> None:
        self.set_version("0.1.0-beta.2")
        subprocess.run(["cargo", "update", "--workspace", "--offline", "--quiet"],
                       cwd=self.root, check=True, capture_output=True)
        run(self.root, "commit", "-qam", "bump")

    def test_a_new_version_replaces_the_old_outputs(self) -> None:
        workspace, third_party = self.outputs("app"), self.outputs("outside")
        self.assertTrue(workspace)
        self.assertTrue(third_party)
        self.bump()
        self.assertIn("0.1.0-beta.1, this one is 0.1.0-beta.2", self.prepare())
        self.assertEqual(self.outputs("app"), set())
        self.assertEqual(self.outputs("outside"), third_party)
        self.build()
        self.assertEqual(len(self.outputs("app")), len(workspace))
        self.assertEqual(self.outputs("outside"), third_party)

    def test_a_restored_build_without_cargos_marker_is_cleaned_too(self) -> None:
        self.bump()
        (self.target / "CACHEDIR.TAG").unlink()
        self.assertNotIn("failed", self.prepare())
        self.assertEqual(self.outputs("app"), set())

    def test_the_same_version_keeps_every_output(self) -> None:
        before = self.outputs("app")
        self.assertTrue(before)
        write(self.root, "crates/app/src/lib.rs", "pub fn g() {}\n")
        run(self.root, "commit", "-qam", "change")
        self.assertNotIn("removing", self.prepare())
        self.assertEqual(self.outputs("app"), before)

    def test_a_failed_clean_still_reuses_the_build(self) -> None:
        self.bump()
        (self.root / "Cargo.lock").unlink()  # --locked refuses to run without it
        self.assertIn("cargo clean failed", self.prepare())

    def test_a_marker_that_cannot_be_written_still_reuses_the_build(self) -> None:
        self.bump()
        marker = self.target / "CACHEDIR.TAG"
        marker.unlink()
        # A link to nowhere: it does not exist, and writing through it fails.
        marker.symlink_to(self.target / "missing" / "marker")
        self.assertIn("cargo clean failed", self.prepare())

    def test_a_new_dependency_replaces_the_outputs_of_every_crate_above_it(self) -> None:
        # `top` uses `middle`, which gets another dependency. `app` uses neither.
        manifest = '[package]\nname = "{0}"\nversion.workspace = true\nedition = "2021"\n[dependencies]\n{1}\n'
        write(self.root, "crates/middle/Cargo.toml", manifest.format("middle", ""))
        write(self.root, "crates/middle/src/lib.rs", "pub fn f() {}\n")
        write(self.root, "crates/top/Cargo.toml", manifest.format("top", 'middle = { path = "../middle" }'))
        write(self.root, "crates/top/src/lib.rs", "pub fn f() { middle::f() }\n#[test]\nfn t() {}\n")
        self.build()
        run(self.root, "add", ".")
        run(self.root, "commit", "-qm", "two more crates")
        with contextlib.redirect_stdout(io.StringIO()):
            cache.record(self.target, self.root)
        before = {crate: self.outputs(crate) for crate in ("app", "outside", "middle", "top")}
        write(self.root, "crates/middle/Cargo.toml",
              manifest.format("middle", 'outside = { path = "../../outside" }'))
        subprocess.run(["cargo", "update", "--workspace", "--offline", "--quiet"],
                       cwd=self.root, check=True, capture_output=True)
        run(self.root, "commit", "-qam", "dependency")

        self.assertIn("2 workspace crate(s) have other dependencies", self.prepare())

        self.assertEqual(self.outputs("middle"), set())
        self.assertEqual(self.outputs("top"), set())
        self.assertEqual(self.outputs("app"), before["app"])
        self.assertEqual(self.outputs("outside"), before["outside"])
        self.build()
        for crate in ("middle", "top"):
            self.assertEqual(len(self.outputs(crate)), len(before[crate]), crate)

    def test_a_lock_file_that_cannot_be_read_keeps_every_output(self) -> None:
        before = self.outputs("app")
        for lock in ("not a lock file [", '[[package]]\nname = "app"\n'):
            write(self.root, "Cargo.lock", lock)
            run(self.root, "commit", "-qam", "lock")
            self.assertNotIn("removing", self.prepare())
            self.assertEqual(self.outputs("app"), before)

    def test_a_relative_target_is_the_one_that_is_cleaned(self) -> None:
        self.bump()
        self.addCleanup(os.chdir, os.getcwd())
        os.chdir(self.root / "crates")
        self.target = Path("../target")
        self.prepare()
        self.assertEqual(self.outputs("app"), set())


class UntrackedEmbedTests(unittest.TestCase):
    """A restored build keeps build scripts fresh, so a script that writes into
    the checkout has to ask to run again when what it wrote is missing."""

    def embedded_directories(self) -> list[tuple[Path, str]]:
        found = []
        for source in run(REPOSITORY, "grep", "-l", "include_dir!(", "--", "*.rs").splitlines():
            crate = (REPOSITORY / source).parent
            while not (crate / "Cargo.toml").is_file():
                crate = crate.parent
            for directory in EMBEDDED_DIRECTORY.findall((REPOSITORY / source).read_text(encoding="utf-8")):
                found.append((crate, directory))
        return found

    def test_a_build_script_reruns_when_its_untracked_embed_is_missing(self) -> None:
        untracked = [
            (crate, directory)
            for crate, directory in self.embedded_directories()
            if not run(REPOSITORY, "ls-files", "--", str(crate / directory))
        ]
        # The console and the example plugins embed a `dist/` nothing tracks.
        self.assertGreaterEqual(len(untracked), 5, untracked)
        for crate, directory in untracked:
            script = (crate / "build.rs").read_text(encoding="utf-8")
            literal = f"cargo:rerun-if-changed={directory}/index.html"
            formatted = re.search(
                r'cargo:rerun-if-changed=\{\}",\s*dist_dir\s*\.join\("index\.html"\)', script
            )
            self.assertTrue(
                literal in script or formatted,
                f"{crate.relative_to(REPOSITORY)}/build.rs writes a placeholder into {directory}/ "
                "without watching it, so a restored build embeds a missing directory",
            )
            # Cargo compares a watched file with the time the script started,
            # so one written during the run looks changed on the next build.
            self.assertIn(
                "set_modified(",
                script,
                f"{crate.relative_to(REPOSITORY)}/build.rs must backdate the placeholder it writes, "
                "or the next build reruns the script and rebuilds the crate",
            )


if __name__ == "__main__":
    unittest.main()
