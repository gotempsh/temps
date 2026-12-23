// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { describe, expect, test } from 'bun:test'
import { buildLimitsRequest, ingressSettingsRequest, labelChangeLines, leaseSecsFlag, describeAddress, describeHeartbeat } from './admin.js'
import { registerNodesCommands } from './index.js'
import { runWithApi } from '../../lib/mock-api.js'

describe('node admin helpers', () => {
  const limits = { build_timeout_seconds: 1800, concurrency: 1, queue_wait_seconds: 300 }

  test('buildLimitsRequest keeps unset limits and validates given ones', () => {
    expect(buildLimitsRequest(limits, {})).toBeNull()
    expect(buildLimitsRequest(limits, { concurrency: '4' })).toEqual({ ...limits, concurrency: 4 })
    expect(() => buildLimitsRequest(limits, { timeout: '0' })).toThrow(/--timeout/)
  })

  test('ingressSettingsRequest merges flags; an empty address means automatic', () => {
    const current = { enabled: false, http_port: 80, https_port: 443, listen_address: '0.0.0.0', public_address: null }
    expect(ingressSettingsRequest(current, {})).toBeNull()
    expect(ingressSettingsRequest(current, { enable: true, httpsPort: '8443', listenAddress: '' })).toEqual({
      enabled: true,
      http_port: 80,
      https_port: 8443,
      listen_address: null,
      public_address: null,
    })
    expect(() => ingressSettingsRequest(current, { enable: true, disable: true })).toThrow(/not both/)
    expect(() => ingressSettingsRequest(current, { httpPort: '70000' })).toThrow(/--http-port/)
  })

  test('a change sends back the revision it read, so a save made since is refused (#2081)', () => {
    expect(buildLimitsRequest({ ...limits, revision: '3' }, { concurrency: '2' })).toEqual({
      ...limits,
      concurrency: 2,
      expected_revision: '3',
    })
    const ingress = { enabled: true, http_port: 80, https_port: 443, revision: 'abc' }
    expect(ingressSettingsRequest(ingress, { httpsPort: '8443' })?.expected_revision).toBe('abc')
  })
})

describe('--lease', () => {
  test('takes a duration from 5 minutes to 30 days, or default', () => {
    expect(leaseSecsFlag('default')).toBeNull()
    expect(leaseSecsFlag('5m')).toBe(300)
    expect(leaseSecsFlag('1d')).toBe(86_400)
    expect(leaseSecsFlag('7D')).toBe(604_800)
    expect(leaseSecsFlag('30d')).toBe(2_592_000)
    expect(leaseSecsFlag('3600')).toBe(3600)
  })

  test('refuses what the API would refuse, before asking it', () => {
    expect(() => leaseSecsFlag('299')).toThrow(/outside 5m to 30d/)
    expect(() => leaseSecsFlag('31d')).toThrow(/outside 5m to 30d/)
    expect(() => leaseSecsFlag('forever')).toThrow(/not a duration/)
    expect(() => leaseSecsFlag('-5m')).toThrow(/not a duration/)
  })
})

describe('nodes approve-labels', () => {
  const approve = 'POST /internal/nodes/3/labels/approve'
  const asking = (reported_labels: unknown) => ({
    'GET /internal/nodes/3': { id: 3, labels: { region: 'eu' }, reported_labels },
    [approve]: { node_id: 3, labels: reported_labels },
  })

  test('names each label that is added, removed or changed', () => {
    expect(labelChangeLines({ region: 'eu', zone: 'a', same: '1' }, { region: 'us', gpu: 'true', same: '1' })).toEqual([
      '+ gpu=true',
      'region: eu -> us',
      '- zone=a',
    ])
    expect(labelChangeLines({ gpu: true }, { gpu: 'true' })).toEqual(['gpu: true -> "true"'])
    expect(labelChangeLines(null, ['x'])).toEqual([])
  })

  test('sends exactly the labels the node asks for, no labels included', async () => {
    for (const labels of [{ region: 'us', gpu: 'true' }, {}]) {
      const run = await runWithApi(registerNodesCommands, ['nodes', 'approve-labels', '3', '--yes', '--json'], asking(labels))
      expect(run.error).toBeUndefined()
      expect(run.requests).toEqual(['GET /internal/nodes/3', approve])
      expect(run.bodies).toEqual([{ request: approve, body: { labels } }])
    }
  })

  test('approves nothing without a request or a terminal to confirm on', async () => {
    const nothing = await runWithApi(registerNodesCommands, ['nodes', 'approve-labels', '3', '--yes'], asking(null))
    expect(nothing.error?.message).toMatch(/asks for no other labels/)
    const unattended = await runWithApi(registerNodesCommands, ['nodes', 'approve-labels', '3'], asking({ gpu: 'true' }), { stdin: '' })
    expect(unattended.error?.message).toMatch(/not an interactive terminal/)
    expect([...nothing.requests, ...unattended.requests]).not.toContain(approve)
  })
})

describe('temps nodes (admin)', () => {
  const routes = {
    'GET /internal/nodes/3': { id: 3, name: 'worker-a' },
    'GET /internal/nodes/3/containers': { containers: [] },
    'GET /internal/nodes/3/drain': { complete: false },
    'POST /internal/nodes/3/drain': { status: 'draining' },
    'DELETE /internal/nodes/3/drain': { status: 'active' },
    'DELETE /internal/nodes/3': { removed: true },
    'GET /internal/nodes/3/build-limits': { build_timeout_seconds: 1800, concurrency: 1, queue_wait_seconds: 300 },
    'PUT /internal/nodes/3/build-limits': { build_timeout_seconds: 1800, concurrency: 2, queue_wait_seconds: 300 },
    'GET /internal/nodes/3/public-ingress/settings': { enabled: true, http_port: 80, https_port: 443 },
    'PUT /internal/nodes/3/public-ingress/settings': { enabled: true },
    'PATCH /internal/nodes/3/public-ingress': { enabled: false },
    'POST /internal/nodes/3/public-ingress/check': { reachable: true },
    'PUT /internal/nodes/3/public-ingress/lease': { enabled: true, http_port: 80, https_port: 443, lease_secs: 86400, effective_lease_secs: 86400 },
    'GET /internal/environments/9/workload-mode': { workload_mode: 'legacy' },
    'PUT /internal/environments/9/workload-mode': { workload_mode: 'shadow' },
  }

  test.each([
    [['show', '3'], ['GET /internal/nodes/3']],
    [['containers', '3'], ['GET /internal/nodes/3/containers']],
    [['drain', '3', '--status'], ['GET /internal/nodes/3/drain']],
    [['drain', '3', '--yes'], ['POST /internal/nodes/3/drain']],
    [['undrain', '3'], ['DELETE /internal/nodes/3/drain']],
    [['remove', '3', '--force', '--yes'], ['DELETE /internal/nodes/3?force=true']],
    [['build-limits', '3'], ['GET /internal/nodes/3/build-limits']],
    [['build-limits', '3', '--concurrency', '2'], ['GET /internal/nodes/3/build-limits', 'PUT /internal/nodes/3/build-limits']],
    [['public-ingress', '3'], ['GET /internal/nodes/3/public-ingress/settings']],
    [['public-ingress', '3', '--https-port', '8443'], ['GET /internal/nodes/3/public-ingress/settings', 'PUT /internal/nodes/3/public-ingress/settings']],
    [['public-ingress', '3', '--disable', '--toggle-only', '--yes'], ['PATCH /internal/nodes/3/public-ingress']],
    [['public-ingress', '3', '--check'], ['POST /internal/nodes/3/public-ingress/check']],
    [['public-ingress', '3', '--lease', '1d'], ['PUT /internal/nodes/3/public-ingress/lease']],
    [['public-ingress', '3', '--lease', 'default'], ['PUT /internal/nodes/3/public-ingress/lease']],
    [
      ['public-ingress', '3', '--lease', '1d', '--https-port', '8443'],
      ['PUT /internal/nodes/3/public-ingress/lease', 'GET /internal/nodes/3/public-ingress/settings', 'PUT /internal/nodes/3/public-ingress/settings'],
    ],
    [['workload-mode', '9'], ['GET /internal/environments/9/workload-mode']],
    [['workload-mode', '9', 'shadow', '--yes'], ['PUT /internal/environments/9/workload-mode']],
  ])('nodes %p', async (argv, requests) => {
    const run = await runWithApi(registerNodesCommands, ['nodes', ...argv, '--json'], routes)
    expect(run.error).toBeUndefined()
    expect(run.requests).toEqual(requests)
  })

  test('drain shows why a replacement shares a node or may be refused, and keeps JSON clean', async () => {
    const note = 'deployment 3 of project 1 (environment 2): the replacement shares a node with one'
    const platforms = 'Could not verify image platforms for shop/production (deployment 4); the redeploy may be refused.'
    const draining = { ...routes, 'POST /internal/nodes/3/drain': { status: 'draining', warnings: [note, platforms] } }
    const human = await runWithApi(registerNodesCommands, ['nodes', 'drain', '3', '--yes'], draining)
    expect(human.error).toBeUndefined()
    expect(`${human.stdout}\n${human.stderr}`).toContain(note)
    expect(`${human.stdout}\n${human.stderr}`).toContain(platforms)
    const json = await runWithApi(registerNodesCommands, ['nodes', 'drain', '3', '--yes', '--json'], draining)
    expect(JSON.parse(json.stdout).warnings).toEqual([note, platforms])
  })

  test('drain and remove refuse without a terminal', async () => {
    for (const argv of [['drain', '3'], ['remove', '3']]) {
      const run = await runWithApi(registerNodesCommands, ['nodes', ...argv], routes, { stdin: '' })
      expect(run.error?.message).toMatch(/not an interactive terminal/)
      expect(run.requests).toEqual([])
    }
  })

  test('an unknown workload mode or node id fails before calling the API', async () => {
    const mode = await runWithApi(registerNodesCommands, ['nodes', 'workload-mode', '9', 'strict'], routes)
    expect(mode.error?.message).toMatch(/Unknown workload mode/)
    const node = await runWithApi(registerNodesCommands, ['nodes', 'show', 'worker-a'], routes)
    expect(node.error?.message).toMatch(/<node-id> must be/)
    expect([...mode.requests, ...node.requests]).toEqual([])
  })

  test('public-ingress refuses --enable with --disable on every branch, before calling the API', async () => {
    for (const extra of [[], ['--toggle-only'], ['--check']]) {
      const run = await runWithApi(registerNodesCommands, ['nodes', 'public-ingress', '3', '--enable', '--disable', ...extra, '--yes'], routes)
      expect(run.error?.message).toMatch(/not both/)
      expect(run.requests).toEqual([])
    }
  })

  test('public-ingress refuses a lease outside 5m to 30d before calling the API', async () => {
    for (const lease of ['1m', '31d', 'forever']) {
      const run = await runWithApi(registerNodesCommands, ['nodes', 'public-ingress', '3', '--lease', lease], routes)
      expect(run.error?.message).toMatch(/--lease/)
      expect(run.requests).toEqual([])
    }
  })

  test('ssh list passes paging', async () => {
    const run = await runWithApi(registerNodesCommands, ['nodes', 'ssh', '--page', '2', '--per-page', '50', '--json'], {
      'GET /nodes/ssh/enrollments': { enrollments: [] },
    })
    expect(run.requests).toEqual(['GET /nodes/ssh/enrollments?page=2&per_page=50'])
  })
})

// #2445: the docs tell operators to run `temps nodes list` to find the ids
// `show`, `drain` and `remove` take, but the group had no way to list nodes.
describe('nodes list', () => {
  const twoNodes = {
    'GET /internal/nodes': {
      total: 2,
      nodes: [
        { id: 1, name: 'control-plane', role: 'control_plane', status: 'active', address: '198.51.100.10', private_address: '10.0.0.1', last_heartbeat: new Date().toISOString() },
        { id: 4, name: 'worker-a', role: 'worker', status: 'draining', address: '', private_address: '10.0.0.4', last_heartbeat: null },
      ],
    },
  }

  test('lists the cluster nodes with the id every other node command needs', async () => {
    const run = await runWithApi(registerNodesCommands, ['nodes', 'list'], twoNodes)

    expect(run.error).toBeUndefined()
    expect(run.exitCode).toBe(0)
    expect(run.requests).toEqual(['GET /internal/nodes'])
    expect(run.stdout).toContain('control-plane')
    expect(run.stdout).toContain('worker-a')
    // The id is what `temps nodes show/drain/remove <node-id>` takes.
    expect(run.stdout).toContain('4')
  })

  test('--json answers with the API payload unchanged', async () => {
    const run = await runWithApi(registerNodesCommands, ['nodes', 'list', '--json'], twoNodes)

    expect(run.error).toBeUndefined()
    expect(JSON.parse(run.stdout).nodes.map((node: { id: number }) => node.id)).toEqual([1, 4])
  })

  test('an empty cluster says how to add a node instead of printing an empty table', async () => {
    const run = await runWithApi(registerNodesCommands, ['nodes', 'list'], {
      'GET /internal/nodes': { total: 0, nodes: [] },
    })

    expect(run.error).toBeUndefined()
    expect(run.stdout).toContain('nodes pair create')
  })

  test('`ls` is the same command', async () => {
    const run = await runWithApi(registerNodesCommands, ['nodes', 'ls', '--json'], twoNodes)

    expect(run.error).toBeUndefined()
    expect(run.requests).toEqual(['GET /internal/nodes'])
  })

  test('a node that never reported, or joined outbound, still shows a cell', () => {
    expect(describeHeartbeat({ last_heartbeat: null })).toBe('never')
    expect(describeHeartbeat({ last_heartbeat: new Date(Date.now() - 120_000).toISOString() })).toBe('2m ago')
    expect(describeAddress({ address: '198.51.100.10', private_address: '10.0.0.1' })).toBe('198.51.100.10')
    expect(describeAddress({ address: '', private_address: '10.0.0.4' })).toBe('10.0.0.4')
    expect(describeAddress({ address: '', private_address: '' })).toBe('joined outbound')
  })
})
