// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { describe, expect, test } from 'bun:test'
import {
  comparisonLabel,
  formatChange,
  kpiChange,
  metricToAggregation,
  parseOverviewMetric,
  previousWindow,
  whatChangedWindow,
} from './overview-kpis'

describe('previousWindow', () => {
  test('has the same length and ends where the window starts', () => {
    const start = new Date('2026-01-02T00:00:00Z')
    const end = new Date('2026-01-03T00:00:00Z')
    const previous = previousWindow(start, end)
    expect(previous.start.toISOString()).toBe('2026-01-01T00:00:00.000Z')
    expect(previous.end.toISOString()).toBe(start.toISOString())
  })
})

describe('kpiChange', () => {
  test('up and down in percent', () => {
    expect(kpiChange({ current: 138, previous: 100 })).toEqual({
      kind: 'delta',
      direction: 'up',
      amount: 38,
      unit: 'percent',
      better: 'up',
    })
    const down = kpiChange({ current: 92, previous: 100 })
    expect(down.kind === 'delta' && down.direction).toBe('down')
  })

  test('from zero is new, never +100%', () => {
    expect(kpiChange({ current: 269, previous: 0 })).toEqual({ kind: 'new' })
  })

  test('both zero shows no change', () => {
    expect(kpiChange({ current: 0, previous: 0 })).toEqual({ kind: 'none' })
  })

  test('a missing value shows no change', () => {
    expect(
      kpiChange({ current: 27.8, previous: null, unit: 'points' })
    ).toEqual({ kind: 'none' })
  })

  test('rates change in points', () => {
    const change = kpiChange({
      current: 27.8,
      previous: 31,
      unit: 'points',
      better: 'down',
    })
    expect(change.kind).toBe('delta')
    if (change.kind !== 'delta') return
    expect(change.unit).toBe('points')
    expect(change.direction).toBe('down')
    expect(change.amount).toBeCloseTo(3.2)
  })
})

describe('formatChange', () => {
  const comparison = 'the previous 24 hours'

  test('a falling bounce rate is good', () => {
    const formatted = formatChange(
      kpiChange({
        current: 27.8,
        previous: 31,
        unit: 'points',
        better: 'down',
      }),
      comparison
    )
    expect(formatted?.text).toBe('3.2 pt')
    expect(formatted?.tone).toBe('good')
    expect(formatted?.description).toBe(
      'down 3.2 points versus the previous 24 hours'
    )
  })

  test('falling visitors are bad', () => {
    const formatted = formatChange(
      kpiChange({ current: 92, previous: 100 }),
      comparison
    )
    expect(formatted?.text).toBe('8.0%')
    expect(formatted?.tone).toBe('bad')
    expect(formatted?.description).toBe(
      'down 8.0% versus the previous 24 hours'
    )
  })

  test('rising visitors are good and name the period', () => {
    const formatted = formatChange(
      kpiChange({ current: 138, previous: 100 }),
      comparison
    )
    expect(formatted).toEqual({
      text: '38%',
      direction: 'up',
      tone: 'good',
      description: 'up 38% versus the previous 24 hours',
    })
  })

  test('new and none', () => {
    expect(formatChange({ kind: 'new' }, comparison)?.text).toBe('New')
    expect(formatChange({ kind: 'none' }, comparison)).toBeNull()
  })

  test('a change that rounds to nothing is flat and neutral', () => {
    const formatted = formatChange(
      kpiChange({ current: 1001, previous: 1000 }),
      comparison
    )
    expect(formatted?.direction).toBe('flat')
    expect(formatted?.tone).toBe('neutral')
  })
})

describe('comparisonLabel', () => {
  test('names each preset', () => {
    const none = [undefined, undefined] as const
    expect(comparisonLabel('lasthour', ...none)).toBe('the previous hour')
    expect(comparisonLabel('6hours', ...none)).toBe('the previous 6 hours')
    expect(comparisonLabel('24hours', ...none)).toBe('the previous 24 hours')
    expect(comparisonLabel('7days', ...none)).toBe('the previous 7 days')
  })

  test('measures a custom range', () => {
    const start = new Date('2026-01-01T00:00:00Z')
    expect(
      comparisonLabel('custom', start, new Date('2026-01-01T03:00:00Z'))
    ).toBe('the previous 3 hours')
    expect(
      comparisonLabel('custom', start, new Date('2026-01-11T00:00:00Z'))
    ).toBe('the previous 10 days')
    expect(comparisonLabel('custom', undefined, undefined)).toBe(
      'the previous period'
    )
  })
})

describe('metric parameters', () => {
  test('page views draw events; unknown metrics are visitors', () => {
    expect(metricToAggregation('page_views')).toBe('events')
    expect(metricToAggregation('sessions')).toBe('sessions')
    expect(parseOverviewMetric('sessions')).toBe('sessions')
    expect(parseOverviewMetric('bounce_rate')).toBe('visitors')
    expect(parseOverviewMetric(null)).toBe('visitors')
  })

  test('What changed has windows only for the four presets', () => {
    expect(whatChangedWindow('24hours')).toBe('24')
    expect(whatChangedWindow('7days')).toBe('168')
    expect(whatChangedWindow('custom')).toBeUndefined()
    expect(whatChangedWindow('30days')).toBeUndefined()
  })
})
