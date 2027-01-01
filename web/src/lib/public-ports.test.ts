// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { describe, expect, test } from 'bun:test'
import type { PublicPort, PublicPortPool } from '@/api/client/types.gen'
import {
  addPortBody,
  addPortSchema,
  defaultPortName,
  dnsRecordFor,
  formatPortRanges,
  parsePortRanges,
  poolBody,
  poolSchema,
  poolStatus,
  portInPool,
  portServers,
  publicPortsRefetchInterval,
  removePortConsequence,
  type AddPortValues,
} from './public-ports'

const POOL = [
  { start: 20000, end: 29999 },
  { start: 25565, end: 25565 },
]

describe('parsePortRanges', () => {
  test('reads ports and ranges, and writes them back the same', () => {
    const { ranges } = parsePortRanges(' 20000 - 29999,25565 ,\n7777')
    expect(ranges).toEqual([...POOL, { start: 7777, end: 7777 }])
    expect(parsePortRanges(formatPortRanges(ranges ?? [])).ranges).toEqual(
      ranges
    )
  })

  test('an empty text is an empty pool', () => {
    expect(parsePortRanges(' , ').ranges).toEqual([])
  })

  test.each([
    ['7777/udp', 'is not a port or a range'],
    ['a-b', 'is not a port or a range'],
    ['0', 'from 1 to 65535'],
    ['65535-65536', 'from 1 to 65535'],
    ['300-200', 'lower port first'],
  ])('refuses %s', (text, message) => {
    expect(parsePortRanges(text).error).toContain(message)
  })
})

test('a pool holds both ends of its ranges and nothing beside them', () => {
  expect([19999, 20000, 29999, 30000].map((p) => portInPool(p, POOL))).toEqual([
    false,
    true,
    true,
    false,
  ])
})

const port = (overrides: Partial<PublicPort> = {}): PublicPort => ({
  id: 1,
  name: 'game',
  service_name: null,
  transport: 'udp',
  container_port: 7777,
  public_port: 27777,
  state: 'active',
  state_reason: null,
  address: 'play.example.com:27777',
  created_at: '2026-01-01T00:00:00Z',
  ...overrides,
})

test('ports are read again only while one is moving', () => {
  expect(publicPortsRefetchInterval(undefined)).toBe(false)
  expect(publicPortsRefetchInterval([port()])).toBe(false)
  const waiting = publicPortsRefetchInterval([port({ state: 'pending' })])
  const closing = publicPortsRefetchInterval([
    port({ state: 'failed' }),
    port({ state: 'releasing' }),
  ])
  expect(waiting).toBeGreaterThan(closing as number)
  expect(closing).toBeGreaterThan(0)
  expect(
    publicPortsRefetchInterval([
      port({ state: 'releasing', state_reason: 'Still open: no image' }),
    ])
  ).toBe(waiting)
})

test('removing says who is cut off and what stays open', () => {
  const udp = port()
  const tcp = port({ id: 2, transport: 'tcp' })
  const both = removePortConsequence(udp, [udp, tcp])
  expect(both).toContain('play.example.com:27777 are disconnected')
  expect(both).toContain('27777/tcp stays open')
  const pending = removePortConsequence(port({ state: 'pending' }), [])
  expect(pending).not.toContain('disconnected')
  expect(pending).not.toContain('stays open')
  const beside = removePortConsequence(udp, [
    udp,
    port({ id: 2, transport: 'tcp', state: 'pending' }),
  ])
  expect(beside).not.toContain('stays open')
  // Its container is back, and so are the clients on it.
  const stuck = port({
    state: 'releasing',
    state_reason: 'Still open: no image',
  })
  expect(removePortConsequence(stuck, [stuck])).toContain('are disconnected')
})

test('a domain points at an address by A or AAAA and at a name by CNAME', () => {
  expect(
    ['203.0.113.7', '2001:db8::7', 'play.example.com'].map(dnsRecordFor)
  ).toEqual(['A', 'AAAA', 'CNAME'])
})

const SERVER = {
  node_id: 0,
  name: 'control-plane',
  public_address: '203.0.113.7',
  public_address_configured: true,
  pool: POOL,
}
const OPEN = {
  configured: true,
  reason_code: null,
  reason: null,
  setup_path: null,
}
const NO_POOL = {
  configured: false,
  reason_code: 'no_pool',
  reason: 'No ports.',
  setup_path: null,
}

const pool = (overrides: Partial<PublicPortPool> = {}): PublicPortPool => ({
  node_id: 4,
  name: 'worker-1',
  capability: OPEN,
  ranges: [{ start: 7000, end: 7999 }],
  publish_address: null,
  effective_publish_address: '10.0.0.4',
  public_address: null,
  ephemeral_range: { start: 32768, end: 60999 },
  ports: [],
  revision: 41,
  ...overrides,
})

describe('portServers', () => {
  const data = {
    capability: OPEN,
    server: SERVER,
    can_choose_server: false,
  }

  test('an environment tied to a server has only that one', () => {
    expect(portServers(data, [pool()]).map((s) => s.nodeId)).toEqual([0])
  })

  test('a free one can go to any server that opens ports', () => {
    const pools = [
      pool({ node_id: 0 }),
      pool(),
      pool({ node_id: 5, capability: NO_POOL }),
    ]
    const servers = portServers({ ...data, can_choose_server: true }, pools)
    expect(servers.map((s) => s.nodeId)).toEqual([0, 4])
    expect(servers[1].publicAddress).toBe('10.0.0.4')
  })

  test('its own server being closed does not hide the others', () => {
    const closed = { ...data, capability: NO_POOL, can_choose_server: true }
    expect(portServers(closed, [pool()]).map((s) => s.nodeId)).toEqual([4])
    expect(portServers(closed, undefined)).toEqual([])
  })
})

const VALUES: AddPortValues = {
  serverId: 0,
  serviceName: '',
  transport: 'both',
  containerPort: 7777,
  publicPort: Number.NaN,
  name: ' game ',
  acknowledged: false,
}

describe('adding a port', () => {
  const schema = addPortSchema({
    servers: portServers(
      { capability: OPEN, server: SERVER, can_choose_server: false },
      undefined
    ),
    needsService: true,
    needsAcknowledgement: true,
  })
  const problems = (values: Partial<AddPortValues>) =>
    schema
      .safeParse({
        ...VALUES,
        serviceName: 'server',
        acknowledged: true,
        ...values,
      })
      .error?.issues.map((issue) => issue.path[0]) ?? []

  test('accepts what the server would', () => {
    expect(problems({})).toEqual([])
    expect(problems({ publicPort: 25000 })).toEqual([])
  })

  test.each([
    ['containerPort', { containerPort: Number.NaN }],
    ['containerPort', { containerPort: 70000 }],
    ['publicPort', { publicPort: 7777 }],
    ['serviceName', { serviceName: '' }],
    ['acknowledged', { acknowledged: false }],
    ['name', { name: 'two words' }],
  ] as const)('%s is asked for before anything is sent', (field, values) => {
    expect(problems(values)).toEqual([field])
  })

  test('sends only what was chosen', () => {
    expect(
      addPortBody(VALUES, {
        server: SERVER,
        unprotected_by: [],
        compose: false,
      })
    ).toEqual({ name: 'game', transport: 'both', container_port: 7777 })
  })

  test('sends the service, server, port and acknowledgement when they matter', () => {
    expect(
      addPortBody(
        {
          ...VALUES,
          serverId: 4,
          serviceName: 'server',
          publicPort: 7100,
          acknowledged: true,
        },
        {
          server: SERVER,
          unprotected_by: ['Password protection'],
          compose: true,
        }
      )
    ).toEqual({
      name: 'game',
      transport: 'both',
      container_port: 7777,
      service_name: 'server',
      public_port: 7100,
      node_id: 4,
      acknowledge_unprotected: true,
    })
  })

  test('the first port is the game, the next ones are named after theirs', () => {
    expect(defaultPortName([], 7777)).toBe('game')
    expect(defaultPortName([{ name: 'game' }], 27015)).toBe('port-27015')
    expect(defaultPortName([{ name: 'game' }], undefined)).toBe('')
  })
})

describe('a server pool', () => {
  const form = { ports: '20000-29999', publicAddress: '', publishAddress: '' }

  test('an address left empty goes back to the automatic one', () => {
    expect(poolBody(form, 41)).toEqual({
      ranges: [{ start: 20000, end: 29999 }],
      publish_address: null,
      public_address: null,
      revision: 41,
    })
  })

  test.each([
    ['ports', { ports: 'x' }],
    ['publishAddress', { publishAddress: '0.0.0.0' }],
    ['publishAddress', { publishAddress: 'eth0' }],
    ['publishAddress', { publishAddress: '127.0.0.1' }],
    ['publishAddress', { publishAddress: '224.0.0.1' }],
    ['publishAddress', { publishAddress: '169.254.1.1' }],
    ['publishAddress', { publishAddress: '255.255.255.255' }],
    ['publicAddress', { publicAddress: 'play.example.com:7777' }],
    ['publicAddress', { publicAddress: '203.0.113.7:7777' }],
    ['publicAddress', { publicAddress: '203.0.113.700' }],
    ['publicAddress', { publicAddress: '-play.example.com' }],
    ['publicAddress', { publicAddress: '127.0.0.1' }],
    ['publicAddress', { publicAddress: '::1' }],
    ['publicAddress', { publicAddress: 'https://play.example.com' }],
  ] as const)('refuses an invalid %s', (field, values) => {
    const result = poolSchema.safeParse({ ...form, ...values })
    expect(result.error?.issues.map((issue) => issue.path[0])).toEqual([field])
  })

  test.each([
    { publishAddress: '10.0.0.4' },
    { publishAddress: '203.0.113.7' },
    { publicAddress: '203.0.113.7' },
    { publicAddress: '2001:db8::7' },
    { publicAddress: 'play.example.com.' },
    { publicAddress: 'game-1' },
  ])('accepts %p', (values) => {
    expect(poolSchema.safeParse({ ...form, ...values }).success).toBe(true)
  })

  test('names why a server opens none', () => {
    const label = (reason_code: string | null) =>
      poolStatus({ capability: { ...NO_POOL, reason_code }, ranges: [] }).label
    expect(
      [
        null,
        'no_pool',
        'denied_by_host_policy',
        'no_address',
        'turned_off',
        'no_workloads',
      ].map(label)
    ).toEqual([
      'Open',
      'No ports open',
      'Refused',
      'Needs an address',
      'Off',
      'Runs no projects',
    ])
  })
})
