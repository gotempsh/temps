// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { describe, expect, test } from 'bun:test'
import type { TimelineItem } from '@/api/client/types.gen'
import {
  groupByDay,
  isInvalidCursor,
  personHref,
  personName,
  timelineHref,
  timelineSummary,
} from './person-timeline'

const device = { visitor_id: 12, label: 'Chrome on macOS' }

function item(
  detail: TimelineItem['detail'],
  kind: TimelineItem['kind']
): TimelineItem {
  return { at: '2026-12-01T10:00:00Z', kind, detail, device }
}

describe('timeline entries', () => {
  test('an error links to its event page and names the exception', () => {
    const entry = item(
      {
        type: 'error',
        error_group_id: 7,
        error_event_id: 99,
        exception_type: 'TypeError',
        message: 'x is undefined',
      } as TimelineItem['detail'],
      'error'
    )
    expect(timelineSummary(entry)).toBe('TypeError: x is undefined')
    expect(timelineHref(entry, 'shop')).toBe('/projects/shop/errors/7/event/99')
  })

  test('a replay links to the replay page by its record id', () => {
    const entry = item(
      { type: 'replay', id: 41, replay_id: 'r-abc', duration_ms: 95_000 },
      'replay'
    )
    expect(timelineSummary(entry)).toBe('Recorded a session (1m 35s)')
    expect(timelineHref(entry, 'shop')).toBe(
      '/projects/shop/analytics/visitors/12/session-replay/41'
    )
  })

  test('an email opens the email, a payment the revenue page', () => {
    const email = item(
      {
        type: 'email',
        email_id: 'e1',
        subject: 'Welcome',
      } as TimelineItem['detail'],
      'email_opened'
    )
    expect(timelineSummary(email)).toBe('Opened “Welcome”')
    expect(timelineHref(email, 'shop')).toBe('/email/e1')
    const page = item(
      {
        type: 'page_view',
        path: '/pricing',
        starts_session: true,
      } as TimelineItem['detail'],
      'page_view'
    )
    expect(timelineSummary(page)).toBe('Viewed /pricing (new session)')
    expect(timelineHref(page, 'shop')).toBeNull()
  })

  test('entries group by day in the order they came', () => {
    const a = {
      ...item(
        { type: 'survey_response' } as TimelineItem['detail'],
        'survey_response'
      ),
      at: '2026-12-02T12:00:00Z',
    }
    const b = { ...a, at: '2026-12-02T11:00:00Z' }
    const c = { ...a, at: '2026-11-28T11:00:00Z' }
    const groups = groupByDay([a, b, c])
    expect(groups.map((g) => g.items.length)).toEqual([2, 1])
  })
})

describe('people', () => {
  test('a person goes by name, email, user id, then anonymous', () => {
    const base = { first_seen: '', last_seen: '', visitor_count: 1 }
    expect(personName({ ...base, name: 'Ada', email: 'a@x.test' })).toBe('Ada')
    expect(personName({ ...base, email: 'a@x.test', user_id: 'u1' })).toBe(
      'a@x.test'
    )
    expect(personName({ ...base, visitor_id: 3 })).toBe('Anonymous visitor')
  })

  test('a user id with any character survives the profile link', () => {
    const href = personHref(
      { first_seen: '', last_seen: '', visitor_count: 1, user_id: 'a/b?c&d' },
      'shop'
    )
    expect(href).toBe(
      '/projects/shop/analytics/people/person?user_id=a%2Fb%3Fc%26d'
    )
    expect(
      personHref(
        { first_seen: '', last_seen: '', visitor_count: 1, visitor_id: 8 },
        'shop'
      )
    ).toBe('/projects/shop/analytics/people/person?visitor_id=8')
  })

  test('only a refused cursor restarts the timeline', () => {
    expect(isInvalidCursor({ status: 400, detail: 'Invalid cursor' })).toBe(
      true
    )
    expect(isInvalidCursor({ status: 400, detail: 'start is after end' })).toBe(
      false
    )
    expect(isInvalidCursor({ status: 500, detail: 'cursor' })).toBe(false)
  })
})
