// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { describe, expect, test } from 'bun:test'
import {
  acceptedStatusValues,
  parseHealthCommand,
  healthProbeFormSchema,
  healthConfigFromForm,
} from './health-probe'

describe('health command arguments', () => {
  test('preserves arguments without shell expansion', () => {
    expect(
      parseHealthCommand(
        '["check-worker", "argument with spaces", "$VALUE", ""]'
      )
    ).toEqual(['check-worker', 'argument with spaces', '$VALUE', ''])
  })
  test('rejects missing executables and malformed commands', () => {
    for (const value of [
      '',
      'check-worker --ready',
      '[]',
      '[""]',
      '[" "]',
      '["check", 1]',
      'null',
      '{}',
    ]) {
      expect(parseHealthCommand(value)).toBeNull()
    }
  })
})

describe('switching health probe controls', () => {
  const values = {
    probeType: 'http' as const,
    stableFor: 15,
    probeTimeout: NaN,
    probeInterval: NaN,
    probeCommand: '',
    healthPath: '/',
    acceptedPreset: 'default' as const,
    acceptedCustom: '',
  }
  test('a cleared TCP timeout does not block HTTP and is normalized before saving', () => {
    expect(healthProbeFormSchema.safeParse(values).success).toBe(true)
    expect(healthConfigFromForm(values).timeout).toBe(5)
    expect(
      healthProbeFormSchema.safeParse({ ...values, probeType: 'tcp' }).success
    ).toBe(false)
  })
  test('a cleared HTTP path does not block a process probe', () => {
    const process = { ...values, probeType: 'process' as const, healthPath: '' }
    expect(healthProbeFormSchema.safeParse(process).success).toBe(true)
    expect(healthConfigFromForm(process).path).toBe('/')
    expect(
      healthProbeFormSchema.safeParse({ ...process, probeType: 'http' }).success
    ).toBe(false)
  })
  test('exec and process still validate their visible fields', () => {
    expect(
      healthProbeFormSchema.safeParse({
        ...values,
        probeType: 'process',
        stableFor: NaN,
      }).success
    ).toBe(false)
    expect(
      healthProbeFormSchema.safeParse({
        ...values,
        probeType: 'exec',
        probeTimeout: 5,
        probeInterval: 1,
      }).success
    ).toBe(false)
  })
  test('a list left behind by another probe type blocks nothing and is not sent', () => {
    const custom = {
      ...values,
      acceptedPreset: 'custom' as const,
      acceptedCustom: 'nonsense',
    }
    expect(healthProbeFormSchema.safeParse(custom).success).toBe(false)
    const process = { ...custom, probeType: 'process' as const }
    expect(healthProbeFormSchema.safeParse(process).success).toBe(true)
    expect(healthConfigFromForm(process).accepted_statuses).toEqual([])
  })
})

describe('accepted status codes', () => {
  test('a stored list or exact code becomes a preset or a custom list', () => {
    for (const [health, acceptedPreset, acceptedCustom] of [
      [null, 'default', ''],
      [{}, 'default', ''],
      [{ accepted_statuses: [] }, 'default', ''],
      [{ status: 200 }, 'only200', ''],
      [{ status: 204 }, 'custom', '204'],
      [{ accepted_statuses: ['3xx', '2xx'] }, 'success', ''],
      [{ accepted_statuses: ['2xx', '401'] }, 'custom', '2xx, 401'],
    ] as const) {
      expect(
        acceptedStatusValues(
          health as Parameters<typeof acceptedStatusValues>[0]
        )
      ).toEqual({ acceptedPreset, acceptedCustom })
    }
  })
})
