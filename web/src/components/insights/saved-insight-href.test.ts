// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { expect, test } from 'bun:test'
import {
  dimensionOfColumn,
  savedInsightHref,
  savedInsightKindLabel,
} from './saved-insight-href'

const NOW = Date.parse('2026-12-07T12:00:00Z')
const href = (d: Parameters<typeof savedInsightHref>[0]) =>
  savedInsightHref(d, 'shop', NOW)

test('retention opens the retention report with its settings', () => {
  expect(
    href({
      kind: 'retention',
      start_event: 'signup',
      cohorts: 12,
      split: 'flag_variant',
      flag_key: 'new-checkout',
    })
  ).toBe(
    '/projects/shop/analytics/insights/retention?start_event=signup&cohorts=12&split=flag_variant&flag=new-checkout'
  )
})

test('retention a page cannot show as saved stays API-only', () => {
  expect(href({ kind: 'retention', environment_id: 3 })).toBeNull()
  expect(href({ kind: 'retention', cohorts: 8, periods: 4 })).toBeNull()
  expect(href({ kind: 'retention', cohorts: 6 })).toBeNull()
  expect(href({ kind: 'retention', cohorts: 4, periods: 4 })).toBe(
    '/projects/shop/analytics/insights/retention?cohorts=4'
  )
})

test('impact opens the impact page around its change', () => {
  expect(
    href({
      kind: 'impact',
      change_kind: 'deployment',
      change_id: 31,
      window_hours: 6,
      metrics: ['visitors', 'error_rate'],
    })
  ).toBe(
    '/projects/shop/analytics/insights/impact?change_kind=deployment&change_id=31&window_hours=6&metrics=visitors%2Cerror_rate'
  )
})

test('what changed keeps its window, or stays API-only', () => {
  expect(
    href({
      kind: 'what_changed',
      metric: 'conversion',
      goal_id: 3,
      window_hours: 6,
    })
  ).toBe(
    '/projects/shop/analytics/insights/what-changed?metric=conversion&window=6&goal=3'
  )
  expect(
    href({ kind: 'what_changed', metric: 'visitors', window_hours: 48 })
  ).toBeNull()
})

test('a funnel drop-off opens the funnel on its step and window', () => {
  expect(
    href({ kind: 'funnel_drop_off', funnel_id: 7, step: 2, window_days: 14 })
  ).toBe('/projects/shop/analytics/funnels/7?step=2&days=14')
  // The funnel page has no environment filter.
  expect(
    href({ kind: 'funnel_drop_off', funnel_id: 7, step: 2, environment_id: 3 })
  ).toBeNull()
})

test('a saved row limit travels with the link', () => {
  expect(
    href({
      kind: 'breakdown',
      group_by: 'browser',
      aggregation_level: 'visitors',
      limit: 5,
    })
  ).toContain('&limit=5&')
  expect(
    href({
      kind: 'what_changed',
      metric: 'visitors',
      window_hours: 24,
      limit: 3,
    })
  ).toContain('&limit=3')
})

test('a breakdown opens its dimension page over its window', () => {
  expect(
    href({
      kind: 'breakdown',
      group_by: 'browser',
      aggregation_level: 'visitors',
      window_days: 7,
    })
  ).toBe(
    '/projects/shop/analytics/dimensions/browsers?filter=custom&from=2026-11-30T12%3A00%3A00.000Z&to=2026-12-07T12%3A00%3A00.000Z&env=all'
  )
  expect(
    href({
      kind: 'breakdown',
      group_by: 'browser',
      aggregation_level: 'visitors',
      environment_id: 3,
    })
  ).toContain('&environment=3')
  // Saved without a level it runs as events; the browser page counts visitors.
  expect(href({ kind: 'breakdown', group_by: 'browser' })).toBeNull()
  // The events page counts custom events.
  expect(
    href({
      kind: 'breakdown',
      group_by: 'event_name',
      custom_events_only: true,
    })
  ).toContain('/analytics/dimensions/events?')
  // Over every event (page views included) it is another report.
  expect(href({ kind: 'breakdown', group_by: 'event_name' })).toBeNull()
  expect(
    href({
      kind: 'breakdown',
      group_by: 'event_type',
      custom_events_only: true,
    })
  ).toBeNull()
  expect(
    href({ kind: 'breakdown', group_by: 'browser', event_name: 'signup' })
  ).toBeNull()
  expect(
    href({
      kind: 'breakdown',
      group_by: 'browser',
      aggregation_level: 'events',
    })
  ).toBeNull()
  expect(dimensionOfColumn('event_name')).toBe('events')
  expect(href({ kind: 'breakdown', group_by: 'browser_version' })).toBeNull()
})

test('kinds have names', () => {
  expect(savedInsightKindLabel('funnel_drop_off')).toBe('Funnel drop-off')
})
