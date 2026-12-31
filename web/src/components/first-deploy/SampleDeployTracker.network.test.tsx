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
import { installBrowserWindow } from '@/test/dom'
import { mockApi } from '@/test/fetch-mock'
import { SampleDeployTracker } from './SampleDeployTracker'

installBrowserWindow()

const happyDom = (globalThis as { happyDOM?: { setURL(url: string): void } })
  .happyDOM

afterEach(() => {
  cleanup()
  happyDom?.setURL('http://localhost/')
})

const PROJECT = { id: 42, name: 'hello-temps', slug: 'hello-temps' }

function follow(primary_extent: string) {
  happyDom?.setURL('http://192.168.1.20:8080/projects')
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
      environment: { id: 3, domains: [], primary_extent },
    } as unknown as DeploymentResponse,
  })
  client.setQueryData(
    getDeploymentJobsQueryKey({ path: { project_id: 42, deployment_id: 9 } }),
    { jobs: [], total: 0 }
  )
  return render(
    <QueryClientProvider client={client}>
      <MemoryRouter>
        <SampleDeployTracker projectSlug="hello-temps" />
      </MemoryRouter>
    </QueryClientProvider>
  )
}

test('while the sample deploys, a browser that could not open it says so', () => {
  const view = follow('this_computer')
  expect(view.getByText(/open only on the computer Temps runs on/)).toBeTruthy()
})

test('an address that opens from here needs no such note', () => {
  const view = follow('internet')
  expect(view.getByText('Deploying')).toBeTruthy()
  expect(view.container.textContent).not.toContain('open only on the computer')
})
