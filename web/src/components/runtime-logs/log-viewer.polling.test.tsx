// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterEach, beforeEach, expect, test } from 'bun:test'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { cleanup, render, waitFor } from '@testing-library/react'
import { MemoryRouter } from 'react-router'
import type { ProjectResponse } from '@/api/client'
import {
  createPageSubjectStore,
  PageSubjectStoreContext,
} from '@/components/agent-handoff/page-subject'
import { installBrowserWindow } from '@/test/dom'
import { jsonResponse, mockApi } from '@/test/fetch-mock'
import LogViewer from './log-viewer'

installBrowserWindow()

const realWebSocket = globalThis.WebSocket
beforeEach(() => {
  globalThis.WebSocket = class {
    close() {}
  } as unknown as typeof WebSocket
})
afterEach(() => {
  cleanup()
  globalThis.WebSocket = realWebSocket
})

test('asks about redeploys every 10 seconds, never in a hidden tab, and at once when shown', async () => {
  mockApi({
    'GET /projects/7/environments': () =>
      jsonResponse([{ id: 3, name: 'production', slug: 'production' }]),
    'GET /projects/7/environments/3/containers': () =>
      jsonResponse({ containers: [] }),
  })
  const client = new QueryClient({
    defaultOptions: { queries: { retry: false } },
  })
  const view = render(
    <QueryClientProvider client={client}>
      <PageSubjectStoreContext.Provider value={createPageSubjectStore()}>
        <MemoryRouter>
          <LogViewer
            project={{ id: 7, slug: 'example' } as unknown as ProjectResponse}
          />
        </MemoryRouter>
      </PageSubjectStoreContext.Provider>
    </QueryClientProvider>
  )
  await view.findByText(
    'No containers are running in this environment.',
    undefined,
    { timeout: 10_000 }
  )

  const polls = client
    .getQueryCache()
    .getAll()
    .flatMap((query) => query.observers.map((observer) => observer.options))
    .filter((options) => options.refetchInterval)
  await waitFor(() => expect(polls).toHaveLength(1))
  expect(polls[0].refetchInterval).toBe(10_000)
  expect(polls[0].refetchIntervalInBackground).toBeFalsy()
  expect(polls[0].refetchOnWindowFocus).toBe(true)
}, 15_000)
