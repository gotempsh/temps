// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { describe, expect, test } from 'bun:test'
import { cutOff, noLongerAllowed, parseAccess, parseApiAccess } from './deployment-access.js'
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

test('parseApiAccess reads none, full or the features themselves', () => {
  expect(parseApiAccess(' None ')).toEqual({ mode: 'none', features: [] })
  expect(parseApiAccess('full')).toEqual({ mode: 'full', features: [] })
  expect(parseApiAccess('kv,source_maps')).toEqual({ mode: 'features', features: ['kv', 'source_maps'] })
  expect(() => parseApiAccess('')).toThrow()
  expect(() => parseApiAccess('everything')).toThrow(/Unknown feature everything/)
})

describe('projects create --api-access', () => {
  const create = (...args: string[]) =>
    runWithApi(
      registerProjectsCommands,
      ['projects', 'create', '--name', 'web', '--external', '--yes', ...args],
      { 'POST /projects': project }
    )

  test('sends what the apps may do, and nothing without it', async () => {
    const chosen = await create('--api-access', 'flags,email')
    expect(chosen.error).toBeUndefined()
    expect(chosen.bodies[0]?.body).toMatchObject({
      deployment_api_access: { mode: 'features', features: ['flags', 'email'] },
    })
    // The server applies its default for new projects.
    const left = await create()
    expect(left.requests).toEqual(['POST /projects'])
    expect(left.bodies[0]?.body).not.toHaveProperty('deployment_api_access')
  })

  test('refuses what it does not know before anything is created', async () => {
    const run = await create('--api-access', 'flags,storage')
    expect(run.exitCode).toBe(1)
    expect(run.requests).toEqual([])
    expect(run.stdout + run.stderr).toContain('Unknown feature storage')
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

  test('says how to give access to a project that has none', async () => {
    const run = await runWithApi(
      registerProjectsCommands,
      ['projects', 'deployment-access', '--project', '12'],
      {
        'GET /projects/12': project,
        'GET /projects/12/deployment-access': { ...access, mode: 'none', used_features: [], chosen: true },
      }
    )
    const shown = run.stdout + run.stderr
    expect(shown).toContain('cannot use the Temps API')
    expect(shown).toContain('--features flags,email --project web')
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

  test('names what a new list takes away, used or not', () => {
    const next = { mode: 'features' as const, features: ['flags' as const] }
    expect(noLongerAllowed(next, { mode: 'features', features: ['kv', 'flags'] })).toEqual(['kv'])
    expect(noLongerAllowed({ mode: 'full', features: [] }, { mode: 'features', features: ['kv'] })).toEqual([])
    // Full access names no feature, and none allowed nothing.
    expect(noLongerAllowed(next, { mode: 'full', features: [] })).toEqual([])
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
