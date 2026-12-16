// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterEach, expect, test } from 'bun:test'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { cleanup, fireEvent, render, waitFor } from '@testing-library/react'
import { MemoryRouter, Route, Routes } from 'react-router'
import type { ProjectResponse } from '@/api/client/types.gen'
import { installBrowserWindow } from '@/test/dom'
import { jsonResponse, mockApi } from '@/test/fetch-mock'
import MetricAlertForm from './MetricAlertForm'

installBrowserWindow()
afterEach(() => {
  cleanup()
  window.sessionStorage.clear()
  window.localStorage.clear()
})

const project = { id: 4, slug: 'shop', name: 'Shop' } as ProjectResponse

function api(goals: { id: number; name: string }[]) {
  const sent: { create?: Record<string, unknown> } = {}
  const mock = mockApi({
    'GET /otel/metric-names/4': () => jsonResponse({ names: [] }),
    'GET /projects/4/analytics/goals': () =>
      jsonResponse({
        items: goals,
        page: 1,
        page_size: 100,
        total: goals.length,
      }),
    'POST /otel/alerts': async (request) => {
      sent.create = (await request.json()) as Record<string, unknown>
      return jsonResponse({ id: 11 }, 201)
    },
  })
  return { sent, mock }
}

function renderForm(url: string) {
  const client = new QueryClient({
    defaultOptions: { queries: { retry: false }, mutations: { retry: false } },
  })
  return render(
    <QueryClientProvider client={client}>
      <MemoryRouter initialEntries={[url]}>
        <Routes>
          <Route
            path="/projects/shop/metrics/alerts/new"
            element={<MetricAlertForm project={project} />}
          />
          <Route
            path="/projects/shop/metrics/alerts"
            element={<p>alert list</p>}
          />
        </Routes>
      </MemoryRouter>
    </QueryClientProvider>
  )
}

function submit(view: ReturnType<typeof renderForm>) {
  const form = view.container.querySelector('form')
  if (!form) throw new Error('no form')
  fireEvent.submit(form)
}

test('a goal link opens a conversions rule and sends the analytics source', async () => {
  const { sent, mock } = api([{ id: 4, name: 'Signup' }])
  const view = renderForm(
    '/projects/shop/metrics/alerts/new?signal=conversions&goal_id=4'
  )
  expect(await view.findByText('Goal')).toBeTruthy()
  expect(
    view.getByText(/website visitors or conversions cross a threshold/)
  ).toBeTruthy()
  expect(view.queryByText('Metric')).toBeNull()
  expect(view.queryByText('Scope')).toBeNull()
  expect(view.getByText('Threshold (conversions per window)')).toBeTruthy()
  fireEvent.change(view.getByLabelText('Name'), {
    target: { value: 'Signups dropped' },
  })
  submit(view)
  await waitFor(() => expect(sent.create).toBeDefined())
  expect(sent.create).toMatchObject({
    project_id: 4,
    name: 'Signups dropped',
    source: { kind: 'analytics', series: 'conversions', goal_id: 4 },
    aggregation: 'count',
    window_secs: 3600,
    label_filters: [],
    group_by: [],
    dynamic_alerts: false,
  })
  expect(sent.create?.metric_name).toBeUndefined()
  mock.restore()
})

test('a visitors rule refuses a window shorter than five minutes', async () => {
  const { sent, mock } = api([])
  const view = renderForm('/projects/shop/metrics/alerts/new?signal=visitors')
  fireEvent.change(await view.findByLabelText('Name'), {
    target: { value: 'Traffic fell' },
  })
  fireEvent.change(view.getByLabelText('Evaluation window (seconds)'), {
    target: { value: '60' },
  })
  submit(view)
  expect(
    await view.findByText(
      'An analytics alert counts between 300 and 86400 seconds'
    )
  ).toBeTruthy()
  expect(sent.create).toBeUndefined()
  mock.restore()
})

test('conversions without a goal ask for one and say where to add it', async () => {
  const { sent, mock } = api([])
  const view = renderForm(
    '/projects/shop/metrics/alerts/new?signal=conversions'
  )
  expect(await view.findByText('Analytics overview')).toBeTruthy()
  fireEvent.change(view.getByLabelText('Name'), {
    target: { value: 'No goal' },
  })
  submit(view)
  expect(await view.findByText('Pick a goal')).toBeTruthy()
  expect(sent.create).toBeUndefined()
  mock.restore()
})
