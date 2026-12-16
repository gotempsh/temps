// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { expect, test } from 'bun:test'
import { clampToDays, daysRange } from './funnel-drop-off'

test('a saved window opens as the last N days, within 90', () => {
  const now = Date.parse('2026-12-07T12:00:00Z')
  expect(daysRange(14, now)?.from.toISOString()).toBe(
    '2026-11-23T12:00:00.000Z'
  )
  expect(daysRange(0, now)).toBeUndefined()
  expect(daysRange(91, now)).toBeUndefined()
  expect(daysRange(Number.NaN, now)).toBeUndefined()
})

test('a range longer than the limit keeps its last days', () => {
  const to = new Date('2026-12-07T12:00:00Z')
  const from = new Date('2026-01-01T00:00:00Z')
  const window = clampToDays(from, to, 90)
  expect(window.clamped).toBe(true)
  expect(window.days).toBe(90)
  expect(window.start).toBe('2026-09-08T12:00:00.000Z')
})
