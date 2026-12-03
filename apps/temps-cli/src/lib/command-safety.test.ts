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
const commands = new Map(walk(createProgram()))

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
      'backups cleanup',
      'backups delete',
      'cluster rotate-ca',
      'deployments rollback',
      'deployments teardown',
      'environments volumes rm',
      'projects delete',
      'rollback',
      'services remove',
      'users reset-password',
    ]) {
      expect(commands.has(name), name).toBe(true)
      expect(isPersonRun(name), name).toBe(true)
      expect(safetyNotes(name)[0], name).toStartWith('**Run by the person, not the agent.**')
    }
  })

  test('reads, recoveries and ordinary writes are not', () => {
    for (const name of [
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

  test('a restore is the agent’s to run only into a new service', () => {
    expect(commands.get('services restore')?.options.map((option) => option.long)).toContain('--new-service')
    expect(safetyNotes('services restore')).toEqual([
      expect.stringContaining('**Without `--new-service`, run by the person, not the agent.**'),
    ])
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
    for (const name of ['login', 'apikeys create', 'tokens create', 'services reveal-parameter']) {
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
