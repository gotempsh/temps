// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { test, expect, describe } from 'bun:test'
import { applyEnvVariables, type EnvImportApi } from './env-var-import.js'

const refused = {
  error: {
    type: 'about:blank',
    title: 'Invalid environment variable',
    status: 400,
    detail: 'key "A B" is not a valid environment variable name',
  },
}

function api(overrides: Partial<EnvImportApi> = {}): EnvImportApi & { calls: string[] } {
  const calls: string[] = []
  return {
    calls,
    create: async key => {
      calls.push(`create ${key}`)
      return {}
    },
    update: async (id, key) => {
      calls.push(`update ${id} ${key}`)
      return {}
    },
    ...overrides,
  }
}

describe('applyEnvVariables', () => {
  test('a create the server refuses is counted as failed, not created', async () => {
    const failures: string[] = []
    const counts = await applyEnvVariables(
      { 'A B': 'prod', NODE_ENV: 'production' },
      [],
      false,
      api({ create: async key => (key === 'A B' ? refused : {}) }),
      message => failures.push(message),
    )
    expect(counts).toEqual({ created: 1, updated: 0, skipped: 0, failed: 1 })
    expect(failures).toEqual([
      'Failed to create A B: key "A B" is not a valid environment variable name',
    ])
  })

  test('an update the server refuses is counted as failed, not updated', async () => {
    const failures: string[] = []
    const counts = await applyEnvVariables(
      { API_URL: 'x' },
      [{ id: 7, key: 'API_URL' }],
      true,
      api({ update: async () => refused }),
      message => failures.push(message),
    )
    expect(counts).toEqual({ created: 0, updated: 0, skipped: 0, failed: 1 })
    expect(failures[0]).toStartWith('Failed to update API_URL:')
  })

  test('a thrown error is counted as failed', async () => {
    const failures: string[] = []
    const counts = await applyEnvVariables(
      { API_URL: 'x' },
      [],
      false,
      api({
        create: async () => {
          throw new Error('connection refused')
        },
      }),
      message => failures.push(message),
    )
    expect(counts.failed).toBe(1)
    expect(failures).toEqual(['Failed to create API_URL: connection refused'])
  })

  test('existing variables are skipped without overwrite and updated with it', async () => {
    const existing = [{ id: 3, key: 'KEEP' }]
    const skipping = api()
    expect(await applyEnvVariables({ KEEP: '1', NEW: '2' }, existing, false, skipping, () => {})).toEqual({
      created: 1,
      updated: 0,
      skipped: 1,
      failed: 0,
    })
    expect(skipping.calls).toEqual(['create NEW'])

    const overwriting = api()
    expect(await applyEnvVariables({ KEEP: '1' }, existing, true, overwriting, () => {})).toEqual({
      created: 0,
      updated: 1,
      skipped: 0,
      failed: 0,
    })
    expect(overwriting.calls).toEqual(['update 3 KEEP'])
  })
})
