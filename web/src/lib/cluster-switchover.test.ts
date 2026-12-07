// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { expect, test } from 'bun:test'

import type { SwitchoverStatus } from '@/api/client'

import {
  describeFencedMembers,
  describeSwitchover,
  switchoverIsActive,
} from './cluster-switchover'

function status(
  phase: SwitchoverStatus['phase'],
  detail = 'detail'
): SwitchoverStatus {
  return {
    target: 'db-ha-2',
    previous_primary: 'db-ha-1',
    phase,
    detail,
    fence_lsn: '0/3000148',
    started_at: '2026-01-01T00:00:00Z',
    updated_at: '2026-01-01T00:00:05Z',
  }
}

test('a running switchover is shown as progress and keeps polling', () => {
  for (const phase of [
    'preflight',
    'fence',
    'catch_up',
    'promote',
    'waiting_for_promotion',
  ] as const) {
    expect(describeSwitchover(status(phase)).tone).toBe('progress')
    expect(switchoverIsActive(status(phase))).toBe(true)
  }
})

test('a refused switchover says why, naming both members', () => {
  expect(
    describeSwitchover(
      status('refused', "primary 'db-ha-1' replicates async, not synchronously")
    )
  ).toEqual({
    tone: 'warning',
    title: 'Switchover refused: db-ha-2 from db-ha-1',
    body: "primary 'db-ha-1' replicates async, not synchronously",
  })
  expect(switchoverIsActive(status('refused'))).toBe(false)
})

test('a stopped or stalled switchover is shown as an error', () => {
  expect(describeSwitchover(status('failed')).tone).toBe('danger')
  expect(describeSwitchover(status('stalled')).tone).toBe('danger')
  expect(describeSwitchover(status('completed')).tone).toBe('success')
})

test('a switchover refused before it found the primary names only the target', () => {
  expect(
    describeSwitchover({ ...status('refused'), previous_primary: null }).title
  ).toBe('Switchover refused: db-ha-2')
})

test('each read-only member gets a line with its reason', () => {
  expect(
    describeFencedMembers([
      {
        member: 'db-ha-1',
        reason: 'the monitor is demoting it',
        since: '2026-01-01T00:00:00Z',
      },
    ])
  ).toEqual(['db-ha-1 is read-only: the monitor is demoting it'])
})
