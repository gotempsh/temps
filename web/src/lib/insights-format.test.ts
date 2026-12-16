// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { describe, expect, test } from 'bun:test'
import {
  fmtInterval,
  fmtMetricChange,
  fmtMetricValue,
  fmtMinorMoney,
  fmtPointChange,
  fmtRatio,
  fmtRelativeChange,
} from './insights-format'

describe('insights format', () => {
  test('money is read from minor units of its currency', () => {
    expect(fmtMinorMoney(1250, 'usd')).toBe('$12.50')
    expect(fmtMinorMoney(1250, 'JPY')).toBe('¥1,250')
  })

  test('ratios, points and relative changes carry their sign', () => {
    expect(fmtRatio(0.0412)).toBe('4.1%')
    expect(fmtRatio(null)).toBe('—')
    expect(fmtPointChange(0.012)).toBe('+1.2 pts')
    expect(fmtPointChange(-0.004)).toBe('−0.4 pts')
    expect(fmtRelativeChange(0.125)).toBe('+12.5%')
    expect(fmtRelativeChange(0)).toBe('0.0%')
  })

  test('a metric value follows its unit', () => {
    expect(fmtMetricValue(0.25, 'ratio')).toBe('25.0%')
    expect(fmtMetricValue(412.4, 'milliseconds')).toBe('412 ms')
    expect(fmtMetricValue(12.25, 'visitors_per_hour')).toBe('12.3/h')
    expect(fmtMetricValue(990, 'minor_units_per_hour', 'EUR')).toBe('€9.90/h')
    expect(fmtMetricValue(null, 'ratio')).toBe('—')
  })

  test('a change is in points for ratios and relative otherwise', () => {
    expect(fmtMetricChange(0.01, 0.5, 'ratio')).toBe('+1.0 pts')
    expect(fmtMetricChange(10, 0.1, 'milliseconds')).toBe('+10.0%')
  })

  test('an interval says its confidence', () => {
    expect(fmtInterval(-0.004, 0.012, 'ratio')).toBe('−0.4 to +1.2 pts (95%)')
  })
})
