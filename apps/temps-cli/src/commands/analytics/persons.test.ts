// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { describe, expect, test } from 'bun:test'
import {
  describeCapabilities,
  describeDeletion,
  describeFirstTouch,
  describeTimelineItem,
  parsePositive,
  parseSearchField,
  personLabel,
  personSelector,
} from './persons'

const person = {
  first_seen: '2026-11-01T09:00:00Z',
  last_seen: '2026-11-20T10:00:00Z',
  visitor_count: 2,
}

describe('parseSearchField', () => {
  test('accepts known fields, case-insensitively', () => {
    expect(parseSearchField(' Email ')).toBe('email')
    expect(parseSearchField('customer_ref')).toBe('customer_ref')
  })

  test('names the accepted fields', () => {
    expect(() => parseSearchField('phone')).toThrow(
      '--field must be one of any, user_id, email, name, plan, customer_ref; got "phone"',
    )
  })
})

describe('parsePositive', () => {
  test('accepts whole numbers in range', () => {
    expect(parsePositive('20', '--limit', 100)).toBe(20)
  })

  test('names the flag and the range', () => {
    expect(() => parsePositive('0', '--limit', 100)).toThrow(
      '--limit must be a whole number from 1 to 100; got "0"',
    )
    expect(() => parsePositive('1.5', '--page')).toThrow('--page must be a whole number of 1 or more')
  })
})

describe('personSelector', () => {
  test('takes a user id or a visitor id', () => {
    expect(personSelector({ userId: ' user_123 ' })).toEqual({ user_id: 'user_123' })
    expect(personSelector({ visitorId: '42' })).toEqual({ visitor_id: 42 })
  })

  test('refuses neither and both', () => {
    expect(() => personSelector({})).toThrow('Pass exactly one of --user-id and --visitor-id')
    expect(() => personSelector({ userId: 'u', visitorId: '1' })).toThrow('exactly one')
  })
})

describe('personLabel', () => {
  test('names an identified person with their email', () => {
    expect(personLabel({ ...person, user_id: 'user_123', email: 'ada@example.com' })).toBe(
      'user_123 (ada@example.com)',
    )
  })

  test('names an anonymous visitor by id', () => {
    expect(personLabel({ ...person, visitor_id: 42 })).toBe('anonymous visitor 42')
  })
})

describe('describeTimelineItem', () => {
  test('describes a page view that starts a session', () => {
    expect(
      describeTimelineItem({
        at: '2026-11-20T10:00:00Z',
        kind: 'page_view',
        detail: { type: 'page_view', path: '/pricing', starts_session: true },
      }),
    ).toBe('2026-11-20T10:00:00Z  viewed /pricing (new session)')
  })

  test('describes a conversion and a payment', () => {
    expect(
      describeTimelineItem({
        at: '2026-11-20T10:05:00Z',
        kind: 'conversion',
        detail: { type: 'conversion', event_id: 9, goal_id: 3, goal_name: 'Signup' },
      }),
    ).toBe('2026-11-20T10:05:00Z  converted on Signup (goal 3)')
    expect(
      describeTimelineItem({
        at: '2026-11-20T11:00:00Z',
        kind: 'revenue',
        detail: {
          type: 'revenue',
          provider: 'stripe',
          event_type: 'payment',
          amount_minor: 4900,
          currency: 'EUR',
          revenue_event_id: 1,
        },
      }),
    ).toBe('2026-11-20T11:00:00Z  stripe payment 4900 EUR')
  })
})

describe('describeFirstTouch', () => {
  test('includes the source, UTM tags and the first conversion', () => {
    expect(
      describeFirstTouch({
        first_seen: '2026-11-01T09:00:00Z',
        visitor_id: 7,
        channel: 'search',
        referrer_hostname: 'search.example',
        utm_source: 'newsletter',
        seconds_to_first_conversion: 600,
        first_conversion: { at: '2026-11-01T09:10:00Z', goal_id: 3, goal_name: 'Signup' },
      }),
    ).toEqual([
      'First seen: 2026-11-01T09:00:00Z as visitor 7',
      'Arrived from: search via search.example',
      'UTM: newsletter',
      'First conversion: Signup after 10 min',
    ])
  })
})

describe('describeCapabilities', () => {
  test('says what is ready and where to set up the rest', () => {
    expect(
      describeCapabilities({
        project_id: 3,
        events_backend: 'postgres',
        request_logs_backend: 'postgres',
        identity_mode: 'persistent',
        features: [
          { feature: 'persons', configured: true, supported_on_backend: true },
          {
            feature: 'person_revenue',
            configured: false,
            supported_on_backend: true,
            reason: 'No revenue integration is connected',
            setup_path: '/projects/shop/revenue',
          },
        ],
      }),
    ).toEqual([
      'persons: ready',
      'person_revenue: No revenue integration is connected (set up in the console at /projects/shop/revenue)',
    ])
  })
})

describe('describeDeletion', () => {
  test('shows progress and the last error without the user id', () => {
    expect(
      describeDeletion({
        id: 5,
        project_id: 3,
        status: 'running',
        subject_kind: 'user_id',
        attempts: 2,
        visitors_requested: 3,
        visitors_deleted: 1,
        events_deleted: 120,
        replays_deleted: 2,
        error_events_deleted: 0,
        request_logs_deleted: 0,
        sessions_deleted: 0,
        performance_metrics_deleted: 0,
        emails_deleted: 0,
        emails_redacted: 0,
        revenue_events_anonymized: 0,
        ai_usage_untagged: 0,
        error_groups_redacted: 0,
        notifications_deleted: 0,
        alarms_deleted: 0,
        emails_kept: 0,
        customer_refs_kept: 0,
        replica_visitors_pending: 0,
        last_error: 'replay storage timed out',
        created_at: '2026-11-20T10:00:00Z',
      }),
    ).toBe(
      '#5 running (user_id): 1/3 visitors, 120 events, 2 replays; last error: replay storage timed out',
    )
  })
})
