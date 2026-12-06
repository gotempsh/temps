// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { describe, expect, test } from 'bun:test'
import type { SandboxEvent } from '@/api/client/types.gen'
import { eventPresentation } from './sandbox-events'

function event(
  event_type: string,
  detail?: Record<string, unknown>
): SandboxEvent {
  return { event_type, detail, at: 0 } as unknown as SandboxEvent
}

describe('eventPresentation', () => {
  test('a retention destroy is labelled apart from a user destroy', () => {
    expect(eventPresentation(event('destroyed')).label).toBe('Destroyed')
    const retention = eventPresentation(
      event('destroyed_by_retention', {
        stopped_at: '2026-05-01T08:00:00Z',
        idle_deadline: '2026-05-01T07:00:00Z',
      })
    )
    expect(retention.label).toBe('Destroyed by retention')
    expect(retention.detail).toStartWith('stopped since ')
  })

  test('a retention destroy without a stop time has no detail', () => {
    expect(
      eventPresentation(event('destroyed_by_retention')).detail
    ).toBeUndefined()
  })

  test('an unknown event shows its type', () => {
    expect(eventPresentation(event('future_event')).label).toBe('future_event')
  })
})
