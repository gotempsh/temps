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
import type { ProjectResponse, SurveyResponse } from '@/api/client'
import { client } from '@/api/client/client.gen'
import { installBrowserWindow } from '@/test/dom'
import { ProjectSurveys } from './ProjectSurveys'

installBrowserWindow()
const realFetch = globalThis.fetch
const realBaseUrl = client.getConfig().baseUrl
afterEach(() => {
  cleanup()
  globalThis.fetch = realFetch
  client.setConfig({ baseUrl: realBaseUrl })
})

const project = { id: 1, slug: 'sample-app' } as ProjectResponse
const base = '/projects/sample-app/analytics/surveys'

function survey(id: number, name: string): SurveyResponse {
  return {
    id,
    project_id: 1,
    name,
    description: null,
    status: 'draft',
    questions: [{ id: 'q_score', kind: 'nps', prompt: 'How likely?' }],
    targeting: { sample_rate: 1, once_per_visitor: true },
    created_at: '2026-11-20T09:00:00Z',
    updated_at: '2026-11-20T10:00:00Z',
  } as SurveyResponse
}

/** Answers the survey API from `routes`, recording every request. */
function serve(routes: Record<string, unknown>) {
  const requests: { method: string; path: string; body: unknown }[] = []
  client.setConfig({ baseUrl: 'http://console.example.test/api' })
  globalThis.fetch = (async (request: Request) => {
    const path = new URL(request.url).pathname.replace(/^\/api/, '')
    const body = request.method === 'GET' ? null : await request.json()
    requests.push({ method: request.method, path, body })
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
  return requests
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
                <ProjectSurveys project={project} />
                <Where />
              </>
            }
          />
        </Routes>
      </MemoryRouter>
    </QueryClientProvider>
  )
}

test('the new survey route is a page of its own with a blank draft', () => {
  serve({})
  open(`${base}/new`)
  expect(screen.getByRole('heading', { name: 'New survey' })).toBeTruthy()
  expect(screen.getByLabelText('Name')).toHaveProperty('value', '')
  expect(screen.getByRole('button', { name: 'Create draft' })).toBeTruthy()
  expect(screen.getByRole('button', { name: 'Cancel' })).toBeTruthy()
  expect(screen.queryByRole('dialog')).toBeNull()
})

test('creating a draft lands on the new survey', async () => {
  const requests = serve({
    'POST /projects/1/surveys': survey(9, 'Checkout feedback'),
    'GET /projects/1/surveys/9': survey(9, 'Checkout feedback'),
  })
  open(`${base}/new`)
  fireEvent.change(screen.getByLabelText('Name'), {
    target: { value: 'Checkout feedback' },
  })
  fireEvent.change(screen.getByLabelText('Question 1'), {
    target: { value: 'How did checkout go?' },
  })
  await act(async () => {
    fireEvent.click(screen.getByRole('button', { name: 'Create draft' }))
  })
  await waitFor(() =>
    expect(screen.getByTestId('where').textContent).toBe(`${base}/9`)
  )
  const created = requests.find((r) => r.method === 'POST')
  expect(created?.path).toBe('/projects/1/surveys')
  expect(created?.body).toMatchObject({
    name: 'Checkout feedback',
    status: 'draft',
  })
})

test('the edit route loads the survey by its id, and saving returns to it', async () => {
  const requests = serve({
    'GET /projects/1/surveys/3': survey(3, 'Ours'),
    'PATCH /projects/1/surveys/3': survey(3, 'Ours, renamed'),
  })
  open(`${base}/3/edit`)
  await waitFor(() =>
    expect(screen.getByLabelText('Name')).toHaveProperty('value', 'Ours')
  )
  expect(screen.getByRole('heading', { name: 'Edit Ours' })).toBeTruthy()
  expect(requests[0]).toMatchObject({
    method: 'GET',
    path: '/projects/1/surveys/3',
  })
  fireEvent.change(screen.getByLabelText('Name'), {
    target: { value: 'Ours, renamed' },
  })
  await act(async () => {
    fireEvent.click(screen.getByRole('button', { name: 'Save' }))
  })
  await waitFor(() =>
    expect(screen.getByTestId('where').textContent).toBe(`${base}/3`)
  )
  expect(requests.find((r) => r.method === 'PATCH')?.body).toMatchObject({
    name: 'Ours, renamed',
    expected_updated_at: '2026-11-20T10:00:00Z',
  })
})

test('an edit link to a survey that does not exist says so', async () => {
  serve({})
  open(`${base}/404/edit`)
  await waitFor(() => expect(screen.getByText(/404/)).toBeTruthy())
  expect(screen.queryByRole('button', { name: 'Save' })).toBeNull()
})
