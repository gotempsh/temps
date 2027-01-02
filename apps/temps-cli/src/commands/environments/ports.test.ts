// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { describe, expect, test } from 'bun:test'
import type { PublicPort, PublicPortsResponse } from '../../api/types.gen.js'
import { runWithApi } from '../../lib/mock-api.js'
import { registerEnvironmentsCommands } from './index.js'
import { addPortWarnings, buildAddPortRequest, findPort } from './ports.js'

const PORTS = '/projects/4/environments/7/public-ports'
const ENVIRONMENTS = {
  'GET /projects/4/environments': [{ id: 7, slug: 'production', name: 'Production', deployment_config: {} }],
}
const base = ['environments', 'ports']
const target = ['production', '-p', '4']

function port(overrides: Partial<PublicPort> = {}): PublicPort {
  return {
    id: 1,
    name: 'game',
    service_name: 'server',
    transport: 'udp',
    container_port: 7777,
    public_port: 27777,
    state: 'active',
    state_reason: null,
    address: 'play.example.com:27777',
    created_at: '2026-01-01T00:00:00Z',
    ...overrides,
  }
}

function status(overrides: Partial<PublicPortsResponse> = {}): PublicPortsResponse {
  return {
    capability: { configured: true, reason_code: null, reason: null, setup_path: null },
    server: {
      node_id: 0,
      name: 'control-plane',
      public_address: 'play.example.com',
      public_address_configured: true,
      pool: [{ start: 20000, end: 29999 }],
    },
    can_choose_server: false,
    ports: [],
    unprotected_by: [],
    stop_timeout_seconds: 60,
    compose: true,
    services: [{ name: 'server', suggested_ports: [] }],
    blockers: [],
    ...overrides,
  }
}

describe('buildAddPortRequest', () => {
  test('only what was given is sent', () => {
    expect(buildAddPortRequest({ containerPort: '7777', protocol: 'UDP' })).toEqual({
      name: 'port-7777',
      transport: 'udp',
      container_port: 7777,
    })
    expect(
      buildAddPortRequest({
        containerPort: '25565',
        protocol: 'both',
        publicPort: '25565',
        name: 'game',
        service: 'server',
        node: 'control-plane',
      }),
    ).toEqual({
      name: 'game',
      transport: 'both',
      container_port: 25565,
      public_port: 25565,
      service_name: 'server',
      node_id: 0,
    })
  })

  test.each([
    [{ containerPort: '7777', protocol: 'sctp' }, 'Unknown --protocol "sctp"'],
    [{ containerPort: '70000', protocol: 'udp' }, '--container-port'],
    [{ containerPort: '7777', protocol: 'udp', publicPort: '0' }, '--public-port'],
    [{ containerPort: '7777', protocol: 'udp', node: 'worker-a' }, '--node must be a node id'],
  ])('%p is refused: %s', (options, message) => {
    expect(() => buildAddPortRequest(options)).toThrow(message)
  })
})

describe('findPort', () => {
  const ports = [port(), port({ id: 2, transport: 'tcp' }), port({ id: 3, name: 'query', public_port: 27015 })]

  test('by port and protocol, name or id', () => {
    expect(findPort(ports, '27777/tcp').id).toBe(2)
    expect(findPort(ports, 'query').id).toBe(3)
    expect(findPort(ports, '1').id).toBe(1)
  })

  test('a name two ports share is not guessed', () => {
    expect(() => findPort(ports, 'game')).toThrow('names more than one port')
    const numbered = [port({ id: 12 }), port({ id: 13, name: '12', public_port: 27015 })]
    expect(() => findPort(numbered, '12')).toThrow('27777/udp (game, id 12), 27015/udp (12, id 13)')
    expect(findPort(numbered, '13').name).toBe('12')
    expect(() => findPort(ports, 'nope')).toThrow('There are: 27777/udp (game, id 1)')
    expect(() => findPort([], 'game')).toThrow('has no public ports')
  })
})

test('only the first port changes how an environment deploys', () => {
  expect(addPortWarnings('game/production', status()).join(' ')).toContain('60 seconds')
  expect(addPortWarnings('game/production', status({ ports: [port()] }))).toEqual([])
  expect(
    addPortWarnings('game/production', status({ ports: [port()], unprotected_by: ['Password protection'] })).join(' '),
  ).toContain('Password protection')
})

describe('temps environments ports', () => {
  const add = [...base, 'add', ...target, '--container-port', '7777', '--protocol', 'udp']

  test('wrong flags fail before any request', async () => {
    const run = await runWithApi(registerEnvironmentsCommands, [...base, 'add', ...target, '--container-port', 'x', '--protocol', 'udp'], {})
    expect(run.error?.message ?? run.stderr).toContain('--container-port')
    expect(run.requests).toEqual([])
  })

  test('--yes claims the port and acknowledges what will not protect it', async () => {
    const run = await runWithApi(registerEnvironmentsCommands, [...add, '--yes'], {
      ...ENVIRONMENTS,
      [`GET ${PORTS}`]: status({ unprotected_by: ['Password protection'] }),
      [`POST ${PORTS}`]: { ports: [port({ state: 'pending' })] },
    })
    expect(run.error).toBeUndefined()
    expect(run.bodies).toEqual([
      {
        request: `POST ${PORTS}`,
        body: { name: 'port-7777', transport: 'udp', container_port: 7777, acknowledge_unprotected: true },
      },
    ])
    expect(run.stdout).toContain('reachable at play.example.com:27777 over UDP after its next deployment')
  })

  test('without a terminal and without --yes nothing is claimed', async () => {
    const run = await runWithApi(
      registerEnvironmentsCommands,
      add,
      { ...ENVIRONMENTS, [`GET ${PORTS}`]: status() },
      { stdin: '' },
    )
    expect(run.requests.filter((request) => request.startsWith('POST'))).toEqual([])
  })

  test('list says why none can be opened and why one failed', async () => {
    const run = await runWithApi(registerEnvironmentsCommands, [...base, 'list', ...target], {
      ...ENVIRONMENTS,
      [`GET ${PORTS}`]: status({
        capability: { configured: false, reason_code: 'turned_off', reason: 'Public ports are turned off.', setup_path: null },
        ports: [port({ state: 'failed', state_reason: 'port 27777 is already in use' })],
      }),
    })
    expect(run.error).toBeUndefined()
    const printed = `${run.stdout}\n${run.stderr}`
    expect(printed).toContain('Public ports are turned off.')
    expect(printed).toContain('play.example.com:27777')
    expect(printed).toContain('port 27777 is already in use')
  })

  test('remove names the port by id and says it is still closing', async () => {
    const run = await runWithApi(registerEnvironmentsCommands, [...base, 'remove', 'production', '27777/udp', '-p', '4', '--yes'], {
      ...ENVIRONMENTS,
      [`GET ${PORTS}`]: status({ ports: [port({ id: 12 })] }),
      [`DELETE ${PORTS}/12`]: { id: 12, freed: false },
    })
    expect(run.error).toBeUndefined()
    expect(run.requests).toContain(`DELETE ${PORTS}/12`)
    expect(run.stdout).toContain('Closing game (27777/udp)')
  })

  test('a refused port carries the reason', async () => {
    const run = await runWithApi(registerEnvironmentsCommands, [...add, '--yes'], {
      ...ENVIRONMENTS,
      [`GET ${PORTS}`]: status({ ports: [port()] }),
      [`POST ${PORTS}`]: Response.json(
        { title: 'Port taken', status: 409, detail: "UDP port 7777 on server 'control-plane' is already taken" },
        { status: 409 },
      ),
    })
    expect(run.error?.message).toContain('already taken')
  })
})
