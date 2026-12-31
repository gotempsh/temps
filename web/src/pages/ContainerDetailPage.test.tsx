// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterEach, beforeEach, expect, test } from 'bun:test'
import type { ProjectResponse } from '@/api/client'
import { installBrowserWindow } from '@/test/dom'
import { jsonResponse, mockApi } from '@/test/fetch-mock'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import {
  cleanup,
  fireEvent,
  render,
  screen,
  waitFor,
} from '@testing-library/react'
import { MemoryRouter, Route, Routes } from 'react-router'
import { ContainerDetailPage } from './ContainerDetailPage'

installBrowserWindow()
const originalEventSource = globalThis.EventSource
beforeEach(() => {
  // A running container streams its metrics, which happy-dom cannot.
  globalThis.EventSource = class {
    close() {}
  } as unknown as typeof EventSource
})
afterEach(() => {
  cleanup()
  globalThis.EventSource = originalEventSource
})

const CONTAINERS = '/projects/7/environments/3/containers'
const STOPPED = {
  container_id: 'abc',
  container_name: 'web-1',
  image_name: 'example:latest',
  status: 'exited',
  created_at: '2026-01-01T00:00:00Z',
}

function renderPage(tab: string) {
  const client = new QueryClient({
    defaultOptions: { queries: { retry: false } },
  })
  render(
    <QueryClientProvider client={client}>
      <MemoryRouter initialEntries={[`/abc?env=3&tab=${tab}`]}>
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
  return client
}

test('the terminal tab notices a container started somewhere else', async () => {
  mockApi({
    [`GET ${CONTAINERS}`]: () =>
      jsonResponse({ total: 1, containers: [STOPPED] }),
    [`GET ${CONTAINERS}/abc`]: () => jsonResponse(STOPPED),
  })
  const client = renderPage('terminal')
  const interval = () =>
    client
      .getQueryCache()
      .getAll()
      .find(({ queryKey }) =>
        JSON.stringify(queryKey).includes('listContainers')
      )?.observers[0].options.refetchInterval

  await screen.findByText('Container is not running')
  expect(interval()).toBe(10_000)

  // The other tabs keep asking only when they are opened.
  fireEvent.click(screen.getByRole('button', { name: 'Configuration' }))
  expect(interval()).toBe(false)
})

test('opening the terminal tab asks at once whether the container runs', async () => {
  let container = STOPPED
  mockApi({
    [`GET ${CONTAINERS}`]: () =>
      jsonResponse({ total: 1, containers: [container] }),
    [`GET ${CONTAINERS}/abc`]: () => jsonResponse(container),
  })
  renderPage('configuration')
  const terminal = await screen.findByRole('button', { name: 'Terminal' })

  container = { ...STOPPED, status: 'running' }
  fireEvent.click(terminal)

  // Well before the next regular check, ten seconds later.
  await waitFor(() =>
    expect(screen.queryByText('Container is not running')).toBeNull()
  )
})
