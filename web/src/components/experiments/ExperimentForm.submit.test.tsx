// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterEach, expect, test } from 'bun:test'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { cleanup, fireEvent, render, waitFor } from '@testing-library/react'
import { MemoryRouter, Route, Routes, useLocation } from 'react-router'
import type { ProjectResponse } from '@/api/client/types.gen'
import { installBrowserWindow } from '@/test/dom'
import { jsonResponse, mockApi } from '@/test/fetch-mock'
import { ExperimentForm } from './ExperimentForm'
import { experiment, flag } from './fixtures.test-data'

installBrowserWindow()
afterEach(cleanup)

const project = { id: 4, slug: 'shop' } as ProjectResponse

function Landed() {
  const location = useLocation()
  const state = location.state as { startError?: string } | null
  return (
    <p>
      landed {location.pathname} {state?.startError ?? 'started'}
    </p>
  )
}

function api(start: () => Response) {
  const sent: { create?: unknown; started: boolean } = { started: false }
  const mock = mockApi({
    'GET /projects/4/flags': () =>
      jsonResponse({
        flags: [flag()],
        page: 1,
        page_size: 100,
        total: 1,
        total_pages: 1,
      }),
    'GET /projects/4/analytics/goals': () =>
      jsonResponse({
        items: [{ id: 3, name: 'Signup' }],
        page: 1,
        page_size: 100,
        total: 1,
      }),
    'GET /projects/4/funnels': () =>
      jsonResponse({ items: [], page: 1, page_size: 100, total: 0 }),
    'POST /projects/4/experiments': async (request) => {
      sent.create = await request.json()
      return jsonResponse(experiment({ id: 9, status: 'draft' }), 201)
    },
    'POST /projects/4/experiments/9/start': () => {
      sent.started = true
      return start()
    },
  })
  return { sent, mock }
}

function renderForm() {
  const client = new QueryClient({
    defaultOptions: { queries: { retry: false }, mutations: { retry: false } },
  })
  return render(
    <QueryClientProvider client={client}>
      <MemoryRouter
        initialEntries={[
          '/projects/shop/analytics/experiments/new?flag=checkout-button',
        ]}
      >
        <Routes>
          <Route
            path="/projects/shop/analytics/experiments/new"
            element={<ExperimentForm project={project} />}
          />
          <Route
            path="/projects/shop/analytics/experiments/:id"
            element={<Landed />}
          />
        </Routes>
      </MemoryRouter>
    </QueryClientProvider>
  )
}

async function fillAndStart(view: ReturnType<typeof renderForm>) {
  fireEvent.change(await view.findByLabelText('Name'), {
    target: { value: 'Checkout copy' },
  })
  const goal = await view.findByRole('combobox', { name: /Goal/ })
  fireEvent.click(goal)
  fireEvent.click(await view.findByRole('option', { name: /Signup/ }))
  fireEvent.submit(
    view
      .getByRole('button', { name: 'Start experiment' })
      .closest('form') as HTMLFormElement
  )
}

test('starting creates the experiment, starts it, and opens it', async () => {
  const { sent, mock } = api(() => jsonResponse(experiment({ id: 9 })))
  const view = renderForm()
  await fillAndStart(view)
  await view.findByText(
    /landed \/projects\/shop\/analytics\/experiments\/9 started/
  )
  expect(sent.started).toBe(true)
  expect(sent.create).toMatchObject({
    name: 'Checkout copy',
    flag_key: 'checkout-button',
    control_variant: 'control',
    variants: ['control', 'new-layout'],
    primary_goal_id: 3,
    exposure_sample_rate: 1,
    planned_days: 14,
  })
  mock.restore()
})

test('a start that fails lands on the draft with the reason', async () => {
  const { sent, mock } = api(() =>
    jsonResponse(
      {
        title: 'Conflict',
        status: 409,
        detail: 'checkout-button already has a running experiment',
      },
      409
    )
  )
  const view = renderForm()
  await fillAndStart(view)
  await waitFor(() => expect(sent.started).toBe(true))
  await view.findByText(/already has a running experiment/)
  expect(
    view.getByText(/landed \/projects\/shop\/analytics\/experiments\/9/)
  ).toBeTruthy()
  mock.restore()
})
