// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { expect, test } from 'bun:test'
import {
  renewalAttemptOutcomeLabel,
  renewalAttemptOutcomeVariant,
  renewalAttemptStageLabel,
  renewalAttemptTone,
} from './renewal-attempts'

test('each renewal stage has its own heading', () => {
  expect(renewalAttemptStageLabel('request_challenge')).toBe('Order creation')
  expect(renewalAttemptStageLabel('complete_challenge')).toBe(
    'Challenge completion'
  )
  expect(renewalAttemptStageLabel('dns_automation')).toBe(
    'DNS provider records'
  )
})

test('a manual fallback is not shown as a failure', () => {
  expect(renewalAttemptTone('success')).toBe('success')
  expect(renewalAttemptTone('manual')).toBe('manual')
  expect(renewalAttemptTone('failed')).toBe('failed')
})

test('every outcome is named in words, not only by colour', () => {
  expect(renewalAttemptOutcomeLabel('success')).toBe('Succeeded')
  expect(renewalAttemptOutcomeLabel('manual')).toBe('Manual action needed')
  expect(renewalAttemptOutcomeLabel('failed')).toBe('Failed')
  expect(renewalAttemptOutcomeVariant('success')).toBe('success-subtle')
  expect(renewalAttemptOutcomeVariant('manual')).toBe('warning-subtle')
  expect(renewalAttemptOutcomeVariant('failed')).toBe('destructive-subtle')
})
