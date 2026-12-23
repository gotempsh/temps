// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterEach, expect, test } from 'bun:test'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { cleanup, fireEvent, render, waitFor } from '@testing-library/react'
import type { ExperimentResponse } from '@/api/client/types.gen'
import { installBrowserWindow } from '@/test/dom'
import { jsonResponse, mockApi } from '@/test/fetch-mock'
import { StopExperimentDialog } from './StopExperimentDialog'
import { experiment } from './fixtures.test-data'

installBrowserWindow()
afterEach(cleanup)

function open(stopping: ExperimentResponse) {
  let sent: { reason?: string; serve_control?: boolean } | null = null
  const api = mockApi({
    'POST /projects/4/experiments/7/stop': async (request) => {
      sent = await request.json()
      return jsonResponse({ ...stopping, status: 'completed' })
    },
  })
  const client = new QueryClient({
    defaultOptions: { queries: { retry: false }, mutations: { retry: false } },
  })
  const view = render(
    <QueryClientProvider client={client}>
      <StopExperimentDialog
        open
        onOpenChange={() => {}}
        experiment={stopping}
      />
    </QueryClientProvider>
  )
  return { view, api, sent: () => sent }
}

test('retrying a stop that kept the rules keeps them, locked', async () => {
  const { view, api, sent } = open(
    experiment({
      status: 'stopping',
      stop_reason: 'Planned end',
      stop_serve_control: false,
    })
  )
  const toggle = view.getByRole('switch')
  expect(toggle.getAttribute('aria-checked')).toBe('false')
  expect(toggle.hasAttribute('disabled')).toBe(true)
  expect(view.getByRole('textbox').hasAttribute('readonly')).toBe(true)
  fireEvent.click(view.getByRole('button', { name: 'Retry stop' }))
  await waitFor(() =>
    expect(sent()).toEqual({ reason: 'Planned end', serve_control: false })
  )
  api.restore()
})

test('a first stop serves the control by default and can be changed', () => {
  const { view, api } = open(experiment())
  const toggle = view.getByRole('switch')
  expect(toggle.getAttribute('aria-checked')).toBe('true')
  expect(toggle.hasAttribute('disabled')).toBe(false)
  expect(view.getByRole('button', { name: 'Stop experiment' })).toBeTruthy()
  api.restore()
})
