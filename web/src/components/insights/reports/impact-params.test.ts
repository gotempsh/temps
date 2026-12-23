// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { expect, test } from 'bun:test'
import { impactParams } from './impact-params'

test('a change needs its id, an instant needs its time', () => {
  expect(
    impactParams({
      change_kind: 'deployment',
      change_id: '31',
      window_hours: '6',
    })
  ).toEqual({
    change_kind: 'deployment',
    change_id: 31,
    at: undefined,
    window_hours: 6,
    goal_id: undefined,
    metrics: undefined,
  })
  expect(impactParams({ change_kind: 'deployment' })).toBeNull()
  expect(
    impactParams({ change_kind: 'instant', at: '2026-12-07T10:00:00Z' })
  ).toMatchObject({ change_kind: 'instant', at: '2026-12-07T10:00:00Z' })
  expect(impactParams({ change_kind: 'instant' })).toBeNull()
  expect(impactParams({ change_kind: 'reboot', change_id: '1' })).toBeNull()
})

test('a window outside 1 to 168 hours falls back to the default', () => {
  expect(
    impactParams({ change_kind: 'alarm', change_id: '2', window_hours: '500' })
      ?.window_hours
  ).toBeUndefined()
})
