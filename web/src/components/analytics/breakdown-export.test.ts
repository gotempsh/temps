// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { expect, test } from 'bun:test'
import { dimensionOfColumn } from '@/components/insights/saved-insight-href'
import {
  breakdownAggregation,
  breakdownColumn,
  breakdownCustomEventsOnly,
  breakdownLimit,
  breakdownWindowDays,
} from './breakdown-export'

test('each dimension page exports its own column, and opens again from it', () => {
  expect(breakdownColumn('browsers')).toBe('browser')
  expect(breakdownColumn('events')).toBe('event_name')
  for (const dimension of ['browsers', 'events', 'countries'] as const) {
    const column = breakdownColumn(dimension)
    expect(column && dimensionOfColumn(column)).toBe(dimension)
  }
})

test('a saved breakdown keeps 1 to 90 whole days of the range', () => {
  const end = new Date('2026-12-07T00:00:00Z')
  expect(breakdownWindowDays(new Date('2026-11-30T00:00:00Z'), end)).toBe(7)
  expect(breakdownWindowDays(new Date('2025-01-01T00:00:00Z'), end)).toBe(90)
  expect(breakdownWindowDays(new Date('2026-12-06T00:00:00Z'), end)).toBe(1)
  expect(breakdownWindowDays(undefined, end)).toBe(30)
})

test('a range under a day is not saved as a day', () => {
  const end = new Date('2026-12-07T00:00:00Z')
  expect(breakdownWindowDays(new Date('2026-12-06T23:00:00Z'), end)).toBeNull()
  expect(breakdownWindowDays(new Date('2026-12-06T06:00:00Z'), end)).toBeNull()
})

test('a limit in the URL is used only when the API accepts it', () => {
  expect(breakdownLimit('5')).toBe(5)
  for (const value of [null, '', '0', '101', '2.5', 'x'])
    expect(breakdownLimit(value)).toBeUndefined()
})

test('only the events page keeps to custom events', () => {
  expect(breakdownCustomEventsOnly('events')).toBe(true)
  expect(breakdownCustomEventsOnly('browsers')).toBe(false)
})

test('the events page counts events, every other dimension visitors', () => {
  expect(breakdownAggregation('events')).toBe('events')
  expect(breakdownAggregation('browsers')).toBe('visitors')
  expect(breakdownAggregation('countries')).toBe('visitors')
})
