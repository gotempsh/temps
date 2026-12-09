// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { expect, test } from 'bun:test'
import { renderToStaticMarkup } from 'react-dom/server'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { MemoryRouter } from 'react-router'
import { explainWhatChangedOptions } from '@/api/client/@tanstack/react-query.gen'
import type {
  ProjectResponse,
  WhatChangedResponse,
} from '@/api/client/types.gen'
import { WhatChanged } from './WhatChanged'

const project = { id: 4, slug: 'shop' } as ProjectResponse
const NOW = Date.parse('2026-12-07T12:00:30Z')
const END = '2026-12-07T12:00:00.000Z'
const START = '2026-12-06T12:00:00.000Z'

function client() {
  return new QueryClient({
    defaultOptions: {
      queries: { retry: false, retryOnMount: false, staleTime: Infinity },
    },
  })
}

const key = explainWhatChangedOptions({
  path: { project_id: 4 },
  query: { metric: 'visitors', start: START, end: END, goal_id: undefined },
}).queryKey

function render(c: QueryClient, url = '/') {
  return renderToStaticMarkup(
    <QueryClientProvider client={c}>
      <MemoryRouter initialEntries={[url]}>
        <WhatChanged project={project} now={NOW} />
      </MemoryRouter>
    </QueryClientProvider>
  )
}

function response(
  over: Partial<WhatChangedResponse> = {}
): WhatChangedResponse {
  const window = { start: START, end: END, sample_size: 100 }
  return {
    project_id: 4,
    metric: 'visitors',
    direction: 'worse',
    window: { start: START, end: END },
    previous_window: { start: START, end: START },
    candidates_considered: 14,
    scoring: 'Closer in time and larger shifts rank higher.',
    unavailable: [],
    headline: {
      metric: 'visitors',
      unit: 'visitors_per_hour',
      before: { ...window, value: 120 },
      after: { ...window, value: 80 },
      baseline: [],
      relative_change: -0.333,
      absolute_change: -40,
      verdict: 'regressed',
      verdict_reason: 'Visitors per hour fell by a third.',
    },
    causes: [
      {
        kind: 'deployment',
        id: '31',
        title: 'Deployment of main',
        evidence: 'Went live 12 minutes before the drop',
        score: 0.8,
      },
    ],
    ...over,
  }
}

test('the headline and a ranked cause with its link', () => {
  const c = client()
  c.setQueryData(key, response())
  const html = render(c)
  expect(html).toContain('80/h')
  expect(html).toContain('Worse')
  expect(html).toContain('Visitors per hour fell by a third.')
  expect(html).toContain('Deployment of main')
  expect(html).toContain('/projects/shop/deployments/31')
  expect(html).toContain('Save')
})

test('a linked cause title wraps between words, not inside them', () => {
  const c = client()
  c.setQueryData(key, response())
  // RecordLink breaks anywhere (it is built for IDs); a title must not.
  expect(render(c)).toMatch(/\[word-break:normal\][^>]*>Deployment of main</)
})

test('nothing found says what was checked', () => {
  const c = client()
  c.setQueryData(key, response({ causes: [] }))
  const html = render(c)
  expect(html).toContain('No likely cause found')
  expect(html).toContain('Checked 14 candidates: deployments, flag changes')
})

test('a missing headline and unchecked sources are said, not hidden', () => {
  const c = client()
  c.setQueryData(
    key,
    response({
      headline: null,
      headline_unavailable: 'No traffic in the earlier window.',
      unavailable: [{ section: 'routes', reason: 'request logs are off' }],
    })
  )
  const html = render(c)
  expect(html).toContain('No traffic in the earlier window.')
  expect(html).toContain('Could not check: routes (request logs are off)')
})

test('a refused report names what failed', () => {
  const c = client()
  c.getQueryCache()
    .build(c, { queryKey: key })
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
