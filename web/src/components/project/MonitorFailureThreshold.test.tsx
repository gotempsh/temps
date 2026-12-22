// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterEach, expect, spyOn, test } from 'bun:test'
import {
  QueryClient,
  QueryClientProvider,
  useQuery,
} from '@tanstack/react-query'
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
import {
  MonitorAcceptedStatusesForm,
  TreatAsHealthy,
} from './MonitorAcceptedStatuses'
import { MonitorFailureThresholdForm } from './MonitorFailureThreshold'
import { MonitorPathForm } from './MonitorPathForm'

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

/** The monitor's own page: every form reads the same cached monitor. */
function DetailForms() {
  const { data: monitor } = useQuery({
    ...getMonitorOptions({ path: { monitor_id: 5 } }),
    // Read again only when a save asks for it, as between two polls.
    staleTime: Infinity,
  })
  if (!monitor) return null
  return (
    <>
      <MonitorPathForm monitor={monitor} />
      <MonitorAcceptedStatusesForm monitor={monitor} />
      <MonitorFailureThresholdForm monitor={monitor} />
      <TreatAsHealthy monitor={monitor} status="degraded" httpStatus={401} />
    </>
  )
}

/**
 * The page against a server that saves one field per request and answers with
 * the whole monitor as it was then. `hold` keeps back the answer to saves of
 * one field until `release` is called. `elsewhere` saves from another tab.
 * With `slowReads`, reading the monitor again is not answered before
 * `answerReads`, so that what a save itself shows can be seen.
 */
function showDetail(hold: keyof MonitorResponse, slowReads = false) {
  spyOn(toast, 'success').mockImplementation(() => 'id')
  let stored = {
    ...MONITOR,
    check_path: '/',
    accepted_statuses: ['200', '201'],
  } as MonitorResponse
  const saved: unknown[] = []
  let release: () => void = () => {}
  const held = new Promise<void>((resolve) => {
    release = resolve
  })
  let reads = 0
  let answerReads: () => void = () => {}
  const readsAnswered = new Promise<void>((resolve) => {
    answerReads = resolve
  })
  mockApi({
    'GET /monitors/5': async () => {
      reads += 1
      if (slowReads) await readsAnswered
      return jsonResponse(stored)
    },
    'PATCH /monitors/5': async (request) => {
      const body = (await request.json()) as Partial<MonitorResponse>
      saved.push(body)
      stored = { ...stored, ...body }
      const answer = stored
      if (hold in body) await held
      return jsonResponse(answer)
    },
  })
  const client = new QueryClient({
    defaultOptions: { queries: { retry: false } },
  })
  const key = getMonitorOptions({ path: { monitor_id: 5 } }).queryKey
  client.setQueryData(key, stored)
  render(
    <QueryClientProvider client={client}>
      <DetailForms />
    </QueryClientProvider>
  )
  return {
    saved,
    release: () => release(),
    shown: () => client.getQueryData<MonitorResponse>(key),
    reads: () => reads,
    reading: () => client.isFetching({ queryKey: key }) > 0,
    answerReads: () => answerReads(),
    elsewhere: (change: Partial<MonitorResponse>) => {
      stored = { ...stored, ...change }
    },
  }
}

function save(label: string, value: string, button: string) {
  fireEvent.change(screen.getByLabelText(label), { target: { value } })
  fireEvent.click(screen.getByRole('button', { name: button }))
}

test('a late threshold answer keeps the status codes saved meanwhile', async () => {
  const page = showDetail('failure_threshold', true)
  save('Failed checks before an outage', '3', 'Save threshold')
  await waitFor(() => expect(page.saved).toEqual([{ failure_threshold: 3 }]))
  save('Status codes', '200, 201, 204', 'Save status codes')
  await waitFor(() =>
    expect(page.shown()?.accepted_statuses).toEqual(['200', '201', '204'])
  )

  page.release()
  await waitFor(() =>
    expect(toast.success).toHaveBeenCalledWith('Failure threshold updated')
  )
  expect(page.shown()?.failure_threshold).toBe(3)
  expect(page.shown()?.accepted_statuses).toEqual(['200', '201', '204'])

  fireEvent.click(screen.getByRole('button', { name: 'Accept HTTP 401' }))
  await waitFor(() =>
    expect(page.saved[page.saved.length - 1]).toEqual({
      accepted_statuses: ['200', '201', '204', '401'],
    })
  )
  page.answerReads()
  await waitFor(() =>
    expect(page.shown()?.accepted_statuses).toEqual([
      '200',
      '201',
      '204',
      '401',
    ])
  )
  expect(page.shown()?.failure_threshold).toBe(3)
})

test('a threshold save shows the status codes another tab saved, so the next save keeps them', async () => {
  const page = showDetail('check_path')
  // Nothing is read while the page only shows what it has.
  expect(page.reads()).toBe(0)
  page.elsewhere({ accepted_statuses: ['200', '201', '204'] })
  save('Failed checks before an outage', '3', 'Save threshold')
  await waitFor(() =>
    expect(toast.success).toHaveBeenCalledWith('Failure threshold updated')
  )
  await waitFor(() =>
    expect(page.shown()?.accepted_statuses).toEqual(['200', '201', '204'])
  )
  expect(page.shown()?.failure_threshold).toBe(3)

  fireEvent.click(screen.getByRole('button', { name: 'Accept HTTP 401' }))
  await waitFor(() =>
    expect(page.saved[page.saved.length - 1]).toEqual({
      accepted_statuses: ['200', '201', '204', '401'],
    })
  )
})

test.each([
  {
    field: 'accepted_statuses' as const,
    label: 'Status codes',
    value: '200, 204',
    button: 'Save status codes',
    done: 'Healthy status codes updated',
    shown: ['200', '204'],
  },
  {
    field: 'check_path' as const,
    label: 'Monitor path',
    value: '/healthz',
    button: 'Save monitor path',
    done: 'Monitor path updated',
    shown: '/healthz',
  },
])('a late $field answer keeps the threshold saved meanwhile', async (late) => {
  const page = showDetail(late.field, true)
  save(late.label, late.value, late.button)
  await waitFor(() => expect(page.saved).toHaveLength(1))
  save('Failed checks before an outage', '3', 'Save threshold')
  await waitFor(() => expect(page.shown()?.failure_threshold).toBe(3))

  page.release()
  await waitFor(() => expect(toast.success).toHaveBeenCalledWith(late.done))
  expect(page.shown()).toMatchObject({ [late.field]: late.shown })
  expect(page.shown()?.failure_threshold).toBe(3)
  expect(thresholdInput().value).toBe('3')

  expect(page.reading()).toBe(true)
  page.answerReads()
  await waitFor(() => expect(page.reading()).toBe(false))
  expect(page.shown()).toMatchObject({ [late.field]: late.shown })
  expect(page.shown()?.failure_threshold).toBe(3)
})
