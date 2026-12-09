// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { expect, test } from 'bun:test'
import {
  analyticsAlertHref,
  analyticsPrefill,
  analyticsSourceLabel,
  signalOfSource,
  sourceOfForm,
} from './alert-analytics'

test('a stored source reads back as the form signal', () => {
  expect(signalOfSource({ kind: 'metric' })).toBe('metric')
  expect(signalOfSource({ kind: 'logs', saved_search_id: 2 })).toBe('logs')
  expect(
    signalOfSource({ kind: 'analytics', series: 'conversions', goal_id: 4 })
  ).toBe('conversions')
})

test('the form sends the source its signal names', () => {
  const base = { saved_search_id: null, goal_id: 4 }
  expect(sourceOfForm({ ...base, signal: 'visitors' })).toEqual({
    kind: 'analytics',
    series: 'visitors',
    goal_id: null,
  })
  expect(sourceOfForm({ ...base, signal: 'conversions' })).toEqual({
    kind: 'analytics',
    series: 'conversions',
    goal_id: 4,
  })
  expect(sourceOfForm({ ...base, signal: 'metric' })).toEqual({
    kind: 'metric',
  })
})

test('links prefill visitors or one goal, and nothing else', () => {
  expect(analyticsAlertHref('shop')).toBe(
    '/projects/shop/metrics/alerts/new?signal=visitors'
  )
  expect(analyticsAlertHref('shop', 4)).toBe(
    '/projects/shop/metrics/alerts/new?signal=conversions&goal_id=4'
  )
  expect(
    analyticsPrefill(new URLSearchParams('signal=conversions&goal_id=4'))
  ).toMatchObject({ signal: 'conversions', goal_id: 4, aggregation: 'count' })
  expect(
    analyticsPrefill(new URLSearchParams('signal=conversions&goal_id=x'))
  ).toMatchObject({ goal_id: null })
  expect(analyticsPrefill(new URLSearchParams('signal=logs'))).toBeNull()
})

test('the alert list names visitors and the goal', () => {
  const names = (id: number) => (id === 4 ? 'Signup' : undefined)
  expect(analyticsSourceLabel({ kind: 'metric' }, names)).toBeNull()
  expect(
    analyticsSourceLabel(
      { kind: 'analytics', series: 'visitors', goal_id: null },
      names
    )
  ).toBe('Visitors')
  expect(
    analyticsSourceLabel(
      { kind: 'analytics', series: 'conversions', goal_id: 4 },
      names
    )
  ).toBe('Conversions: Signup')
  expect(
    analyticsSourceLabel(
      { kind: 'analytics', series: 'conversions', goal_id: 9 },
      names
    )
  ).toBe('Conversions: goal #9')
})
