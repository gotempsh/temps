// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { describe, expect, test } from 'bun:test'
import { buildPolicy, namesEveryLimit, nextPageCommand, policyRequest, reasons } from './policy.js'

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

describe('replacing limits the server cannot read', () => {
  const every = { maxLifetime: '30', requireExpiry: true, unusedAfter: 'none' }

  test('a change that names every limit needs no stored ones', () => {
    expect(namesEveryLimit(every)).toBe(true)
    expect(buildPolicy(undefined, every)).toEqual({
      max_lifetime_days: 30,
      require_expiry: true,
      unused_warning_days: null,
    })
    // --no-require-expiry names the limit too.
    expect(namesEveryLimit({ ...every, requireExpiry: false })).toBe(true)
  })

  test('a partial change is refused without them, and says how to replace', () => {
    for (const partial of [{ maxLifetime: '30' }, { requireExpiry: true }, { maxLifetime: '30', unusedAfter: '60' }]) {
      expect(namesEveryLimit(partial)).toBe(false)
      expect(() => buildPolicy(undefined, partial)).toThrow('name all three')
    }
  })
})

describe('a change made over limits that were read', () => {
  const read = { max_lifetime_days: 90, require_expiry: true, unused_warning_days: 90 }

  test('names them, so the server can refuse it when they changed meanwhile', () => {
    expect(policyRequest(read, { unusedAfter: '30' })).toEqual({
      max_lifetime_days: 90,
      require_expiry: true,
      unused_warning_days: 30,
      replaces: read,
    })
  })

  test('one that names every limit read nothing and replaces whatever is stored', () => {
    const request = policyRequest(undefined, { maxLifetime: '30', requireExpiry: false, unusedAfter: 'none' })
    expect(request).toEqual({ max_lifetime_days: 30, require_expiry: false, unused_warning_days: null })
    expect('replaces' in request).toBe(false)
  })
})

test('the next page of the report keeps the page size', () => {
  expect(nextPageCommand(1, 1)).toBe('temps apikeys policy report --page 2 --page-size 1')
  expect(nextPageCommand(3, 50)).toBe('temps apikeys policy report --page 4 --page-size 50')
  // The default size needs no flag.
  expect(nextPageCommand(1, 20)).toBe('temps apikeys policy report --page 2')
})

test('a reported credential says why', () => {
  expect(reasons({ outside_policy: true, unused: true, expires_at: null })).toBe('never expires, unused')
  expect(reasons({ outside_policy: true, unused: false, expires_at: '2030-01-01T00:00:00Z' })).toBe('lives too long')
  expect(reasons({ outside_policy: false, unused: true, expires_at: null })).toBe('unused')
})
