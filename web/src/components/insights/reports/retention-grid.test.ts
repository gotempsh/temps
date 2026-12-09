// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { expect, test } from 'bun:test'
import {
  cellShade,
  cohortWeekLabel,
  fmtRate,
  isCookielessRefusal,
  retentionRows,
  segmentLabel,
} from './retention-grid'

test('rows index each week by its period and count the widest cohort', () => {
  const { rows, periodCount } = retentionRows(
    [
      {
        cohort_start: '2026-11-23T00:00:00Z',
        visitors: 100,
        periods: [
          { period: 0, rate: 1, visitors: 100, complete: true },
          { period: 1, rate: 0.3, visitors: 30, complete: true },
          { period: 2, rate: 0.1, visitors: 10, complete: false },
        ],
      },
      {
        cohort_start: '2026-11-30T00:00:00Z',
        visitors: 40,
        periods: [{ period: 0, rate: 1, visitors: 40, complete: false }],
      },
    ],
    null
  )
  expect(periodCount).toBe(3)
  expect(rows[0].week).toBe('Week of 23 Nov')
  expect(rows[0].periods[1]?.rate).toBe(0.3)
  expect(rows[1].periods[1]).toBeUndefined()
  expect(rows[1].segment).toBeNull()
})

test('segments read as people say them', () => {
  expect(segmentLabel('control', 'flag_variant')).toBe('control')
  expect(segmentLabel(null, 'flag_variant')).toBe('Not exposed to the flag')
  expect(segmentLabel('error_in_first_session', 'error_in_first_session')).toBe(
    'Error in first session'
  )
  expect(segmentLabel('x', null)).toBeNull()
})

test('a higher rate is a stronger shade of one hue', () => {
  expect(cellShade(0)).toContain('var(--chart-1) 5%')
  expect(cellShade(1)).toContain('var(--chart-1) 90%')
  expect(cellShade(4)).toBe(cellShade(1))
  expect(fmtRate(0.3125)).toBe('31.3%')
  expect(cohortWeekLabel('2026-12-07T00:00:00Z')).toBe('Week of 7 Dec')
})

test('only a cookieless 422 counts as the cookieless refusal', () => {
  expect(
    isCookielessRefusal({
      status: 422,
      type: 'https://temps.sh/probs/retention-unavailable-cookieless',
    })
  ).toBe(true)
  expect(isCookielessRefusal({ status: 422, type: 'other' })).toBe(false)
  expect(isCookielessRefusal(undefined)).toBe(false)
})
