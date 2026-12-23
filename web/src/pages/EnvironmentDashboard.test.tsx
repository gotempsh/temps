// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterEach, expect, test } from 'bun:test'
import {
  act,
  cleanup,
  fireEvent,
  render,
  waitFor,
} from '@testing-library/react'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { MemoryRouter } from 'react-router'
import { installBrowserWindow } from '@/test/dom'
import { client as apiClient } from '@/api/client/client.gen'
import { restoreApiClient } from '@/test/api-client'
import { getEnvironmentOptions } from '@/api/client/@tanstack/react-query.gen'
import type { EnvironmentResponse, ProjectResponse } from '@/api/client'
import { EnvironmentDashboard } from './EnvironmentDashboard'

installBrowserWindow()
const original = apiClient.getConfig()
afterEach(() => {
  cleanup()
  restoreApiClient(original)
})

test('the environment name is left to the project bar and "New environment" sits in the tab row', () => {
  // Every other read of the page (containers, metrics) gets an empty list.
  apiClient.setConfig({
    baseUrl: 'https://console.example.test/api',
    fetch: Object.assign(async () => Response.json([]), {
      preconnect: fetch.preconnect,
    }),
  })
  const environment = {
    id: 3,
    name: 'staging',
    slug: 'staging',
  } as EnvironmentResponse
  const query = new QueryClient({
    defaultOptions: { queries: { retry: false, staleTime: Infinity } },
  })
  query.setQueryData(
    getEnvironmentOptions({ path: { project_id: 17, env_id: 3 } }).queryKey,
    environment
  )
  let creates = 0
  const view = render(
    <QueryClientProvider client={query}>
      <MemoryRouter>
        <EnvironmentDashboard
          project={{ id: 17, slug: 'synthetic' } as ProjectResponse}
          environmentId={3}
          onCreateEnvironment={() => creates++}
          onDelete={() => {}}
        />
      </MemoryRouter>
    </QueryClientProvider>
  )

  // Screen readers still get the page's name; nobody sees it twice.
  const heading = view.getByRole('heading', { level: 1, name: 'staging' })
  expect(heading.className).toContain('sr-only')
  expect(
    view.queryByText('Its deployments, containers, logs and settings.')
  ).toBeNull()

  const row = view.getByRole('tablist', { name: 'staging pages' }).parentElement
    ?.parentElement
  const create = view.getByRole('button', { name: 'New environment' })
  expect(row?.contains(create)).toBe(true)
  fireEvent.click(create)
  expect(creates).toBe(1)
})

test('a failed refresh says every tab shows the last copy loaded, and Retry reads again', async () => {
  let reads = 0
  apiClient.setConfig({
    baseUrl: 'https://console.example.test/api',
    fetch: Object.assign(
      async (input: RequestInfo | URL) => {
        const url = input instanceof Request ? input.url : String(input)
        if (new URL(url).pathname.endsWith('/projects/17/environments/3')) {
          reads += 1
          return Response.json({ title: 'Unavailable' }, { status: 503 })
        }
        // Every other read of the page (containers, metrics) gets an empty list.
        return Response.json([])
      },
      { preconnect: fetch.preconnect }
    ),
  })
  const environment = {
    id: 3,
    name: 'staging',
    slug: 'staging',
    current_deployment_id: 41,
  } as EnvironmentResponse
  const query = new QueryClient({
    defaultOptions: { queries: { retry: false, staleTime: Infinity } },
  })
  const key = getEnvironmentOptions({
    path: { project_id: 17, env_id: 3 },
  }).queryKey
  query.setQueryData(key, environment)
  const view = render(
    <QueryClientProvider client={query}>
      <MemoryRouter initialEntries={['/?view=containers']}>
        <EnvironmentDashboard
          project={{ id: 17, slug: 'synthetic' } as ProjectResponse}
          environmentId={3}
        />
      </MemoryRouter>
    </QueryClientProvider>
  )

  // A rollout may have moved the deployment: the containers tab must not
  // present the cached copy as current without saying so.
  await act(async () => {
    await query.refetchQueries({ queryKey: key })
  })
  await waitFor(() =>
    expect(
      view.getByText(/Couldn.t refresh this environment/).textContent
    ).toContain('Showing the last copy loaded.')
  )
  expect(view.getByRole('tablist', { name: 'staging pages' })).toBeTruthy()

  fireEvent.click(view.getByRole('button', { name: 'Retry' }))
  await waitFor(() => expect(reads).toBe(2))
})
