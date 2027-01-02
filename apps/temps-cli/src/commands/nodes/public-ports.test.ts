// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { describe, expect, test } from 'bun:test'
import type { PublicPortPool } from '../../api/types.gen.js'
import { runWithApi } from '../../lib/mock-api.js'
import { registerNodesCommands } from './index.js'
import { buildPoolRequest, describeRanges, parsePortRanges } from './public-ports.js'

const POOLS = 'GET /nodes/public-port-pools'

function pool(overrides: Partial<PublicPortPool> = {}): PublicPortPool {
  return {
    node_id: 4,
    name: 'worker-a',
    capability: { configured: true, reason_code: null, reason: null, setup_path: null },
    ranges: [{ start: 20000, end: 29999 }],
    publish_address: '10.0.0.4',
    effective_publish_address: '10.0.0.4',
    public_address: 'play.example.com',
    ephemeral_range: { start: 32768, end: 60999 },
    ports: [],
    revision: 41,
    ...overrides,
  }
}

describe('parsePortRanges', () => {
  test('ports, ranges and none', () => {
    const ranges = parsePortRanges('20000-29999, 25565')
    expect(ranges).toEqual([
      { start: 20000, end: 29999 },
      { start: 25565, end: 25565 },
    ])
    expect(describeRanges(ranges)).toBe('20000-29999, 25565')
    expect(parsePortRanges('none')).toEqual([])
  })

  // An empty value is a mistake (an unset variable), not "give out no ports".
  test.each([[''], [','], ['a-b'], ['0'], ['30-20'], ['1-65536']])('%p is refused', (value) => {
    expect(() => parsePortRanges(value)).toThrow('--ports')
  })
})

test('what was not given keeps its value, and "auto" clears an address', () => {
  expect(buildPoolRequest({ publicAddress: 'auto' }, pool())).toEqual({
    ranges: [{ start: 20000, end: 29999 }],
    public_address: null,
    publish_address: '10.0.0.4',
    revision: 41,
  })
  expect(buildPoolRequest({ ports: '7777' }, pool())).toEqual({
    ranges: [{ start: 7777, end: 7777 }],
    public_address: 'play.example.com',
    publish_address: '10.0.0.4',
    revision: 41,
  })
})

describe('temps nodes public-ports', () => {
  const base = ['nodes', 'public-ports']

  test('set keeps the rest of the pool', async () => {
    const run = await runWithApi(registerNodesCommands, [...base, 'set', '4', '--ports', '7000-7999'], {
      [POOLS]: { servers: [pool({ node_id: 0, name: 'control-plane' }), pool()] },
      'PUT /nodes/4/public-port-pool': pool({ ranges: [{ start: 7000, end: 7999 }] }),
    })
    expect(run.error).toBeUndefined()
    expect(run.bodies).toEqual([
      {
        request: 'PUT /nodes/4/public-port-pool',
        body: {
          ranges: [{ start: 7000, end: 7999 }],
          public_address: 'play.example.com',
          publish_address: '10.0.0.4',
          revision: 41,
        },
      },
    ])
    expect(run.stdout).toContain('7000-7999')
  })

  test('nothing is sent for a wrong node, wrong ports or no change', async () => {
    for (const argv of [['worker-a', '--ports', '7000'], ['4', '--ports', 'x'], ['4']]) {
      const run = await runWithApi(registerNodesCommands, [...base, 'set', ...argv], {})
      expect(run.error).toBeDefined()
      expect(run.requests).toEqual([])
    }
  })

  test('list says why a server opens none and who uses the others', async () => {
    const run = await runWithApi(registerNodesCommands, [...base, 'list'], {
      [POOLS]: {
        servers: [
          pool({
            ports: [
              {
                id: 9,
                name: 'game',
                transport: 'udp',
                public_port: 27777,
                state: 'active',
                project_id: 3,
                project_name: 'Arena',
                project_slug: 'arena',
                environment_id: 8,
                environment_name: 'production',
              },
            ],
          }),
          pool({
            node_id: 5,
            name: 'worker-b',
            ranges: [],
            capability: { configured: false, reason_code: 'turned_off', reason: 'Public ports are turned off on this server.', setup_path: null },
          }),
        ],
      },
    })
    expect(run.error).toBeUndefined()
    const printed = `${run.stdout}\n${run.stderr}`
    expect(printed).toContain('27777/udp')
    expect(printed).toContain('arena/production')
    expect(printed).toContain('worker-b: Public ports are turned off on this server.')
  })
})
