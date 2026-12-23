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
    expect(buildPrivateServer({})).toBeNull()
    expect(buildPrivateServer({ json: true, allowlist: true })).toBeNull()
  })

  test('only what a flag names is sent, so nothing somebody else changed is undone', () => {
    expect(buildPrivateServer({ private: true })).toEqual({ enabled: true })
    expect(buildPrivateServer({ public: true })).toEqual({ enabled: false })
    expect(buildPrivateServer({ publicAddress: '203.0.113.8' })).toEqual({ public_address: '203.0.113.8' })
    expect(buildPrivateServer({ clearPublicAddress: true })).toEqual({ public_address: null })
    expect(buildPrivateServer({ private: true, publicAddress: '203.0.113.8' })).toEqual({
      enabled: true,
      public_address: '203.0.113.8',
    })
  })

  test('contradicting flags are refused', () => {
    expect(() => buildPrivateServer({ private: true, public: true })).toThrow(/not both/)
    expect(() => buildPrivateServer({ publicAddress: '203.0.113.7', clearPublicAddress: true })).toThrow(/not both/)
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
  test('lists without saving; --private saves only that', async () => {
    const stored = { ...open, public_address: '203.0.113.7' }
    const routes = {
      'GET /settings/outbound-connections': stored,
      'PATCH /settings/private-server': { ...stored, private_server: true },
    }
    const show = await runWithApi(registerSettingsCommands, ['settings', 'outbound'], routes)
    expect(show.error).toBeUndefined()
    expect(show.requests).toEqual(['GET /settings/outbound-connections'])
    expect(show.stdout).toContain('api.example.com')
    expect(show.stdout).toContain('When: Every two hours')
    const save = await runWithApi(registerSettingsCommands, ['settings', 'outbound', '--private', '--json'], routes)
    expect(save.bodies).toEqual([
      { request: 'PATCH /settings/private-server', body: { enabled: true } },
    ])
    expect(JSON.parse(save.stdout).private_server).toBe(true)
  })

  test('a refused address is reported with the reason', async () => {
    const run = await runWithApi(registerSettingsCommands, ['settings', 'outbound', '--public-address', '127.0.0.1'], {
      'GET /settings/outbound-connections': open,
      'PATCH /settings/private-server': () =>
        Response.json({ title: 'Invalid Public Address', detail: 'no other machine can reach that address' }, { status: 400 }),
    })
    expect(run.error?.message).toMatch(/no other machine can reach that address/)
  })
})
