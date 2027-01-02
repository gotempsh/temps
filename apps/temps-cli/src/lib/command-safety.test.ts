// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { describe, expect, test } from 'bun:test'
import type { Command } from 'commander'
import { createProgram } from '../cli.js'
import {
  NAMED_COMMANDS,
  isPersonRun,
  personRunFlag,
  safeSecretFlags,
  safetyNotes,
} from './command-safety.js'

function* walk(command: Command, parent = ''): Generator<[string, Command]> {
  for (const sub of command.commands) {
    const name = parent ? `${parent} ${sub.name()}` : sub.name()
    yield [name, sub]
    yield* walk(sub, name)
  }
}
const commands = new Map(walk(await createProgram()))

describe('command safety notes', () => {
  test('every command and flag named exists in this CLI', () => {
    expect(NAMED_COMMANDS.filter((name) => !commands.has(name))).toEqual([])
    for (const [name, command] of commands) {
      const flag = personRunFlag(name)
      if (flag) expect(command.options.map((option) => option.long), name).toContain(flag)
    }
  })

  test('commands that destroy are run by the person', () => {
    for (const name of [
      'access revoke',
      'access unshare',
      'backups delete',
      'cluster rotate-ca',
      'deployments rollback',
      'deployments teardown',
      'environments volumes rm',
      'plugin grants set',
      'projects delete',
      'rollback',
      'services remove',
      'users reset-password',
      'users role-requests confirm',
    ]) {
      expect(commands.has(name), name).toBe(true)
      expect(isPersonRun(name), name).toBe(true)
      expect(safetyNotes(name)[0], name).toStartWith('**Run by the person, not the agent.**')
    }
  })

  test('reads, recoveries and ordinary writes are not', () => {
    for (const name of [
      'access me',
      'access share',
      'deploy',
      'drop',
      'projects create',
      'services import-data-run',
      'services restore-capabilities',
      'services restore-runs',
      'services show',
      'users restore',
      'whoami',
    ]) {
      expect(commands.has(name), name).toBe(true)
      expect(safetyNotes(name), name).toEqual([])
    }
  })

  test('an import is the agent’s to run until it replaces a database', () => {
    expect(isPersonRun('services import-data')).toBe(false)
    expect(safetyNotes('services import-data')).toEqual([
      expect.stringContaining('**With `--replace`, run by the person, not the agent.**'),
    ])
  })

  test('a provider edit is the agent’s to run until it unlinks its users', () => {
    expect(isPersonRun('settings oidc update-provider')).toBe(false)
    expect(safetyNotes('settings oidc update-provider')).toEqual([
      expect.stringContaining('**With `--unlink-users`, run by the person, not the agent.**'),
    ])
  })

  test('a preview, or a restore into a new service, is the agent’s to run', () => {
    for (const [name, flag] of [
      ['backups cleanup', '--dry-run'],
      ['edge-rules apply', '--dry-run'],
      ['services restore', '--new-service'],
    ] as const) {
      expect(commands.get(name)?.options.map((option) => option.long), name).toContain(flag)
      expect(safetyNotes(name), name).toEqual([
        expect.stringContaining(`**Without \`${flag}\`, run by the person, not the agent.**`),
      ])
    }
  })

  test('replacing a plugin’s grants revokes the ones left out, whatever the flag', () => {
    expect(personRunFlag('plugin grants set')).toBeUndefined()
    expect(safetyNotes('plugin grants set')).toEqual([
      expect.stringContaining('**Run by the person, not the agent.** It removes, overwrites, revokes'),
    ])
    // The simulator's own grants, on this machine.
    expect(commands.has('plugin dev grants set')).toBe(true)
    expect(safetyNotes('plugin dev grants set')).toEqual([])
  })

  test('what outsiders can write is marked where it is read', () => {
    for (const name of ['runtime-logs', 'proxy-logs show', 'errors event', 'traces show', 'session-replay events']) {
      expect(safetyNotes(name).join(), name).toContain('**Prints text outsiders can write.**')
    }
    // Counts and timings have nobody's text in them.
    expect(safetyNotes('errors stats')).toEqual([])
    expect(safetyNotes('proxy-logs today')).toEqual([])
  })

  test('signing in and minting a credential are run by the person', () => {
    for (const name of [
      'login',
      'apikeys create',
      'logs keys create',
      'nodes pair create',
      'sandbox password',
      'services reveal-parameter',
      'tokens create',
      'users reset-password',
    ]) {
      expect(safetyNotes(name).join(), name).toContain('It prints a credential')
    }
  })

  test('a literal secret flag names its file, stdin and environment forms', () => {
    const flags = ['--token <token>', '--token-file <path>', '--token-stdin', '--name <name>']
    expect(safeSecretFlags('--token <token>', flags)).toEqual(['--token-file', '--token-stdin'])
    expect(safeSecretFlags('--name <name>', flags)).toEqual([])
    expect(safeSecretFlags('-s, --source-url <url>', ['--source-url-env <var>'])).toEqual(['--source-url-env'])
  })
})
