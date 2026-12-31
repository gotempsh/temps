// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterAll, describe, expect, test } from 'bun:test'
import { mkdtempSync, rmSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import { runWithApi } from '../../lib/mock-api.js'
import { registerMonitorsEndpoints } from './endpoints.js'

const dir = mkdtempSync(join(tmpdir(), 'temps-monitors-test-'))
afterAll(() => rmSync(dir, { recursive: true, force: true }))

const UNSAVED = 'Monitor 5 was saved without --failure-threshold 3'

/** `monitors update 5 ...` against a server that answers with `monitor`. */
function update(argv: string[], monitor: Record<string, unknown>) {
  return runWithApi(registerMonitorsEndpoints, ['monitors', 'update', '5', ...argv], {
    'PATCH /monitors/5': { id: 5, name: 'API', ...monitor },
  })
}

describe('monitors update --failure-threshold', () => {
  test('succeeds when the server answers with the threshold sent', async () => {
    const run = await update(['--failure-threshold', '3'], { failure_threshold: 3 })
    expect(run.error).toBeUndefined()
    expect(run.bodies.map(({ body }) => body)).toEqual([{ failure_threshold: 3 }])
    expect(run.exitCode).toBe(0)
    expect(run.stderr).not.toContain('was saved without')
  })

  test('fails against a server that predates thresholds and ignores the field', async () => {
    const file = join(dir, 'monitor.json')
    await Bun.write(file, JSON.stringify({ name: 'API', failure_threshold: 3 }))
    for (const argv of [
      ['--name', 'API', '--failure-threshold', '3'],
      ['--set', 'failure_threshold=3'],
      ['--from-file', file],
    ]) {
      const run = await update(argv, {})
      expect(run.exitCode).not.toBe(0)
      expect(run.stderr).toContain(UNSAVED)
      expect(run.stderr).toContain('does not support failure thresholds')
    }
  })

  test('--json still prints the monitor alone on stdout', async () => {
    const run = await update(['--failure-threshold', '3', '--json'], {})
    expect(JSON.parse(run.stdout)).toEqual({ id: 5, name: 'API' })
    expect(run.exitCode).not.toBe(0)
    expect(run.stderr).toContain(UNSAVED)
  })

  test('says nothing about the threshold when none was sent', async () => {
    const run = await update(['--name', 'API'], {})
    expect(run.exitCode).toBe(0)
    expect(run.stderr).not.toContain('was saved without')
  })
})
