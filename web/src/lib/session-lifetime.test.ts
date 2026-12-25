// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { describe, expect, test } from 'bun:test'
import {
  describeSessionLifetime,
  parseSessionIdleMinutes,
  validateSessionIdleMinutes,
  validateSessionLifetimeHours,
} from './session-lifetime'

describe('validateSessionLifetimeHours', () => {
  test('accepts the bounds the server accepts', () => {
    expect(validateSessionLifetimeHours(1)).toBe(true)
    expect(validateSessionLifetimeHours(168)).toBe(true)
    expect(validateSessionLifetimeHours(2160)).toBe(true)
  })

  test('refuses what the server refuses', () => {
    expect(validateSessionLifetimeHours(0)).toContain('between 1 and 2160')
    expect(validateSessionLifetimeHours(2161)).toContain('between 1 and 2160')
    expect(validateSessionLifetimeHours(1.5)).toBe(
      'Enter a whole number of hours'
    )
    expect(validateSessionLifetimeHours(Number.NaN)).toBe(
      'Enter a whole number of hours'
    )
  })
})

describe('describeSessionLifetime', () => {
  test('reads whole days as days and the rest as hours', () => {
    expect(describeSessionLifetime(168)).toBe('7 days')
    expect(describeSessionLifetime(24)).toBe('1 day')
    expect(describeSessionLifetime(36)).toBe('36 hours')
    expect(describeSessionLifetime(1)).toBe('1 hour')
    expect(describeSessionLifetime(0)).toBe('')
  })
})

describe('the idle limit', () => {
  test('empty is no limit', () => {
    expect(validateSessionIdleMinutes(' ')).toBe(true)
    expect(parseSessionIdleMinutes(' ')).toBeNull()
  })

  test('accepts and refuses what the server does', () => {
    for (const minutes of ['5', '30', '10080']) {
      expect(validateSessionIdleMinutes(minutes)).toBe(true)
      expect(parseSessionIdleMinutes(minutes)).toBe(Number(minutes))
    }
    for (const minutes of ['0', '4', '10081', '7.5', 'soon']) {
      expect(typeof validateSessionIdleMinutes(minutes)).toBe('string')
    }
  })
})
