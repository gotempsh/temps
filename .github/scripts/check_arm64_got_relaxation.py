#!/usr/bin/env python3
# SPDX-FileCopyrightText: 2024-2026 Temps Contributors
# SPDX-License-Identifier: MIT OR Apache-2.0

"""Fail when a linked AArch64 binary computes a wrong address after GOT relaxation.

GCC loads a variable's address from the global offset table (GOT) in two
instructions, and lets two paths share the second one:

        adrp x25, :got:var        // path A
        ldr  x0, [x25, :got_lo12:var]
        ...
        b.hi 2f                   // x25 still holds the GOT page
        ...
        adrp x25, :got:var        // path B
    2:  ldr  x25, [x25, :got_lo12:var]

LLD before 23 rewrites path B alone, to `adrp x25, var` / `add x25, x25,
:lo12:var` (https://github.com/llvm/llvm-project/issues/138254). Path A then
adds the variable's page offset to the GOT page and reads an unrelated pointer.
In AWS-LC that variable is the list of CPU features, so SHA-512 instructions ran
on Neoverse N1, which has none, in every build whose unrelated pointer had the
wrong bit set.

Whether a given build crashes is luck, and only on such a CPU. The rewritten
code is there in all of them, on any machine, so this looks for that: a direct
branch to the `add` of an `adrp`/`add` pair, taken while the register holds a
page of the GOT.

Usage: check_arm64_got_relaxation.py <binary>
"""

from __future__ import annotations

import struct
import sys
from array import array
from pathlib import Path
from typing import NamedTuple

EM_AARCH64 = 183
SHF_EXECINSTR = 0x4
SHT_NOBITS = 8
PAGE = 0xFFF
# How far back from a branch to look for the `adrp` that set the register.
LOOKBACK = 256


class Finding(NamedTuple):
    branch: int
    add: int
    register: int
    wrong: int
    intended: int


class Section(NamedTuple):
    name: str
    type: int
    flags: int
    address: int
    offset: int
    size: int


def sections(image: bytes) -> list[Section]:
    if image[:6] != b"\x7fELF\x02\x01":
        raise ValueError("not a 64-bit little-endian ELF file")
    if struct.unpack_from("<H", image, 18)[0] != EM_AARCH64:
        raise ValueError("not an AArch64 binary")
    table = struct.unpack_from("<Q", image, 40)[0]
    entry_size, count, names_index = struct.unpack_from("<HHH", image, 58)
    raw = [struct.unpack_from("<IIQQQQ", image, table + entry_size * i) for i in range(count)]
    if not raw:
        raise ValueError("no section headers, so the GOT cannot be located")
    names = raw[names_index][4]
    found = []
    for name, kind, flags, address, offset, size in raw:
        start = names + name
        text = image[start : image.index(b"\0", start)].decode()
        found.append(Section(text, kind, flags, address, offset, size))
    return found


def signed(value: int, bits: int) -> int:
    return value - (1 << bits) if value >> (bits - 1) else value


def is_adrp(word: int) -> bool:
    return word & 0x9F000000 == 0x90000000


def adrp_page(word: int, address: int) -> int:
    immediate = signed(((word >> 5) & 0x7FFFF) << 2 | ((word >> 29) & 3), 21)
    return (address & ~PAGE) + (immediate << 12)


def branch_offset(word: int) -> int | None:
    """Distance in instructions of a direct branch that is not a call."""
    if word & 0xFC000000 == 0x14000000:  # b
        return signed(word & 0x3FFFFFF, 26)
    if word & 0xFF000000 == 0x54000000 or word & 0x7E000000 == 0x34000000:  # b.cond, cbz, cbnz
        return signed((word >> 5) & 0x7FFFF, 19)
    if word & 0x7E000000 == 0x36000000:  # tbz, tbnz
        return signed((word >> 5) & 0x3FFF, 14)
    return None


def overwrites(word: int, register: int) -> bool:
    """Whether an instruction puts another value in the register."""
    if register < 19 and (word & 0xFC000000 == 0x94000000 or word & 0xFFFFFC1F == 0xD63F0000):
        return True  # a call does not preserve x0 to x18
    kind = (word >> 25) & 15
    first = word & 31 == register
    if kind & 0b1110 == 0b1000 or kind & 0b0111 == 0b0101:  # arithmetic, moves
        return first
    if kind & 0b0101 != 0b0100 or word >> 26 & 1:  # not a load or store of x registers
        return False
    if word & 0x3A000000 == 0x28000000:  # pairs
        return bool(word >> 22 & 1) and (first or (word >> 10) & 31 == register)
    if word & 0x3B000000 == 0x18000000 or word & 0x3B200C00 == 0x38200000:  # literals, atomics
        return first
    if word & 0x3A000000 == 0x38000000:
        return first and (word >> 22) & 3 != 0
    return first and bool(word >> 22 & 1)  # exclusive and acquiring loads


def scan(words: array, base: int, got: list[tuple[int, int]]) -> list[Finding]:
    """`got` holds the first and last page of every GOT section."""
    # `add xN, xN, #imm` directly after `adrp xN`.
    pairs = {
        i
        for i, word in enumerate(words)
        if word & 0xFFC00000 == 0x91000000
        and word & 31 == (word >> 5) & 31
        and i
        and words[i - 1] & 0x9F00001F == 0x90000000 | (word & 31)
    }
    findings = []
    for i, word in enumerate(words):
        # Every direct branch has bits 28..26 = 0b101; skip the rest quickly.
        if word & 0x1C000000 != 0x14000000:
            continue
        offset = branch_offset(word)
        if offset is None or i + offset not in pairs:
            continue
        target = i + offset
        register = words[target] & 31
        for j in range(i - 1, max(-1, i - LOOKBACK), -1):
            if is_adrp(words[j]) and words[j] & 31 == register:
                break
            if overwrites(words[j], register):
                j = -1
                break
        else:
            continue
        if j < 0:
            continue
        held = adrp_page(words[j], base + 4 * j)
        intended = adrp_page(words[target - 1], base + 4 * (target - 1))
        if held == intended or not any(low <= held <= high for low, high in got):
            continue
        low12 = (words[target] >> 10) & 0xFFF
        findings.append(
            Finding(base + 4 * i, base + 4 * target, register, held + low12, intended + low12)
        )
    return findings


def check(image: bytes) -> tuple[int, list[Finding]]:
    """The number of instructions read, and every wrong address computation."""
    listed = sections(image)
    got = [
        (section.address & ~PAGE, (section.address + section.size - 1) & ~PAGE)
        for section in listed
        if section.name in (".got", ".got.plt") and section.size
    ]
    read = 0
    findings: list[Finding] = []
    for section in listed:
        if not section.flags & SHF_EXECINSTR or section.type == SHT_NOBITS:
            continue
        words = array("I")
        words.frombytes(image[section.offset : section.offset + section.size // 4 * 4])
        if sys.byteorder == "big":
            words.byteswap()
        read += len(words)
        findings += scan(words, section.address, got)
    if not read:
        raise ValueError("no executable code found")
    return read, findings


def main(arguments: list[str]) -> int:
    if len(arguments) != 1:
        print(f"usage: {Path(__file__).name} <binary>", file=sys.stderr)
        return 2
    path = Path(arguments[0])
    try:
        read, findings = check(path.read_bytes())
    except (OSError, ValueError, struct.error) as error:
        print(f"::error::cannot check {path}: {error}", file=sys.stderr)
        return 2
    if not findings:
        print(f"{path}: {read} instructions, no wrong address after GOT relaxation")
        return 0
    for finding in findings:
        print(
            f"  branch at {finding.branch:#x} enters the add at {finding.add:#x} with a GOT page in "
            f"x{finding.register}: it computes {finding.wrong:#x} instead of {finding.intended:#x}"
        )
    print(
        f"::error::{path}: the linker made {len(findings)} code path(s) compute a wrong address "
        "(https://github.com/llvm/llvm-project/issues/138254). Link with -Wl,--no-relax."
    )
    return 1


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
