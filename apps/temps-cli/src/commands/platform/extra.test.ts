// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { describe, expect, test } from 'bun:test'
import { operationsQuery, staticFilePath, topologyRows } from './extra.js'
import { registerPlatformCommands } from './index.js'
import { runWithApi } from '../../lib/mock-api.js'

describe('platform extras', () => {
  test('operationsQuery validates status and kind', () => {
    expect(operationsQuery({ status: 'running', kind: 'backup', project: '3', page: '1', pageSize: '5' })).toEqual({
      status: 'running',
      kind: 'backup',
      project_id: 3,
      page: 1,
      page_size: 5,
    })
    expect(() => operationsQuery({ status: 'done' })).toThrow(/--status/)
    expect(() => operationsQuery({ kind: 'deploy' })).toThrow(/--kind/)
  })

  test('staticFilePath refuses traversal', () => {
    expect(staticFilePath('/img/logo.png')).toBe('img/logo.png')
    expect(() => staticFilePath('../etc/passwd')).toThrow(/not a path/)
  })

  const topology = {
    layout: 'single_host' as const,
    summary:
      'Applications and builds run on the same machine as the console, the database credentials and the installation key.',
    workloads_share_control_plane: true,
    profile: 'full',
    control_plane: {
      roles: ['console_api' as const, 'public_ingest' as const, 'key_material' as const, 'workloads' as const],
      key_material: 'data_directory' as const,
      database: 'local_address' as const,
      public_proxy: 'separate_process' as const,
    },
    proxies: [{ hostname: 'plane-1', shares_control_plane_host_name: true, holds_key_material: true }],
    workers: { total: 3, active: 2, applications: 2, builders: 1, edges: 0, public_ingress: 1 },
    docs_url: 'https://temps.sh/docs/multi-node#trust-boundaries',
  }

  test('topologyRows names where each role runs and what the control plane holds', () => {
    expect(topologyRows(topology)).toEqual([
      ['Layout', 'single host'],
      ['Serve profile', 'full'],
      ['Control plane roles', 'console api, public ingest, key material, workloads'],
      ['Installation key', 'data directory'],
      ['Database', 'local address'],
      ['Public proxy', 'separate process'],
      ['Proxy plane-1', 'same host name as the control plane, holds the installation key'],
      ['Worker nodes', '3 (2 active): 2 for applications, 1 builders, 0 edges, 1 with public ingress'],
      ['Documented layouts', 'https://temps.sh/docs/multi-node#trust-boundaries'],
    ])
  })

  test('topologyRows does not guess where a proxy runs when no host name was compared', () => {
    const rows = topologyRows({
      ...topology,
      proxies: [{ hostname: 'front-1', shares_control_plane_host_name: null, holds_key_material: true }],
    })
    expect(rows).toContainEqual(['Proxy front-1', 'host name not compared, holds the installation key'])
  })

  test('platform topology prints the server sentence and the rows', async () => {
    const run = await runWithApi(registerPlatformCommands, ['platform', 'topology'], {
      'GET /platform/topology': topology,
    })
    expect(run.error).toBeUndefined()
    expect(run.requests).toEqual(['GET /platform/topology'])
    expect(run.stdout).toContain(topology.summary)
    expect(run.stdout).toContain('single host')
    expect(run.stdout).toContain(topology.docs_url)
  })

  test.each([
    [['topology'], 'GET /platform/topology', topology],
    [['operations', '--status', 'all'], 'GET /operations?status=all', { operations: [], total: 0, running_count: 0, page: 1, page_size: 20 }],
    [['maturity'], 'GET /v1/platform/feature-maturity', []],
    [['geo', '192.0.2.1'], 'GET /geo/192.0.2.1', { ip: '192.0.2.1', is_eu: false }],
  ])('platform %p', async (argv, request, body) => {
    const run = await runWithApi(registerPlatformCommands, ['platform', ...argv, '--json'], { [request.split('?')[0] as string]: body })
    expect(run.error).toBeUndefined()
    expect(run.requests).toEqual([request])
  })

  test('file keeps nested slashes literal and prints the content', async () => {
    const run = await runWithApi(registerPlatformCommands, ['platform', 'file', 'docs/a b.txt', '-o', '/dev/null'], {
      'GET /files/docs/a%20b.txt': new Response('hello'),
    })
    expect(run.error).toBeUndefined()
    expect(run.requests).toEqual(['GET /files/docs/a%20b.txt'])
  })
})
