// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { describe, expect, test } from 'bun:test'
import type { EncryptionStatusResponse } from '../../api/types.gen.js'
import { runWithApi } from '../../lib/mock-api.js'
import { registerSettingsCommands } from './index.js'

const before: EncryptionStatusResponse = { key_provider: 'local', key_ref: 'local:0a1b2c3d', state: 'encryption_key' }
const during: EncryptionStatusResponse = {
  ...before,
  state: 'reencrypting',
  sealing_from: '2026-01-01T00:00:00Z',
  reencryption: {
    pass: 1,
    columns: 70,
    columns_done: 12,
    rows: 400,
    rows_done: 90,
    reencrypted: 80,
    unreadable: [{ table: 'dns_providers', column: 'credentials', rows: 1 }],
  },
}
const routes = {
  'GET /settings/encryption': during,
  'POST /settings/encryption/data-keys': { ...before, state: 'starting' },
}

describe('temps settings stored-secrets', () => {
  test('shows the state and what cannot be read, and changes nothing', async () => {
    const run = await runWithApi(registerSettingsCommands, ['settings', 'stored-secrets'], routes)
    expect(run.error).toBeUndefined()
    expect(run.requests).toEqual(['GET /settings/encryption'])
    expect(run.stdout).toContain('12 of 70 kinds of secrets')
    expect(run.stdout).toContain('local:0a1b2c3d')
    expect(run.stdout).toContain('dns_providers.credentials: 1')
  })

  test('--use-data-keys starts them', async () => {
    const run = await runWithApi(registerSettingsCommands, ['settings', 'stored-secrets', '--use-data-keys', '--yes', '--json'], routes)
    expect(run.requests).toEqual(['POST /settings/encryption/data-keys'])
    expect(JSON.parse(run.stdout).state).toBe('starting')
  })

  test('a provider that does not answer is reported with the reason', async () => {
    const run = await runWithApi(registerSettingsCommands, ['settings', 'stored-secrets', '--use-data-keys', '--yes'], {
      ...routes,
      'POST /settings/encryption/data-keys': () =>
        Response.json({ title: 'Key Provider Did Not Protect the Keys', detail: "key provider 'vault' is not available" }, { status: 502 }),
    })
    expect(run.error?.message).toMatch(/key provider 'vault' is not available/)
  })
})
