// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterEach, expect, test } from 'bun:test'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { cleanup, render } from '@testing-library/react'
import { MemoryRouter } from 'react-router'
import type { DeploymentResponse, ProjectResponse } from '@/api/client'
import {
  getDeploymentJobsQueryKey,
  getLastDeploymentQueryKey,
  getProjectBySlugQueryKey,
} from '@/api/client/@tanstack/react-query.gen'
import { ConsoleShell, expectOnlyConsoleScrolled } from '@/test/console-shell'
import { installBrowserWindow } from '@/test/dom'
import { installFakeScrollLayout } from '@/test/fake-scroll-layout'
import { mockApi } from '@/test/fetch-mock'
import { SampleDeployTracker } from './SampleDeployTracker'

installBrowserWindow()
const layout = installFakeScrollLayout()
afterEach(cleanup)

const PROJECT = { id: 42, name: 'hello-temps', slug: 'hello-temps' }
const CARD = 'section[aria-labelledby="first-deploy-project"]'

function follow() {
  mockApi({})
  const client = new QueryClient({
    defaultOptions: { queries: { retry: false, staleTime: Infinity } },
  })
  client.setQueryData(
    getProjectBySlugQueryKey({ path: { slug: PROJECT.slug } }),
    PROJECT as unknown as ProjectResponse
  )
  client.setQueryData(getLastDeploymentQueryKey({ path: { id: 42 } }), {
    deployment: {
      id: 9,
      project_id: 42,
      status: 'running',
      environment: { id: 3, domains: [] },
    } as unknown as DeploymentResponse,
  })
  client.setQueryData(
    getDeploymentJobsQueryKey({ path: { project_id: 42, deployment_id: 9 } }),
    { jobs: [], total: 0 }
  )
  render(
    <QueryClientProvider client={client}>
      <MemoryRouter>
        <ConsoleShell>
          <SampleDeployTracker projectSlug="hello-temps" />
        </ConsoleShell>
      </MemoryRouter>
    </QueryClientProvider>
  )
}

test('what the deployment is doing comes into view below the options', () => {
  layout.place(CARD, { top: 600, height: 300 })
  follow()
  // Its bottom at the bottom of the page's view: 600 + 300 - 700.
  expectOnlyConsoleScrolled(layout, 200)
})

test('a deployment already in view moves nothing', () => {
  layout.place(CARD, { top: 200, height: 300 })
  follow()
  expect(layout.scrolls).toEqual([])
})
