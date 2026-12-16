// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { expect, test } from 'bun:test'
import { renderToStaticMarkup } from 'react-dom/server'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { MemoryRouter } from 'react-router'
import {
  getInsightsCapabilitiesOptions,
  listExperimentsOptions,
} from '@/api/client/@tanstack/react-query.gen'
import type {
  InsightsCapabilities,
  ProjectResponse,
} from '@/api/client/types.gen'
import { ExperimentsList } from './ExperimentsList'
import ExperimentsAnalytics from './ExperimentsAnalytics'
import { experiment } from './fixtures.test-data'

const project = { id: 4, slug: 'shop' } as ProjectResponse
const listKey = listExperimentsOptions({
  path: { project_id: 4 },
  query: { status: undefined, page: 1, page_size: 20 },
}).queryKey
const capsKey = getInsightsCapabilitiesOptions({
  path: { project_id: 4 },
}).queryKey

function client() {
  return new QueryClient({
    defaultOptions: {
      queries: { retry: false, retryOnMount: false, staleTime: Infinity },
    },
  })
}

function render(c: QueryClient, node = <ExperimentsList project={project} />) {
  return renderToStaticMarkup(
    <QueryClientProvider client={c}>
      <MemoryRouter>{node}</MemoryRouter>
    </QueryClientProvider>
  )
}

function caps(configured: boolean): InsightsCapabilities {
  return {
    features: [
      {
        feature: 'experiments',
        configured,
        supported_on_backend: true,
        reason: configured
          ? null
          : 'The project defines no conversion goal or funnel for an experiment to measure',
      },
    ],
  } as unknown as InsightsCapabilities
}

test('experiments list with status and flag', () => {
  const c = client()
  c.setQueryData(listKey, {
    items: [experiment()],
    page: 1,
    page_size: 20,
    total: 1,
  })
  const html = render(c)
  expect(html).toContain('Checkout copy')
  expect(html).toContain('checkout-button')
  expect(html).toContain('Running')
  expect(html).toContain('/projects/shop/analytics/experiments/7')
  expect(html).toContain('Safety settings')
})

test('no goal or funnel: the page says what to add, with an example', () => {
  const c = client()
  c.setQueryData(listKey, { items: [], page: 1, page_size: 20, total: 0 })
  c.setQueryData(capsKey, caps(false))
  const html = render(c)
  expect(html).toContain('No goal or funnel to measure.')
  expect(html).toContain('Compare control and new-layout of checkout-button')
  expect(html).toContain('Add a goal')
})

test('ready but empty invites the first experiment', () => {
  const c = client()
  c.setQueryData(listKey, { items: [], page: 1, page_size: 20, total: 0 })
  c.setQueryData(capsKey, caps(true))
  const html = render(c)
  expect(html).toContain('No experiments yet')
  expect(html).toContain(
    'Compare a flag&#x27;s variants on a goal or a funnel.'
  )
})

test('a refused list names what failed', () => {
  const c = client()
  c.getQueryCache()
    .build(c, { queryKey: listKey })
    .setState({
      status: 'error',
      error: {
        status: 403,
        title: 'Forbidden',
        detail: 'Requires analytics:read',
      } as unknown as Error,
      fetchStatus: 'idle',
    })
  expect(render(c)).toContain('Requires analytics:read')
})

test('a monitoring-only project is told experiments need flags', () => {
  const html = render(
    client(),
    <ExperimentsAnalytics
      project={{ ...project, source_type: 'external' } as ProjectResponse}
    />
  )
  expect(html).toContain('Experiments need feature flags')
})

test('a cookieless project with experiments is told new ones cannot start', () => {
  const c = client()
  c.setQueryData(listKey, {
    items: [experiment({ status: 'stopped' })],
    page: 1,
    page_size: 20,
    total: 1,
  })
  c.setQueryData(capsKey, {
    ...caps(false),
    identity_mode: 'cookieless',
  } as InsightsCapabilities)
  const html = render(c)
  expect(html).toContain('Checkout copy')
  expect(html).toContain('Experiments cannot start in cookieless mode')
  expect(html).toContain('/projects/shop/analytics/settings#visitor-identity')
})
