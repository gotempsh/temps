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
import { MemoryRouter, Route, Routes } from 'react-router'
import { toast } from 'sonner'
import type { ProjectResponse } from '@/api/client'
import { installBrowserWindow } from '@/test/dom'
import { jsonResponse, mockApi } from '@/test/fetch-mock'
import { MONITOR_REFRESH_MS, MonitorDetail } from './MonitorDetail'

installBrowserWindow()
afterEach(() => {
  cleanup()
  spyOn(toast, 'error').mockRestore()
})

test('a failed Refresh keeps the loaded monitor on screen', async () => {
  const failure = spyOn(toast, 'error').mockImplementation(() => 'id')
  let failing = false
  const broken = () =>
    jsonResponse({ title: 'Internal Server Error', status: 500 }, 500)
  mockApi({
    'GET /monitors/5': () =>
      failing
        ? broken()
        : jsonResponse({
            id: 5,
            name: 'Homepage check',
            monitor_type: 'web',
            monitor_url: 'https://app.example.test/',
            check_interval_seconds: 60,
            created_at: '2026-01-01T00:00:00Z',
            is_active: true,
            is_managed: false,
          }),
    'GET /monitors/5/current-status': () =>
      failing
        ? broken()
        : jsonResponse({
            current_status: 'operational',
            uptime_percentage: 99,
          }),
    'GET /monitors/5/bucketed': () =>
      failing ? broken() : jsonResponse({ buckets: [] }),
  })
  render(
    <QueryClientProvider
      client={
        new QueryClient({ defaultOptions: { queries: { retry: false } } })
      }
    >
      <MemoryRouter initialEntries={['/monitors/5']}>
        <Routes>
          <Route
            path="/monitors/:monitorId"
            element={
              <MonitorDetail
                project={{ id: 17, slug: 'demo' } as ProjectResponse}
              />
            }
          />
        </Routes>
      </MemoryRouter>
    </QueryClientProvider>
  )
  await screen.findByRole('heading', { name: 'Homepage check' })
  await new Promise((resolve) => setTimeout(resolve, 5))

  failing = true
  fireEvent.click(screen.getByRole('button', { name: 'Refresh' }))

  await waitFor(() => expect(failure).toHaveBeenCalled())
  await screen.findByText("Couldn't refresh monitor")
  expect(screen.getByRole('heading', { name: 'Homepage check' })).toBeTruthy()
  expect(screen.queryByText('Failed to load monitor')).toBeNull()
})

test('the monitor, which carries the latest location answers, refreshes with its history', async () => {
  mockApi({
    'GET /monitors/5': () =>
      jsonResponse({
        id: 5,
        name: 'Homepage check',
        monitor_type: 'web',
        monitor_url: 'https://app.example.test/',
        check_interval_seconds: 60,
        created_at: '2026-01-01T00:00:00Z',
        is_active: true,
        is_managed: false,
      }),
    'GET /monitors/5/current-status': () =>
      jsonResponse({ current_status: 'operational', uptime_percentage: 99 }),
    'GET /monitors/5/bucketed': () => jsonResponse({ buckets: [] }),
  })
  const client = new QueryClient({
    defaultOptions: { queries: { retry: false } },
  })
  render(
    <QueryClientProvider client={client}>
      <MemoryRouter initialEntries={['/monitors/5']}>
        <Routes>
          <Route
            path="/monitors/:monitorId"
            element={
              <MonitorDetail
                project={{ id: 17, slug: 'demo' } as ProjectResponse}
              />
            }
          />
        </Routes>
      </MemoryRouter>
    </QueryClientProvider>
  )
  await screen.findByRole('heading', { name: 'Homepage check' })
  const intervals = (match: (key: string) => boolean) =>
    client
      .getQueryCache()
      .getAll()
      .filter((query) => match(JSON.stringify(query.queryKey)))
      .flatMap((query) =>
        query.observers.map((observer) => observer.options.refetchInterval)
      )
  expect(
    intervals(
      (key) => key.includes('getMonitor"') || key.includes('"getMonitor')
    )
  ).toContain(MONITOR_REFRESH_MS)
  expect(intervals((key) => key.includes('Bucketed'))).toContain(
    MONITOR_REFRESH_MS
  )
})

test('the timeline says what each hour found, successful checks included', async () => {
  mockApi({
    'GET /monitors/5': () =>
      jsonResponse({
        id: 5,
        name: 'Homepage check',
        monitor_type: 'web',
        monitor_url: 'https://app.example.test/',
        check_interval_seconds: 60,
        created_at: '2026-01-01T00:00:00Z',
        is_active: true,
        is_managed: false,
      }),
    'GET /monitors/5/current-status': () =>
      jsonResponse({ current_status: 'operational', uptime_percentage: 12 }),
    // An hour all degraded, then one that recovered part-way through.
    'GET /monitors/5/bucketed': () =>
      jsonResponse({
        interval: 'hourly',
        monitor_id: 5,
        buckets: [
          {
            bucket_start: '2026-11-27T19:00:00Z',
            status: 'degraded',
            total_checks: 49,
            operational_count: 0,
            degraded_count: 49,
            down_count: 0,
          },
          {
            bucket_start: '2026-11-27T20:00:00Z',
            status: 'degraded',
            total_checks: 41,
            operational_count: 5,
            degraded_count: 36,
            down_count: 0,
          },
        ],
      }),
  })
  render(
    <QueryClientProvider
      client={
        new QueryClient({ defaultOptions: { queries: { retry: false } } })
      }
    >
      <MemoryRouter initialEntries={['/monitors/5']}>
        <Routes>
          <Route
            path="/monitors/:monitorId"
            element={
              <MonitorDetail
                project={{ id: 17, slug: 'demo' } as ProjectResponse}
              />
            }
          />
        </Routes>
      </MemoryRouter>
    </QueryClientProvider>
  )

  const recovered = await screen.findByRole('button', {
    name: /5 successful, 36 degraded of 41 checks$/,
  })
  expect(recovered.querySelector('[data-tone="operational"]')).not.toBeNull()
  const degraded = screen.getByRole('button', {
    name: /49 checks, all degraded$/,
  })
  expect(degraded.querySelector('[data-tone="operational"]')).toBeNull()
  // The legend names what a check found, as the columns split.
  for (const label of ['Successful', 'Degraded', 'Failed', 'Not verified'])
    expect(screen.getAllByText(label).length).toBeGreaterThan(0)
})

const ENVIRONMENT_MONITOR = {
  id: 5,
  project_id: 17,
  name: 'Production',
  monitor_type: 'web',
  monitor_url: 'https://app.example.test/api/health',
  check_interval_seconds: 60,
  created_at: '2026-01-01T00:00:00Z',
  is_active: true,
  is_managed: true,
}

/** The monitor page, with the settings writes it sent. */
function showMonitor(options: {
  accepted?: string[]
  status: Record<string, unknown>
  monitor?: Record<string, unknown>
}) {
  const saved: string[][] = []
  let accepted = options.accepted ?? []
  const monitor = () =>
    jsonResponse({
      ...ENVIRONMENT_MONITOR,
      accepted_statuses: accepted,
      ...options.monitor,
    })
  mockApi({
    'GET /monitors/5': monitor,
    'PATCH /monitors/5': async (request: Request) => {
      const body = (await request.json()) as { accepted_statuses: string[] }
      saved.push(body.accepted_statuses)
      accepted = body.accepted_statuses
      return monitor()
    },
    'GET /monitors/5/current-status': () =>
      jsonResponse({ uptime_percentage: 99.92, ...options.status }),
    'GET /monitors/5/bucketed': () => jsonResponse({ buckets: [] }),
  })
  render(
    <QueryClientProvider
      client={
        new QueryClient({ defaultOptions: { queries: { retry: false } } })
      }
    >
      <MemoryRouter initialEntries={['/monitors/5']}>
        <Routes>
          <Route
            path="/monitors/:monitorId"
            element={
              <MonitorDetail
                project={{ id: 17, slug: 'demo' } as ProjectResponse}
              />
            }
          />
        </Routes>
      </MemoryRouter>
    </QueryClientProvider>
  )
  return saved
}

test('a healthy application that answers a 401 reads operational, with the code', async () => {
  showMonitor({
    status: {
      current_status: 'operational',
      last_check_message: 'Returning HTTP 401',
      last_check_http_status: 401,
      avg_response_time_ms: 0.4,
    },
  })
  const heading = await screen.findByText('Operational')
  expect(heading.textContent).toBe('Operational, returning HTTP 401')
  // Once, not again as the reason.
  expect(screen.queryByText('Returning HTTP 401')).toBeNull()
  expect(screen.queryByRole('button', { name: /^Accept HTTP/ })).toBeNull()
  // A loopback answer faster than a millisecond is not "0ms".
  expect(screen.getByText('<1 ms')).toBeTruthy()
})

test('every other status says why, and no answer has no response time', async () => {
  for (const [status, label, message] of [
    ['degraded', 'Degraded', 'HTTP 404, expected 200'],
    ['major_outage', 'Major outage', 'Connection refused'],
    ['unknown', 'Unverified', 'Temps answered HTTP 403 itself'],
  ]) {
    showMonitor({
      status: { current_status: status, last_check_message: message },
    })
    await screen.findByText(label)
    expect(screen.getByText(message)).toBeTruthy()
    expect(screen.queryByText('0ms')).toBeNull()
    cleanup()
  }
})

test('a code the monitor does not accept is accepted from the monitor page', async () => {
  const success = spyOn(toast, 'success').mockImplementation(() => 'id')
  const saved = showMonitor({
    accepted: ['200'],
    status: {
      current_status: 'degraded',
      last_check_message: 'HTTP 404, expected 200',
      last_check_http_status: 404,
    },
  })
  fireEvent.click(
    await screen.findByRole('button', { name: 'Accept HTTP 404' })
  )
  await waitFor(() => expect(saved).toEqual([['200', '404']]))
  // The settings show what was saved, and the offer is gone.
  await waitFor(() =>
    expect(
      (screen.getByLabelText('Status codes') as HTMLInputElement).value
    ).toBe('200, 404')
  )
  expect(screen.queryByRole('button', { name: 'Accept HTTP 404' })).toBeNull()
  success.mockRestore()
})

test('accepting only 200 is a choice on the monitor page, not the default', async () => {
  const success = spyOn(toast, 'success').mockImplementation(() => 'id')
  const saved = showMonitor({ status: { current_status: 'operational' } })
  const byDefault = await screen.findByRole('radio', {
    name: 'Any response below 500 (default)',
  })
  expect(byDefault.getAttribute('aria-checked')).toBe('true')
  const save = screen.getByRole('button', { name: 'Save status codes' })
  expect((save as HTMLButtonElement).disabled).toBe(true)

  fireEvent.click(screen.getByRole('radio', { name: 'Only 200' }))
  fireEvent.click(save)
  await waitFor(() => expect(saved).toEqual([['200']]))
  success.mockRestore()
})

test('a custom list is validated and warns about server errors', async () => {
  const saved = showMonitor({ status: { current_status: 'operational' } })
  fireEvent.click(await screen.findByRole('radio', { name: 'Custom' }))
  const input = await screen.findByLabelText('Status codes')
  const save = screen.getByRole('button', { name: 'Save status codes' })

  fireEvent.change(input, { target: { value: '200, teapot' } })
  fireEvent.click(save)
  await screen.findByText(/“teapot” is not a code/)
  expect(saved).toEqual([])
  expect(screen.queryByText('This list accepts server errors')).toBeNull()

  fireEvent.change(input, { target: { value: '200-299, 503' } })
  await screen.findByText('This list accepts server errors')
  fireEvent.click(save)
  await waitFor(() => expect(saved).toEqual([['200-299', '503']]))
})

test('a monitor of a target outside Temps keeps its own expected status', async () => {
  showMonitor({
    status: {
      current_status: 'degraded',
      last_check_http_status: 404,
      last_check_message: 'HTTP 404, expected 2xx or 3xx',
    },
    monitor: {
      accepted_statuses: [],
      check_kind: 'http',
      check: {
        target: 'https://example.com/',
        spec: { kind: 'http', method: 'GET', expected_status: [] },
        header_names: [],
      },
    },
  })
  await screen.findByText('HTTP 404, expected 2xx or 3xx')
  expect(screen.queryByText('Healthy status codes')).toBeNull()
  expect(screen.queryByRole('button', { name: /^Accept HTTP/ })).toBeNull()
})
