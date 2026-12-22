// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { describe, expect, test } from 'bun:test'
import { runWithApi } from '../../lib/mock-api.js'
import { parseSwitch, registerImagePolicyCommands } from './index.js'

const ENVIRONMENT = '/projects/4/environments/9/image-policy'
const ENVIRONMENTS = { 'GET /projects/4/environments': [{ id: 9, name: 'Production', slug: 'production' }] }

function run(argv: string[], routes: Record<string, unknown>) {
  return runWithApi(registerImagePolicyCommands, ['image-policy', ...argv], routes)
}

describe('image-policy', () => {
  test('without an environment the whole server is changed, from the revision just read', async () => {
    const result = await run(['set', '--require-digest', 'on'], {
      'GET /image-policy': { require_digest: false, revision: 3 },
      'PUT /image-policy': { require_digest: true, revision: 4 },
    })

    expect(result.error).toBeUndefined()
    expect(result.bodies).toEqual([
      { request: 'PUT /image-policy', body: { require_digest: true, expected_revision: 3 } },
    ])
    expect(result.stdout).toContain('Digest required')
  })

  test('an environment is changed by its own route', async () => {
    const result = await run(['set', '-p', '4', '-e', 'production', '--require-digest', 'off', '--json'], {
      ...ENVIRONMENTS,
      [`GET ${ENVIRONMENT}`]: { require_digest: true, server_require_digest: false, effective_require_digest: true, revision: 1 },
      [`PUT ${ENVIRONMENT}`]: { require_digest: false, server_require_digest: false, effective_require_digest: false, revision: 2 },
    })

    expect(result.error).toBeUndefined()
    expect(result.bodies).toEqual([
      { request: `PUT ${ENVIRONMENT}`, body: { require_digest: false, expected_revision: 1 } },
    ])
    expect(JSON.parse(result.stdout).effective_require_digest).toBe(false)
  })

  test("an environment under the server's rule says where the rule comes from", async () => {
    const result = await run(['show', '-p', '4', '-e', 'production'], {
      ...ENVIRONMENTS,
      [`GET ${ENVIRONMENT}`]: { require_digest: false, server_require_digest: true, effective_require_digest: true, revision: 0 },
    })

    expect(result.stdout).toContain('yes')
    expect(result.stdout + result.stderr).toContain('whole server')
  })

  test('a project without an environment is refused before any request', async () => {
    const result = await run(['set', '-p', '4', '--require-digest', 'on'], {})

    expect(result.error?.message ?? result.stderr).toContain('--environment')
    expect(result.requests).toEqual([])
  })

  test('only on and off are understood', () => {
    expect(parseSwitch('--require-digest', 'ON')).toBe(true)
    expect(parseSwitch('--require-digest', 'off')).toBe(false)
    expect(() => parseSwitch('--require-digest', 'true')).toThrow('--require-digest must be "on" or "off" (got "true")')
  })
})
