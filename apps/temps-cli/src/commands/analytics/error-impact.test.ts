// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { describe, expect, test } from 'bun:test'
import { describeErrorGroup, describeMoney, describePage } from './error-impact'

describe('describeErrorGroup', () => {
  test('leads with who the error reached, then the money', () => {
    expect(
      describeErrorGroup({
        error_group_id: 9,
        title: 'TypeError: total is NaN',
        status: 'unresolved',
        events: 12,
        visitors: 5,
        persons: 2,
        paying_customers: 1,
        mrr_at_risk: [{ currency: 'EUR', amount_minor: 2000 }],
        goal_revenue: [{ currency: 'EUR', amount: 49.5 }],
        first_seen_in_window: '2026-12-01T00:00:00Z',
        last_seen_in_window: '2026-12-02T00:00:00Z',
        api_path: '/projects/1/error-groups/9',
      }),
    ).toBe(
      'TypeError: total is NaN (group 9, unresolved): 1 paying, 2 persons, 5 visitors, 12 events; EUR 20.00 MRR; EUR 49.50 goal revenue',
    )
  })

  test('says nothing about money when there is none', () => {
    expect(describeMoney([], 'MRR')).toBeUndefined()
    expect(
      describeMoney(
        [
          { currency: 'EUR', amount_minor: 150 },
          { currency: 'USD', amount_minor: 7 },
        ],
        'MRR',
      ),
    ).toBe('EUR 1.50 + USD 0.07 MRR')
  })
})

describe('describePage', () => {
  test('compares fast and slow loads with the verdict in words', () => {
    expect(
      describePage({
        pathname: '/pricing',
        visitors: 2000,
        lcp_p75_ms: 3100.4,
        fast_visitors: 1000,
        fast_conversion_rate: 0.2,
        slow_visitors: 1000,
        slow_conversion_rate: 0.08,
        difference: -0.12,
        difference_lower: -0.15,
        difference_upper: -0.09,
        verdict: 'slower_converts_less',
      }),
    ).toBe('/pricing: LCP p75 3100 ms; fast 20.0% of 1000, slow 8.0% of 1000; slower converts less')
  })
})
