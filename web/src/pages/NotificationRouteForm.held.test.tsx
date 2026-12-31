// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

// When the route form holds a save until the user confirms it: their changes
// sit on a route that is no longer the one they were made on, and saving them
// would forward more than the saved route does. Only "Keep my changes"
// confirms; editing another field does not.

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

const submit = (view: ReturnType<typeof render>) =>
  fireEvent.submit(saveButton(view).closest('form') as HTMLFormElement)

// A server that refuses a save naming an older version of `saved()`.
const versionedPut =
  (
    saved: () => { updated_at: string },
    sent: Record<string, unknown>[]
  ): ((request: Request) => Promise<Response>) =>
  async (request) => {
    const body = (await request.json()) as Record<string, unknown>
    sent.push(body)
    if (body.expected_updated_at !== saved().updated_at)
      return jsonResponse(
        { title: 'Notification route changed', status: 409 },
        409
      )
    return jsonResponse({ ...saved(), ...body })
  }

test('renaming the route does not confirm a refused save that would forward every project', async () => {
  let saved = {
    ...ROUTE,
    project_filter: true,
    projects: [whole(1), whole(2)],
  }
  const sent: Record<string, unknown>[] = []
  const api = mockApi({
    'GET /projects': () =>
      jsonResponse({ projects: [project(1), project(2)], total: 2 }),
    'GET /projects/1/environments': () => jsonResponse([]),
    'GET /projects/2/environments': () => jsonResponse([]),
    'GET /notification-providers': () => jsonResponse(PROVIDERS),
    'GET /notification-routes/7': () => jsonResponse(saved),
    'PUT /notification-routes/7': versionedPut(() => saved, sent),
  })
  const view = renderRoute(newClient())
  const name = await view.findByDisplayValue('Shop alerts')
  await view.findByText('service-1')

  // Another operator keeps only project 1. This page is not read again, and
  // its user keeps only project 2.
  saved = { ...saved, projects: [whole(1)], updated_at: SAVED_AT }
  fireEvent.click(checkboxOf(view, 'service-1'))
  fireEvent.click(saveButton(view))

  // The save names the version the page opened on and is refused; the route
  // is read again, and the two removals together leave no project.
  await waitFor(() => expect(sent.length).toBe(1))
  expect(sent[0]).toEqual({
    projects: [whole(2)],
    expected_updated_at: OPENED_AT,
  })
  await waitFor(() =>
    expect(view.queryByText(/would forward every project/)).not.toBeNull()
  )
  expect(saveButton(view).disabled).toBe(true)

  // Typing in the name is not an answer to that.
  fireEvent.change(name, { target: { value: 'Shop alerts!' } })
  expect(view.queryByText(CHANGED)).not.toBeNull()
  expect(view.queryByText(/would forward every project/)).not.toBeNull()
  expect(saveButton(view).disabled).toBe(true)
  submit(view)
  expect(sent.length).toBe(1)

  // "Keep my changes" is: the route is then saved for every project.
  fireEvent.click(view.getByRole('button', { name: 'Keep my changes' }))
  await waitFor(() => expect(saveButton(view).disabled).toBe(false))
  fireEvent.click(saveButton(view))
  await waitFor(() => expect(sent.length).toBe(2))
  expect(sent[1]).toEqual({
    name: 'Shop alerts!',
    projects: [],
    expected_updated_at: SAVED_AT,
  })
  api.restore()
})

test('renaming the route does not confirm a refused save that would forward every notification type', async () => {
  let saved = { ...ROUTE, sources: ['uptime', 'platform'] }
  const sent: Record<string, unknown>[] = []
  const api = mockApi({
    'GET /projects': () => jsonResponse({ projects: [], total: 0 }),
    'GET /notification-providers': () => jsonResponse(PROVIDERS),
    'GET /notification-routes/7': () => jsonResponse(saved),
    'PUT /notification-routes/7': versionedPut(() => saved, sent),
  })
  const view = renderRoute(newClient())
  const name = await view.findByDisplayValue('Shop alerts')

  // Another operator keeps only Uptime; this user keeps only Platform.
  saved = { ...saved, sources: ['uptime'], updated_at: SAVED_AT }
  fireEvent.click(checkboxOf(view, 'Uptime'))
  fireEvent.click(saveButton(view))

  await waitFor(() => expect(sent.length).toBe(1))
  expect(sent[0]).toEqual({
    sources: ['platform'],
    expected_updated_at: OPENED_AT,
  })
  await waitFor(() =>
    expect(view.queryByText(/every notification type/)).not.toBeNull()
  )
  expect(saveButton(view).disabled).toBe(true)

  fireEvent.change(name, { target: { value: 'Shop alerts!' } })
  expect(view.queryByText(CHANGED)).not.toBeNull()
  expect(saveButton(view).disabled).toBe(true)
  submit(view)
  expect(sent.length).toBe(1)

  // Ticking a type again leaves a filter, so nothing is lifted any more;
  // the route is still shown as changed.
  fireEvent.click(checkboxOf(view, 'Cron monitors'))
  expect(view.queryByText(/every notification type/)).toBeNull()
  expect(view.queryByText(CHANGED)).not.toBeNull()
  expect(saveButton(view).disabled).toBe(false)
  fireEvent.click(saveButton(view))
  await waitFor(() => expect(sent.length).toBe(2))
  expect(sent[1]).toEqual({
    name: 'Shop alerts!',
    sources: ['cron_monitor'],
    expected_updated_at: SAVED_AT,
  })
  api.restore()
})

test('a kept project deleted meanwhile never turns a removal into every project', async () => {
  let saved = {
    ...ROUTE,
    project_filter: true,
    projects: [whole(1), whole(2)],
  }
  const sent: Record<string, unknown>[] = []
  const api = mockApi({
    'GET /projects': () =>
      jsonResponse({ projects: [project(1), project(2)], total: 2 }),
    'GET /projects/1/environments': () => jsonResponse([]),
    'GET /projects/2/environments': () => jsonResponse([]),
    'GET /notification-providers': () => jsonResponse(PROVIDERS),
    'GET /notification-routes/7': () => jsonResponse(saved),
    'PUT /notification-routes/7': versionedPut(() => saved, sent),
  })
  const client = newClient()
  const view = renderRoute(client)
  await view.findByDisplayValue('Shop alerts')
  await view.findByText('service-1')
  // Keep only project 2.
  fireEvent.click(checkboxOf(view, 'service-1'))

  // Project 2 is deleted. The route itself is not saved: same `updated_at`.
  saved = { ...saved, projects: [whole(1)] }
  await client.refetchQueries()
  await waitFor(() =>
    expect(view.queryByText(/would forward every project/)).not.toBeNull()
  )
  expect(view.queryByText(CHANGED)).toBeNull()
  expect(
    view.queryByText(
      'The projects of this route changed while you were editing'
    )
  ).not.toBeNull()
  expect(saveButton(view).disabled).toBe(true)
  submit(view)
  expect(sent.length).toBe(0)

  // Confirmed, it is the user's own choice of every project.
  fireEvent.click(view.getByRole('button', { name: 'Keep my changes' }))
  await waitFor(() => expect(saveButton(view).disabled).toBe(false))
  fireEvent.click(saveButton(view))
  await waitFor(() => expect(sent.length).toBe(1))
  expect(sent[0]).toEqual({ projects: [], expected_updated_at: OPENED_AT })
  api.restore()
})

test('adding an environment does not put back one another operator removed', async () => {
  const environment = (project_id: number, environment_id: number) => ({
    project_id,
    environment_id,
  })
  let saved = {
    ...ROUTE,
    project_filter: true,
    projects: [environment(1, 11), environment(1, 12)],
  }
  const sent: Record<string, unknown>[] = []
  const api = mockApi({
    'GET /projects': () => jsonResponse({ projects: [project(1)], total: 1 }),
    'GET /projects/1/environments': () =>
      jsonResponse([
        { id: 11, name: 'production' },
        { id: 12, name: 'staging' },
        { id: 13, name: 'preview' },
      ]),
    'GET /notification-providers': () => jsonResponse(PROVIDERS),
    'GET /notification-routes/7': () => jsonResponse(saved),
    'PUT /notification-routes/7': versionedPut(() => saved, sent),
  })
  const view = renderRoute(newClient())
  await view.findByDisplayValue('Shop alerts')
  await view.findByText('preview')

  // Another operator removes staging; this user adds preview.
  saved = { ...saved, projects: [environment(1, 11)], updated_at: SAVED_AT }
  fireEvent.click(checkboxOf(view, 'preview'))
  fireEvent.click(saveButton(view))
  await waitFor(() => expect(sent.length).toBe(1))
  await waitFor(() => expect(view.queryByText(CHANGED)).not.toBeNull())
  expect(checkboxOf(view, 'staging').getAttribute('aria-checked')).toBe('false')
  expect(checkboxOf(view, 'preview').getAttribute('aria-checked')).toBe('true')

  // Saved again: preview is added, staging stays removed.
  fireEvent.click(saveButton(view))
  await waitFor(() => expect(sent.length).toBe(2))
  expect(sent[1]).toEqual({
    projects: [environment(1, 11), environment(1, 13)],
    expected_updated_at: SAVED_AT,
  })
  api.restore()
})

test('a whole project chosen over environments another operator changed waits for confirmation', async () => {
  const environment = (project_id: number, environment_id: number) => ({
    project_id,
    environment_id,
  })
  let saved = {
    ...ROUTE,
    project_filter: true,
    projects: [environment(1, 11), environment(1, 12)],
  }
  const sent: Record<string, unknown>[] = []
  const api = mockApi({
    'GET /projects': () => jsonResponse({ projects: [project(1)], total: 1 }),
    'GET /projects/1/environments': () =>
      jsonResponse([
        { id: 11, name: 'production' },
        { id: 12, name: 'staging' },
      ]),
    'GET /notification-providers': () => jsonResponse(PROVIDERS),
    'GET /notification-routes/7': () => jsonResponse(saved),
    'PUT /notification-routes/7': versionedPut(() => saved, sent),
  })
  const client = newClient()
  const view = renderRoute(client)
  await view.findByDisplayValue('Shop alerts')
  await view.findByText('staging')

  // This user makes the project whole by unticking both environments;
  // another operator removes staging meanwhile.
  fireEvent.click(checkboxOf(view, 'production'))
  fireEvent.click(checkboxOf(view, 'staging'))
  await view.findByText('All environments')
  saved = { ...saved, projects: [environment(1, 11)], updated_at: SAVED_AT }
  await client.refetchQueries()

  await waitFor(() =>
    expect(
      view.queryByText(/differ on forwarding the whole project/)
    ).not.toBeNull()
  )
  expect(saveButton(view).disabled).toBe(true)
  submit(view)
  expect(sent.length).toBe(0)

  fireEvent.click(view.getByRole('button', { name: 'Keep my changes' }))
  await waitFor(() => expect(saveButton(view).disabled).toBe(false))
  fireEvent.click(saveButton(view))
  await waitFor(() => expect(sent.length).toBe(1))
  expect(sent[0]).toEqual({
    projects: [{ project_id: 1 }],
    expected_updated_at: SAVED_AT,
  })
  api.restore()
})
