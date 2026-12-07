// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { expect, test } from 'bun:test'
import { renderToStaticMarkup } from 'react-dom/server'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { MemoryRouter } from 'react-router'
import {
  comparePageSpeedConversionOptions,
  getInsightsCapabilitiesOptions,
  listAnalyticsGoalsOptions,
} from '@/api/client/@tanstack/react-query.gen'
import type {
  InsightsCapabilities,
  PageSpeedResponse,
} from '@/api/client/types.gen'
import { PageSpeedConversionCard } from './PageSpeedConversionCard'

const START = '2026-11-07T12:00:00.000Z'
const END = '2026-12-07T12:00:00.000Z'

function client(ready = true) {
  const c = new QueryClient({
    defaultOptions: {
      queries: { retry: false, retryOnMount: false, staleTime: Infinity },
    },
  })
  c.setQueryData(
    getInsightsCapabilitiesOptions({ path: { project_id: 4 } }).queryKey,
    {
      features: [
        {
          feature: 'page_speed_conversion',
          configured: ready,
          supported_on_backend: true,
          reason: ready ? null : 'No conversion goal is defined.',
        },
      ],
    } as unknown as InsightsCapabilities
  )
  c.setQueryData(
    listAnalyticsGoalsOptions({
      path: { project_id: 4 },
      query: { page_size: 100 },
    }).queryKey,
    {
      items: [
        { id: 3, name: 'Signup' },
        { id: 5, name: 'Purchase' },
      ],
      page: 1,
      page_size: 100,
      total: 2,
    } as never
  )
  return c
}

function key(start = START) {
  return comparePageSpeedConversionOptions({
    path: { project_id: 4 },
    query: { goal_id: undefined, start, end: END },
  }).queryKey
}

function render(c: QueryClient, start = START) {
  return renderToStaticMarkup(
    <QueryClientProvider client={c}>
      <MemoryRouter>
        <PageSpeedConversionCard
          projectId={4}
          projectSlug="shop"
          startDate={start}
          endDate={END}
        />
      </MemoryRouter>
    </QueryClientProvider>
  )
}

function response(over: Partial<PageSpeedResponse> = {}): PageSpeedResponse {
  return {
    project_id: 4,
    goal_id: 3,
    goal_name: 'Signup',
    threshold_ms: 2500,
    window_start: START,
    window_end: END,
    pages: [
      {
        pathname: '/pricing',
        visitors: 900,
        lcp_p75_ms: 3100,
        fast_visitors: 600,
        slow_visitors: 300,
        fast_conversion_rate: 0.041,
        slow_conversion_rate: 0.023,
        difference: -0.018,
        difference_lower: -0.03,
        difference_upper: -0.006,
        verdict: 'slower_converts_less',
      },
      {
        pathname: '/docs',
        visitors: 40,
        fast_visitors: 35,
        slow_visitors: 5,
        verdict: 'not_enough_data',
      },
    ],
    ...over,
  }
}

test('each page compares fast and slow loads with a verdict', () => {
  const c = client()
  c.setQueryData(key(), response())
  const html = render(c)
  expect(html).toContain('/pricing')
  expect(html).toContain('3.1 s')
  expect(html).toContain('4.1%')
  expect(html).toContain('2.3%')
  expect(html).toContain('−1.8 pts')
  expect(html).toContain('Slow loads convert less')
  expect(html).toContain('Needs 30 visitors per side')
  expect(html).toContain('Visitors converting on Signup')
  expect(html).toContain('aria-label="Goal"')
  // On a phone the LCP and rate columns hide, and say it under the page.
  expect(html).toContain('LCP 3.1 s · fast 4.1%, slow 2.3%')
  expect(html.match(/hidden @md:table-cell/g)?.length).toBeGreaterThanOrEqual(3)
})

test('a range over 90 days is clamped, and says so', () => {
  const longStart = '2026-01-01T00:00:00.000Z'
  const clampedStart = new Date(Date.parse(END) - 90 * 86_400_000).toISOString()
  const c = client()
  c.setQueryData(key(clampedStart), response())
  expect(render(c, longStart)).toContain('Reads the last 90 days')
})

test('without a goal it shows what it would show', () => {
  const html = render(client(false))
  expect(html).toContain('No conversion goal is defined.')
  expect(html).toContain('4.1% of visitors with a fast load sign up')
})

test('a failure offers a retry', () => {
  const c = client()
  c.getQueryCache()
    .build(c, { queryKey: key() })
    .setState({
      status: 'error',
      error: { status: 500, detail: 'boom' } as unknown as Error,
      fetchStatus: 'idle',
    })
  expect(render(c)).toContain('Retry')
})

test('no measured page says so', () => {
  const c = client()
  c.setQueryData(key(), response({ pages: [] }))
  expect(render(c)).toContain('No page has an LCP measurement')
})
