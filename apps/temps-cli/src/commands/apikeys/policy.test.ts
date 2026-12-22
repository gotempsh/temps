// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { describe, expect, test } from 'bun:test'
import { buildPolicy, reasons } from './policy.js'

const current = { max_lifetime_days: 90, require_expiry: false, unused_warning_days: 60 }

describe('temps apikeys policy set', () => {
  test('changes only what was passed', () => {
    expect(buildPolicy(current, { requireExpiry: true })).toEqual({ ...current, require_expiry: true })
    expect(buildPolicy(current, { maxLifetime: '30' })).toEqual({ ...current, max_lifetime_days: 30 })
    expect(buildPolicy(current, { unusedAfter: 'none' })).toEqual({ ...current, unused_warning_days: null })
    expect(buildPolicy(current, { maxLifetime: 'none', requireExpiry: false })).toEqual({
      ...current,
      max_lifetime_days: null,
    })
  })

  test('refuses no change and day counts the server refuses', () => {
    expect(() => buildPolicy(current, {})).toThrow('Nothing to change')
    for (const value of ['0', '-5', '1.5', '3651', 'ninety', '']) {
      expect(() => buildPolicy(current, { maxLifetime: value })).toThrow('--max-lifetime')
      expect(() => buildPolicy(current, { unusedAfter: value })).toThrow('--unused-after')
    }
  })
})

test('a reported credential says why', () => {
  expect(reasons({ outside_policy: true, unused: true, expires_at: null })).toBe('never expires, unused')
  expect(reasons({ outside_policy: true, unused: false, expires_at: '2030-01-01T00:00:00Z' })).toBe('lives too long')
  expect(reasons({ outside_policy: false, unused: true, expires_at: null })).toBe('unused')
})
