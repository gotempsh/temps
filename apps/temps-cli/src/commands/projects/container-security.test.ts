// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { describe, expect, test } from 'bun:test'
import { assertOneChange, nextCapabilities, normalizeCapability, requestedReadOnlyRoot } from './container-security.js'
import { registerProjectsCommands } from './index.js'
import { runWithApi } from '../../lib/mock-api.js'

describe('normalizeCapability', () => {
  test('accepts the Docker, kernel and setcap spellings', () => {
    expect(normalizeCapability('NET_BIND_SERVICE')).toBe('NET_BIND_SERVICE')
    expect(normalizeCapability('cap_net_bind_service')).toBe('NET_BIND_SERVICE')
    expect(normalizeCapability(' CAP_NET_BIND_SERVICE ')).toBe('NET_BIND_SERVICE')
  })

  test('rejects anything that is not a capability name', () => {
    expect(() => normalizeCapability('NET BIND')).toThrow(/not a Linux capability/)
    expect(() => normalizeCapability('')).toThrow(/not a Linux capability/)
    expect(() => normalizeCapability('--privileged')).toThrow(/not a Linux capability/)
  })
})

describe('nextCapabilities', () => {
  test('adds and removes, sorted and without duplicates', () => {
    expect(nextCapabilities([], ['NET_BIND_SERVICE'], [])).toEqual(['NET_BIND_SERVICE'])
    expect(nextCapabilities(['NET_BIND_SERVICE'], ['NET_BIND_SERVICE'], [])).toEqual(['NET_BIND_SERVICE'])
    expect(nextCapabilities(['NET_BIND_SERVICE'], [], ['NET_BIND_SERVICE'])).toEqual([])
  })

  test('refuses to allow and remove the same capability', () => {
    expect(() => nextCapabilities([], ['NET_BIND_SERVICE'], ['NET_BIND_SERVICE'])).toThrow(/both allow and remove/)
  })
})

test('the read-only root flags', () => {
  expect(requestedReadOnlyRoot({})).toBeUndefined()
  expect(requestedReadOnlyRoot({ readOnlyRoot: true })).toEqual([])
  expect(requestedReadOnlyRoot({ writablePath: ['/run'] })).toEqual(['/run'])
  expect(requestedReadOnlyRoot({ readOnlyRoot: false })).toBeNull()
  expect(() => requestedReadOnlyRoot({ readOnlyRoot: false, writablePath: ['/run'] })).toThrow(/--writable-path/)
})

test('one command changes one setting', () => {
  expect(() => assertOneChange({})).not.toThrow()
  expect(() => assertOneChange({ readOnlyRoot: true, writablePath: ['/run'] })).not.toThrow()
  expect(() => assertOneChange({ allow: [], refuseRootImages: true })).toThrow(/separate commands/)
  expect(() => assertOneChange({ remove: [], readOnlyRoot: false })).toThrow(/separate commands/)
  expect(() => assertOneChange({ writablePath: ['/run'], refuseRootImages: false })).toThrow(/separate commands/)
})

describe('projects container-security --project', () => {
  const security = {
    allowed_capabilities: [],
    options: [],
    always_enforced: [],
    can_edit: true,
    edit_requirement: 'An instance administrator can change it.',
    read_only_root_paths: null,
    always_writable: ['/tmp'],
    can_edit_read_only_root: true,
    refuse_root_images: false,
  }

  test('reads a numeric value as the project ID, never as a slug', async () => {
    const run = await runWithApi(
      registerProjectsCommands,
      ['projects', 'container-security', '--project', '12', '--json'],
      {
        'GET /projects/12': { id: 12, slug: 'web', name: 'web' },
        'GET /projects/12/container-security': security,
      }
    )
    expect(run.error).toBeUndefined()
    expect(run.requests).toEqual(['GET /projects/12', 'GET /projects/12/container-security'])
    expect(JSON.parse(run.stdout).project).toBe('web')
  })

  test('looks any other value up by slug', async () => {
    const run = await runWithApi(
      registerProjectsCommands,
      ['projects', 'container-security', '--project', '12-web', '--json'],
      {
        'GET /projects/by-slug/12-web': { id: 3, slug: '12-web', name: '12-web' },
        'GET /projects/3/container-security': security,
      }
    )
    expect(run.error).toBeUndefined()
    expect(run.requests).toEqual(['GET /projects/by-slug/12-web', 'GET /projects/3/container-security'])
  })

  test('reads a numeric linked or environment project as a slug', async () => {
    const saved = process.env.TEMPS_PROJECT
    process.env.TEMPS_PROJECT = '12'
    try {
      const run = await runWithApi(
        registerProjectsCommands,
        ['projects', 'container-security', '--json'],
        {
          'GET /projects/by-slug/12': { id: 40, slug: '12', name: '12' },
          'GET /projects/40/container-security': security,
        }
      )
      expect(run.error).toBeUndefined()
      expect(run.requests).toEqual(['GET /projects/by-slug/12', 'GET /projects/40/container-security'])
    } finally {
      if (saved === undefined) delete process.env.TEMPS_PROJECT
      else process.env.TEMPS_PROJECT = saved
    }
  })

  test('saves a read-only root filesystem against the value it read', async () => {
    const run = await runWithApi(
      registerProjectsCommands,
      ['projects', 'container-security', '--project', '12', '--writable-path', '/run', '--json'],
      {
        'GET /projects/12': { id: 12, slug: 'web', name: 'web' },
        'GET /projects/12/container-security': security,
        'PUT /projects/12/container-security/read-only-root': { ...security, read_only_root_paths: ['/run'] },
      }
    )
    expect(run.error).toBeUndefined()
    expect(run.requests).toEqual([
      'GET /projects/12',
      'GET /projects/12/container-security',
      'PUT /projects/12/container-security/read-only-root',
    ])
    expect(JSON.parse(run.stdout).read_only_root_paths).toEqual(['/run'])
  })

  test.each([
    ['--refuse-root-images', true],
    ['--no-refuse-root-images', false],
  ])('%s saves whether root images are refused', async (flag, refuse) => {
    const run = await runWithApi(
      registerProjectsCommands,
      ['projects', 'container-security', '--project', '12', flag, '--json'],
      {
        'GET /projects/12': { id: 12, slug: 'web', name: 'web' },
        'GET /projects/12/container-security': security,
        'PUT /projects/12/container-security/refuse-root-images': { ...security, refuse_root_images: refuse },
      }
    )
    expect(run.error).toBeUndefined()
    expect(run.requests.at(-1)).toBe('PUT /projects/12/container-security/refuse-root-images')
    expect(run.bodies.at(-1)?.body).toEqual({ refuse_root_images: refuse })
    expect(JSON.parse(run.stdout).refuse_root_images).toBe(refuse)
  })
})
