// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { describe, expect, test } from 'bun:test'
import { compareLines, describeCountChange, describeRateChange } from './compare'

describe('analytics compare', () => {
  test('a count from zero is new, never +100%', () => {
    expect(describeCountChange(269, 0)).toBe('new')
    expect(describeCountChange(0, 0)).toBe('')
  })

  test('counts change in percent, rates in points', () => {
    expect(describeCountChange(269, 195)).toBe('+38%')
    expect(describeCountChange(0, 40)).toBe('-100%')
    expect(describeRateChange(27.8, 31)).toBe('-3.2 pt')
    expect(describeRateChange(null, 31)).toBe('')
  })

  test('each number is printed with its previous value', () => {
    const lines = compareLines(
      { visitors: 2694, sessions: 4310, page_views: 8802, bounce_rate: 27.8 },
      { visitors: 1952, sessions: 4310, page_views: 0, bounce_rate: null },
    )
    expect(lines[0]).toContain('2,694')
    expect(lines[0]).toContain('was 1,952')
    expect(lines[0]).toContain('+38%')
    expect(lines[1]).toContain('0%')
    expect(lines[2]).toContain('new')
    expect(lines[3]).toContain('27.8%')
    expect(lines[3]).toContain('was —')
  })
})
