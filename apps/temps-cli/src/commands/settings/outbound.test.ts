// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { describe, expect, test } from 'bun:test'
import type { OutboundConnection, OutboundConnectionsResponse } from '../../api/types.gen.js'
import { runWithApi } from '../../lib/mock-api.js'
import { registerSettingsCommands } from './index.js'
import { allowlistLines, buildPrivateServer } from './outbound.js'

function destination(over: Partial<OutboundConnection>): OutboundConnection {
  return {
    id: 'update_check',
    title: 'Update check',
    trigger: 'automatic',
    hosts: ['api.example.com'],
    ports: ['443/tcp'],
    purpose: 'Looks for a newer release.',
    when: 'Every two hours',
    stopped_by: 'Settings > Outgoing connections > Private server',
    stopped_by_private_server: true,
    stopped: false,
    ...over,
  }
}

const open: OutboundConnectionsResponse = { private_server: false, public_address: null, destinations: [destination({})] }

describe('buildPrivateServer', () => {
  test('no change flag means show, not save', () => {
    expect(buildPrivateServer(open, {})).toBeNull()
    expect(buildPrivateServer(open, { json: true, allowlist: true })).toBeNull()
  })

  test('one flag keeps the other value as it is', () => {
    const stored = { private_server: true, public_address: '203.0.113.7' }
    expect(buildPrivateServer(stored, { public: true })).toEqual({ enabled: false, public_address: '203.0.113.7' })
    expect(buildPrivateServer(stored, { publicAddress: '203.0.113.8' })).toEqual({ enabled: true, public_address: '203.0.113.8' })
    expect(buildPrivateServer(stored, { clearPublicAddress: true })).toEqual({ enabled: true, public_address: null })
  })

  test('contradicting flags are refused', () => {
    expect(() => buildPrivateServer(open, { private: true, public: true })).toThrow(/not both/)
    expect(() => buildPrivateServer(open, { publicAddress: '203.0.113.7', clearPublicAddress: true })).toThrow(/not both/)
  })
})

test('the allow-list names each host once and leaves stopped ones out', () => {
  expect(
    allowlistLines([
      destination({ hosts: ['b.example.com', 'a.example.com'] }),
      destination({ hosts: ['b.example.com'], ports: ['80/tcp', '443/tcp'] }),
      destination({ hosts: ['stopped.example.com'], stopped: true }),
    ]),
  ).toEqual(['a.example.com\t443/tcp', 'b.example.com\t443/tcp,80/tcp'])
})

describe('temps settings outbound', () => {
  test('lists without saving; --private saves and keeps the stored address', async () => {
    const stored = { ...open, public_address: '203.0.113.7' }
    const routes = {
      'GET /settings/outbound-connections': stored,
      'PUT /settings/private-server': { ...stored, private_server: true },
    }
    const show = await runWithApi(registerSettingsCommands, ['settings', 'outbound'], routes)
    expect(show.error).toBeUndefined()
    expect(show.requests).toEqual(['GET /settings/outbound-connections'])
    expect(show.stdout).toContain('api.example.com')
    const save = await runWithApi(registerSettingsCommands, ['settings', 'outbound', '--private', '--json'], routes)
    expect(save.bodies).toEqual([
      { request: 'PUT /settings/private-server', body: { enabled: true, public_address: '203.0.113.7' } },
    ])
    expect(JSON.parse(save.stdout).private_server).toBe(true)
  })

  test('a refused address is reported with the reason', async () => {
    const run = await runWithApi(registerSettingsCommands, ['settings', 'outbound', '--public-address', '127.0.0.1'], {
      'GET /settings/outbound-connections': open,
      'PUT /settings/private-server': () =>
        Response.json({ title: 'Invalid Public Address', detail: 'no other machine can reach that address' }, { status: 400 }),
    })
    expect(run.error?.message).toMatch(/no other machine can reach that address/)
  })
})
