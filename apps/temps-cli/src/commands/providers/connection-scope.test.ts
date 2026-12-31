// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { describe, expect, test } from 'bun:test'
import type { Command } from 'commander'
import { runWithApi } from '../../lib/mock-api.js'
import { registerProvidersCommands } from './index.js'
import { registerProvidersEndpoints } from './endpoints.js'

function register(program: Command): void {
  registerProvidersCommands(program)
  registerProvidersEndpoints(program)
}

const UPDATE = ['providers', 'connections', 'update', '3']

describe('providers connections update', () => {
  test('shares a connection with the team', async () => {
    const run = await runWithApi(register, [...UPDATE, '--scope', 'team'], {
      'PATCH /git-connections/3': { id: 3, scope: 'team' },
    })
    expect(run.error).toBeUndefined()
    expect(run.bodies[0]?.body).toEqual({ scope: 'team' })
  })

  test('refuses an unknown scope before sending anything', async () => {
    const run = await runWithApi(register, [...UPDATE, '--scope', 'everyone'], {})
    expect(run.error?.message).toContain('personal')
    expect(run.requests).toEqual([])
  })
})
