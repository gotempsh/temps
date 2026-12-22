// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { describe, expect, test } from 'bun:test'
import { runWithApi } from '../../lib/mock-api.js'
import { registerVaultEndpoints } from './endpoints.js'

describe('temps vault agent-proxy set', () => {
  test('sends the bind address with the other listener settings', async () => {
    const run = await runWithApi(
      registerVaultEndpoints,
      ['vault', 'agent-proxy', 'set', '--enabled', '--port', '8443', '--bind-address', '10.0.0.5', '--json'],
      {
        'PATCH /vault-agent/proxy': {
          enabled: true,
          port: 8443,
          bind_address: '10.0.0.5',
          public_host: '',
          effective_host: 'temps.example.test',
          listening: true,
        },
      },
    )
    expect(run.error).toBeUndefined()
    expect(run.bodies).toEqual([
      { request: 'PATCH /vault-agent/proxy', body: { enabled: true, port: 8443, bind_address: '10.0.0.5' } },
    ])
    expect(JSON.parse(run.stdout).bind_address).toBe('10.0.0.5')
  })
})
