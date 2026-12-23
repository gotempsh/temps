#!/usr/bin/env python3
# SPDX-FileCopyrightText: 2024-2026 Temps Contributors
# SPDX-License-Identifier: MIT OR Apache-2.0

import tempfile
import unittest
from pathlib import Path
from validate_skill import (
    CLI_SKILLS,
    Reference,
    check_agent_commands,
    check_cli_references,
    check_guides,
    cli_invocations,
)


class CliReferenceTests(unittest.TestCase):
    def test_latest_and_source_attribution_are_allowed_but_fixed_invocations_fail(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            for skill in CLI_SKILLS:
                (root / skill).mkdir()
                (root / skill / 'SKILL.md').write_text(
                    'Generated from: @temps-sdk/cli@1.2.3\nbunx @temps-sdk/cli@latest --help')
            self.assertEqual(check_cli_references(root), [])
            (root / 'temps/SKILL.md').write_text('npx @temps-sdk/cli@1.2.3 --help')
            self.assertEqual(len(check_cli_references(root)), 1)

    def test_beta_is_allowed_but_mixing_channels_fails(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            for skill in CLI_SKILLS:
                (root / skill).mkdir()
                (root / skill / 'SKILL.md').write_text(
                    'Generated from: @temps-sdk/cli@0.2.0-beta.1\nbunx @temps-sdk/cli@beta --help')
            self.assertEqual(check_cli_references(root), [])
            (root / 'temps/SKILL.md').write_text('npx @temps-sdk/cli@latest --help')
            errors = check_cli_references(root)
            self.assertEqual(len(errors), 1)
            self.assertIn('mix channels', errors[0])
            (root / 'temps/SKILL.md').write_text('npx @temps-sdk/cli@beta.1 --help')
            self.assertIn('stale CLI invocation pin', check_cli_references(root)[0])

    def test_checked_in_skills(self):
        self.assertEqual(check_cli_references(Path(__file__).resolve().parents[2]), [])


CLI = 'bunx @temps-sdk/cli@beta'


def block(command, info='bash', label=''):
    return f'{label}\n\n```{info}\n{command}\n```\n'


class AgentCommandTests(unittest.TestCase):
    def test_an_agent_is_never_given_a_sign_in_or_a_destructive_command(self):
        for command in (
            f'{CLI} login https://temps.example.com --context prod --no-wait',
            f'TEMPS_NO_BROWSER=1 {CLI} login "$console_url"',
            'npx @temps-sdk/cli@latest --target-context prod projects delete --id 3',
            f'{CLI} --target-context prod services import-data \\\n  --id 7 --target shop --replace',
            f'{CLI} --target-context prod services restore --id 7 --backup-id 9 --yes',
            f'{CLI} --target-context prod deployments teardown -p shop',
            f'{CLI} --target-context prod cluster rotate-ca',
            'temps rollback --to 456',
            # Options before the command, and between its words.
            'temps --target-context=prod projects delete --id 3',
            'temps --debug login https://temps.example.com',
            'temps --no-color --target-context prod projects --debug delete --id 3',
            # Not the first command of its line.
            'temps whoami && temps login https://temps.example.com',
            f'{CLI} whoami || {CLI} login https://temps.example.com',
            'temps whoami; temps projects delete --id 3',
            'temps projects list --json | xargs -n1 temps projects delete --id',
            'link="$(temps login https://temps.example.com --no-wait)"',
            'echo `temps login https://temps.example.com`',
            "bash -lc 'temps projects delete --id 3'",
            # Other ways to start the CLI.
            'bunx --bun @temps-sdk/cli projects delete --id 3',
            '~/.local/bin/temps projects delete --id 3',
            # An alias, and commands only the reference marks.
            'temps project rm --id 3',
            'temps blob disable',
            'temps kv disable --yes',
            'temps logs keys create --name collector',
            'temps plugin grants set sample --grant events_read',
            'temps edge-rules apply --project-id 12 --file rules.json',
            'temps errors comment 3 --delete',
            # A command the reference does not have.
            'temps widgets delete --id 3',
            # An apostrophe in prose hides nothing after it.
            "Don't run this:\ntemps projects delete --id 3",
        ):
            with self.subTest(command):
                self.assertEqual(len(check_agent_commands('x.md', block(command))), 1)

    def test_indented_blocks_are_checked(self):
        text = f'1. Do it:\n\n   ```bash\n   {CLI} projects delete --id 3\n   ```\n'
        self.assertEqual(len(check_agent_commands('x.md', text)), 1)

    def test_the_person_may_be_given_one_that_still_asks(self):
        command = f'{CLI} --target-context prod services import-data --id 7 --target shop --replace'
        label = '**The person runs:**'
        self.assertEqual(check_agent_commands('x.md', block(command, 'bash person-runs', label)), [])
        for flag in ('--yes', '-y', '--force', '--confirm-target shop'):
            with self.subTest(flag):
                errors = check_agent_commands('x.md', block(f'{command} {flag}', 'bash person-runs', label))
                self.assertEqual(len(errors), 1)
                self.assertIn('must not confirm itself', errors[0])

    def test_the_marker_needs_the_words_a_reader_sees(self):
        command = f'{CLI} login https://temps.example.com'
        errors = check_agent_commands('x.md', block(command, 'bash person-runs'))
        self.assertEqual(len(errors), 1)
        self.assertIn('The person runs', errors[0])

    def test_reads_and_ordinary_writes_are_allowed(self):
        for command in (
            f'{CLI} --target-context prod whoami --json',
            f'{CLI} --target-context prod services import-data --id 7 --target new --source-url-env SRC',
            f'{CLI} --target-context prod services restore --id 7 --backup-id 9 --new-service copy --yes',
            f'{CLI} --target-context prod services restore-capabilities --id 7',
            f'{CLI} --target-context prod projects create --name delete-me -y',
            f'{CLI} mcp remove claude-code',
            f'{CLI} --target-context prod drop "$dir"',
            f'{CLI} --target-context prod edge-rules apply --project-id 12 --file rules.json --dry-run',
            f'{CLI} --target-context prod backups cleanup --dry-run --json',
            f'{CLI} --target-context prod plugin grants get sample',
            'temps plugin dev grants set --session authoring --clear',
            'temps projects list # then temps projects delete',
            'temps projects show delete',
            "echo 'temps login is for the person'",
            'bunx skills add gotempsh/temps --skill temps && cd temps && rm -rf dist',
        ):
            with self.subTest(command):
                self.assertEqual(check_agent_commands('x.md', block(command)), [])

    def test_a_script_is_split_into_its_commands(self):
        self.assertEqual(
            cli_invocations('A=1 temps whoami --json \\\n  --debug | jq . && temps "a b" \'c;d\' # temps x\n'),
            [['whoami', '--json', '--debug'], ['a b', 'c;d']],
        )

    def test_the_reference_says_which_commands_are_the_persons(self):
        reference = Reference([
            '## `kv` (alias: `k`)\n\n### `kv disable` (alias: `off`, `stop`)\n\n'
            '**Run by the person, not the agent.** It removes.\n\n### `kv apply`\n\n'
            '**Without `--dry-run`, run by the person, not the agent.** It then removes.\n\n### `kv get`\n'
        ])
        self.assertEqual(reference.resolve(['k', 'off', 'x']), ('kv disable', ['x']))
        self.assertEqual(reference.notes['kv disable'], [('', '')])
        self.assertEqual(reference.notes['kv apply'], [('Without', '--dry-run')])
        self.assertEqual(reference.notes['kv get'], [])

    def test_checked_in_guides(self):
        self.assertEqual(check_guides(Path(__file__).resolve().parents[2]), [])


if __name__ == '__main__':
    unittest.main()
