// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { expect, test } from 'bun:test'
import type { OutboundConnection } from '@/api/client/types.gen'
import { firewallAllowlist, groupDestinations } from './outbound-connections'

function destination(changes: Partial<OutboundConnection>): OutboundConnection {
  return {
    id: 'update_check',
    title: 'Look for a newer release',
    trigger: 'automatic',
    hosts: ['api.example.com'],
    ports: ['443/tcp'],
    purpose: 'p',
    when: 'w',
    stopped_by: 's',
    stopped_by_private_server: true,
    stopped: false,
    ...changes,
  }
}

test('the firewall list merges a shared host and leaves out what is stopped', () => {
  expect(
    firewallAllowlist([
      destination({ hosts: ['git.example.com'], ports: ['443/tcp', '22/tcp'] }),
      destination({ hosts: ['api.example.com', 'git.example.com'] }),
      destination({ hosts: ['stats.example.com'], stopped: true }),
    ])
  ).toBe('api.example.com 443/tcp\ngit.example.com 22/tcp,443/tcp')
})

test('destinations are grouped by what triggers them, without empty groups', () => {
  const groups = groupDestinations([
    destination({ id: 'b', trigger: 'configured' }),
    destination({ id: 'a' }),
  ])
  expect(
    groups.map((group) => [group.trigger, group.destinations.length])
  ).toEqual([
    ['automatic', 1],
    ['configured', 1],
  ])
})
