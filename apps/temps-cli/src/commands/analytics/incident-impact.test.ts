// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { describe, expect, test } from 'bun:test'
import { describeIncidentMetric, incidentSelector } from './incident-impact'

describe('incident impact', () => {
  test('one selector at a time', () => {
    expect(incidentSelector({ alarm: '8' })).toEqual({ source: 'alarm', id: 8 })
    expect(incidentSelector({ incident: '3' })).toEqual({ source: 'uptime_incident', id: 3 })
    expect(incidentSelector({ start: 'a', end: 'b' })).toEqual({ source: 'window', start: 'a', end: 'b' })
    expect(() => incidentSelector({})).toThrow('exactly one')
    expect(() => incidentSelector({ alarm: '1', incident: '2' })).toThrow('exactly one')
    expect(() => incidentSelector({ start: 'a' })).toThrow('go together')
  })

  test('revenue reads in major units with its shortfall', () => {
    expect(
      describeIncidentMetric({
        metric: 'revenue',
        goal_id: null,
        currency: 'USD',
        unit: 'minor_units',
        during: 1000,
        baseline: [],
        baseline_mean: 3000,
        baseline_min: 3000,
        baseline_max: 3000,
        change: -2000,
        relative_change: -2 / 3,
        estimated_shortfall: 2000,
        verdict: 'below_normal',
        verdict_reason: '1000 is below all 4 earlier weeks (3000 to 3000)',
      }),
    ).toBe(
      'revenue: USD 10.00 during, usually USD 30.00, about USD 20.00 lost. below normal: 1000 is below all 4 earlier weeks (3000 to 3000)',
    )
  })
})
