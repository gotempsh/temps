// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { describe, expect, test } from 'bun:test'
import {
  LEASE_PRESETS,
  formatLease,
  ingressLeaseSummary,
  leaseChoiceOf,
  leaseChoices,
  leaseSecsOf,
} from './ingress-lease'

const WEEK = 7 * 24 * 60 * 60

describe('ingress lease presets', () => {
  test('are 5 minutes, 1 day, 7 days (the default) and 30 days', () => {
    expect(LEASE_PRESETS.map((p) => [p.label, p.secs])).toEqual([
      ['5 minutes', 300],
      ['1 day', 86_400],
      ['7 days (default)', null],
      ['30 days', 2_592_000],
    ])
  })

  test('stay inside what the API accepts', () => {
    for (const preset of LEASE_PRESETS) {
      if (preset.secs === null) continue
      expect(preset.secs).toBeGreaterThanOrEqual(300)
      expect(preset.secs).toBeLessThanOrEqual(2_592_000)
    }
  })

  test('the default is sent as null, the rest as seconds', () => {
    expect(leaseSecsOf('default')).toBeNull()
    expect(leaseSecsOf('300')).toBe(300)
    expect(leaseSecsOf(leaseChoiceOf(2_592_000, WEEK))).toBe(2_592_000)
  })

  test('null and an explicit seven days both show as the default', () => {
    expect(leaseChoiceOf(null, WEEK)).toBe('default')
    expect(leaseChoiceOf(undefined, WEEK)).toBe('default')
    expect(leaseChoiceOf(WEEK, WEEK)).toBe('default')
    expect(leaseChoiceOf(86_400, WEEK)).toBe('86400')
  })

  test('a lease set through the API that is no preset is still shown', () => {
    expect(leaseChoices(null, WEEK)).toEqual(LEASE_PRESETS)
    expect(leaseChoices(86_400, WEEK)).toEqual(LEASE_PRESETS)
    const choices = leaseChoices(36 * 60 * 60, WEEK)
    expect(choices).toHaveLength(5)
    expect(choices[4]).toMatchObject({
      value: '129600',
      secs: 129_600,
      label: '36 hours',
    })
  })

  test('are put in words', () => {
    expect(formatLease(300)).toBe('5 minutes')
    expect(formatLease(3600)).toBe('1 hour')
    expect(formatLease(86_400)).toBe('1 day')
    expect(formatLease(WEEK)).toBe('7 days')
    expect(formatLease(301)).toBe('301 seconds')
  })
})

describe('ingressLeaseSummary', () => {
  test("marks the default, and shows a node's own lease as it is", () => {
    expect(
      ingressLeaseSummary({ lease_secs: null, effective_lease_secs: WEEK })
    ).toBe('7 days (default)')
    expect(
      ingressLeaseSummary({ lease_secs: 300, effective_lease_secs: 300 })
    ).toBe('5 minutes')
  })
})
