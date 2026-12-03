// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { expect, test } from 'bun:test'
import type { ExecuteImportResponse, StepResult } from '@/api/client/types.gen'
import { canImportAsChosen, importOutcome, stepsToRead } from './import-outcome'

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

test('failed steps and how to start the application are kept, the rest is not', () => {
  const step = (step_id: string, success: boolean): StepResult => ({
    step_id,
    step_title: step_id,
    success,
    skipped: step_id === 'start-application',
    message: '',
    created_resources: [],
    duration_seconds: 0,
  })
  expect(
    stepsToRead([
      step('create-service-db', true),
      step('populate-db', false),
      step('start-application', true),
    ]).map((s) => s.step_id)
  ).toEqual(['populate-db', 'start-application'])
})

test('not starting is only possible when the server says it understands it', () => {
  expect(canImportAsChosen(true, undefined)).toBe(true)
  expect(canImportAsChosen(true, 'notice')).toBe(true)
  expect(canImportAsChosen(false, 'notice')).toBe(true)
  expect(canImportAsChosen(false, undefined)).toBe(false)
  expect(canImportAsChosen(false, null)).toBe(false)
})
