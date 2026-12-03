// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterEach, expect, test } from 'bun:test'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { cleanup, render } from '@testing-library/react'
import { MemoryRouter } from 'react-router'
import type {
  EnvironmentResponse,
  ProjectResponse,
  RuntimeHealthSummary,
} from '@/api/client'
import { installBrowserWindow } from '@/test/dom'
import { jsonResponse, mockApi, restoreAllMockApis } from '@/test/fetch-mock'
import { RuntimeHealthPanel } from './RuntimeHealthPanel'

installBrowserWindow()
afterEach(() => {
  cleanup()
  restoreAllMockApis()
})

test('a replica shows the status code it answered and what was accepted', async () => {
  const health: RuntimeHealthSummary = {
    environment_id: 2,
    configured: true,
    state: 'unhealthy',
    reason: 'probe_failed',
    portless: false,
    probe: {
      kind: 'http',
      source: 'deployment_settings',
      description: 'HTTP GET /ready → 2xx',
      path: '/ready',
      expected_status: null,
      accepted_statuses: ['2xx'],
      interval_seconds: 30,
      timeout_seconds: 5,
      failure_threshold: 3,
      recovery_threshold: 2,
      desired_replicas: 2,
      required_healthy: 2,
      unavailable_reason: null,
    },
    policy: { enabled: true, paused: false, required_healthy: null },
    coverage: {
      healthy_seconds: 0,
      unhealthy_seconds: 60,
      unknown_seconds: 0,
      excluded_seconds: 0,
      availability_percent: 0,
      coverage_percent: 100,
    },
    replicas: [
      {
        replica_id: 1,
        state: 'unhealthy',
        reason: 'http_status_mismatch',
        http_status: 401,
        detail: 'HTTP 401, accepted 2xx',
        checked_at: new Date().toISOString(),
      },
      {
        replica_id: 2,
        state: 'unhealthy',
        reason: 'connection_failed',
        http_status: null,
        detail: null,
        checked_at: new Date().toISOString(),
      },
    ],
    history: [],
  }
  mockApi({
    'GET /projects/3/environments/2/runtime-health': () => jsonResponse(health),
  })
  const view = render(
    <QueryClientProvider
      client={
        new QueryClient({ defaultOptions: { queries: { retry: false } } })
      }
    >
      <MemoryRouter>
        <RuntimeHealthPanel
          project={{ id: 3, slug: 'app' } as unknown as ProjectResponse}
          environment={
            { id: 2, name: 'Production' } as unknown as EnvironmentResponse
          }
        />
      </MemoryRouter>
    </QueryClientProvider>
  )
  expect(await view.findByText('HTTP 401, accepted 2xx')).toBeTruthy()
  expect(view.getByText('HTTP GET /ready → 2xx')).toBeTruthy()
  expect(view.getByText('connection failed')).toBeTruthy()
})
