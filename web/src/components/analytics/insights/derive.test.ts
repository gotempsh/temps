// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { expect, test } from 'bun:test'
import { deriveBurstInsight, deriveKpiChangeInsight } from './derive'

const comparison = 'the previous 24 hours'

test('a 38% rise in visitors is one sentence with the change', () => {
  const insight = deriveKpiChangeInsight({
    label: 'Visitors',
    current: 138,
    previous: 100,
    comparison,
  })
  expect(insight?.title).toBe('Visitors are up 38% on the previous 24 hours.')
  expect(insight?.value).toBe('+38%')
  expect(insight?.tone).toBe('positive')
})

test('a fall reads as down and negative', () => {
  const insight = deriveKpiChangeInsight({
    label: 'Page views',
    current: 50,
    previous: 100,
    comparison,
  })
  expect(insight?.title).toBe(
    'Page views are down 50% on the previous 24 hours.'
  )
  expect(insight?.value).toBe('-50%')
  expect(insight?.tone).toBe('negative')
})

test('a change under 20% is not news', () => {
  expect(
    deriveKpiChangeInsight({
      label: 'Visitors',
      current: 119,
      previous: 100,
      comparison,
    })
  ).toBeNull()
  // 20% exactly is.
  expect(
    deriveKpiChangeInsight({
      label: 'Visitors',
      current: 120,
      previous: 100,
      comparison,
    })
  ).not.toBeNull()
})

test('a previous period under 20 is too thin to compare', () => {
  expect(
    deriveKpiChangeInsight({
      label: 'Visitors',
      current: 190,
      previous: 19,
      comparison,
    })
  ).toBeNull()
  expect(
    deriveKpiChangeInsight({
      label: 'Visitors',
      current: 5,
      previous: 0,
      comparison,
    })
  ).toBeNull()
})

function hourly(counts: Record<string, number>) {
  return Object.entries(counts).map(([date, count]) => ({ date, count }))
}

test('80% of a range in one hour is a burst', () => {
  const insight = deriveBurstInsight(
    hourly({
      '2026-11-10T14:00:00Z': 2,
      '2026-11-10T15:00:00Z': 40,
      '2026-11-10T16:00:00Z': 8,
    }),
    24
  )
  expect(insight?.id).toBe('stat-burst')
  expect(insight?.title).toStartWith('Most visitors came in one hour, around ')
  expect(insight?.value).toBe('80%')
})

test('the burst names the series the chart shows', () => {
  const insight = deriveBurstInsight(
    hourly({ '2026-11-10T15:00:00Z': 20 }),
    24,
    'page views'
  )
  expect(insight?.title).toStartWith('Most page views came in one hour')
})

test('no burst when the peak holds less than 80%', () => {
  expect(
    deriveBurstInsight(
      hourly({
        '2026-11-10T14:00:00Z': 3,
        '2026-11-10T15:00:00Z': 7,
        '2026-11-10T16:00:00Z': 1,
      }),
      24
    )
  ).toBeNull()
})

test('no burst from too few visits or too short a range', () => {
  expect(
    deriveBurstInsight(hourly({ '2026-11-10T15:00:00Z': 9 }), 24)
  ).toBeNull()
  expect(
    deriveBurstInsight(hourly({ '2026-11-10T15:00:00Z': 50 }), 5)
  ).toBeNull()
})

test('rows of one hour add up before the peak is picked', () => {
  // Two rows inside 15:00 make one bucket of 40 against 10 elsewhere.
  const insight = deriveBurstInsight(
    hourly({
      '2026-11-10T15:00:00Z': 20,
      '2026-11-10T15:30:00Z': 20,
      '2026-11-10T18:00:00Z': 10,
    }),
    24
  )
  expect(insight?.value).toBe('80%')
})
