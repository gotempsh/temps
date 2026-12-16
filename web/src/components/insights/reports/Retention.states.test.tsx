// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { expect, test } from 'bun:test'
import { renderToStaticMarkup } from 'react-dom/server'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { MemoryRouter } from 'react-router'
import {
  getInsightsCapabilitiesOptions,
  getRetentionOptions,
} from '@/api/client/@tanstack/react-query.gen'
import type {
  InsightsCapabilities,
  ProjectResponse,
  RetentionResponse,
} from '@/api/client/types.gen'
import { Retention } from './Retention'

const project = { id: 4, slug: 'shop' } as ProjectResponse

function client(retentionReady = true, errorSplitReady = true) {
  const c = new QueryClient({
    defaultOptions: {
      queries: { retry: false, retryOnMount: false, staleTime: Infinity },
    },
  })
  c.setQueryData(
    getInsightsCapabilitiesOptions({ path: { project_id: 4 } }).queryKey,
    {
      identity_mode: retentionReady ? 'cookie' : 'cookieless',
      features: [
        {
          feature: 'retention',
          configured: retentionReady,
          supported_on_backend: true,
          reason: retentionReady
            ? null
            : 'This project uses cookieless tracking.',
        },
        {
          feature: 'retention_error_split',
          configured: errorSplitReady,
          supported_on_backend: errorSplitReady,
          reason: errorSplitReady
            ? null
            : 'Errors and analytics events are stored apart.',
        },
      ],
    } as unknown as InsightsCapabilities
  )
  return c
}

function key(over: Record<string, unknown> = {}) {
  return getRetentionOptions({
    path: { project_id: 4 },
    query: {
      start_event: undefined,
      return_event: undefined,
      cohorts: 8,
      periods: 8,
      split: undefined,
      flag_key: undefined,
      ...over,
    },
  }).queryKey
}

function render(c: QueryClient, url = '/') {
  return renderToStaticMarkup(
    <QueryClientProvider client={c}>
      <MemoryRouter initialEntries={[url]}>
        <Retention project={project} />
      </MemoryRouter>
    </QueryClientProvider>
  )
}

function response(over: Partial<RetentionResponse> = {}): RetentionResponse {
  return {
    project_id: 4,
    start_event: 'page_view',
    return_event: 'page_view',
    definition: 'A cohort is the week a visitor first did the start event.',
    sampled: false,
    visitors_total: 420,
    window_start: '2026-11-30T00:00:00Z',
    window_end: '2026-12-07T12:00:00Z',
    cohorts: [
      {
        cohort_start: '2026-11-30T00:00:00Z',
        visitors: 420,
        periods: [
          { period: 0, rate: 1, visitors: 420, complete: true },
          { period: 1, rate: 0.31, visitors: 130, complete: false },
        ],
      },
    ],
    ...over,
  }
}

test('cohorts render as weekly rates, with weeks in progress marked', () => {
  const c = client()
  c.setQueryData(key(), response())
  const html = render(c)
  expect(html).toContain('Week of 30 Nov')
  expect(html).toContain('31%*')
  expect(html).toContain('Week still in progress')
  expect(html).toContain('130 of 420 visitors so far')
})

test('a sampled split says the rates are estimates', () => {
  const c = client()
  c.setQueryData(
    key({ split: 'error_in_first_session' }),
    response({
      split: 'error_in_first_session',
      sampled: true,
      visitors_total: 120000,
    })
  )
  const html = render(c, '/?split=error_in_first_session')
  expect(html).toContain('fixed sample of 50,000 of')
  expect(html).toContain('120,000')
})

test('a cookieless project shows what retention would show, without asking', () => {
  const html = render(client(false))
  expect(html).toContain('Of 420 visitors who signed up')
  expect(html).not.toContain('aria-busy')
})

test('a cookieless refusal from the server shows the same state', () => {
  const c = client()
  c.getQueryCache()
    .build(c, { queryKey: key() })
    .setState({
      status: 'error',
      error: {
        status: 422,
        type: 'https://temps.sh/probs/retention-unavailable-cookieless',
        detail: 'Cookieless.',
      } as unknown as Error,
      fetchStatus: 'idle',
    })
  expect(render(c)).toContain('Of 420 visitors who signed up')
})

test('the error split is inert, with why, where storage cannot answer it', () => {
  const html = render(client(true, false), '/?split=error_in_first_session')
  expect(html).toContain('Errors and analytics events are stored apart.')
})

test('a flag split waits for a flag', () => {
  expect(render(client(), '/?split=flag_variant')).toContain('Pick a flag')
})

test('loading shows skeleton rows', () => {
  expect(render(client())).toContain('aria-busy')
})

test('no cohort yet says so', () => {
  const c = client()
  c.setQueryData(key(), response({ cohorts: [] }))
  expect(render(c)).toContain('No cohort yet')
})
