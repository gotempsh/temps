// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { expect, test } from 'bun:test'
import { renderToStaticMarkup } from 'react-dom/server'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { MemoryRouter } from 'react-router'
import {
  getDeploymentImpactOptions,
  listAnalyticsGoalsOptions,
} from '@/api/client/@tanstack/react-query.gen'
import type {
  DeploymentResponse,
  ImpactResponse,
  ProjectResponse,
} from '@/api/client/types.gen'
import { DeploymentImpactCard } from './DeploymentImpactCard'
import {
  impactReadyAt,
  measuredGoalId,
  servedTraffic,
} from './deployment-impact'

const project = { id: 4, slug: 'shop' } as ProjectResponse
const deployment = {
  id: 31,
  status: 'completed',
  finished_at: '2026-12-01T10:00:00Z',
} as DeploymentResponse
const impactKey = getDeploymentImpactOptions({
  path: { project_id: 4, deployment_id: 31 },
  query: { window_hours: 24, goal_id: undefined },
}).queryKey
const goalsKey = listAnalyticsGoalsOptions({
  path: { project_id: 4 },
  query: { page_size: 100 },
}).queryKey

function client() {
  return new QueryClient({
    defaultOptions: {
      queries: { retry: false, retryOnMount: false, staleTime: Infinity },
    },
  })
}

function render(c: QueryClient, now: number) {
  return renderToStaticMarkup(
    <QueryClientProvider client={c}>
      <MemoryRouter>
        <DeploymentImpactCard
          project={project}
          deployment={deployment}
          now={now}
        />
      </MemoryRouter>
    </QueryClientProvider>
  )
}

test('only deployments that served traffic have an impact', () => {
  expect(servedTraffic(deployment)).toBe(true)
  expect(servedTraffic({ ...deployment, status: 'failed' })).toBe(false)
  expect(impactReadyAt({ ...deployment, finished_at: null })).toBeNull()
})

test('the goal shown is the one the server measured, not "every goal"', () => {
  const comparisons = [
    { metric: 'bounce_rate' },
    { metric: 'conversion', goal_id: 8 },
  ]
  expect(measuredGoalId(undefined, comparisons)).toBe(8)
  expect(measuredGoalId(3, comparisons)).toBe(3)
  expect(measuredGoalId(undefined, undefined)).toBeUndefined()
  expect(render(client(), Date.parse('2026-12-03T00:00:00Z'))).not.toContain(
    'Every goal'
  )
})

test('a deployment under an hour old says when to check back', () => {
  const html = render(client(), Date.parse('2026-12-01T10:20:00Z'))
  expect(html).toContain('Impact needs one hour of traffic. Check back after')
  expect(html).not.toContain('Regressed')
})

test('the comparison and its unavailable metrics are shown', () => {
  const c = client()
  c.setQueryData(goalsKey, { items: [], page: 1, page_size: 100, total: 0 })
  const impact: ImpactResponse = {
    project_id: 4,
    window_hours: 24,
    change: {
      kind: 'deployment',
      at: '2026-12-01T10:00:00Z',
      label: 'Fix checkout',
      id: 31,
    },
    comparisons: [
      {
        metric: 'bounce_rate',
        unit: 'ratio',
        before: { start: 'a', end: 'b', sample_size: 900, value: 0.4 },
        after: { start: 'b', end: 'c', sample_size: 950, value: 0.38 },
        baseline: [],
        absolute_change: -0.02,
        relative_change: -0.05,
        verdict: 'no_significant_change',
        verdict_reason: 'Within what chance explains.',
      },
    ],
    unavailable: [
      { metric: 'revenue', reason: 'No revenue integration is connected' },
    ],
  }
  c.setQueryData(impactKey, impact)
  const html = render(c, Date.parse('2026-12-03T00:00:00Z'))
  expect(html).toContain('Bounce rate')
  expect(html).toContain('No clear change')
  expect(html).toContain('No revenue integration is connected')
  expect(html).toContain('Connect provider')
})

test('a refused read is not an empty table', () => {
  const c = client()
  c.getQueryCache()
    .build(c, { queryKey: impactKey })
    .setState({
      status: 'error',
      error: {
        title: 'Forbidden',
        status: 403,
        detail: 'Requires analytics:read',
      } as unknown as Error,
      fetchStatus: 'idle',
    })
  const html = render(c, Date.parse('2026-12-03T00:00:00Z'))
  expect(html).toContain('Deploy impact: access denied')
})
