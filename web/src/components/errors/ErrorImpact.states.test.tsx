// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { expect, test } from 'bun:test'
import { renderToStaticMarkup } from 'react-dom/server'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { MemoryRouter } from 'react-router'
import {
  getInsightsCapabilitiesOptions,
  rankErrorsByImpactOptions,
} from '@/api/client/@tanstack/react-query.gen'
import type {
  ErrorImpactResponse,
  InsightsCapabilities,
  ProjectResponse,
} from '@/api/client/types.gen'
import { ErrorImpact } from './ErrorImpact'
import { lastDays } from './report-windows'

const project = { id: 4, slug: 'shop' } as ProjectResponse
const NOW = Date.parse('2026-12-07T12:00:00Z')
const key = rankErrorsByImpactOptions({
  path: { project_id: 4 },
  query: {
    ...lastDays(7, NOW),
    environment_id: undefined,
    page: 1,
    page_size: 20,
  },
}).queryKey
const capsKey = getInsightsCapabilitiesOptions({
  path: { project_id: 4 },
}).queryKey

function render(c: QueryClient) {
  return renderToStaticMarkup(
    <QueryClientProvider client={c}>
      <MemoryRouter>
        <ErrorImpact project={project} now={NOW} />
      </MemoryRouter>
    </QueryClientProvider>
  )
}

function client(revenueReady: boolean) {
  const c = new QueryClient({
    defaultOptions: {
      queries: { retry: false, retryOnMount: false, staleTime: Infinity },
    },
  })
  c.setQueryData(capsKey, {
    features: [
      {
        feature: 'error_revenue_impact',
        configured: revenueReady,
        supported_on_backend: true,
      },
    ],
  } as unknown as InsightsCapabilities)
  return c
}

function response(
  over: Partial<ErrorImpactResponse> = {}
): ErrorImpactResponse {
  return {
    project_id: 4,
    window_start: '2026-11-30T12:00:00Z',
    window_end: '2026-12-07T12:00:00Z',
    page: 1,
    page_size: 20,
    total: 1,
    total_pages: 1,
    events_without_visitor: 7,
    error_groups: [
      {
        error_group_id: 12,
        title: 'TypeError: plan is undefined',
        status: 'unresolved',
        api_path: '/projects/4/error-groups/12',
        events: 40,
        visitors: 18,
        persons: 9,
        paying_customers: 3,
        mrr_at_risk: [{ amount_minor: 14700, currency: 'usd' }],
        goal_revenue: [{ amount: 120, currency: 'USD' }],
        first_seen_in_window: '2026-12-01T10:00:00Z',
        last_seen_in_window: '2026-12-06T10:00:00Z',
      },
    ],
    ...over,
  }
}

test('errors are ranked with the customers and revenue they reach', () => {
  const c = client(true)
  c.setQueryData(key, response())
  const html = render(c)
  expect(html).toContain('TypeError: plan is undefined')
  expect(html).toContain('/projects/shop/errors/12')
  // A long title wraps (two lines at most) instead of forcing a wide column.
  expect(html).toContain('line-clamp-2')
  expect(html).not.toContain('max-w-80')
  expect(html).toContain('$147.00')
  expect(html).toContain('$120.00')
  expect(html).toContain('7 error events had no visitor and are not ranked.')
  expect(html).not.toContain('Connect a payment provider')
})

test('without a payment provider the table stays and says what to connect', () => {
  const c = client(false)
  c.setQueryData(key, response())
  const html = render(c)
  expect(html).toContain(
    'Connect a payment provider to see paying customers and revenue at risk.'
  )
  expect(html).toContain('/projects/shop/revenue')
  expect(html).toContain('TypeError: plan is undefined')
  expect(html).not.toContain('$147.00')
})

test('an empty range says no error reached a visitor', () => {
  const c = client(true)
  c.setQueryData(
    key,
    response({ error_groups: [], total: 0, events_without_visitor: 0 })
  )
  expect(render(c)).toContain('No error reached a visitor in this range.')
})
