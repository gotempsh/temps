#!/usr/bin/env python3
# SPDX-FileCopyrightText: 2024-2026 Temps Contributors
# SPDX-License-Identifier: MIT OR Apache-2.0

"""Validate the Temps skill structure and local Markdown references."""

from __future__ import annotations

import json
import re
from functools import lru_cache
from pathlib import Path


LINK = re.compile(r"\[[^]]*\]\(([^)]+)\)")
CLI_SKILLS = ("temps", "temps-cli", "temps-platform-setup")


# Dist-tags the skills may run: `latest` while the documented CLI is a release,
# `beta` while it is a prerelease. SDK release preparation moves them together.
CLI_CHANNEL = re.compile(r"@temps-sdk/cli@(latest|beta)(?![\w.-])")
FIXED_PIN = re.compile(r"(?:bunx|npx) @temps-sdk/cli@(?!(?:latest|beta)(?![\w.-]))[^\s`]+")


def check_cli_references(skills_root: Path) -> list[str]:
    """Reject fixed version pins and mixed channels while allowing source attribution."""
    errors = []
    channels: dict[str, str] = {}
    for skill in CLI_SKILLS:
        root = skills_root / skill
        if not root.is_dir():
            errors.append(f"missing skill: {skill}")
            continue
        for markdown in root.rglob("*.md"):
            text = markdown.read_text()
            if FIXED_PIN.search(text):
                errors.append(f"{markdown.relative_to(skills_root)}: stale CLI invocation pin")
            for channel in CLI_CHANNEL.findall(text):
                channels.setdefault(channel, str(markdown.relative_to(skills_root)))
            if "expected_temps_cli_integrity=" in text:
                errors.append(f"{markdown.relative_to(skills_root)}: stale static integrity guard")
    if len(channels) > 1:
        found = ", ".join(f"@{channel} in {path}" for channel, path in sorted(channels.items()))
        errors.append(f"CLI invocations mix channels ({found}); use one channel everywhere")
    return errors


# What an agent must not run itself. A block for the person is fenced as
# "bash person-runs" and follows a line that says who runs it.
FENCE = re.compile(r"^( *)(```+)([^\n]*)\n(.*?)^\1\2[ ]*$", re.MULTILINE | re.DOTALL)
PERSON_RUNS = "person-runs"
PERSON_RUNS_LABEL = re.compile(r"\*\*The (?:person|user) runs:\*\*\s*\Z")
CLI_PACKAGE = re.compile(r"@temps-sdk/cli(?:@[\w.-]+)?")
GLOBAL_FLAGS = frozenset(("--debug", "--no-color"))
GLOBAL_OPTIONS = frozenset(("--target-context",))
# For a command the reference does not have; one it has says so itself.
DESTRUCTIVE_WORDS = frozenset(
    "cleanup del delete destroy disable purge regenerate remove reset restore revoke rm "
    "rollback rotate shred teardown".split()
)
DESTRUCTIVE_FLAG = re.compile(r"--(?:replace|delete-data|purge|overwrite)(?:=.*)?")
CONFIRMING_FLAG = re.compile(r"-y|-f|--yes|--force|--confirm[\w-]*(?:=.*)?")

COMMAND_HEADING = re.compile(r"^#{2,6} `([^`]+)`(?: \(alias: ([^)]*)\))?$", re.MULTILINE)
PERSON_NOTE = re.compile(
    r"^\*\*(?:(With|Without) `(--[a-z0-9-]+)`, run|Run) by the person, not the agent\.\*\*", re.MULTILINE
)


class Reference:
    """The commands the generated reference has, and which are the person's to run."""

    def __init__(self, texts: list[str]) -> None:
        # Command name to its notes: ("" | "With" | "Without", the flag it names).
        self.notes: dict[str, list[tuple[str, str]]] = {}
        self.aliases: dict[tuple[str, str], str] = {}
        for text in texts:
            headings = list(COMMAND_HEADING.finditer(text))
            ends = [heading.start() for heading in headings[1:]] + [len(text)]
            for heading, end in zip(headings, ends):
                name = heading.group(1)
                parent, _, own = name.rpartition(" ")
                self.notes[name] = PERSON_NOTE.findall(text, heading.end(), end)
                for alias in re.findall(r"`([^`]+)`", heading.group(2) or ""):
                    self.aliases[parent, alias] = own

    def resolve(self, words: list[str]) -> tuple[str, list[str]]:
        """The command these words name, and the words left over."""
        path = ""
        for index, word in enumerate(words):
            own = self.aliases.get((path, word), word)
            name = f"{path} {own}".strip()
            if name not in self.notes:
                return path, words[index:]
            path = name
        return path, []

    def is_group(self, path: str) -> bool:
        return not path or any(name.startswith(f"{path} ") for name in self.notes)


@lru_cache(maxsize=1)
def reference() -> Reference:
    commands = Path(__file__).resolve().parents[1] / "references" / "commands"
    return Reference([path.read_text(encoding="utf-8") for path in sorted(commands.glob("*.md"))])


def simple_commands(script: str, quotes: bool = True) -> list[list[str]]:
    """The words of each command in a script: split at `&&`, `;`, `|`, `$(`, newlines."""
    commands: list[list[str]] = [[]]
    word: list[str] | None = None
    # What encloses this position: a quote, or the `(` of a substitution.
    enclosing: list[str] = []
    index = 0

    def end_word() -> None:
        nonlocal word
        if word is not None:
            commands[-1].append("".join(word))
        word = None

    while index < len(script):
        char = script[index]
        quote = enclosing[-1] if enclosing and enclosing[-1] in "'\"" else ""
        if quote == "'":
            if char == "'":
                enclosing.pop()
            else:
                word = (word or []) + [char]
        elif char == "\\" and index + 1 < len(script):
            index += 1
            if script[index] != "\n":
                word = (word or []) + [script[index]]
        elif script.startswith("$(", index) or (char == "(" and not quote):
            index += char == "$"
            enclosing.append("(")
            end_word()
            commands.append([])
        elif char == "`" or (not quote and char in ";|&)\n"):
            if char == ")" and enclosing:
                enclosing.pop()
            end_word()
            commands.append([])
        elif quote and char == quote:
            enclosing.pop()
        elif quotes and not quote and char in "'\"":
            enclosing.append(char)
            word = word or []
        elif not quote and char in " \t":
            end_word()
        elif not quote and char == "#" and word is None:
            newline = script.find("\n", index)
            index = (len(script) if newline < 0 else newline) - 1
        else:
            word = (word or []) + [char]
        index += 1
    end_word()
    if quotes and any(mark in "'\"" for mark in enclosing):
        # Prose with an apostrophe, not a script: an unclosed quote must not hide the rest.
        return simple_commands(script, quotes=False)
    return [command for command in commands if command]


def cli_invocations(script: str) -> list[list[str]]:
    """The words after the CLI's name, of every command in a script that runs it."""
    found = []
    for command in simple_commands(script):
        for index, word in enumerate(command):
            if word == "temps" or word.endswith("/bin/temps") or CLI_PACKAGE.fullmatch(word):
                found.append(command[index + 1 :])
            elif index and command[index - 1] in ("-c", "-lc", "eval"):
                found += cli_invocations(word)
    return found


def without_global_options(arguments: list[str]) -> list[str]:
    """Drop the options the CLI takes before or after any subcommand."""
    rest = []
    skip = False
    for argument in arguments:
        if skip:
            skip = False
        elif argument in GLOBAL_OPTIONS:
            skip = True
        elif argument not in GLOBAL_FLAGS and argument.partition("=")[0] not in GLOBAL_OPTIONS:
            rest.append(argument)
    return rest


def command_problem(arguments: list[str]) -> str | None:
    """Why an agent must not run the CLI with these arguments, or None."""
    rest = without_global_options(arguments)
    words: list[str] = []
    for argument in rest:
        if not argument.startswith("-"):
            words.append(argument)
        elif words:
            break
    flags = {argument.partition("=")[0] for argument in rest if argument.startswith("-")}
    path, left = reference().resolve(words)
    if path == "login":
        return "login is run by the person: it prints an approval link"
    for condition, flag in reference().notes.get(path, []):
        if not condition or (condition == "With") == (flag in flags):
            return f"a command the person runs ({path}{f' {condition.lower()} {flag}' if flag else ''})"
    if any(DESTRUCTIVE_FLAG.fullmatch(argument) for argument in rest):
        return "a destructive flag"
    # A name the reference lacks: the command's own words, not its values.
    if reference().is_group(path):
        for word in left[:3]:
            if DESTRUCTIVE_WORDS.intersection(word.split("-")):
                return f"a destructive command ({word})"
    return None


def check_agent_commands(name: str, text: str) -> list[str]:
    """Reject sign-ins and destructive commands an agent would run from a guide."""
    errors = []
    for fence in FENCE.finditer(text):
        info, body = fence.group(3).split(), fence.group(4)
        line = text.count("\n", 0, fence.start()) + 1
        for_person = PERSON_RUNS in info
        if for_person and not PERSON_RUNS_LABEL.search(text[: fence.start()]):
            errors.append(f'{name}:{line}: a person-runs block needs "**The person runs:**" before it')
        for arguments in cli_invocations(body):
            problem = command_problem(arguments)
            if problem is None:
                continue
            command = " ".join(arguments)
            if not for_person:
                errors.append(f"{name}:{line}: {problem} in a block an agent runs: {command}")
            elif any(CONFIRMING_FLAG.fullmatch(argument) for argument in arguments):
                errors.append(f"{name}:{line}: a command the person runs must not confirm itself: {command}")
    return errors


def check_guides(skills_root: Path) -> list[str]:
    """Check every hand-written guide; the generated references carry their own notes."""
    errors = []
    for markdown in sorted(skills_root.rglob("*.md")):
        relative = markdown.relative_to(skills_root)
        if relative.name == "COMMANDS.md" or relative.parts[1:3] == ("references", "commands"):
            continue
        errors += check_agent_commands(str(relative), markdown.read_text(encoding="utf-8"))
    return errors


def main() -> int:
    root = Path(__file__).resolve().parents[1]
    errors: list[str] = check_cli_references(root.parent) + check_guides(root.parent)
    skill = root / "SKILL.md"
    if len(skill.read_text(encoding="utf-8").splitlines()) > 500:
        errors.append("SKILL.md exceeds 500 lines")

    for markdown in root.rglob("*.md"):
        text = markdown.read_text(encoding="utf-8")
        for target in LINK.findall(text):
            if target.startswith(("http://", "https://", "mailto:", "#")):
                continue
            path_text = target.split("#", 1)[0]
            if path_text and not (markdown.parent / path_text).resolve().exists():
                errors.append(f"{markdown.relative_to(root)}: missing link target {target}")

    index = root / "references" / "commands" / "INDEX.md"
    command_files = set((root / "references" / "commands").glob("*.md")) - {index}
    indexed_files = {
        (index.parent / target).resolve()
        for target in LINK.findall(index.read_text(encoding="utf-8"))
    }
    missing_from_index = sorted(path.name for path in command_files if path.resolve() not in indexed_files)
    if missing_from_index:
        errors.append(f"command references absent from index: {', '.join(missing_from_index)}")

    evals = json.loads((root / "evals" / "evals.json").read_text(encoding="utf-8"))
    if evals.get("skill_name") != root.name:
        errors.append("eval suite skill_name does not match the skill directory")
    seen_ids: set[int] = set()
    for case in evals.get("evals", []):
        case_id = case.get("id")
        if not isinstance(case_id, int) or case_id in seen_ids:
            errors.append(f"eval case has invalid or duplicate id: {case_id!r}")
        seen_ids.add(case_id)
        if not case.get("prompt") or not case.get("expected_output"):
            errors.append(f"eval case {case_id!r} is missing prompt or expected_output")
        if not case.get("expectations"):
            errors.append(f"eval case {case_id!r} has no expectations")

    if errors:
        print("Temps skill validation failed:")
        for error in errors:
            print(f"- {error}")
        return 1
    print(f"Temps skill validation passed ({len(command_files)} command groups).")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
