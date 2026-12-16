// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterEach, expect, test } from 'bun:test'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { cleanup, fireEvent, render, waitFor } from '@testing-library/react'
import { MemoryRouter } from 'react-router'
import type { ProjectResponse } from '@/api/client/types.gen'
import { installBrowserWindow } from '@/test/dom'
import { jsonResponse, mockApi } from '@/test/fetch-mock'
import { ExperimentSafetySettings } from './ExperimentSafetySettings'
import { safetySchema, safetyValues } from './safety-settings-data'

installBrowserWindow()
afterEach(cleanup)

const project = { id: 4, slug: 'shop' } as ProjectResponse
const SETTINGS = {
  project_id: 4,
  auto_stop: true,
  is_default: true,
  max_error_rate_increase: 0.02,
  max_p95_latency_increase: 0.25,
  min_exposed_per_variant: 200,
}

test('the settings show in points and percent, and 100 is the floor', () => {
  expect(safetyValues(SETTINGS)).toEqual({
    autoStop: true,
    errorPoints: 2,
    latencyPercent: 25,
    minVisitors: 200,
  })
  const at = (minVisitors: number) =>
    safetySchema.safeParse({ ...safetyValues(SETTINGS), minVisitors }).success
  expect(at(99)).toBe(false)
  expect(at(100)).toBe(true)
})

test('saving sends fractions and keeps the saved values', async () => {
  let sent: unknown = null
  const api = mockApi({
    'GET /projects/4/experiment-safety-settings': () => jsonResponse(SETTINGS),
    'PUT /projects/4/experiment-safety-settings': async (request) => {
      sent = await request.json()
      return jsonResponse({
        ...SETTINGS,
        is_default: false,
        min_exposed_per_variant: 300,
      })
    },
  })
  const client = new QueryClient({
    defaultOptions: { queries: { retry: false }, mutations: { retry: false } },
  })
  const view = render(
    <QueryClientProvider client={client}>
      <MemoryRouter>
        <ExperimentSafetySettings project={project} />
      </MemoryRouter>
    </QueryClientProvider>
  )
  const min = await view.findByLabelText('Minimum visitors per variant')
  expect(view.getByText('Using defaults.')).toBeTruthy()
  fireEvent.change(min, { target: { value: '300' } })
  const save = view.getByRole('button', { name: 'Save settings' })
  expect(save.getAttribute('aria-disabled')).toBe('false')
  fireEvent.submit(save.closest('form') as HTMLFormElement)
  await waitFor(() => expect(sent).not.toBeNull())
  expect(sent).toEqual({
    auto_stop: true,
    max_error_rate_increase: 0.02,
    max_p95_latency_increase: 0.25,
    min_exposed_per_variant: 300,
  })
  expect(view.getByText('Stopped experiments')).toBeTruthy()
  api.restore()
})
