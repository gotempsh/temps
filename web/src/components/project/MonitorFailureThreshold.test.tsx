// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterEach, expect, spyOn, test } from 'bun:test'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import {
  cleanup,
  fireEvent,
  render,
  screen,
  waitFor,
} from '@testing-library/react'
import { toast } from 'sonner'
import type { MonitorResponse } from '@/api/client'
import { getMonitorOptions } from '@/api/client/@tanstack/react-query.gen'
import { installBrowserWindow } from '@/test/dom'
import { jsonResponse, mockApi } from '@/test/fetch-mock'
import { MonitorFailureThresholdForm } from './MonitorFailureThreshold'

installBrowserWindow()
afterEach(() => {
  cleanup()
  spyOn(toast, 'success').mockRestore()
})

const MONITOR = {
  id: 5,
  project_id: 17,
  name: 'Production',
  monitor_type: 'web',
  monitor_url: 'https://app.example.test/',
  check_interval_seconds: 60,
  failure_threshold: 1,
  created_at: '2026-01-01T00:00:00Z',
  is_active: true,
  is_managed: true,
} as unknown as MonitorResponse

function showForm(
  monitor: MonitorResponse,
  client = new QueryClient({ defaultOptions: { queries: { retry: false } } })
) {
  const saved: { path: string; body: unknown }[] = []
  const answer = async (request: Request) => {
    const body = (await request.json()) as { failure_threshold: number }
    saved.push({ path: new URL(request.url).pathname, body })
    return jsonResponse({
      ...monitor,
      failure_threshold: body.failure_threshold,
    })
  }
  mockApi({
    'PATCH /monitors/5': answer,
    'PATCH /projects/17/monitors/5/target': answer,
  })
  render(
    <QueryClientProvider client={client}>
      <MonitorFailureThresholdForm monitor={monitor} />
    </QueryClientProvider>
  )
  return saved
}

function thresholdInput() {
  return screen.getByLabelText(
    'Failed checks before an outage'
  ) as HTMLInputElement
}

test('shows the default and saves a new threshold for an environment monitor', async () => {
  const success = spyOn(toast, 'success').mockImplementation(() => 'id')
  const saved = showForm(MONITOR)
  expect(thresholdInput().value).toBe('1')
  const save = screen.getByRole('button', { name: 'Save threshold' })
  expect((save as HTMLButtonElement).disabled).toBe(true)

  fireEvent.change(thresholdInput(), { target: { value: '3' } })
  fireEvent.click(save)

  await waitFor(() =>
    expect(saved).toEqual([
      { path: '/api/monitors/5', body: { failure_threshold: 3 } },
    ])
  )
  await waitFor(() =>
    expect(success).toHaveBeenCalledWith('Failure threshold updated')
  )
  expect(thresholdInput().value).toBe('3')
})

test('a monitor of a target outside Temps saves through its own endpoint', async () => {
  const saved = showForm({
    ...MONITOR,
    failure_threshold: 4,
    check: { target: 'https://api.example.test/' },
  } as unknown as MonitorResponse)
  expect(thresholdInput().value).toBe('4')

  fireEvent.change(thresholdInput(), { target: { value: '1' } })
  fireEvent.click(screen.getByRole('button', { name: 'Save threshold' }))

  await waitFor(() =>
    expect(saved).toEqual([
      {
        path: '/api/projects/17/monitors/5/target',
        body: { failure_threshold: 1 },
      },
    ])
  )
})

test('a threshold outside 1 to 10 is refused before anything is sent', async () => {
  const saved = showForm(MONITOR)
  for (const value of ['0', '11', '2.5']) {
    fireEvent.change(thresholdInput(), { target: { value } })
    fireEvent.click(screen.getByRole('button', { name: 'Save threshold' }))
    await screen.findByText('Enter a whole number from 1 to 10.')
  }
  expect(saved).toEqual([])
})

test('a monitor from a server without the setting reads as the default', () => {
  const { failure_threshold: _unused, ...older } = MONITOR as unknown as Record<
    string,
    unknown
  >
  showForm(older as unknown as MonitorResponse)
  expect(thresholdInput().value).toBe('1')
})

test('a server that ignores the threshold is not reported as saved', async () => {
  const success = spyOn(toast, 'success').mockImplementation(() => 'id')
  const { failure_threshold: _unused, ...older } = MONITOR as unknown as Record<
    string,
    unknown
  >
  mockApi({ 'PATCH /monitors/5': () => jsonResponse(older) })
  render(
    <QueryClientProvider client={new QueryClient()}>
      <MonitorFailureThresholdForm monitor={MONITOR} />
    </QueryClientProvider>
  )

  fireEvent.change(thresholdInput(), { target: { value: '3' } })
  fireEvent.click(screen.getByRole('button', { name: 'Save threshold' }))

  await screen.findByText(
    'This Temps server does not support failure thresholds, so nothing was saved. Upgrade the server to use this setting.'
  )
  expect(success).not.toHaveBeenCalled()
  expect(thresholdInput().value).toBe('3')
})

test('a poll that started before the save does not bring the old value back', async () => {
  spyOn(toast, 'success').mockImplementation(() => 'id')
  const client = new QueryClient({
    defaultOptions: { queries: { retry: false } },
  })
  showForm(MONITOR, client)
  // After `showForm`: the key carries the mocked client's base URL.
  const key = getMonitorOptions({ path: { monitor_id: 5 } }).queryKey
  let answerPoll: (monitor: MonitorResponse) => void = () => {}
  const poll = client
    .fetchQuery({
      queryKey: key,
      queryFn: () =>
        new Promise<MonitorResponse>((resolve) => {
          answerPoll = resolve
        }),
    })
    .catch(() => undefined)

  fireEvent.change(thresholdInput(), { target: { value: '3' } })
  fireEvent.click(screen.getByRole('button', { name: 'Save threshold' }))
  await waitFor(() =>
    expect(client.getQueryData<MonitorResponse>(key)?.failure_threshold).toBe(3)
  )

  answerPoll(MONITOR)
  await poll
  expect(client.getQueryData<MonitorResponse>(key)?.failure_threshold).toBe(3)
})
