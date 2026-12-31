// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

// A refused save of the route form is announced like any other failed action:
// the form reads the route again, but that must not replace the message.

import { afterEach, expect, spyOn, test } from 'bun:test'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { cleanup, fireEvent, render, waitFor } from '@testing-library/react'
import { MemoryRouter, Route, Routes } from 'react-router'
import { toast } from 'sonner'
import { BreadcrumbProvider } from '@/contexts/BreadcrumbContext'
import { createAppQueryClient } from '@/test/app-query-client'
import { installBrowserWindow } from '@/test/dom'
import { jsonResponse, mockApi } from '@/test/fetch-mock'
import { NotificationRouteForm } from './NotificationRouteForm'

installBrowserWindow()
afterEach(() => {
  cleanup()
  spyOn(toast, 'error').mockRestore()
})

const OPENED_AT = '2026-01-01T00:00:00Z'
const ROUTE = {
  id: 7,
  name: 'Shop alerts',
  enabled: true,
  min_severity: 'debug',
  max_severity: 'emergency',
  provider_ids: [1],
  project_filter: false,
  projects: [] as { project_id: number; environment_id: number | null }[],
  sources: [] as string[],
  has_hidden_projects: false,
  created_at: OPENED_AT,
  updated_at: OPENED_AT,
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
const CHANGED = 'This route was changed while you were editing'

function renderRoute(client: QueryClient) {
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

const saveButton = (view: ReturnType<typeof render>) =>
  view.getByRole('button', { name: 'Save' }) as HTMLButtonElement

test('a save refused for another reason says why, and the route is unchanged', async () => {
  const error = spyOn(toast, 'error').mockImplementation(() => 'id')
  let reads = 0
  const api = mockApi({
    'GET /projects': () => jsonResponse({ projects: [], total: 0 }),
    'GET /notification-providers': () => jsonResponse(PROVIDERS),
    'GET /notification-routes/7': () => {
      reads += 1
      return jsonResponse(ROUTE)
    },
    'PUT /notification-routes/7': () =>
      jsonResponse(
        {
          title: 'Notification route name already exists',
          detail: "A notification route named 'Default' already exists",
          status: 409,
        },
        409
      ),
  })
  const view = renderRoute(createAppQueryClient())
  const name = await view.findByDisplayValue('Shop alerts')
  fireEvent.change(name, { target: { value: 'Default' } })
  fireEvent.click(saveButton(view))

  await waitFor(() => expect(error).toHaveBeenCalledTimes(1))
  expect(error.mock.calls[0]).toEqual([
    'Failed to update notification route',
    { description: "A notification route named 'Default' already exists" },
  ])
  // The route is read again all the same, and is as it was: no conflict.
  await waitFor(() => expect(reads).toBe(2))
  expect(view.queryByText(CHANGED)).toBeNull()
  expect((name as HTMLInputElement).value).toBe('Default')
  api.restore()
})
