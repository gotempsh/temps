// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { expect, test } from 'bun:test'
import { saveInsightError } from './save-insight-error'

test('a taken name is a field error', () => {
  expect(
    saveInsightError({
      status: 409,
      detail: 'a saved insight named "Weekly retention" already exists',
    })
  ).toEqual({ field: 'name', message: 'That name is taken' })
})

test('the project limit says to delete one first', () => {
  expect(
    saveInsightError({
      status: 409,
      detail:
        'the project already keeps 500 saved insights, the most allowed (500); delete one first',
    })
  ).toEqual({
    field: 'form',
    message: 'This project keeps at most 500 saved insights. Delete one first.',
  })
})

test('another refusal shows the server reason', () => {
  expect(
    saveInsightError({ status: 400, detail: 'window_hours must be 1 to 168' })
  ).toEqual({ field: 'form', message: 'window_hours must be 1 to 168' })
})
