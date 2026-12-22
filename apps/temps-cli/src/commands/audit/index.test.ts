// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { test, expect, describe } from 'bun:test'
import { formatAuditUser, hostCommand, formatIpLocation, joinLocationParts, formatAuditData } from './index.js'

describe('formatAuditUser', () => {
  test('prefers the user name when present', () => {
    expect(formatAuditUser({ user: { id: 1, name: 'Ada', email: 'ada@example.com' } })).toBe('Ada')
  })

  test('falls back to email when the name is empty', () => {
    expect(formatAuditUser({ user: { id: 1, name: '', email: 'ada@example.com' } })).toBe(
      'ada@example.com',
    )
  })

  test('falls back to the raw ID when the account has been deleted', () => {
    expect(formatAuditUser({ user: null, user_id: 42 })).toBe('ID: 42')
  })

  test('falls back to the raw ID when user is absent entirely', () => {
    expect(formatAuditUser({ user_id: 7 })).toBe('ID: 7')
  })

  test('names the server host for a change made by a command run there', () => {
    const data = { actor: { kind: 'host_command', command: 'temps setup' } }
    expect(formatAuditUser({ user: null, user_id: null, data })).toBe('server host')
    expect(hostCommand(data)).toBe('temps setup')
  })

  test('names the plugin or deployment token that made a change', () => {
    expect(
      formatAuditUser({ user_id: null, data: { actor: { kind: 'plugin', name: 'example' } } }),
    ).toBe('plugin example')
    expect(
      formatAuditUser({
        user_id: null,
        data: { actor_kind: 'deployment_token', deployment_token_name: 'checkout-app' },
      }),
    ).toBe('deployment token checkout-app')
    expect(formatAuditUser({ user_id: null, data: { actor_kind: 'deployment_token' } })).toBe(
      'deployment token',
    )
  })

  test('says system, never a null ID, for a record with no user at all', () => {
    expect(formatAuditUser({ user: null, user_id: null, data: {} })).toBe('system')
    expect(formatAuditUser({})).toBe('system')
    expect(hostCommand(null)).toBeUndefined()
    expect(hostCommand({ actor: { kind: 'plugin', command: 'x' } })).toBeUndefined()
  })
})

describe('formatIpLocation', () => {
  test('renders a dash when there is no IP info at all', () => {
    expect(formatIpLocation(null)).toBe('-')
    expect(formatIpLocation(undefined)).toBe('-')
  })

  test('joins city and country', () => {
    expect(formatIpLocation({ ip: '1.2.3.4', city: 'Madrid', country: 'ES' })).toBe('Madrid, ES')
  })

  test('renders city alone when country is missing', () => {
    expect(formatIpLocation({ ip: '1.2.3.4', city: 'Madrid' })).toBe('Madrid')
  })

  test('renders country alone when city is missing', () => {
    expect(formatIpLocation({ ip: '1.2.3.4', country: 'ES' })).toBe('ES')
  })

  test('renders a dash when IP info has neither city nor country', () => {
    expect(formatIpLocation({ ip: '1.2.3.4' })).toBe('-')
  })
})

describe('joinLocationParts', () => {
  test('joins city and country without a fallback dash', () => {
    expect(joinLocationParts({ ip: '1.2.3.4', city: 'Madrid', country: 'ES' })).toBe('Madrid, ES')
  })

  test('returns an empty string when there is nothing to join', () => {
    expect(joinLocationParts({ ip: '1.2.3.4' })).toBe('')
    expect(joinLocationParts(null)).toBe('')
  })
})

describe('formatAuditData', () => {
  test('returns string data untouched, without quoting', () => {
    expect(formatAuditData('plain text')).toBe('plain text')
  })

  test('pretty-prints object data as JSON', () => {
    expect(formatAuditData({ a: 1 })).toBe(JSON.stringify({ a: 1 }, null, 2))
  })

  test('falls back to String() for values JSON.stringify cannot serialise', () => {
    const circular: Record<string, unknown> = {}
    circular.self = circular
    expect(formatAuditData(circular)).toBe(String(circular))
  })
})
