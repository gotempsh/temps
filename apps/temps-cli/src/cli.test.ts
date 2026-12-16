// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

/**
 * The exit status is decided centrally (`utils/exit-status.ts`, `run()`), not
 * per command. These tests pin that mechanism and guard the commands against
 * the pattern that let failures exit 0: print a warning, then `return`.
 */

import { afterEach, beforeEach, describe, expect, spyOn, test } from 'bun:test'
import { Command } from 'commander'
import { readdirSync, readFileSync, statSync } from 'node:fs'
import { join, relative } from 'node:path'
import { run, UNFINISHED_COMMAND_MESSAGE } from './cli.js'
import { runWithApi } from './lib/mock-api.js'
import { registerDeployCommands } from './commands/deploy/index.js'
import { registerMonitorsCommands } from './commands/monitors/index.js'
import { registerScansCommands } from './commands/scans/index.js'
import { registerEnvSyncCommands } from './commands/env-sync/index.js'

describe('run()', () => {
  let stderr: string[]
  let spies: Array<{ mockRestore(): void }>
  beforeEach(() => {
    process.exitCode = 0
    stderr = []
    spies = [
      spyOn(console, 'error').mockImplementation((...args: unknown[]) => {
        stderr.push(args.join(' '))
      }),
      spyOn(process, 'exit').mockImplementation(((code?: number) => {
        throw new Error(`exit ${code}`)
      }) as typeof process.exit),
    ]
  })
  afterEach(() => {
    spies.forEach((spy) => spy.mockRestore())
    process.exitCode = 0
  })

  const program = (action: () => Promise<void>) => {
    const p = new Command()
    p.command('act').action(action)
    return p
  }

  test('an error thrown by a command exits 1', async () => {
    await expect(
      run(
        ['node', 'temps', 'act'],
        program(async () => {
          throw new Error('Deployment 42 could not be started')
        }),
      ),
    ).rejects.toThrow('exit 1')
    expect(stderr.join('\n')).toContain('Deployment 42 could not be started')
  })

  test('a command that finishes leaves the exit status alone and stops watching for an unfinished exit', async () => {
    const before = process.listenerCount('beforeExit')
    await run(
      ['node', 'temps', 'act'],
      program(async () => {}),
    )
    expect(process.listenerCount('beforeExit')).toBe(before)
    expect(process.exitCode).toBe(0)
  })

  test('a command still waiting when the process runs out of work exits 1, not 0', async () => {
    // What an unanswerable prompt does under Bun: the action's promise never
    // settles, the event loop empties, and the process would exit 0.
    const before = process.listenerCount('beforeExit')
    void run(
      ['node', 'temps', 'act'],
      program(() => new Promise<void>(() => {})),
    )
    await new Promise((resolve) => setTimeout(resolve, 0))
    expect(process.listenerCount('beforeExit')).toBe(before + 1)
    process.emit('beforeExit', 0)
    expect(process.exitCode).toBe(1)
    expect(stderr.join('\n')).toContain(UNFINISHED_COMMAND_MESSAGE)
    expect(process.listenerCount('beforeExit')).toBe(before)
  })
})

describe('failures in other commands exit non-zero', () => {
  const problem = (status: number, detail: string) =>
    Response.json({ title: 'Error', detail }, { status, headers: { 'content-type': 'application/problem+json' } })

  test('an invalid ID flag exits 1', async () => {
    const cases: Array<[(program: Command) => void, string[]]> = [
      [registerMonitorsCommands, ['monitors', 'list', '--project-id', 'abc']],
      [registerScansCommands, ['scans', 'show', '--id', 'abc']],
      [registerDeployCommands, ['deployments', 'pause', '-p', 'abc', '-d', '1']],
    ]
    for (const [register, argv] of cases) {
      const result = await runWithApi(register, argv, {})
      expect({ argv, exitCode: result.exitCode }).toEqual({ argv, exitCode: 1 })
      expect(result.requests).toEqual([])
    }
  })

  test('a resource the API does not have exits 1', async () => {
    const logs = await runWithApi(registerDeployCommands, ['deployments', 'logs', '-p', 'web'], {
      'GET /projects/by-slug/web': problem(404, 'Project web not found'),
    })
    expect(logs.exitCode).toBe(1)

    const pull = await runWithApi(registerEnvSyncCommands, ['env:pull', '-p', 'web', '--environment', 'staging'], {
      'GET /projects/by-slug/web': { id: 7, slug: 'web', name: 'web' },
      'GET /projects/7/environments': [{ id: 2, name: 'production' }],
      'GET /projects/7/env-vars': [],
    })
    expect(pull.exitCode).toBe(1)
  })
})

describe('commands report failures through the central helpers', () => {
  const root = join(import.meta.dir)
  const sources = (dir: string): string[] =>
    readdirSync(dir).flatMap((name) => {
      const path = join(dir, name)
      if (statSync(path).isDirectory()) return sources(path)
      return /\.tsx?$/.test(name) && !/\.test\.tsx?$/.test(name) ? [path] : []
    })
  const files = [...sources(join(root, 'commands')), ...sources(join(root, 'lib'))]

  const offenders = (pattern: RegExp): string[] =>
    files.flatMap((file) => {
      const text = readFileSync(file, 'utf8')
      return [...text.matchAll(pattern)].map((m) => {
        const line = text.slice(0, m.index).split('\n').length
        return `${relative(root, file)}:${line}: ${m[0].split('\n')[0]?.trim()}`
      })
    })

  test('no command gives up with warning() and a return, which exits 0', () => {
    // `warning()` leaves the exit status alone; a command that stops because a
    // flag is invalid or a resource is missing uses `failure()` (exit 1).
    const giveUp =
      /(?<![\w.])warning\(\s*[`'"](?:Invalid |No project specified|Provide |Pass |[^`'"\n]* not found)[^\n]*\)\s*\n\s*return\b/g
    expect(offenders(giveUp)).toEqual([])
  })

  test('a declined confirmation goes through cancelled(), which exits 1', () => {
    const declined = /(?<![\w.])(?:info|warning|console\.log)\(\s*[`'"](?:Cancelled|Aborted)\b/g
    expect(offenders(declined)).toEqual([])
  })
})
