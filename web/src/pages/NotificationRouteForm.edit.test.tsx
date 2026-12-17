// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterEach, expect, test } from 'bun:test'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { cleanup, fireEvent, render, waitFor } from '@testing-library/react'
import { MemoryRouter, Route, Routes } from 'react-router'
import { BreadcrumbProvider } from '@/contexts/BreadcrumbContext'
import { installBrowserWindow } from '@/test/dom'
import { jsonResponse, mockApi } from '@/test/fetch-mock'
import { NotificationRouteForm } from './NotificationRouteForm'

installBrowserWindow()
afterEach(cleanup)

const UNRESTRICTED = {
  id: 7,
  name: 'Shop alerts',
  enabled: true,
  min_severity: 'debug',
  max_severity: 'emergency',
  provider_ids: [1],
  project_filter: false,
  projects: [],
  sources: [],
  created_at: '1970-01-01T00:00:00Z',
  updated_at: '1970-01-01T00:00:00Z',
}
const PROVIDERS = [
  {
    id: 1,
    name: 'Ops channel',
    provider_type: 'slack',
    config: {},
    enabled: true,
  },
]
const project = (id: number) => ({
  id,
  name: `service-${id}`,
  slug: `service-${id}`,
})

function renderPage(client: QueryClient, path: string) {
  return render(
    <QueryClientProvider client={client}>
      <BreadcrumbProvider>
        <MemoryRouter initialEntries={[path]}>
          <Routes>
            <Route
              path="/settings/notifications/routes/new"
              element={<NotificationRouteForm />}
            />
            <Route
              path="/settings/notifications/routes/:id"
              element={<NotificationRouteForm />}
            />
          </Routes>
        </MemoryRouter>
      </BreadcrumbProvider>
    </QueryClientProvider>
  )
}

test('a rename saved after a refetch keeps the filters another operator added', async () => {
  let saved: Record<string, unknown> = UNRESTRICTED
  let sent: Record<string, unknown> | undefined
  const api = mockApi({
    'GET /projects': () => jsonResponse({ projects: [project(3)], total: 1 }),
    'GET /notification-providers': () => jsonResponse(PROVIDERS),
    'GET /notification-routes/7': () => jsonResponse(saved),
    'PUT /notification-routes/7': async (request) => {
      sent = (await request.json()) as Record<string, unknown>
      return jsonResponse({ ...saved, ...sent })
    },
  })
  const client = new QueryClient({
    defaultOptions: { queries: { retry: false }, mutations: { retry: false } },
  })
  const view = renderPage(client, '/settings/notifications/routes/7')
  const name = (await view.findByDisplayValue(
    'Shop alerts'
  )) as HTMLInputElement
  fireEvent.change(name, { target: { value: 'Shop on call' } })

  // Another operator narrows the route; the page refetches it.
  saved = {
    ...UNRESTRICTED,
    project_filter: true,
    projects: [{ project_id: 3, environment_id: null }],
    sources: ['uptime'],
  }
  await client.refetchQueries()
  await waitFor(() =>
    expect(
      view.queryByText(
        'Only the selected projects. Platform notifications skip this route.'
      )
    ).not.toBeNull()
  )

  fireEvent.click(view.getByRole('button', { name: 'Save' }))
  await waitFor(() => expect(sent).toBeDefined())
  expect(sent?.name).toBe('Shop on call')
  expect(sent).not.toHaveProperty('projects')
  expect(sent).not.toHaveProperty('sources')
  api.restore()
})

test('Enter in the project search does not submit the route form', async () => {
  const api = mockApi({
    'GET /projects': () =>
      jsonResponse({
        projects: Array.from({ length: 20 }, (_, i) => project(i + 1)),
        total: 25,
        page: 1,
        per_page: 20,
      }),
    'GET /notification-providers': () => jsonResponse(PROVIDERS),
  })
  const client = new QueryClient({
    defaultOptions: { queries: { retry: false }, mutations: { retry: false } },
  })
  const view = renderPage(client, '/settings/notifications/routes/new')
  const search = await view.findByLabelText('Search projects')
  fireEvent.change(search, { target: { value: 'service-2' } })
  // `false` means the key press was cancelled, so the browser does not
  // submit the form implicitly.
  expect(fireEvent.keyDown(search, { key: 'Enter', code: 'Enter' })).toBe(false)
  api.restore()
})
