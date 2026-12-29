// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterEach, expect, test } from 'bun:test'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { cleanup, render } from '@testing-library/react'
import { MemoryRouter } from 'react-router'
import type { ProjectResponse } from '@/api/client'
import { installBrowserWindow } from '@/test/dom'
import { jsonResponse, mockApi } from '@/test/fetch-mock'
import { ProjectDeployments } from './ProjectDeployments'

installBrowserWindow()
afterEach(cleanup)

const deployment = (id: number, status: string) => ({
  id,
  project_id: 7,
  environment_id: 3,
  status,
  is_current: status === 'completed',
  created_at: '2026-01-01T00:00:00Z',
  url: 'hello-1.example.test',
  environment: {
    id: 3,
    name: 'production',
    slug: 'production',
    domains: ['hello.example.test'],
    primary_url: 'https://hello.example.test',
    primary_extent: 'internet',
  },
})

function show(deployments: unknown[]) {
  mockApi({
    'GET /projects/7/deployments': () =>
      jsonResponse({ deployments, total: deployments.length }),
    'GET /projects/7/environments': () => jsonResponse([]),
  })
  return render(
    <QueryClientProvider
      client={
        new QueryClient({ defaultOptions: { queries: { retry: false } } })
      }
    >
      <MemoryRouter>
        <ProjectDeployments
          project={
            {
              id: 7,
              slug: 'hello',
              name: 'hello',
              source_type: 'manual',
            } as unknown as ProjectResponse
          }
        />
      </MemoryRouter>
    </QueryClientProvider>
  )
}

test('a project that was never live shows its first deployment above the list', async () => {
  const view = show([deployment(1, 'running')])
  await view.findByRole('heading', { name: 'Deploying your app' })
  expect(view.getByRole('list', { name: 'Deployments' })).toBeTruthy()
})

test('a later deployment is in the list only', async () => {
  const view = show([deployment(2, 'running'), deployment(1, 'completed')])
  await view.findByRole('list', { name: 'Deployments' })
  expect(view.queryByRole('heading', { name: 'Deploying your app' })).toBeNull()
})
