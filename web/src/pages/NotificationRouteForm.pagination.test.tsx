// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterEach, expect, test } from 'bun:test'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import {
  act,
  cleanup,
  fireEvent,
  render,
  waitFor,
} from '@testing-library/react'
import { MemoryRouter, Route, Routes } from 'react-router'
import { BreadcrumbProvider } from '@/contexts/BreadcrumbContext'
import { installBrowserWindow } from '@/test/dom'
import { jsonResponse, mockApi } from '@/test/fetch-mock'
import { NotificationRouteForm } from './NotificationRouteForm'

installBrowserWindow()
afterEach(cleanup)

const ROUTE = {
  id: 7,
  name: 'Shop alerts',
  enabled: true,
  min_severity: 'debug',
  max_severity: 'emergency',
  provider_ids: [],
  project_filter: false,
  projects: [],
  sources: [],
  created_at: '1970-01-01T00:00:00Z',
  updated_at: '1970-01-01T00:00:00Z',
}

function renderEditPage() {
  const client = new QueryClient({
    defaultOptions: { queries: { retry: false }, mutations: { retry: false } },
  })
  return render(
    <QueryClientProvider client={client}>
      <BreadcrumbProvider>
        <MemoryRouter initialEntries={['/settings/notifications/routes/7']}>
          <Routes>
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

test('the project filter pages through every project', async () => {
  const requestedPages: string[] = []
  const project = (id: number) => ({
    id,
    name: `service-${id}`,
    slug: `service-${id}`,
  })
  const api = mockApi({
    'GET /projects': (request) => {
      const page = new URL(request.url).searchParams.get('page') ?? '1'
      requestedPages.push(page)
      const first = page === '2' ? 21 : 1
      const count = page === '2' ? 5 : 20
      return jsonResponse({
        projects: Array.from({ length: count }, (_, i) => project(first + i)),
        total: 25,
        page: Number(page),
        per_page: 20,
      })
    },
    'GET /notification-providers': () => jsonResponse([]),
    'GET /notification-routes/7': () => jsonResponse(ROUTE),
  })
  const view = renderEditPage()
  await view.findByText('service-1')
  expect(view.queryByText('service-21')).toBeNull()

  fireEvent.click(view.getAllByRole('button', { name: /next page/i })[0])

  await view.findByText('service-21')
  expect(requestedPages).toContain('2')
  api.restore()
})

test('the project filter keeps its pagination and search while a page loads and after it fails', async () => {
  const project = (id: number) => ({
    id,
    name: `service-${id}`,
    slug: `service-${id}`,
  })
  let answerPageTwo: (response: Response) => void = () => {}
  const api = mockApi({
    'GET /projects': (request) => {
      const page = new URL(request.url).searchParams.get('page') ?? '1'
      if (page === '2') {
        return new Promise<Response>((resolve) => {
          answerPageTwo = resolve
        })
      }
      return jsonResponse({
        projects: Array.from({ length: 20 }, (_, i) => project(1 + i)),
        total: 25,
        page: 1,
        per_page: 20,
      })
    },
    'GET /notification-providers': () => jsonResponse([]),
    'GET /notification-routes/7': () => jsonResponse(ROUTE),
  })
  const view = renderEditPage()
  await view.findByText('service-1')

  fireEvent.click(view.getAllByRole('button', { name: /next page/i })[0])

  // Page 2 has not arrived: the controls just used are still there.
  await waitFor(() => expect(api.calls.length).toBeGreaterThan(3))
  expect(view.getByLabelText('Search projects')).not.toBeNull()
  expect(
    view.getAllByRole('button', { name: /previous page/i }).length
  ).toBeGreaterThan(0)
  expect(view.queryByText('service-1')).not.toBeNull()

  // It fails: the way back to page 1, and the search, stay.
  await act(async () => {
    answerPageTwo(jsonResponse({ title: 'Unavailable' }, 500))
  })
  await view.findByText('Projects unavailable')
  expect(view.getByLabelText('Search projects')).not.toBeNull()
  fireEvent.click(view.getAllByRole('button', { name: /previous page/i })[0])
  await view.findByText('service-1')
  api.restore()
})

test('each project in the filter shows its service icon', async () => {
  const api = mockApi({
    'GET /projects': () =>
      jsonResponse({
        projects: [
          {
            id: 1,
            name: 'storefront',
            slug: 'storefront',
            service_template_image_url:
              'https://cdn.example.com/storefront.png',
          },
        ],
        total: 1,
        page: 1,
        per_page: 20,
      }),
    'GET /notification-providers': () => jsonResponse([]),
    'GET /notification-routes/7': () => jsonResponse(ROUTE),
  })
  const view = renderEditPage()
  const name = await view.findByText('storefront')
  const card = name.closest('label')
  expect(card).not.toBeNull()
  const icon = card?.querySelector('img')
  expect(icon?.getAttribute('src')).toBe(
    'https://cdn.example.com/storefront.png'
  )
  api.restore()
})
