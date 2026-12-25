// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { describe, expect, test } from 'bun:test'
import {
  CUSTOM_DATE,
  LONGEST_ALLOWED,
  earliestExpiryDate,
  effectiveExpiryChoice,
  expiryChoices,
  expiryDateInput,
  expiryForUpdate,
  expiryFromDateInput,
  linkExpiryPreset,
  longestAllowedExpiry,
  presetExpiry,
} from './api-key-expiry'

// A key created by `temps login` expires 90 days after sign-in, at that time.
const STORED = '2026-12-05T17:30:00Z'

test('saving a key without touching its expiry keeps the stored timestamp', () => {
  const shown = expiryDateInput(STORED)
  expect(shown).toBe('2026-12-05')
  expect(expiryForUpdate(shown, STORED)).toBe(STORED)
})

test('an expired key saves with its expiry unchanged', () => {
  const expired = '2020-01-01T12:00:00Z'
  expect(expiryForUpdate(expiryDateInput(expired), expired)).toBe(expired)
})

test('a changed or cleared date replaces the stored expiry', () => {
  expect(expiryForUpdate('2027-01-10', STORED)).toBe('2027-01-10T00:00:00.000Z')
  expect(expiryForUpdate('', STORED)).toBeNull()
  expect(expiryForUpdate('2027-01-10', null)).toBe('2027-01-10T00:00:00.000Z')
  expect(expiryForUpdate('', null)).toBeNull()
})

test('the earliest pickable expiry is tomorrow in UTC, never today', () => {
  expect(earliestExpiryDate(new Date('2026-11-05T23:59:00Z'))).toBe(
    '2026-11-06'
  )
  expect(earliestExpiryDate(new Date('2026-12-31T00:00:00Z'))).toBe(
    '2027-01-01'
  )
  // Today's date as an expiry is 00:00 UTC today: already in the past.
  expect(Date.parse(expiryFromDateInput('2026-11-05')!)).toBeLessThan(
    Date.parse('2026-11-05T08:00:00Z')
  )
})

describe('the expiry choices under a longest lifetime', () => {
  const limit = (days: number | null) => ({ max_lifetime_days: days })

  test('no limit, or one no preset reaches, offers every preset and nothing else', () => {
    for (const limits of [undefined, limit(null), limit(366), limit(3650)]) {
      expect(expiryChoices(limits)).toEqual({
        presets: ['1d', '7d', '30d', '90d', '1y'],
        longestDays: null,
      })
    }
  })

  test('a limit that cuts presets off offers itself, whatever is selected', () => {
    expect(expiryChoices(limit(45))).toEqual({
      presets: ['1d', '7d', '30d'],
      longestDays: 45,
    })
    // The default preset stands for the longest allowed...
    expect(effectiveExpiryChoice('1y', limit(45))).toBe(LONGEST_ALLOWED)
    // ...a shorter one is kept, and the longest can be chosen again after it.
    expect(effectiveExpiryChoice('7d', limit(45))).toBe('7d')
    expect(effectiveExpiryChoice(LONGEST_ALLOWED, limit(45))).toBe(
      LONGEST_ALLOWED
    )
    expect(effectiveExpiryChoice(CUSTOM_DATE, limit(45))).toBe(CUSTOM_DATE)
  })

  test('"longest" without a limit that cuts a preset is the longest preset', () => {
    expect(effectiveExpiryChoice(LONGEST_ALLOWED, undefined)).toBe('1y')
    expect(effectiveExpiryChoice(LONGEST_ALLOWED, limit(400))).toBe('1y')
  })

  test('a copied link carries a preset that opens as the same choice', () => {
    expect(linkExpiryPreset(CUSTOM_DATE)).toBeNull()
    expect(linkExpiryPreset('30d')).toBe('30d')
    const carried = linkExpiryPreset(LONGEST_ALLOWED)
    expect(carried).toBe('1y')
    expect(effectiveExpiryChoice(carried ?? '1d', limit(45))).toBe(
      LONGEST_ALLOWED
    )
  })
})

describe('the expiry sent for "longest allowed"', () => {
  const NOW = new Date('2026-06-01T10:00:00Z')

  test('is left to the server while its default lifetime reaches the limit', () => {
    // Without an expiry a key gets 90 days or the limit, whichever is
    // shorter, so up to 90 days the server's answer is the limit itself.
    expect(longestAllowedExpiry(45, NOW)).toBeUndefined()
    expect(longestAllowedExpiry(90, NOW)).toBeUndefined()
  })

  test('is named when the limit is longer than the default lifetime', () => {
    // Left out, a 200-day limit would give a 90-day key.
    expect(longestAllowedExpiry(200, NOW)).toBe('2026-12-18T10:00:00.000Z')
    expect(longestAllowedExpiry(91, NOW)).toBe('2026-08-31T10:00:00.000Z')
  })

  test('is left out when no limit cuts a preset off', () => {
    expect(longestAllowedExpiry(null, NOW)).toBeUndefined()
  })
})

test('a preset is named, except the default one while the limits are unknown', () => {
  const now = new Date('2026-12-10T12:00:00Z')
  const none = { max_lifetime_days: null }
  expect(presetExpiry('90d', none, now)).toBe('2027-03-10T12:00:00.000Z')
  expect(presetExpiry('90d', undefined, now)).toBeUndefined()
  // A lifetime someone picked is sent, and refused if it is too long.
  expect(presetExpiry('30d', undefined, now)).toBe('2027-01-09T12:00:00.000Z')
})
