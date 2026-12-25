// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { describe, expect, test } from 'bun:test'
import { cutOff, parseAccess } from './deployment-access.js'
import { registerProjectsCommands } from './index.js'
import { runWithApi } from '../../lib/mock-api.js'

const access = {
  project_id: 12,
  mode: 'full',
  chosen: false,
  features: [],
  permissions: ['*'],
  used_features: ['flags'],
  available_features: [{ feature: 'flags', permissions: ['flags:read'] }],
}
const project = { id: 12, slug: 'web', name: 'web' }

describe('parseAccess', () => {
  test('reads the mode and the features, and --features alone', () => {
    expect(parseAccess({})).toBeNull()
    expect(parseAccess({ mode: 'None' })).toEqual({ mode: 'none', features: [] })
    expect(parseAccess({ features: 'flags, Email,flags' })).toEqual({
      mode: 'features',
      features: ['flags', 'email'],
    })
  })

  test('refuses what would not mean anything', () => {
    expect(() => parseAccess({ mode: 'some' })).toThrow(/none, features, full/)
    expect(() => parseAccess({ mode: 'features' })).toThrow(/--features/)
    expect(() => parseAccess({ mode: 'full', features: 'flags' })).toThrow(/only to --mode features/)
    expect(() => parseAccess({ features: 'flags,storage' })).toThrow(/Unknown feature storage/)
  })
})

test('cutOff names the used features a choice leaves out', () => {
  expect(cutOff({ mode: 'full', features: [] }, ['flags'])).toEqual([])
  expect(cutOff({ mode: 'none', features: [] }, ['flags'])).toEqual(['flags'])
  expect(cutOff({ mode: 'features', features: ['flags'] }, ['flags', 'ai'])).toEqual(['ai'])
})

describe('projects deployment-access', () => {
  test('shows the access without changing it', async () => {
    const run = await runWithApi(
      registerProjectsCommands,
      ['projects', 'deployment-access', '--project', '12'],
      { 'GET /projects/12': project, 'GET /projects/12/deployment-access': access }
    )
    expect(run.error).toBeUndefined()
    expect(run.requests).toEqual(['GET /projects/12', 'GET /projects/12/deployment-access'])
    expect(run.stdout + run.stderr).toContain('--features flags')
  })

  test('names a feature in use that the apps have no access to', async () => {
    const run = await runWithApi(
      registerProjectsCommands,
      ['projects', 'deployment-access', '--project', '12'],
      {
        'GET /projects/12': project,
        'GET /projects/12/deployment-access': { ...access, mode: 'features', features: ['email'], chosen: true },
      }
    )
    const shown = run.stdout + run.stderr
    expect(shown).toContain('The project uses flags')
    expect(shown).toContain('--features email,flags')
  })

  test('stores a choice', async () => {
    const run = await runWithApi(
      registerProjectsCommands,
      ['projects', 'deployment-access', '--project', '12', '--features', 'flags', '--yes', '--json'],
      {
        'GET /projects/12': project,
        'GET /projects/12/deployment-access': access,
        'PUT /projects/12/deployment-access': { ...access, mode: 'features', features: ['flags'], chosen: true },
      }
    )
    expect(run.error).toBeUndefined()
    expect(run.requests).toContain('PUT /projects/12/deployment-access')
    expect(JSON.parse(run.stdout).mode).toBe('features')
  })
})
