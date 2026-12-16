// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { describe, expect, test } from 'bun:test'
import { describeCohort, parseSplit } from './retention'

describe('retention', () => {
  test('splits are checked locally', () => {
    expect(parseSplit('flag_variant')).toBe('flag_variant')
    expect(() => parseSplit('country')).toThrow('--split must be one of')
  })

  test('a cohort reads as its week, size and weekly rates', () => {
    expect(
      describeCohort({
        cohort_start: '2026-11-16T00:00:00Z',
        segment: 'test',
        visitors: 40,
        periods: [
          { period: 0, visitors: 40, rate: 1, complete: true },
          { period: 1, visitors: 10, rate: 0.25, complete: true },
          { period: 2, visitors: 2, rate: 0.05, complete: false },
        ],
      }),
    ).toBe('2026-11-16 [test] (40): 100%  25%  5%*')
  })
})
