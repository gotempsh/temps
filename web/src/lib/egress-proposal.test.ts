// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { describe, expect, test } from 'bun:test'
import type { ProposedDestination } from '@/api/client'
import {
  destinationKey,
  destinationName,
  toAllow,
  unavailableReason,
} from './egress-proposal'

function destination(
  over: Partial<ProposedDestination> = {}
): ProposedDestination {
  return {
    host: 'api.example.com',
    address: '203.0.113.7',
    port: 443,
    connections: 3,
    first_seen: '2026-01-01T00:00:00Z',
    last_seen: '2026-01-02T00:00:00Z',
    already_allowed: false,
    host_addresses: 1,
    ...over,
  }
}

describe('destinationName', () => {
  test('uses the host, or the address when the app used no name', () => {
    expect(destinationName(destination())).toBe('api.example.com:443')
    expect(destinationName(destination({ host: null }))).toBe('203.0.113.7:443')
    expect(
      destinationName(destination({ host: null, address: '2001:db8::7' }))
    ).toBe('[2001:db8::7]:443')
  })
})

describe('toAllow', () => {
  test('sends only what was picked and can be applied', () => {
    const picked = destination()
    const left = destination({ address: '203.0.113.8' })
    const allowed = destination({
      address: '203.0.113.9',
      already_allowed: true,
    })
    const unresolved = destination({ address: null })
    expect(
      toAllow(
        [picked, left, allowed, unresolved],
        new Set([picked, allowed, unresolved].map(destinationKey))
      )
    ).toEqual([{ address: '203.0.113.7', port: 443, host: 'api.example.com' }])
  })

  test('sends an address and port once when two hosts share it', () => {
    const first = destination({ host: 'a.example.com' })
    const second = destination({ host: 'b.example.com' })
    expect(
      toAllow([first, second], new Set([first, second].map(destinationKey)))
    ).toHaveLength(1)
  })
})

test('says why a destination cannot be picked', () => {
  expect(unavailableReason(destination())).toBeNull()
  expect(unavailableReason(destination({ already_allowed: true }))).toBe(
    'Allowed'
  )
  expect(unavailableReason(destination({ port: null }))).toBe(
    'No address recorded'
  )
})
