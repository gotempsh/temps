// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { describe, expect, test } from 'bun:test'
import type { ProposedDestination } from '../../api/types.gen.js'
import { chooseDestinations, countAllowed, endpointOf, MAX_APPLIED, nothingToAdd, outcome, parseDays } from './recorded.js'

function destination(over: Partial<ProposedDestination> = {}): ProposedDestination {
  return {
    host: 'api.example.com',
    address: '203.0.113.7',
    port: 443,
    connections: 1,
    first_seen: '2026-01-01T00:00:00Z',
    last_seen: '2026-01-01T00:00:00Z',
    already_allowed: false,
    host_addresses: 1,
    ...over,
  }
}

const list = {
  destinations: [
    destination(),
    destination({ address: '203.0.113.8' }),
    destination({ host: null, address: '2001:db8::7', port: 8443 }),
    destination({ host: 'done.example.com', address: '203.0.113.9', already_allowed: true }),
    destination({ host: 'lost.example.com', address: null }),
  ],
}

describe('chooseDestinations', () => {
  test('a host means every address of it', () => {
    expect(chooseDestinations(list, { destination: ['API.example.com'] })).toEqual([
      { address: '203.0.113.7', port: 443, host: 'api.example.com' },
      { address: '203.0.113.8', port: 443, host: 'api.example.com' },
    ])
  })

  test('an address and port means that one', () => {
    expect(chooseDestinations(list, { destination: ['[2001:db8::7]:8443'] })).toEqual([
      { address: '2001:db8::7', port: 8443 },
    ])
  })

  test('--all leaves out what is allowed or has no address', () => {
    expect(chooseDestinations(list, { all: true }).map((d) => d.address)).toEqual([
      '203.0.113.7',
      '203.0.113.8',
      '2001:db8::7',
    ])
  })

  test('nothing is chosen by default', () => {
    expect(() => chooseDestinations(list, {})).toThrow('--destination')
    expect(() => chooseDestinations(list, { all: true, destination: ['x'] })).toThrow('not both')
  })

  test('refuses a destination that was not recorded or cannot be allowed', () => {
    expect(() => chooseDestinations(list, { destination: ['typo.example.com'] })).toThrow('typo.example.com')
    expect(() => chooseDestinations(list, { destination: ['lost.example.com'] })).toThrow('lost.example.com')
  })

  test('refuses more than one request takes', () => {
    const many = Array.from({ length: MAX_APPLIED + 1 }, (_, i) =>
      destination({ address: `203.0.${Math.floor(i / 250)}.${i % 250}` }),
    )
    expect(() => chooseDestinations({ destinations: many }, { all: true })).toThrow(`at most ${MAX_APPLIED}`)
  })
})

test('an empty choice says whether it is allowed already or was never recorded', () => {
  const done = destination({ already_allowed: true })
  const alias = { ...done, host: 'alias.example.com' }
  expect(countAllowed({ destinations: [done, alias] }, { all: true })).toBe(1)
  expect(nothingToAdd({ destinations: [done] }, 1)).toBe('Everything chosen is already allowed')
  for (const destinations of [[], [destination({ address: null })]]) {
    expect(countAllowed({ destinations }, { all: true })).toBe(0)
    expect(nothingToAdd({ destinations }, 0)).toStartWith('Nothing to allow')
  }
})

test('what was already allowed is counted also when something new is added', () => {
  const options = { destination: ['done.example.com', '203.0.113.7:443'] }
  expect(chooseDestinations(list, options)).toHaveLength(1)
  const allowed = countAllowed(list, options)
  // One more was allowed by somebody else in between: the server counts that.
  const reported = outcome({ created: [], already_allowed: 1 }, allowed, { warnings: [] })
  expect(reported).toEqual({ created: [], already_allowed: 2, warnings: [] })
})

test('endpointOf brackets IPv6', () => {
  expect(endpointOf(destination())).toBe('203.0.113.7:443')
  expect(endpointOf(destination({ address: '2001:db8::7' }))).toBe('[2001:db8::7]:443')
  expect(endpointOf(destination({ port: null }))).toBeNull()
})

test('parseDays keeps to what the server looks at', () => {
  expect(parseDays(undefined)).toBeUndefined()
  expect(parseDays('7')).toBe(7)
  for (const bad of ['0', '31', 'x']) expect(() => parseDays(bad)).toThrow('--days')
})
