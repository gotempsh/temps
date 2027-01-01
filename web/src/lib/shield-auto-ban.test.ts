// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { expect, test } from 'bun:test'
import {
  autoBanFromForm,
  autoBanSchema,
  autoBanToForm,
  banSchedule,
  fmtBanLength,
  toBanLength,
} from './shield-auto-ban'

const DEFAULTS = {
  enabled: false,
  probe_threshold: 5,
  first_ban_minutes: 60,
  backoff_multiplier: 24,
  max_ban_minutes: 10_080,
  forget_after_days: 30,
}

function schedule(first: number, multiplier: number, max: number) {
  const { minutes, capped } = banSchedule({
    first_ban_minutes: first,
    backoff_multiplier: multiplier,
    max_ban_minutes: max,
  })
  return [...minutes.map(fmtBanLength), ...(capped ? [] : ['…'])]
}

test('a length is said in one unit, or in parts when none is whole', () => {
  expect([5, 60, 270, 1440, 2430, 10_080].map(fmtBanLength)).toEqual([
    '5 minutes',
    '1 hour',
    '4 h 30 min',
    '1 day',
    '1 d 16 h 30 min',
    '7 days',
  ])
  expect(toBanLength(2880)).toEqual({ amount: 2, unit: 'days' })
})

test('each ban multiplies the last one until the longest', () => {
  expect(schedule(60, 24, 10_080)).toEqual(['1 hour', '1 day', '7 days'])
  expect(schedule(60, 2, 180)).toEqual(['1 hour', '2 hours', '3 hours'])
  // Always the same length.
  expect(schedule(60, 1, 10_080)).toEqual(['1 hour'])
  expect(schedule(60, 24, 60)).toEqual(['1 hour'])
  // Still growing after the last one shown.
  expect(schedule(5, 2, 129_600)).toEqual([
    '5 minutes',
    '10 minutes',
    '20 minutes',
    '40 minutes',
    '1 h 20 min',
    '…',
  ])
})

test('the form saves what it was opened with', () => {
  const { enabled: _enabled, ...rest } = DEFAULTS
  const form = autoBanSchema.parse(autoBanToForm(DEFAULTS))
  expect(autoBanFromForm(form)).toEqual(rest)
})

test('values the server refuses are caught beside their field', () => {
  const form = autoBanToForm(DEFAULTS)
  const problems = (change: object) =>
    autoBanSchema
      .safeParse({ ...form, ...change })
      .error?.issues.map((issue) => issue.path.join('.'))
  expect(problems({ probe_threshold: 0 })).toEqual(['probe_threshold'])
  expect(problems({ probe_threshold: Number.NaN })).toEqual(['probe_threshold'])
  expect(problems({ backoff_multiplier: 1.5 })).toEqual(['backoff_multiplier'])
  expect(problems({ first_ban: { amount: 4, unit: 'minutes' } })).toEqual([
    'first_ban.amount',
  ])
  expect(problems({ max_ban: { amount: 91, unit: 'days' } })).toEqual([
    'max_ban.amount',
  ])
  expect(problems({ max_ban: { amount: 30, unit: 'minutes' } })).toEqual([
    'max_ban.amount',
  ])
})
