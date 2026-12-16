// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { test, expect, describe } from 'bun:test'
import { applyEnvVariables, isValidEnvVarName, type EnvImportApi } from './env-var-import.js'
import { parseEnvFile as parseSharedEnvFile } from './env-file.js'
import { parseEnvFile as parseEnvSyncFile } from '../commands/env-sync/index.js'

const refused = {
  error: {
    type: 'about:blank',
    title: 'Invalid environment variable',
    status: 400,
    detail: 'key "API_URL" is reserved',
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
      { API_URL: 'prod', NODE_ENV: 'production' },
      [],
      false,
      api({ create: async key => (key === 'API_URL' ? refused : {}) }),
      message => failures.push(message),
    )
    expect(counts).toEqual({ created: 1, updated: 0, skipped: 0, failed: 1 })
    expect(failures).toEqual(['Failed to create API_URL: key "API_URL" is reserved'])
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

  test('a line of a multi-line value is never sent or printed', async () => {
    // What a line-based parser makes of CONFIG='{ ... }' spread over lines.
    const leaked = '"db": "postgres://user:example-password@db/db?sslmode'
    const failures: string[] = []
    const client = api()
    const counts = await applyEnvVariables(
      { CONFIG: "'{", [leaked]: 'require"', NODE_ENV: 'production' },
      [],
      false,
      client,
      message => failures.push(message),
    )
    expect(client.calls).toEqual(['create CONFIG', 'create NODE_ENV'])
    expect(counts).toEqual({ created: 2, updated: 0, skipped: 0, failed: 1 })
    expect(failures).toHaveLength(1)
    expect(failures[0]).toContain('Skipped 1 line(s)')
    expect(failures.join('\n')).not.toContain('example-password')
  })

  test('valid names match what the server accepts', () => {
    for (const key of ['NODE_ENV', '_x', 'discovery.type', 'APP-MODE']) {
      expect(isValidEnvVarName(key)).toBe(true)
    }
    for (const key of ['', '1ABC', 'A B', 'A=B', '"db"', 'CAFÉ', 'K'.repeat(256)]) {
      expect(isValidEnvVarName(key)).toBe(false)
    }
  })

  test('no line of a multi-line secret reaches the server or the output', async () => {
    // A Base64 key line ending in `=` padding looks like `NAME=` once a
    // file is read line by line, and its "name" passes the name check.
    const secret = 'c2VjcmV0LXNpZ25pbmcta2V5LXRoYXQtbXVzdC1ub3QtbGVhaw'
    const file = ['SIGNING="signing_key: |-', `  ${secret}==`, '"', 'NODE_ENV=production'].join('\n')
    const forbidden = { error: { title: 'Forbidden', status: 403, detail: 'Permission denied' } }
    for (const parse of [parseSharedEnvFile, parseEnvSyncFile]) {
      const failures: string[] = []
      const client = api({
        create: async key => {
          client.calls.push(`create ${key}`)
          return forbidden
        },
      })
      const counts = await applyEnvVariables(parse(file), [], false, client, message =>
        failures.push(message),
      )
      expect(client.calls).toEqual(['create SIGNING', 'create NODE_ENV'])
      expect(counts.failed).toBe(2)
      expect([...client.calls, ...failures].join('\n')).not.toContain(secret)
    }
  })
})

