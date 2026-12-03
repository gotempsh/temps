// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { expect, test } from 'bun:test'
import type { ExecuteImportResponse } from '@/api/client/types.gen'
import { canImportAsChosen, importOutcome, stepOutcome } from './import-outcome'

test('only a completed import is a running application', () => {
  expect(importOutcome('completed')).toBe('running')
  expect(importOutcome('imported-not-started')).toBe('not-started')
  expect(importOutcome('failed')).toBe('failed')
})

test('a status this build does not know is never shown as a success', () => {
  expect(
    importOutcome('something-new' as ExecuteImportResponse['status'])
  ).toBe('failed')
})

test('every step has an outcome, and a failure is never shown as skipped', () => {
  expect(stepOutcome({ success: true, skipped: false })).toBe('succeeded')
  expect(stepOutcome({ success: true, skipped: true })).toBe('skipped')
  expect(stepOutcome({ success: false, skipped: false })).toBe('failed')
  expect(stepOutcome({ success: false, skipped: true })).toBe('failed')
})

test('not starting is only possible when the server says it understands it', () => {
  expect(canImportAsChosen(true, undefined)).toBe(true)
  expect(canImportAsChosen(true, 'notice')).toBe(true)
  expect(canImportAsChosen(false, 'notice')).toBe(true)
  expect(canImportAsChosen(false, undefined)).toBe(false)
  expect(canImportAsChosen(false, null)).toBe(false)
})
