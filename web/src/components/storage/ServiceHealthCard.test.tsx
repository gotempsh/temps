// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterEach, expect, spyOn, test } from 'bun:test'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import {
  act,
  cleanup,
  fireEvent,
  render,
  screen,
  waitFor,
} from '@testing-library/react'
import { MemoryRouter } from 'react-router'
import { toast } from 'sonner'
import { installBrowserWindow } from '@/test/dom'
import { jsonResponse, mockApi } from '@/test/fetch-mock'
import { ServiceHealthCard } from './ServiceHealthCard'

installBrowserWindow()
afterEach(() => {
  cleanup()
  spyOn(toast, 'error').mockRestore()
})

const HEALTH = {
  service_id: 3,
  status: 'operational',
  consecutive_failures: 0,
  last_checked_at: '2026-11-01T10:00:00Z',
  last_error: null,
  response_time_ms: 4,
  uptime_24h_percent: 100,
  recent_checks: [],
}

async function checkNow(answer: () => Response) {
  const failure = spyOn(toast, 'error').mockImplementation(() => 'id')
  mockApi({
    'GET /external-services/3/health-status': () => jsonResponse(HEALTH),
    'POST /external-services/3/health-check': answer,
  })
  const client = new QueryClient({
    defaultOptions: { queries: { retry: false }, mutations: { retry: false } },
  })
  render(
    <QueryClientProvider client={client}>
      <MemoryRouter>
        <ServiceHealthCard serviceId={3} />
      </MemoryRouter>
    </QueryClientProvider>
  )
  const button = await screen.findByRole('button', { name: 'Check now' })
  await act(async () => {
    fireEvent.click(button)
  })
  return failure
}

test('a refused check gives the reason, not a failing service', async () => {
  const detail = 'You need the external_services:write permission'
  const failure = await checkNow(() =>
    jsonResponse({ title: 'Forbidden', detail }, 403)
  )
  await waitFor(() =>
    expect(failure).toHaveBeenCalledWith(
      "You can't run a health check on this service",
      { description: detail }
    )
  )
  // The status that can be read stays on the page.
  expect(screen.getByText('100.00%')).toBeTruthy()
})

test('a check that could not run says so', async () => {
  const detail = 'Health monitor is not running on this node'
  const failure = await checkNow(() =>
    jsonResponse({ title: 'Health Monitor Unavailable', detail }, 503)
  )
  await waitFor(() =>
    expect(failure).toHaveBeenCalledWith('Health check failed', {
      description: detail,
    })
  )
})
