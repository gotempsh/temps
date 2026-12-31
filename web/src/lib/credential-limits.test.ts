// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { expect, test } from 'bun:test'
import type { CredentialLimits } from '@/api/client'
import {
  dayCount,
  expiryRequired,
  latestExpiryDate,
  unusedNote,
  withinLifetime,
} from './credential-limits'

const limits = (over: Partial<CredentialLimits> = {}): CredentialLimits => ({
  max_lifetime_days: null,
  require_expiry: false,
  unused_warning_days: 90,
  ...over,
})

test('no limit allows any lifetime and no expiry', () => {
  expect(withinLifetime(undefined, 3650)).toBe(true)
  expect(withinLifetime(limits(), 3650)).toBe(true)
  expect(expiryRequired(undefined)).toBe(false)
  expect(expiryRequired(limits())).toBe(false)
  expect(latestExpiryDate(limits())).toBeUndefined()
})

test('a limit bounds the lifetime and implies an expiry', () => {
  const limited = limits({ max_lifetime_days: 30 })
  expect(withinLifetime(limited, 30)).toBe(true)
  expect(withinLifetime(limited, 31)).toBe(false)
  expect(expiryRequired(limited)).toBe(true)
  expect(latestExpiryDate(limited, Date.UTC(2026, 0, 1, 23))).toBe('2026-01-31')
})

test('an expiry can be required without a limit', () => {
  expect(expiryRequired(limits({ require_expiry: true }))).toBe(true)
  expect(withinLifetime(limits({ require_expiry: true }), 3650)).toBe(true)
})

test('counts days', () => {
  expect(dayCount(1)).toBe('1 day')
  expect(dayCount(90)).toBe('90 days')
})

test('the unused note names the period when it is known', () => {
  expect(unusedNote(90)).toBe('Not used for 90 days')
  expect(unusedNote(1)).toBe('Not used for 1 day')
  expect(unusedNote(null)).toBe('Not used for a long time')
  expect(unusedNote()).toBe('Not used for a long time')
})
