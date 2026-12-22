// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { describe, expect, test } from 'bun:test'
import {
  computeTracesTimeWindow,
  traceTimeBounds,
  traceDetailPath,
  traceTimeBoundsFromSearch,
  tracesListTimeBounds,
  windowMovesOnRefresh,
  type TracesTimeRange,
} from './traces-time-window'

const FIXED_NOW = new Date('2026-08-04T12:00:00.000Z')

describe('computeTracesTimeWindow', () => {
  const cases: Array<[TracesTimeRange, string]> = [
    ['1h', '2026-08-04T11:00:00.000Z'],
    ['6h', '2026-08-04T06:00:00.000Z'],
    ['24h', '2026-08-03T12:00:00.000Z'],
    ['7d', '2026-07-28T12:00:00.000Z'],
    ['30d', '2026-07-05T12:00:00.000Z'],
  ]

  for (const [range, expectedStart] of cases) {
    test(`${range} anchors start relative to now`, () => {
      const window = computeTracesTimeWindow(range, FIXED_NOW)
      expect(window.endTime).toBe(FIXED_NOW.toISOString())
      expect(window.startTime).toBe(expectedStart)
    })
  }

  test('a later now advances end_time (refresh contract)', () => {
    const first = computeTracesTimeWindow('24h', FIXED_NOW)
    const later = new Date('2026-08-04T12:05:00.000Z')
    const second = computeTracesTimeWindow('24h', later)

    expect(second.endTime).toBe(later.toISOString())
    expect(second.endTime > first.endTime).toBe(true)
    // Span ingested at 12:02 would miss first.end (12:00) but land in second.
    const ingestedAt = '2026-08-04T12:02:00.000Z'
    expect(ingestedAt > first.endTime).toBe(true)
    expect(ingestedAt <= second.endTime).toBe(true)
  })
})

describe('tracesListTimeBounds', () => {
  const window = computeTracesTimeWindow('24h', FIXED_NOW)

  test('applies the window when not searching by trace id', () => {
    expect(tracesListTimeBounds(undefined, window)).toEqual({
      start_time: window.startTime,
      end_time: window.endTime,
    })
    expect(tracesListTimeBounds('', window)).toEqual({
      start_time: window.startTime,
      end_time: window.endTime,
    })
  })

  test('retains partition bounds when searching by trace id', () => {
    expect(tracesListTimeBounds('abc123def456', window)).toEqual({
      start_time: window.startTime,
      end_time: window.endTime,
    })
  })
})

describe('trace detail time bounds', () => {
  const trace = {
    trace_id: '0123456789abcdef0123456789abcdef',
    start_time: '2026-08-04T12:00:00.000Z',
    duration_ms: 12_000,
  }

  test('includes trace duration and clock-skew padding', () => {
    expect(traceTimeBounds(trace)).toEqual({
      start_time: '2026-08-04T11:55:00.000Z',
      end_time: '2026-08-04T12:05:12.000Z',
    })
  })

  test('a shared detail link round-trips the window independent of the current date', () => {
    const url = new URL(traceDetailPath(trace), 'https://example.test/traces/')
    expect(url.pathname).toBe(`/traces/${trace.trace_id}`)
    expect(traceTimeBoundsFromSearch(url.searchParams)).toEqual(
      traceTimeBounds(trace)
    )
  })

  test('legacy links leave timestamp lookup to the backend', () => {
    expect(traceTimeBoundsFromSearch(new URLSearchParams())).toEqual({
      start_time: undefined,
      end_time: undefined,
    })
  })

  test('invalid explicit link bounds reach server validation', () => {
    expect(
      traceTimeBoundsFromSearch(new URLSearchParams('start_time=invalid'))
    ).toEqual({ start_time: 'invalid', end_time: undefined })
  })

  test('invalid summaries fall back to backend bounds', () => {
    for (const summary of [
      { ...trace, start_time: 'invalid' },
      { ...trace, duration_ms: -1 },
      { ...trace, duration_ms: Infinity },
      { ...trace, duration_ms: 32 * 24 * 3600_000 },
    ])
      expect(traceTimeBounds(summary)).toEqual({})
  })
})

describe('windowMovesOnRefresh', () => {
  test('a relative range re-anchors on now', () => {
    const current = computeTracesTimeWindow('24h', FIXED_NOW)
    const later = new Date(FIXED_NOW.getTime() + 60_000)
    expect(windowMovesOnRefresh('24h', current, later)).toBe(true)
  })

  test('a custom range keeps its window, so Refresh must re-request it', () => {
    const range = 'custom:2026-01-01T00:00:00.000Z/2026-01-02T00:00:00.000Z'
    const current = computeTracesTimeWindow(range, FIXED_NOW)
    const later = new Date(FIXED_NOW.getTime() + 60_000)
    expect(windowMovesOnRefresh(range, current, later)).toBe(false)
  })
})
