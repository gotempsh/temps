// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { expect, test } from 'bun:test'
import {
  buildAnalyticsDimensionUrl,
  buildAnalyticsEventUrl,
  buildAnalyticsPagesUrl,
  withAnalyticsRange,
} from './viewAllUrl'

const query = (url: string) => new URL(url, 'http://console').searchParams

test('report links keep the environment the overview shows', () => {
  const params = new URLSearchParams('env=staging&filter=7days')
  for (const url of [
    buildAnalyticsDimensionUrl('shop', 'browsers', params),
    buildAnalyticsPagesUrl('shop', params, '/pricing'),
    buildAnalyticsEventUrl('shop', 'signup', params),
    withAnalyticsRange('/projects/shop/analytics/conversions', params),
  ]) {
    expect(query(url).get('env')).toBe('staging')
    expect(query(url).get('filter')).toBe('7days')
  }
})

test('a legacy environment id and "all environments" are carried too', () => {
  expect(
    query(withAnalyticsRange('/x', new URLSearchParams('environment=4'))).get(
      'environment'
    )
  ).toBe('4')
  expect(
    query(withAnalyticsRange('/x', new URLSearchParams('env=all'))).get('env')
  ).toBe('all')
})

test('no environment in the URL adds none', () => {
  expect(withAnalyticsRange('/x', new URLSearchParams('from=a&to=b'))).toBe(
    '/x?filter=24hours&from=a&to=b'
  )
})
