# SPDX-FileCopyrightText: 2024-2026 Temps Contributors
# SPDX-License-Identifier: MIT OR Apache-2.0

import tempfile
import unittest
from pathlib import Path

import image_pins
from image_pins import PinError, Pin, check_copies, parse, registry_of, update, verify

OLD = "sha256:" + "a" * 64
NEW = "sha256:" + "b" * 64
BOTH = {
    "manifests": [
        {"digest": "amd64", "platform": {"os": "linux", "architecture": "amd64"}},
        {"digest": "arm64", "platform": {"os": "linux", "architecture": "arm64"}},
        {"digest": "none", "platform": {"os": "unknown", "architecture": "unknown"}},
    ]
}
AMD64_ONLY = {"manifests": BOTH["manifests"][:1]}


def table(*rows: str) -> str:
    return "macro\n\npins! {\n" + "\n".join(rows) + "\n}\n"


TAGGED = f'    DB = Service "example/db": "1" @ "{OLD}", "A database";'
BY_DIGEST = f'    TOOL = Helper "ghcr.io/example/tool" @ "{OLD}", "A tool";'


class ParseTests(unittest.TestCase):
    def test_reads_tagged_and_digest_only_images(self):
        self.assertEqual(
            parse(table("    // a comment", TAGGED, BY_DIGEST)),
            [Pin("DB", "example/db", "1", OLD), Pin("TOOL", "ghcr.io/example/tool", None, OLD)],
        )

    def test_a_line_it_cannot_read_is_an_error(self):
        for row in (TAGGED.replace(";", ""), TAGGED.replace(OLD, "sha256:abc"), "    nonsense"):
            with self.subTest(row=row), self.assertRaises(PinError):
                parse(table(TAGGED, row))

    def test_the_committed_table_is_readable(self):
        self.assertGreater(len(parse((image_pins.ROOT / image_pins.TABLE).read_text())), 10)


class RegistryTests(unittest.TestCase):
    def test_resolves_the_registry_as_docker_does(self):
        self.assertEqual(registry_of("mongo"), ("registry-1.docker.io", "library/mongo"))
        self.assertEqual(registry_of("example/db"), ("registry-1.docker.io", "example/db"))
        self.assertEqual(registry_of("ghcr.io/a/b"), ("ghcr.io", "a/b"))


class VerifyTests(unittest.TestCase):
    def problems(self, answer):
        return verify([Pin("DB", "example/db", "1", OLD)], fetch=answer)

    def test_accepts_an_index_for_both_architectures(self):
        self.assertEqual(self.problems(lambda repo, ref: (ref, BOTH)), [])

    def test_refuses_a_missing_architecture_or_a_single_platform_manifest(self):
        self.assertIn("linux/arm64", self.problems(lambda *_: (OLD, AMD64_ONLY))[0])
        self.assertIn("linux/amd64, linux/arm64", self.problems(lambda *_: (OLD, {"layers": []}))[0])

    def test_refuses_an_index_whose_image_for_one_architecture_is_gone(self):
        def answer(_repo, reference):
            if reference == "arm64":
                raise PinError("the registry answered 404")
            return reference, BOTH

        self.assertIn("linux/arm64, but not its image", self.problems(answer)[0])

    def test_reports_a_digest_the_registry_does_not_have(self):
        def gone(*_):
            raise PinError("the registry answered 404")

        self.assertIn("404", self.problems(gone)[0])


class UpdateTests(unittest.TestCase):
    def test_moves_only_the_tag_that_changed(self):
        other = TAGGED.replace("DB", "OTHER").replace("example/db", "example/other")
        answers = {"example/db": NEW, "example/other": OLD}
        source, changes = update(
            table(TAGGED, other, BY_DIGEST), fetch=lambda repo, ref: (answers[repo], BOTH)
        )
        self.assertEqual(
            [pin.digest for pin in parse(source)], [NEW, OLD, OLD]
        )
        self.assertEqual(changes, [f"example/db:1: {OLD} -> {NEW}"])

    def test_refuses_to_pin_an_image_without_arm64(self):
        with self.assertRaisesRegex(PinError, "arm64"):
            update(table(TAGGED), fetch=lambda *_: (NEW, AMD64_ONLY))


class CopyTests(unittest.TestCase):
    def test_a_file_that_repeats_another_digest_is_reported(self):
        path, repo = next(iter(image_pins.COPIES.items()))
        with tempfile.TemporaryDirectory() as root:
            copy = Path(root) / path
            copy.parent.mkdir(parents=True)
            pins = [Pin("M", repo, None, OLD)]
            copy.write_text(f"const A = '{repo}@{OLD}'")
            self.assertEqual(check_copies(pins, Path(root)), [])
            copy.write_text(f"const A = '{repo}@{NEW}'")
            self.assertIn(NEW, check_copies(pins, Path(root))[0])
            copy.write_text("")
            self.assertIn("found none", check_copies(pins, Path(root))[0])


if __name__ == "__main__":
    unittest.main()
