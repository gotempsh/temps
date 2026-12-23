// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { expect, test } from 'bun:test'
import type { CredentialPolicy } from '@/api/client'
import {
  dayCount,
  expiryRequired,
  latestExpiryDate,
  policyChanged,
  policySummary,
  policyUnreadable,
  samePolicy,
  withinLifetime,
} from './credential-policy'

const policy = (over: Partial<CredentialPolicy> = {}): CredentialPolicy => ({
  max_lifetime_days: null,
  require_expiry: false,
  unused_warning_days: 90,
  ...over,
})

test('no limit allows any lifetime and no expiry', () => {
  expect(withinLifetime(undefined, 3650)).toBe(true)
  expect(withinLifetime(policy(), 3650)).toBe(true)
  expect(expiryRequired(undefined)).toBe(false)
  expect(expiryRequired(policy())).toBe(false)
  expect(latestExpiryDate(policy())).toBeUndefined()
})

test('a limit bounds the lifetime and implies an expiry', () => {
  const limited = policy({ max_lifetime_days: 30 })
  expect(withinLifetime(limited, 30)).toBe(true)
  expect(withinLifetime(limited, 31)).toBe(false)
  expect(expiryRequired(limited)).toBe(true)
  expect(latestExpiryDate(limited, Date.UTC(2026, 0, 1, 23))).toBe('2026-01-31')
})

test('an expiry can be required without a limit', () => {
  expect(expiryRequired(policy({ require_expiry: true }))).toBe(true)
  expect(withinLifetime(policy({ require_expiry: true }), 3650)).toBe(true)
})

test('counts days', () => {
  expect(dayCount(1)).toBe('1 day')
  expect(dayCount(90)).toBe('90 days')
})

test('only stored limits that do not parse count as unreadable', () => {
  expect(
    policyUnreadable({
      type: 'https://temps.sh/probs/credential-policy-unreadable',
      title: 'Credential Policy Unreadable',
      status: 500,
      detail: 'the stored credential policy cannot be read',
    })
  ).toBe(true)
  // Limits may be in force behind any other failure.
  expect(
    policyUnreadable({
      type: 'https://temps.sh/probs/database-error',
      title: 'Database Error',
      status: 500,
      detail: 'connection lost',
    })
  ).toBe(false)
  expect(policyUnreadable(new TypeError('Failed to fetch'))).toBe(false)
  expect(policyUnreadable(undefined)).toBe(false)
})

test('only a save refused over newer limits counts as changed', () => {
  expect(
    policyChanged({
      type: 'https://temps.sh/probs/credential-policy-changed',
      title: 'Credential Policy Changed',
      status: 409,
      detail: 'the credential policy changed since it was read',
    })
  ).toBe(true)
  expect(
    policyChanged({
      type: 'https://temps.sh/probs/invalid-credential-policy',
      title: 'Invalid Credential Policy',
      status: 400,
      detail: 'max_lifetime_days is 0',
    })
  ).toBe(false)
  expect(policyChanged(undefined)).toBe(false)
})

test('limits are compared by what they say and named in one line', () => {
  expect(samePolicy(policy(), policy())).toBe(true)
  expect(samePolicy(policy(), policy({ max_lifetime_days: 30 }))).toBe(false)
  expect(samePolicy(policy(), policy({ require_expiry: true }))).toBe(false)
  expect(samePolicy(policy(), policy({ unused_warning_days: null }))).toBe(
    false
  )
  expect(policySummary(policy({ max_lifetime_days: 30 }))).toBe(
    'longest lifetime 30 days, an expiry required, a warning after 90 days unused'
  )
  expect(policySummary(policy({ unused_warning_days: null }))).toBe(
    'no longest lifetime, no expiry required, no warning for unused keys'
  )
})
