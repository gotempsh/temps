// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { expect, test } from 'bun:test'
import { renderToStaticMarkup } from 'react-dom/server'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { MemoryRouter } from 'react-router'
import { listDeploymentImpactsOptions } from '@/api/client/@tanstack/react-query.gen'
import type {
  DeploymentImpactListResponse,
  ProjectResponse,
} from '@/api/client/types.gen'
import { DeployImpacts } from './DeployImpacts'

const project = { id: 4, slug: 'shop' } as ProjectResponse

function client() {
  return new QueryClient({
    defaultOptions: {
      queries: { retry: false, retryOnMount: false, staleTime: Infinity },
    },
  })
}

function key(metric = 'error_rate', window_hours = 24) {
  return listDeploymentImpactsOptions({
    path: { project_id: 4 },
    query: {
      metric: metric as 'error_rate',
      window_hours,
      environment_id: undefined,
      page: 1,
      page_size: 20,
    },
  }).queryKey
}

function render(c: QueryClient, url = '/') {
  return renderToStaticMarkup(
    <QueryClientProvider client={c}>
      <MemoryRouter initialEntries={[url]}>
        <DeployImpacts project={project} />
      </MemoryRouter>
    </QueryClientProvider>
  )
}

const window = (value: number) => ({
  start: '2026-12-06T10:00:00Z',
  end: '2026-12-07T10:00:00Z',
  sample_size: 500,
  value,
})

function response(
  over: Partial<DeploymentImpactListResponse> = {}
): DeploymentImpactListResponse {
  return {
    page: 1,
    page_size: 20,
    total: 2,
    total_pages: 1,
    deployments: [
      {
        deployment_id: 31,
        environment_id: 2,
        api_path: '/projects/4/deployments/31/impact',
        commit_message: 'Speed up checkout',
        commit_sha: 'a1b2c3d4e5',
        ready_at: '2026-12-06T10:00:00Z',
        comparison: {
          metric: 'error_rate',
          unit: 'ratio',
          before: window(0.012),
          after: window(0.031),
          baseline: [],
          absolute_change: 0.019,
          relative_change: 1.58,
          verdict: 'regressed',
          verdict_reason: 'Errors rose after the deploy.',
        },
      },
      {
        deployment_id: 30,
        environment_id: 2,
        api_path: '/projects/4/deployments/30/impact',
        ready_at: '2026-12-05T10:00:00Z',
        unavailable_reason: 'Under one hour of traffic after it went live.',
      },
    ],
    ...over,
  }
}

test('each deployment links to its page with before, after and a verdict', () => {
  const c = client()
  c.setQueryData(key(), response())
  const html = render(c)
  expect(html).toContain('href="/projects/shop/deployments/31"')
  expect(html).toContain('Speed up checkout')
  expect(html).toContain('a1b2c3d')
  expect(html).toContain('1.2%')
  expect(html).toContain('3.1%')
  expect(html).toContain('+1.9 pts')
  expect(html).toContain('Regressed')
  expect(html).toContain(
    'title="Under one hour of traffic after it went live."'
  )
})

test('the metric and window come from the URL', () => {
  const c = client()
  c.setQueryData(key('visitors', 6), response({ deployments: [], total: 0 }))
  expect(render(c, '/?metric=visitors&window=6')).toContain(
    'No deployment went live yet'
  )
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
