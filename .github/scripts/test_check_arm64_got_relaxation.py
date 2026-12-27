# SPDX-FileCopyrightText: 2024-2026 Temps Contributors
# SPDX-License-Identifier: MIT OR Apache-2.0

"""Test the ARM64 GOT relaxation check on small hand-assembled binaries."""

import contextlib
import io
import struct
import tempfile
import unittest
from pathlib import Path

import check_arm64_got_relaxation as checker

TEXT = 0x10000
GOT = 0x40000
VARIABLE = 0x900128
UNWIND = 0x1000000
FRAMES = 0x1100000
NOP = 0xD503201F
RET = 0xD65F03C0


def adrp(register, at, target):
    pages = ((target >> 12) - (at >> 12)) & 0x1FFFFF
    return 0x90000000 | (pages & 3) << 29 | (pages >> 2) << 5 | register


def add(register, target):
    return 0x91000000 | (target & 0xFFF) << 10 | register << 5 | register


def load(register, base, target):
    return 0xF9400000 | ((target & 0xFFF) >> 3) << 10 | base << 5 | register


def b_hi(at, target):
    return 0x54000008 | ((target - at) >> 2 & 0x7FFFF) << 5


def cbnz(register, at, target):
    return 0x35000000 | ((target - at) >> 2 & 0x7FFFF) << 5 | register


def tbnz(register, at, target):
    return 0x37000000 | ((target - at) >> 2 & 0x3FFF) << 5 | register


def b(at, target):
    return 0x14000000 | ((target - at) >> 2 & 0x3FFFFFF)


def unwind_table(functions):
    """`.eh_frame_hdr` and `.eh_frame` for functions given as (start, end) in words."""
    rows, frames = b"", b""
    for start, end in functions:
        entry, start, size = FRAMES + len(frames), TEXT + 4 * start, 4 * (end - start)
        rows += struct.pack("<ii", start - UNWIND, entry - UNWIND)
        frames += struct.pack("<IIiI", 12, 0, start - entry - 8, size)
    return b"\x01\x1b\x03\x3b" + struct.pack("<iI", 0, len(functions)) + rows, frames


def elf(words, machine=183, names_index=5, functions=None):
    """One function covers all the code unless `functions` says otherwise."""
    code = struct.pack(f"<{len(words)}I", *words)
    table, frames = unwind_table([(0, len(words))] if functions is None else functions)
    names = b"\0.text\0.got\0.eh_frame_hdr\0.eh_frame\0.shstrtab\0"
    table_at = 64 + len(code)
    frames_at = table_at + len(table)
    names_at = frames_at + len(frames)
    headers_at = names_at + len(names)
    header = b"\x7fELF\x02\x01\x01" + bytes(9)
    header += struct.pack(
        "<HHIQQQIHHHHHH", 3, machine, 1, 0, 0, headers_at, 0, 64, 0, 0, 64, 6, names_index
    )

    def section(name, kind, flags, address, offset, size):
        start = names.index(name + b"\0") if name else 0
        return struct.pack("<IIQQQQIIQQ", start, kind, flags, address, offset, size, 0, 0, 4, 0)

    return (
        header
        + code
        + table
        + frames
        + names
        + section(b"", 0, 0, 0, 0, 0)
        + section(b".text", 1, 0x6, TEXT, 64, len(code))
        + section(b".got", 1, 0x3, GOT, 0, 0x1000)
        + section(b".eh_frame_hdr", 1, 0x2, UNWIND, table_at, len(table))
        + section(b".eh_frame", 1, 0x2, FRAMES, frames_at, len(frames))
        + section(b".shstrtab", 3, 0, 0, names_at, len(names))
    )


def shared_load(second_pair, branch=b_hi, first_page=GOT + 0x698):
    """Two paths to one variable, the first entering the second pair halfway.

    `second_pair` builds the two instructions at the join from their address.
    """
    join = TEXT + 5 * 4
    return [
        adrp(25, TEXT, first_page),
        load(0, 25, GOT + 0x698),
        branch(TEXT + 2 * 4, join + 4),
        RET,
        NOP,
        *second_pair(join),
        RET,
    ]


def relaxed(at):
    return [adrp(25, at, VARIABLE), add(25, VARIABLE)]


def untouched(at):
    return [adrp(25, at, GOT + 0x698), load(25, 25, GOT + 0x698)]


class GotRelaxationTests(unittest.TestCase):
    def findings(self, words):
        read, findings, undecided = checker.check(elf(words))
        self.assertEqual(read, len(words))
        self.assertEqual(undecided, [])
        return findings

    def test_a_jump_into_a_rewritten_pair_is_found(self):
        self.assertEqual(
            self.findings(shared_load(relaxed)),
            [checker.Finding(TEXT + 8, TEXT + 24, 25, GOT + 0x128, VARIABLE)],
        )

    def test_every_kind_of_branch_is_followed(self):
        branches = {
            "b": b,
            "cbnz": lambda at, target: cbnz(0, at, target),
            "tbnz": lambda at, target: tbnz(0, at, target),
        }
        for name, branch in branches.items():
            with self.subTest(name):
                self.assertEqual(len(self.findings(shared_load(relaxed, branch))), 1)

    def test_a_backward_jump_is_found(self):
        words = [
            *relaxed(TEXT),
            RET,
            adrp(25, TEXT + 12, GOT),
            b(TEXT + 16, TEXT + 4),
        ]
        self.assertEqual([finding.branch for finding in self.findings(words)], [TEXT + 16])

    def test_an_untouched_pair_passes(self):
        self.assertEqual(self.findings(shared_load(untouched)), [])

    def test_a_shared_add_with_the_same_page_on_both_paths_passes(self):
        self.assertEqual(self.findings(shared_load(relaxed, first_page=VARIABLE)), [])

    def test_a_jump_to_the_start_of_a_rewritten_pair_passes(self):
        words = shared_load(relaxed)
        words[2] = b_hi(TEXT + 8, TEXT + 20)
        self.assertEqual(self.findings(words), [])

    def test_a_register_given_another_value_first_passes(self):
        others = {
            "the variable's address, loaded": load(25, 25, GOT + 0x698),
            "a restored pair": 0xA94167F8,  # ldp x24, x25, [sp, #16]
            "a move": 0xAA0003F9,  # mov x25, x0
            "an addition": add(25, 0x10),
        }
        for name, other in others.items():
            with self.subTest(name):
                words = shared_load(relaxed)
                words[1] = other
                self.assertEqual(self.findings(words), [])

    def test_instructions_that_only_read_the_register_do_not_hide_it(self):
        readers = {
            "a store": 0xF90023F9,  # str x25, [sp, #64]
            "a stored pair": 0xA90167F8,  # stp x24, x25, [sp, #16]
            "a compare": 0xEB19001F,  # cmp x0, x25
            "a call": 0x94000004,  # bl, which preserves x25
        }
        for name, reader in readers.items():
            with self.subTest(name):
                words = shared_load(relaxed)
                words[1] = reader
                self.assertEqual(len(self.findings(words)), 1)

    def test_a_page_set_long_before_the_branch_is_found(self):
        for distance in (254, 255, 256, 5000, 100_000):
            with self.subTest(distance):
                join = TEXT + 4 * (distance + 3)
                words = [adrp(25, TEXT, GOT), *[NOP] * distance]
                words += [b(TEXT + 4 * len(words), join + 4), RET, *relaxed(join), RET]
                self.assertEqual(len(self.findings(words)), 1)

    def skipped_pages(self, first, skipped):
        """Each skipped `adrp` stands closer to the branch than the one that runs."""
        return [
            adrp(25, TEXT, first),
            b(TEXT + 4, TEXT + 16),
            adrp(25, TEXT + 8, skipped),
            RET,
            b(TEXT + 16, TEXT + 24),
            adrp(25, TEXT + 20, VARIABLE),
            add(25, VARIABLE),
            RET,
        ]

    def test_only_code_that_runs_before_the_branch_counts(self):
        self.assertEqual(len(self.findings(self.skipped_pages(GOT, VARIABLE))), 1)
        self.assertEqual(self.findings(self.skipped_pages(VARIABLE, GOT)), [])

    def test_a_wrong_page_on_one_of_two_paths_is_found(self):
        words = [
            adrp(25, TEXT, GOT),
            cbnz(0, TEXT + 4, TEXT + 12),
            adrp(25, TEXT + 8, VARIABLE),
            b(TEXT + 12, TEXT + 24),
            RET,
            *relaxed(TEXT + 20),
            RET,
        ]
        self.assertEqual(len(self.findings(words)), 1)

    def undecided(self, words, functions=None):
        _, findings, undecided = checker.check(elf(words, functions=functions))
        self.assertEqual(findings, [])
        return [case.branch for case in undecided]

    def test_a_path_with_no_known_start_is_undecided(self):
        # Nothing sets x25, and only an indirect jump can lead here.
        words = [RET, b(TEXT + 4, TEXT + 16), RET, *relaxed(TEXT + 12), RET]
        self.assertEqual(self.undecided(words), [TEXT + 4])

    def test_a_register_never_set_in_the_function_passes(self):
        words = [NOP, b(TEXT + 4, TEXT + 16), RET, *relaxed(TEXT + 12), RET]
        self.assertEqual(self.undecided(words), [])

    def test_a_page_from_the_function_before_does_not_count(self):
        # The first function ends in a call that never returns.
        words = [adrp(25, TEXT, GOT), 0x94000004, b(TEXT + 8, TEXT + 20), RET, *relaxed(TEXT + 16)]
        self.assertEqual(self.undecided(words, [(0, 2), (2, 6)]), [])

    def test_a_page_set_before_code_moved_out_of_the_function_is_found(self):
        words = [adrp(25, TEXT, GOT), b_hi(TEXT + 4, TEXT + 20), *relaxed(TEXT + 8), RET]
        words += [b(TEXT + 20, TEXT + 12)]
        _, findings, _ = checker.check(elf(words, functions=[(0, 5), (5, 6)]))
        self.assertEqual([finding.branch for finding in findings], [TEXT + 20])

    def test_constants_between_functions_are_not_branches(self):
        # 0x428a2f98 and 0x23ef65cd, from the SHA-512 constants, are no instructions.
        constant = b(TEXT + 5 * 4, TEXT + 4)
        words = [*relaxed(TEXT), RET, 0x428A2F98, 0x23EF65CD, constant, NOP]
        self.assertEqual(self.undecided(words, [(0, 3), (6, 7)]), [])

    def test_code_that_no_function_covers_is_undecided(self):
        words = [*relaxed(TEXT), RET, NOP, NOP, b(TEXT + 5 * 4, TEXT + 4), NOP]
        self.assertEqual(self.undecided(words, [(0, 3), (6, 7)]), [TEXT + 20])

    def test_a_path_that_leaves_the_window_is_undecided(self):
        join = TEXT + 4 * (checker.WINDOW + 12)
        words = [adrp(25, TEXT, GOT), *[NOP] * (checker.WINDOW + 9)]
        words += [b(TEXT + 4 * len(words), join + 4), RET, *relaxed(join), RET]
        self.assertEqual(self.undecided(words), [join - 8])

    def test_exit_status_and_message(self):
        cases = [
            (elf([RET, b(TEXT + 4, TEXT + 16), RET, *relaxed(TEXT + 12)]), 2, "could not be decided"),
            (elf([NOP], names_index=6), 2, "the section names are missing"),
            (elf([NOP]).replace(b".eh_frame_hdr", b".other_table_"), 2, "no unwind table"),
            (elf([NOP]).replace(b"\x01\x1b\x03\x3b", b"\x01\x1b\x03\x3c"), 2, "table encoding"),
            (elf(shared_load(untouched)), 0, "no wrong address"),
            (elf(shared_load(relaxed)), 1, "Link with -Wl,--no-relax"),
            (elf([NOP], machine=62), 2, "not an AArch64 binary"),
            (b"not a binary", 2, "not a 64-bit little-endian ELF file"),
        ]
        for image, status, message in cases:
            with self.subTest(message), tempfile.TemporaryDirectory() as directory:
                path = Path(directory) / "temps"
                path.write_bytes(image)
                output = io.StringIO()
                with contextlib.redirect_stdout(output), contextlib.redirect_stderr(output):
                    self.assertEqual(checker.main([str(path)]), status)
                self.assertIn(message, output.getvalue())


if __name__ == "__main__":
    unittest.main()
