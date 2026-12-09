// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { expect, test } from 'bun:test'
import type { CandidateCause, CauseKind } from '@/api/client/types.gen'
import { causeHref } from './cause-link'
import { whatChangedParams } from './what-changed-params'

function cause(kind: CauseKind, id: string): CandidateCause {
  return { kind, id, title: 't', evidence: 'e', score: 0.5 }
}

test('each cause links to its console page, never to the API', () => {
  const at = (kind: CauseKind, id: string) => causeHref(cause(kind, id), 'shop')
  expect(at('deployment', '31')).toBe('/projects/shop/deployments/31')
  expect(at('flag_change', '9')).toBe(
    '/projects/shop/settings/delivery?section=feature-flags'
  )
  expect(at('experiment', '4:started')).toBe(
    '/projects/shop/analytics/experiments/4'
  )
  expect(at('error_group', '12')).toBe('/projects/shop/errors/12')
  expect(at('channel_shift', 'Paid search')).toBe(
    '/projects/shop/analytics/segments/channel/Paid%20search'
  )
  expect(at('route_shift', 'GET /api/cart')).toBe(
    '/projects/shop/request-logs?method=GET&path=%2Fapi%2Fcart'
  )
  expect(at('route_shift', '/api/cart')).toBe(
    '/projects/shop/request-logs?path=%2Fapi%2Fcart'
  )
  expect(at('uptime_incident', '2')).toBe('/projects/shop/status-pages')
})

test('the report settings fall back to visitors over a day', () => {
  expect(whatChangedParams({})).toEqual({
    metric: 'visitors',
    window: '24',
    goalId: undefined,
  })
  expect(whatChangedParams({ metric: 'nope', window: '5' }).window).toBe('24')
  expect(
    whatChangedParams({ metric: 'conversion', goal: '3', window: '168' })
  ).toEqual({
    metric: 'conversion',
    window: '168',
    goalId: 3,
  })
  // A goal only narrows conversion.
  expect(
    whatChangedParams({ metric: 'visitors', goal: '3' }).goalId
  ).toBeUndefined()
})
