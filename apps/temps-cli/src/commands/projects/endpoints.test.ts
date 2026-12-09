// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { describe, expect, test } from 'bun:test'
import { runWithApi } from '../../lib/mock-api.js'
import { registerProjectsEndpoints } from './endpoints.js'

describe('project PostgreSQL login commands', () => {
  test('reads the setting without writing it', async () => {
    const request = 'GET /projects/12/postgres-login'
    const result = await runWithApi(
      registerProjectsEndpoints,
      ['projects', 'get-postgres-login', '--project', '12', '--json'],
      { [request]: { enabled: true } }
    )

    expect(result.error).toBeUndefined()
    expect(result.requests).toEqual([request])
    expect(JSON.parse(result.stdout)).toEqual({ enabled: true })
  })

  test.each([
    ['--enabled', true],
    ['--no-enabled', false],
  ])('saves the login choice with %s', async (flag, enabled) => {
    const request = 'PUT /projects/12/postgres-login'
    const result = await runWithApi(
      registerProjectsEndpoints,
      ['projects', 'set-postgres-login', '--project', '12', flag, '--json'],
      { [request]: { enabled } }
    )

    expect(result.error).toBeUndefined()
    expect(result.bodies).toEqual([{ request, body: { enabled } }])
    expect(JSON.parse(result.stdout)).toEqual({ enabled })
  })
})
