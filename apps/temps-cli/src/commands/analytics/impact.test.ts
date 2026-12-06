// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { describe, expect, test } from 'bun:test'
import { changeFromOptions, describeComparison, parseImpactMetric, parseImpactMetrics } from './impact'

describe('parseImpactMetric', () => {
  test('accepts the metrics, case-insensitively', () => {
    expect(parseImpactMetric(' Error_Rate ')).toBe('error_rate')
  })

  test('names the valid metrics', () => {
    expect(() => parseImpactMetric('happiness')).toThrow(
      '--metric must be one of visitors, conversion, bounce_rate, error_rate, p95_latency, revenue; got "happiness"',
    )
  })

  test('checks every entry of a list', () => {
    expect(parseImpactMetrics('error_rate, p95_latency')).toBe('error_rate,p95_latency')
    expect(() => parseImpactMetrics('error_rate,nope')).toThrow('got "nope"')
  })
})

describe('changeFromOptions', () => {
  test('maps each flag to its change kind', () => {
    expect(changeFromOptions({ deployment: '12' })).toEqual({ change_kind: 'deployment', change_id: 12 })
    expect(changeFromOptions({ flagChange: '90' })).toEqual({ change_kind: 'flag_change', change_id: 90 })
    expect(changeFromOptions({ alarm: '4' })).toEqual({ change_kind: 'alarm', change_id: 4 })
    expect(changeFromOptions({ at: '2026-11-20T10:00:00Z' })).toEqual({
      change_kind: 'instant',
      at: '2026-11-20T10:00:00Z',
    })
  })

  test('needs exactly one', () => {
    expect(() => changeFromOptions({})).toThrow('exactly one of --deployment, --flag-change, --alarm and --at')
    expect(() => changeFromOptions({ deployment: '1', alarm: '2' })).toThrow('exactly one')
  })
})

describe('describeComparison', () => {
  const window = (value: number | null) => ({
    start: '2026-11-19T10:00:00Z',
    end: '2026-11-20T10:00:00Z',
    value,
    sample_size: 10_000,
  })

  test('shows a ratio as a percentage with the verdict and reason', () => {
    expect(
      describeComparison({
        metric: 'error_rate',
        unit: 'ratio',
        before: window(0.01),
        after: window(0.02),
        baseline: [],
        relative_change: 1,
        verdict: 'regressed',
        verdict_reason: 'The 95% interval on the change is entirely on the bad side',
      }),
    ).toBe(
      'error_rate: 1.00% → 2.00% (+100.0%)  regressed: The 95% interval on the change is entirely on the bad side',
    )
  })

  test('shows revenue per hour in its currency and a missing value as n/a', () => {
    expect(
      describeComparison({
        metric: 'revenue',
        unit: 'minor_units_per_hour',
        currency: 'EUR',
        before: window(1234.56),
        after: window(null),
        baseline: [],
        verdict: 'not_enough_data',
        verdict_reason: 'There was nothing to measure in one of the windows',
      }),
    ).toBe('revenue: 1234.6 EUR/h → n/a  not_enough_data: There was nothing to measure in one of the windows')
  })
})
