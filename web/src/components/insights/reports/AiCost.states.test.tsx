// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { expect, test } from 'bun:test'
import { renderToStaticMarkup } from 'react-dom/server'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { MemoryRouter } from 'react-router'
import {
  getInsightsCapabilitiesOptions,
  listAiCostByCustomerOptions,
} from '@/api/client/@tanstack/react-query.gen'
import type {
  AiCostByCustomerResponse,
  InsightsCapabilities,
  ProjectResponse,
} from '@/api/client/types.gen'
import { AiCost } from './AiCost'

const project = { id: 4, slug: 'shop' } as ProjectResponse
const NOW = Date.parse('2026-12-07T12:00:30Z')
const END = '2026-12-07T12:00:00.000Z'
const START = '2026-11-07T12:00:00.000Z'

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
          feature: 'ai_cost_per_customer',
          configured: ready,
          supported_on_backend: true,
          reason: ready ? null : 'No AI gateway request in the last 30 days.',
        },
      ],
    } as unknown as InsightsCapabilities
  )
  return c
}

const key = listAiCostByCustomerOptions({
  path: { project_id: 4 },
  query: { start: START, end: END, plan: undefined, page: 1, page_size: 20 },
}).queryKey

function render(c: QueryClient) {
  return renderToStaticMarkup(
    <QueryClientProvider client={c}>
      <MemoryRouter>
        <AiCost project={project} now={NOW} />
      </MemoryRouter>
    </QueryClientProvider>
  )
}

function response(
  over: Partial<AiCostByCustomerResponse> = {}
): AiCostByCustomerResponse {
  return {
    project_id: 4,
    window_start: START,
    window_end: END,
    attribution: 'Requests tagged user:<id> are attributed to that person.',
    attributed_cost_usd: 12.5,
    unattributed_cost_usd: 3,
    unattributed_requests: 40,
    paying_customers: 2,
    paying_customers_cost_usd: 10,
    cost_per_paying_customer_usd: 5,
    not_included: ['Requests to models without a known price.'],
    plans: [
      { plan: 'pro', customers: 2, cost_usd: 10, cost_per_customer_usd: 5 },
    ],
    customers: [
      {
        user_id: 'user-1',
        plan: 'pro',
        requests: 120,
        requests_without_price: 0,
        cost_usd: 8,
        input_tokens: 1000,
        output_tokens: 500,
        mrr: [{ amount_minor: 4900, currency: 'USD' }],
        cost_share_of_mrr: 0.163,
        person_path: '/projects/4/analytics/persons/profile?user_id=user-1',
      },
    ],
    page: 1,
    page_size: 20,
    total: 1,
    total_pages: 1,
    ...over,
  }
}

test('tiles, plans and customers, each linked to their profile', () => {
  const c = client()
  c.setQueryData(key, response())
  const html = render(c)
  expect(html).toContain('Attributed cost')
  expect(html).toContain('$12.50')
  expect(html).toContain('Cost per paying customer')
  expect(html).toContain(
    '/projects/shop/analytics/people/person?user_id=user-1'
  )
  expect(html).toContain('$49.00')
  expect(html).toContain('16.3%')
  expect(html).toContain('Requests to models without a known price.')
})

test('untagged requests say how to tag them', () => {
  const c = client()
  c.setQueryData(
    key,
    response({
      attributed_cost_usd: 0,
      unattributed_cost_usd: 41.2,
      customers: [],
      plans: [],
    })
  )
  const html = render(c)
  expect(html).toContain('Requests carry no user tag, so $41.20 is')
  expect(html).toContain('x-tags: user:&lt;user id&gt;')
})

test('without AI traffic it shows what it would show', () => {
  const html = render(client(false))
  expect(html).toContain('No AI gateway request in the last 30 days.')
  expect(html).toContain('to see cost per person, per plan')
})

test('loading and failure', () => {
  expect(render(client())).toContain('aria-busy')
  const c = client()
  c.getQueryCache()
    .build(c, { queryKey: key })
    .setState({
      status: 'error',
      error: { status: 500, detail: 'boom' } as unknown as Error,
      fetchStatus: 'idle',
    })
  expect(render(c)).toContain('Retry')
})
