// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterEach, expect, test } from 'bun:test'
import {
  act,
  cleanup,
  fireEvent,
  render,
  screen,
  waitFor,
} from '@testing-library/react'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { MemoryRouter, Route, Routes, useLocation } from 'react-router'
import type { AnalyticsGoal, ProjectResponse } from '@/api/client/types.gen'
import { client } from '@/api/client/client.gen'
import { installBrowserWindow } from '@/test/dom'
import { AnalyticsConversionsPage } from './AnalyticsConversionsPage'

installBrowserWindow()
const realFetch = globalThis.fetch
const realBaseUrl = client.getConfig().baseUrl
afterEach(() => {
  cleanup()
  globalThis.fetch = realFetch
  client.setConfig({ baseUrl: realBaseUrl })
})

const project = { id: 1, slug: 'sample-app' } as ProjectResponse
const base = '/projects/sample-app/analytics/conversions'

function goal(name: string): AnalyticsGoal {
  return {
    id: 5,
    project_id: 1,
    name,
    kind: 'event',
    event_name: 'signup',
    event_filter: [],
    page_path: null,
    revenue_property: null,
    revenue_currency: null,
    created_at: '2026-11-20T09:00:00Z',
    updated_at: '2026-11-20T10:00:00Z',
  } as unknown as AnalyticsGoal
}

/** Answers the goals API from `routes`, recording every write. */
function serve(routes: Record<string, unknown>) {
  const writes: { method: string; path: string; body: unknown }[] = []
  const reads: string[] = []
  client.setConfig({ baseUrl: 'http://console.example.test/api' })
  globalThis.fetch = (async (request: Request) => {
    const path = new URL(request.url).pathname.replace(/^\/api/, '')
    if (request.method === 'GET') reads.push(path)
    else
      writes.push({ method: request.method, path, body: await request.json() })
    const found = routes[`${request.method} ${path}`]
    return found === undefined
      ? new Response(
          JSON.stringify({ title: 'Not Found', status: 404, detail: path }),
          {
            status: 404,
            headers: { 'Content-Type': 'application/problem+json' },
          }
        )
      : new Response(JSON.stringify(found), {
          status: request.method === 'POST' ? 201 : 200,
          headers: { 'Content-Type': 'application/json' },
        })
  }) as unknown as typeof fetch
  return { writes, reads }
}

function Where() {
  return <output data-testid="where">{useLocation().pathname}</output>
}

function open(path: string) {
  const queryClient = new QueryClient({
    defaultOptions: { queries: { retry: false }, mutations: { retry: false } },
  })
  return render(
    <QueryClientProvider client={queryClient}>
      <MemoryRouter initialEntries={[path]}>
        <Routes>
          <Route
            path={`${base}/*`}
            element={
              <>
                <AnalyticsConversionsPage project={project} />
                <Where />
              </>
            }
          />
        </Routes>
      </MemoryRouter>
    </QueryClientProvider>
  )
}

test('adding a conversion is a page of its own', () => {
  serve({})
  open(`${base}/new`)
  expect(screen.getByRole('heading', { name: 'Add a conversion' })).toBeTruthy()
  expect(screen.getByLabelText('Name')).toHaveProperty('value', '')
  expect(screen.getByRole('button', { name: 'Add conversion' })).toBeTruthy()
  expect(screen.queryByRole('dialog')).toBeNull()
})

test('a new conversion is saved and the page returns to the conversions', async () => {
  const { writes } = serve({
    'POST /projects/1/analytics/goals': goal('Signup'),
  })
  open(`${base}/new`)
  fireEvent.change(screen.getByLabelText('Name'), {
    target: { value: 'Signup' },
  })
  fireEvent.change(screen.getByLabelText('Event name'), {
    target: { value: 'signup' },
  })
  await act(async () => {
    fireEvent.click(screen.getByRole('button', { name: 'Add conversion' }))
  })
  await waitFor(() =>
    expect(screen.getByTestId('where').textContent).toBe(base)
  )
  expect(writes).toHaveLength(1)
  expect(writes[0]).toMatchObject({
    method: 'POST',
    path: '/projects/1/analytics/goals',
    body: { name: 'Signup', kind: 'event', event_name: 'signup' },
  })
})

test('the edit route loads the conversion by its id', async () => {
  const { reads, writes } = serve({
    'GET /projects/1/analytics/goals/5': goal('Signup'),
    'PUT /projects/1/analytics/goals/5': goal('Sign-up'),
  })
  open(`${base}/5/edit`)
  await waitFor(() =>
    expect(screen.getByLabelText('Name')).toHaveProperty('value', 'Signup')
  )
  expect(reads).toContain('/projects/1/analytics/goals/5')
  expect(screen.getByRole('heading', { name: 'Edit Signup' })).toBeTruthy()
  fireEvent.change(screen.getByLabelText('Name'), {
    target: { value: 'Sign-up' },
  })
  await act(async () => {
    fireEvent.click(screen.getByRole('button', { name: 'Save' }))
  })
  await waitFor(() =>
    expect(screen.getByTestId('where').textContent).toBe(base)
  )
  expect(writes[0]).toMatchObject({
    method: 'PUT',
    path: '/projects/1/analytics/goals/5',
    body: { name: 'Sign-up' },
  })
})
