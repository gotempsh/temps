// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterEach, expect, test } from 'bun:test'
import type { ProjectResponse } from '@/api/client'
import { installBrowserWindow } from '@/test/dom'
import { jsonResponse, mockApi } from '@/test/fetch-mock'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { cleanup, fireEvent, render, screen } from '@testing-library/react'
import { MemoryRouter, Route, Routes } from 'react-router'
import { ContainerDetailPage } from './ContainerDetailPage'

installBrowserWindow()
afterEach(cleanup)

const CONTAINERS = '/projects/7/environments/3/containers'
const STOPPED = {
  container_id: 'abc',
  container_name: 'web-1',
  image_name: 'example:latest',
  status: 'exited',
  created_at: '2026-01-01T00:00:00Z',
}

test('the terminal tab notices a container started somewhere else', async () => {
  mockApi({
    [`GET ${CONTAINERS}`]: () =>
      jsonResponse({ total: 1, containers: [STOPPED] }),
    [`GET ${CONTAINERS}/abc`]: () => jsonResponse(STOPPED),
  })
  const client = new QueryClient({
    defaultOptions: { queries: { retry: false } },
  })
  const interval = () =>
    client
      .getQueryCache()
      .getAll()
      .find(({ queryKey }) =>
        JSON.stringify(queryKey).includes('listContainers')
      )?.observers[0].options.refetchInterval
  render(
    <QueryClientProvider client={client}>
      <MemoryRouter initialEntries={['/abc?env=3&tab=terminal']}>
        <Routes>
          <Route
            path="/:containerId"
            element={
              <ContainerDetailPage
                project={{ id: 7, slug: 'app' } as ProjectResponse}
              />
            }
          />
        </Routes>
      </MemoryRouter>
    </QueryClientProvider>
  )

  await screen.findByText('Container is not running')
  expect(interval()).toBe(10_000)

  // The other tabs keep asking only when they are opened.
  fireEvent.click(screen.getByRole('button', { name: 'Configuration' }))
  expect(interval()).toBe(false)
})
