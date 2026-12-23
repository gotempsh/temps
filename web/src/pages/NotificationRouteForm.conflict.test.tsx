// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

// What the route form does when someone else saves the route while it is
// open: a save never puts back what they removed, and never forwards every
// project or every notification type unless this user chose that.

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

const OPENED_AT = '2026-01-01T00:00:00Z'
const SAVED_AT = '2026-01-01T00:05:00Z'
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
const project = (id: number) => ({
  id,
  name: `service-${id}`,
  slug: `service-${id}`,
})
const whole = (project_id: number) => ({ project_id, environment_id: null })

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

const newClient = () =>
  new QueryClient({
    defaultOptions: { queries: { retry: false }, mutations: { retry: false } },
  })

// The checkbox inside the card that names `label`.
const checkboxOf = (view: ReturnType<typeof render>, label: string) => {
  const box = view
    .getByText(label)
    .closest('label')
    ?.querySelector('[role="checkbox"]')
  if (!box) throw new Error(`no checkbox for ${label}`)
  return box
}

const saveButton = (view: ReturnType<typeof render>) =>
  view.getByRole('button', { name: 'Save' }) as HTMLButtonElement

test('adding one notification type does not put back a type another operator removed', async () => {
  let saved = { ...ROUTE, sources: ['uptime', 'platform'] }
  let sent: Record<string, unknown> | undefined
  const api = mockApi({
    'GET /projects': () => jsonResponse({ projects: [], total: 0 }),
    'GET /notification-providers': () => jsonResponse(PROVIDERS),
    'GET /notification-routes/7': () => jsonResponse(saved),
    'PUT /notification-routes/7': async (request) => {
      sent = (await request.json()) as Record<string, unknown>
      return jsonResponse({ ...saved, ...sent })
    },
  })
  const client = newClient()
  const view = renderRoute(client)
  await view.findByDisplayValue('Shop alerts')
  fireEvent.click(checkboxOf(view, 'Cron monitors'))

  // Another operator removes Platform; the page reads the route again.
  saved = { ...saved, sources: ['uptime'], updated_at: SAVED_AT }
  await client.refetchQueries()
  await waitFor(() =>
    expect(
      view.queryByText('This route was changed while you were editing')
    ).not.toBeNull()
  )
  expect(checkboxOf(view, 'Platform').getAttribute('aria-checked')).toBe(
    'false'
  )

  fireEvent.click(saveButton(view))
  await waitFor(() => expect(sent).toBeDefined())
  expect(sent).toEqual({
    sources: ['uptime', 'cron_monitor'],
    expected_updated_at: SAVED_AT,
  })
  api.restore()
})

test('a type ticked and unticked again is not sent with a rename', async () => {
  const saved = { ...ROUTE, sources: ['uptime', 'platform'] }
  let sent: Record<string, unknown> | undefined
  const api = mockApi({
    'GET /projects': () => jsonResponse({ projects: [], total: 0 }),
    'GET /notification-providers': () => jsonResponse(PROVIDERS),
    'GET /notification-routes/7': () => jsonResponse(saved),
    'PUT /notification-routes/7': async (request) => {
      sent = (await request.json()) as Record<string, unknown>
      return jsonResponse({ ...saved, ...sent })
    },
  })
  const view = renderRoute(newClient())
  const name = await view.findByDisplayValue('Shop alerts')
  fireEvent.click(checkboxOf(view, 'Cron monitors'))
  fireEvent.click(checkboxOf(view, 'Cron monitors'))
  fireEvent.change(name, { target: { value: 'Shop on call' } })

  fireEvent.click(saveButton(view))
  await waitFor(() => expect(sent).toBeDefined())
  expect(sent).toEqual({ name: 'Shop on call', expected_updated_at: OPENED_AT })
  api.restore()
})

test('a save refused because the route changed shows the route again with the changes on top', async () => {
  let saved = {
    ...ROUTE,
    project_filter: true,
    projects: [whole(1), whole(2)],
  }
  const sent: Record<string, unknown>[] = []
  const api = mockApi({
    'GET /projects': () =>
      jsonResponse({
        projects: [project(1), project(2), project(3)],
        total: 3,
      }),
    'GET /projects/1/environments': () => jsonResponse([]),
    'GET /projects/2/environments': () => jsonResponse([]),
    'GET /projects/3/environments': () => jsonResponse([]),
    'GET /notification-providers': () => jsonResponse(PROVIDERS),
    'GET /notification-routes/7': () => jsonResponse(saved),
    'PUT /notification-routes/7': async (request) => {
      const body = (await request.json()) as Record<string, unknown>
      sent.push(body)
      if (body.expected_updated_at !== saved.updated_at)
        return jsonResponse(
          { title: 'Notification route changed', status: 409 },
          409
        )
      return jsonResponse({ ...saved, ...body })
    },
  })
  const view = renderRoute(newClient())
  await view.findByDisplayValue('Shop alerts')
  await view.findByText('service-3')

  // Another operator removes project 2. This page is not read again.
  saved = { ...saved, projects: [whole(1)], updated_at: SAVED_AT }
  fireEvent.click(checkboxOf(view, 'service-3'))
  fireEvent.click(saveButton(view))

  // Built from the page as opened, the save names that version and is refused.
  await waitFor(() => expect(sent.length).toBe(1))
  expect(sent[0].expected_updated_at).toBe(OPENED_AT)
  await waitFor(() =>
    expect(
      view.queryByText('This route was changed while you were editing')
    ).not.toBeNull()
  )
  expect(checkboxOf(view, 'service-2').getAttribute('aria-checked')).toBe(
    'false'
  )

  // Saved again, it is their change on top of the other operator's.
  fireEvent.click(saveButton(view))
  await waitFor(() => expect(sent.length).toBe(2))
  expect(sent[1]).toEqual({
    projects: [whole(1), { project_id: 3 }],
    expected_updated_at: SAVED_AT,
  })
  api.restore()
})

test('removing a project never becomes "every project" because someone else removed the others', async () => {
  let saved = {
    ...ROUTE,
    project_filter: true,
    projects: [whole(1), whole(2)],
  }
  const api = mockApi({
    'GET /projects': () =>
      jsonResponse({ projects: [project(1), project(2)], total: 2 }),
    'GET /projects/1/environments': () => jsonResponse([]),
    'GET /projects/2/environments': () => jsonResponse([]),
    'GET /notification-providers': () => jsonResponse(PROVIDERS),
    'GET /notification-routes/7': () => jsonResponse(saved),
    'PUT /notification-routes/7': () => jsonResponse(saved),
  })
  const client = newClient()
  const view = renderRoute(client)
  await view.findByDisplayValue('Shop alerts')
  await view.findByText('service-1')
  // Keep only project 2.
  fireEvent.click(checkboxOf(view, 'service-1'))

  // Another operator keeps only project 1; the page reads the route again.
  saved = { ...saved, projects: [whole(1)], updated_at: SAVED_AT }
  await client.refetchQueries()
  await waitFor(() =>
    expect(view.queryByText(/would forward every project/)).not.toBeNull()
  )
  expect(saveButton(view).disabled).toBe(true)
  fireEvent.submit(saveButton(view).closest('form') as HTMLFormElement)
  expect(api.called('PUT', '/notification-routes/7')).toBe(false)

  // Discarding their change shows the saved route, which can be saved.
  fireEvent.click(view.getByRole('button', { name: 'Discard changes' }))
  await waitFor(() => expect(saveButton(view).disabled).toBe(false))
  expect(checkboxOf(view, 'service-1').getAttribute('aria-checked')).toBe(
    'true'
  )
  api.restore()
})

test('more rows than a route may name hold Save, next to the projects', async () => {
  const rows = Array.from({ length: 101 }, (_, index) => whole(index + 1))
  const api = mockApi({
    'GET /projects': () => jsonResponse({ projects: [], total: 0 }),
    'GET /notification-providers': () => jsonResponse(PROVIDERS),
    'GET /notification-routes/7': () =>
      jsonResponse({ ...ROUTE, project_filter: true, projects: rows }),
  })
  const view = renderRoute(newClient())
  await view.findByDisplayValue('Shop alerts')
  expect(
    view.queryByText(
      'A route names at most 100 projects and single environments; 101 are selected. Remove 1 to save.'
    )
  ).not.toBeNull()
  expect(saveButton(view).disabled).toBe(true)
  api.restore()
})

test('a route for every project says why a member limited to some cannot save it', async () => {
  const api = mockApi({
    'GET /projects': () => jsonResponse({ projects: [], total: 0 }),
    'GET /notification-providers': () => jsonResponse(PROVIDERS),
    'GET /notification-routes/7': () =>
      jsonResponse({ ...ROUTE, has_hidden_projects: true }),
  })
  const view = renderRoute(newClient())
  await view.findByDisplayValue('Shop alerts')
  expect(view.queryByText('You cannot save this route')).not.toBeNull()
  expect(
    view.queryByText(
      'It forwards every project, and your access is limited to some of them.'
    )
  ).not.toBeNull()
  expect(saveButton(view).disabled).toBe(true)
  api.restore()
})
