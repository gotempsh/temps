// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { expect, test } from 'bun:test'
import { formattersFor } from './format'

const NOON = '2026-09-17T12:00:00Z'

test('numbers and dates follow the console, not the browser', () => {
  expect(formattersFor('en').number(1234.5)).toBe('1,234.5')
  expect(formattersFor('de').number(1234.5)).toBe('1.234,5')
  expect(formattersFor('en').date(NOON)).toBe('Sep 17, 2026')
  expect(formattersFor('ja').date(NOON)).toBe('2026/09/17')
  expect(formattersFor('en').percent(0.1234)).toBe('12.3%')
})

test('time passed is said in the largest unit that fits', () => {
  const ago = (seconds: number, locale: 'en' | 'es' = 'en') =>
    formattersFor(locale).relative(
      new Date(Date.parse(NOON) - seconds * 1000),
      NOON
    )
  expect(ago(30)).toBe('30 seconds ago')
  expect(ago(3 * 3600)).toBe('3 hours ago')
  expect(ago(86_400)).toBe('yesterday')
  expect(ago(-2 * 86_400)).toBe('in 2 days')
  expect(ago(3 * 3600, 'es')).toBe('hace 3 horas')
  expect(ago(0)).toBe('now')
})

test('a value that is no date or number is a dash', () => {
  const format = formattersFor('en')
  expect(format.date('soon')).toBe('—')
  expect(format.relative('soon')).toBe('—')
  expect(format.number(Number.NaN)).toBe('—')
})

test('a language builds its formatters once', () => {
  expect(formattersFor('fr')).toBe(formattersFor('fr'))
})
