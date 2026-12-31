// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { describe, expect, test } from 'bun:test'
import { limitRows, reasons } from './limits.js'

describe('temps apikeys limits', () => {
  test('a server without limits says so', () => {
    expect(limitRows({ max_lifetime_days: null, require_expiry: false, unused_warning_days: 90 })).toEqual([
      ['Longest lifetime', 'no limit'],
      ['Expiry required', 'no'],
      ['Pointed out when unused for', '90 days'],
    ])
  })

  test('a longest lifetime means every key expires', () => {
    expect(limitRows({ max_lifetime_days: 30, require_expiry: false, unused_warning_days: null })).toEqual([
      ['Longest lifetime', '30 days'],
      ['Expiry required', 'yes'],
      ['Pointed out when unused for', 'never'],
    ])
  })

  test('expiry can be required without a longest lifetime', () => {
    expect(limitRows({ require_expiry: true })[1]).toEqual(['Expiry required', 'yes'])
  })
})

test('a key in the list says why it is pointed out', () => {
  expect(reasons({ outside_limits: true, unused: true, expires_at: null })).toBe('never expires, unused')
  expect(reasons({ outside_limits: true, unused: false, expires_at: '2030-01-01T00:00:00Z' })).toBe('lives too long')
  expect(reasons({ outside_limits: false, unused: true, expires_at: null })).toBe('unused')
  expect(reasons({ expires_at: null })).toBe('')
})
