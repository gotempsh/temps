// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterEach, expect, test } from 'bun:test'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { cleanup, render, screen, waitFor } from '@testing-library/react'
import { MemoryRouter } from 'react-router'
import type {
  DeploymentResponse,
  ImpactResponse,
  ProjectResponse,
} from '@/api/client/types.gen'
import { installBrowserWindow } from '@/test/dom'
import { jsonResponse, mockApi } from '@/test/fetch-mock'
import { DeploymentImpactCard } from './DeploymentImpactCard'

installBrowserWindow()
afterEach(cleanup)

const project = { id: 4, slug: 'shop' } as ProjectResponse

const impact: ImpactResponse = {
  project_id: 4,
  window_hours: 24,
  change: {
    kind: 'deployment',
    at: '2026-12-01T10:00:00Z',
    label: 'Fix',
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
  unavailable: [],
}

test('a card opened during the first hour loads once the hour is up', async () => {
  const mock = mockApi({
    'GET /projects/4/insights/deployments/31/impact': () =>
      jsonResponse(impact),
    'GET /projects/4/analytics/goals': () =>
      jsonResponse({ items: [], page: 1, page_size: 100, total: 0 }),
  })
  // Ready a fraction of a second from now.
  const finished = new Date(Date.now() - 60 * 60 * 1000 + 200).toISOString()
  const deployment = {
    id: 31,
    status: 'completed',
    finished_at: finished,
  } as DeploymentResponse
  const client = new QueryClient({
    defaultOptions: { queries: { retry: false } },
  })
  render(
    <QueryClientProvider client={client}>
      <MemoryRouter>
        <DeploymentImpactCard project={project} deployment={deployment} />
      </MemoryRouter>
    </QueryClientProvider>
  )
  expect(screen.getByText(/Impact needs one hour of traffic/)).toBeTruthy()
  await waitFor(() => expect(screen.getByText('Bounce rate')).toBeTruthy(), {
    timeout: 4_000,
  })
  expect(
    mock.calls.some(
      (c) => c.path === '/projects/4/insights/deployments/31/impact'
    )
  ).toBe(true)
  mock.restore()
})
