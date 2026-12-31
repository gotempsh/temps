// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { test, expect, describe } from 'bun:test'
import {
  buildStatusJson,
  countRunningContainers,
  environmentAccess,
  filterEnvironments,
} from './index.js'
import type { AddressReachability, EnvironmentResponse } from '../../api/types.gen.js'

function makeEnv(overrides: Partial<EnvironmentResponse> = {}): EnvironmentResponse {
  return {
    id: 1,
    name: 'production',
    slug: 'production',
    main_url: 'https://app.example.com',
    is_preview: false,
    project_id: 1,
    created_at: 0,
    ...overrides,
  } as EnvironmentResponse
}

describe('filterEnvironments', () => {
  test('returns everything when no filter is given', () => {
    const envs = [makeEnv({ id: 1, name: 'production' }), makeEnv({ id: 2, name: 'staging' })]
    expect(filterEnvironments(envs, undefined)).toEqual(envs)
  })

  test('matches by name case-insensitively', () => {
    const envs = [makeEnv({ id: 1, name: 'Production', slug: 'production' })]
    expect(filterEnvironments(envs, 'production')).toEqual(envs)
    expect(filterEnvironments(envs, 'PRODUCTION')).toEqual(envs)
  })

  test('matches by exact slug', () => {
    const envs = [makeEnv({ id: 1, name: 'PR Preview', slug: 'pr-123' })]
    expect(filterEnvironments(envs, 'pr-123')).toEqual(envs)
  })

  test('returns an empty list rather than falling back when nothing matches', () => {
    // A silent fallback to the full list would print the wrong environment's
    // status under a filter that looks like it worked.
    const envs = [makeEnv({ id: 1, name: 'production' })]
    expect(filterEnvironments(envs, 'nope')).toEqual([])
  })
})

describe('buildStatusJson', () => {
  test('shapes the payload for --json consumers', () => {
    const project = { id: 5, name: 'My App', slug: 'my-app', main_branch: 'main' }
    const envs = [
      makeEnv({ id: 1, name: 'production', slug: 'production', main_url: 'https://my-app.temps.sh', is_preview: false }),
    ]
    expect(buildStatusJson(project, envs)).toEqual({
      project: { id: 5, name: 'My App', slug: 'my-app', main_branch: 'main' },
      environments: [
        { id: 1, name: 'production', slug: 'production', url: 'https://my-app.temps.sh', is_preview: false },
      ],
    })
  })

  test('produces an empty environments array, not an omitted key, when none matched', () => {
    const project = { id: 5, name: 'My App', slug: 'my-app', main_branch: 'main' }
    const result = buildStatusJson(project, [])
    expect(result.environments).toEqual([])
  })
})

describe('environmentAccess', () => {
  const server = {
    address: 'shop.localho.st',
    state: 'not_reachable',
    extent: 'this_computer',
    internal: { state: 'reachable', url: 'http://shop.localho.st:8080/', reason: '' },
  } as AddressReachability
  const lan = {
    address: 'shop.lan.example.com',
    state: 'unknown',
    extent: 'network',
    internal: { state: 'reachable', url: 'http://shop.lan.example.com:8080/', reason: '' },
  } as AddressReachability
  const web = { address: 'shop.example.com', state: 'reachable', extent: 'internet' } as AddressReachability

  test('the URL is the address the Access line is about, not the stored one', () => {
    expect(environmentAccess('http://shop.localho.st:8080', { addresses: [server, lan] }, false)).toEqual({
      url: 'http://shop.lan.example.com:8080/',
      label: 'Reachable on your network, not from the internet',
    })
    expect(environmentAccess('http://shop.localho.st:8080', { addresses: [server, web] }, false)).toEqual({
      url: 'http://shop.example.com:8080',
      label: 'Reachable',
    })
  })

  test('another address is at the scheme and port that serve it', () => {
    const url = (address: AddressReachability, main: string) =>
      environmentAccess(main, { addresses: [server, address] }, false).url
    expect(url(web, 'https://shop.apps.example.com')).toBe('https://shop.example.com')
    // What stands in front answers over HTTPS, whatever the proxy listens on.
    for (const inFront of [
      { way_in: 'tunnel:office' },
      { source: 'tunnel_host' },
      { way_in: 'cdn:cloudflare' },
      { way_in: 'forwarded' },
      // A public custom domain too, perhaps from a worker with other ports.
      { source: 'custom_domain', way_in: 'direct:edge-1' },
    ])
      expect(url({ ...web, ...inFront } as AddressReachability, 'http://shop.localho.st:8080')).toBe(
        'https://shop.example.com'
      )
    // Served by this server's own HTTPS listener, it is on that port.
    const main = 'https://shop.apps.example.com:8443'
    const custom = { ...web, source: 'custom_domain' }
    const at = (way_in: string, link = main) =>
      url({ ...custom, way_in } as AddressReachability, link)
    expect(at('direct:control-plane')).toBe('https://shop.example.com:8443')
    expect(at('direct:edge-1')).toBe('https://shop.example.com')
    expect(at('cdn:cloudflare')).toBe('https://shop.example.com')
    expect(at('direct:control-plane', 'http://shop.localho.st:8080')).toBe('https://shop.example.com')
  })

  test('the stored URL stays while it reaches as far as any, or nothing is known', () => {
    const other = { ...web, address: 'www.example.com' }
    expect(
      environmentAccess('https://shop.example.com', { addresses: [other, web] }, false).url
    ).toBe('https://shop.example.com')
    // The server's own choice comes before the first of several.
    expect(
      environmentAccess(
        'http://shop.localho.st:8080',
        { addresses: [other, web], primary_address: { address: 'shop.example.com' } as never },
        false
      ).url
    ).toBe('http://shop.example.com:8080')
    const broken = { ...web, state: 'not_reachable', extent: null } as AddressReachability
    expect(environmentAccess('https://shop.example.com', { addresses: [broken] }, false)).toEqual({
      url: 'https://shop.example.com',
      label: 'Not reachable',
    })
    expect(environmentAccess('https://shop.example.com', undefined, false)).toEqual({
      url: 'https://shop.example.com',
      label: null,
    })
    expect(environmentAccess(null, undefined, false).url).toBeNull()
  })
})

describe('countRunningContainers', () => {
  test('counts case-insensitively', () => {
    expect(countRunningContainers([{ status: 'Running' }, { status: 'stopped' }, { status: 'RUNNING' }])).toBe(2)
  })

  test('treats missing status as not running', () => {
    expect(countRunningContainers([{ status: undefined }, { status: null }])).toBe(0)
  })

  test('returns 0 for an empty list', () => {
    expect(countRunningContainers([])).toBe(0)
  })
})
