// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterEach, expect, test } from 'bun:test'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import {
  cleanup,
  fireEvent,
  render,
  screen,
  waitFor,
  within,
} from '@testing-library/react'
import { MemoryRouter, useLocation } from 'react-router'
import { BreadcrumbProvider } from '@/contexts/BreadcrumbContext'
import { installBrowserWindow } from '@/test/dom'
import { jsonResponse, mockApi } from '@/test/fetch-mock'
import { apiTrafficProxyLogsUrl } from '@/lib/api-traffic-navigation'
import ProxyLogs from './ProxyLogs'

installBrowserWindow()
afterEach(cleanup)

function log(index: number) {
  return {
    id: index,
    host: 'app.example.test',
    path: `/checkout/${index}`,
    method: 'POST',
    status_code: 500,
    timestamp: '2026-11-01T10:00:00Z',
    request_id: `req-${index}`,
    request_source: 'proxy',
    routing_status: 'routed',
    is_system_request: false,
    shield_reasons: [],
  }
}

function renderAt(route: string) {
  const requests: URLSearchParams[] = []
  mockApi({
    'GET /proxy-logs': (request) => {
      requests.push(new URL(request.url).searchParams)
      // Traffic keeps arriving: each answer counts more requests.
      const total = 40 + requests.length
      return jsonResponse({
        logs: [log(requests.length)],
        page: 2,
        page_size: 20,
        total,
        total_pages: Math.ceil(total / 20),
      })
    },
  })
  render(
    <QueryClientProvider
      client={
        new QueryClient({ defaultOptions: { queries: { retry: false } } })
      }
    >
      <BreadcrumbProvider>
        <MemoryRouter initialEntries={[route]}>
          <ProxyLogs />
        </MemoryRouter>
      </BreadcrumbProvider>
    </QueryClientProvider>
  )
  return requests
}

test('Refresh keeps the filters and page and updates the total', async () => {
  const requests = renderAt(
    '/proxy-logs?method=POST&status_code=500&page=2&time_range=1h'
  )
  await screen.findByText('/checkout/1')
  expect(screen.getByText(/of 41/)).toBeTruthy()

  fireEvent.click(screen.getByRole('button', { name: 'Refresh' }))

  await screen.findByText('/checkout/2')
  expect(screen.getByText(/of 42/)).toBeTruthy()
  await screen.findByText('Updated just now')
  expect(requests).toHaveLength(2)
  const [first, second] = requests
  for (const key of ['method', 'status_code', 'page', 'page_size']) {
    expect(second.get(key)).toBe(first.get(key))
  }
  expect(second.get('method')).toBe('POST')
  expect(second.get('status_code')).toBe('500')
  expect(second.get('page')).toBe('2')
  // "Last hour" is resolved again, so the window moves forward with the clock.
  expect(Date.parse(second.get('start_date')!)).toBeGreaterThanOrEqual(
    Date.parse(first.get('start_date')!)
  )
})

test('the rows stay on screen while a refresh is in flight', async () => {
  let release: () => void = () => {}
  let calls = 0
  mockApi({
    'GET /proxy-logs': async () => {
      calls += 1
      if (calls > 1) await new Promise<void>((resolve) => (release = resolve))
      return jsonResponse({
        logs: [log(calls)],
        page: 1,
        page_size: 20,
        total: calls,
        total_pages: 1,
      })
    },
  })
  render(
    <QueryClientProvider
      client={
        new QueryClient({ defaultOptions: { queries: { retry: false } } })
      }
    >
      <BreadcrumbProvider>
        <MemoryRouter initialEntries={['/proxy-logs']}>
          <ProxyLogs />
        </MemoryRouter>
      </BreadcrumbProvider>
    </QueryClientProvider>
  )
  await screen.findByText('/checkout/1')

  fireEvent.click(screen.getByRole('button', { name: 'Refresh' }))

  await waitFor(() => expect(calls).toBe(2))
  expect(
    screen.getByRole('button', { name: 'Refresh' }).getAttribute('aria-busy')
  ).toBe('true')
  expect(screen.getByText('/checkout/1')).toBeTruthy()
  release()
  await screen.findByText('/checkout/2')
})

test('a refresh that leaves the page past the end goes to the last page, not an empty table', async () => {
  const pages: string[] = []
  mockApi({
    'GET /proxy-logs': (request) => {
      const page = new URL(request.url).searchParams.get('page')!
      pages.push(page)
      // Older requests aged out of the moved window: two pages left.
      const shrunk = pages.length > 1
      const total = shrunk ? 38 : 41
      return jsonResponse({
        logs: shrunk && page === '3' ? [] : [log(pages.length)],
        page: Number(page),
        page_size: 20,
        total,
        total_pages: Math.ceil(total / 20),
      })
    },
  })
  render(
    <QueryClientProvider
      client={
        new QueryClient({ defaultOptions: { queries: { retry: false } } })
      }
    >
      <BreadcrumbProvider>
        <MemoryRouter initialEntries={['/proxy-logs?page=3&time_range=1h']}>
          <ProxyLogs />
        </MemoryRouter>
      </BreadcrumbProvider>
    </QueryClientProvider>
  )
  await screen.findByText('/checkout/1')

  fireEvent.click(screen.getByRole('button', { name: 'Refresh' }))

  await screen.findByText('/checkout/3')
  expect(pages).toEqual(['3', '3', '2'])
  expect(screen.queryByText('No proxy logs found')).toBeNull()
})

function Location() {
  const location = useLocation()
  return <output data-testid="location">{location.search}</output>
}

function mountFiltered(
  route: string,
  { rows = true }: { rows?: boolean } = {}
) {
  const requests: URLSearchParams[] = []
  const projectSearches: string[] = []
  mockApi({
    'GET /proxy-logs': (request) => {
      requests.push(new URL(request.url).searchParams)
      return jsonResponse({
        logs: rows ? [log(requests.length)] : [],
        page: 1,
        page_size: 20,
        total: rows ? 1 : 0,
        total_pages: rows ? 1 : 0,
      })
    },
    'GET /projects': (request) => {
      // The first page holds "web"; "billing" is only found by searching.
      const search = new URL(request.url).searchParams.get('search')
      if (search) projectSearches.push(search)
      return jsonResponse({
        projects: search
          ? [{ id: 101, name: 'billing', slug: 'billing' }]
          : [{ id: 42, name: 'web', slug: 'web' }],
        page: 1,
        per_page: 100,
        total: 1,
      })
    },
    'GET /projects/101': () =>
      jsonResponse({ id: 101, name: 'billing', slug: 'billing' }),
    'GET /projects/42/environments': () =>
      jsonResponse([{ id: 7, name: 'production' }]),
  })
  const view = render(
    <QueryClientProvider
      client={
        new QueryClient({ defaultOptions: { queries: { retry: false } } })
      }
    >
      <BreadcrumbProvider>
        <MemoryRouter initialEntries={[route]}>
          <ProxyLogs />
          <Location />
        </MemoryRouter>
      </BreadcrumbProvider>
    </QueryClientProvider>
  )
  const location = () =>
    new URLSearchParams(view.getByTestId('location').textContent ?? '')
  return {
    ...view,
    requests,
    projectSearches,
    location,
    last: () => requests[requests.length - 1],
  }
}

test('a URL with filters shows one chip per filter and sends those params', async () => {
  const view = mountFiltered(
    '/proxy-logs?method=POST&status_code=500&response_time_min=500&device_type=mobile'
  )
  await view.findByText('/checkout/1')
  const chips = view.getByRole('group', { name: 'Active filters' })
  expect(
    within(chips).getByRole('group', { name: 'Method filter' }).textContent
  ).toContain('Method: POST')
  expect(
    within(chips).getByRole('group', { name: 'Status code filter' }).textContent
  ).toContain('Status code: 500')
  expect(
    within(chips).getByRole('group', { name: 'Response time filter' })
      .textContent
  ).toContain('Response time ≥ 500 ms')
  expect(
    within(chips).getByRole('group', { name: 'Device filter' }).textContent
  ).toContain('Device: Mobile')
  const sent = view.requests[0]
  expect(sent.get('method')).toBe('POST')
  expect(sent.get('status_code')).toBe('500')
  expect(sent.get('response_time_min')).toBe('500')
  expect(sent.get('device_type')).toBe('mobile')
  view.unmount()
})

test('adding a filter from the menu sends it without an Apply click and resets the page', async () => {
  const view = mountFiltered('/proxy-logs?page=3')
  await view.findByText('/checkout/1')
  fireEvent.click(view.getByRole('button', { name: 'Filter' }))
  const input = await view.findByPlaceholderText('Filter by…')
  fireEvent.change(input, { target: { value: 'method' } })
  fireEvent.click(await view.findByRole('option', { name: 'Method' }))
  fireEvent.click(await view.findByRole('option', { name: /DELETE/ }))
  await waitFor(() => expect(view.last().get('method')).toBe('DELETE'))
  expect(view.last().get('page')).toBe('1')
  expect(view.location().has('page')).toBe(false)
  expect(view.queryByRole('button', { name: /Apply/ })).toBeNull()
  view.unmount()
})

test("with a provider chosen, the menu offers only that provider's agents", async () => {
  const view = mountFiltered('/proxy-logs?ai_provider=OpenAI')
  await view.findByText('/checkout/1')
  fireEvent.click(view.getByRole('button', { name: 'Filter' }))
  const input = await view.findByPlaceholderText('Filter by…')
  fireEvent.change(input, { target: { value: 'claudebot' } })
  // Switching the provider stays possible; an agent it rules out is not offered.
  await view.findByRole('option', { name: /AI provider: Anthropic/ })
  expect(view.queryByRole('option', { name: /AI agent: ClaudeBot/ })).toBeNull()
  fireEvent.change(input, { target: { value: 'gptbot' } })
  fireEvent.click(await view.findByRole('option', { name: /AI agent: GPTBot/ }))
  await waitFor(() => expect(view.last().get('ai_agent')).toBe('GPTBot'))
  expect(view.last().get('ai_provider')).toBe('OpenAI')
  view.unmount()
})

test('the AI agents preset sends is_ai_agent and stops when released', async () => {
  const view = mountFiltered('/proxy-logs')
  await view.findByText('/checkout/1')
  expect(view.requests[0].has('is_ai_agent')).toBe(false)
  fireEvent.click(view.getByRole('button', { name: 'AI agents' }))
  await waitFor(() => expect(view.last().get('is_ai_agent')).toBe('true'))
  expect(
    view.getByRole('button', { name: 'AI agents' }).getAttribute('aria-pressed')
  ).toBe('true')
  expect(view.queryByRole('group', { name: 'AI agents filter' })).toBeNull()
  const sent = view.requests.length
  fireEvent.click(view.getByRole('button', { name: 'AI agents' }))
  await waitFor(() => expect(view.location().has('is_ai_agent')).toBe(false))
  expect(
    view.getByRole('button', { name: 'AI agents' }).getAttribute('aria-pressed')
  ).toBe('false')
  // The unfiltered rows are still cached; nothing asks for AI agents again.
  expect(view.requests.slice(sent).some((r) => r.has('is_ai_agent'))).toBe(
    false
  )
  view.unmount()
})

test('the search box sends path after the pause', async () => {
  const view = mountFiltered('/proxy-logs')
  await view.findByText('/checkout/1')
  fireEvent.change(view.getByRole('searchbox', { name: 'Search path' }), {
    target: { value: '/checkout' },
  })
  expect(view.last().has('path')).toBe(false)
  await waitFor(() => expect(view.last().get('path')).toBe('/checkout'))
  expect(view.location().get('path')).toBe('/checkout')
  view.unmount()
})

test('an API traffic drill-down link shows its filters as chips and keeps its window', async () => {
  const url = apiTrafficProxyLogsUrl({
    projectId: 42,
    clientIp: '203.0.113.42',
    method: 'GET',
    path: '/api/users',
    startDate: '2026-08-14T10:15:00.000Z',
    endDate: '2026-08-15T10:15:00.000Z',
    environmentId: 7,
  })
  const view = mountFiltered(url)
  await view.findByText('/checkout/1')
  await waitFor(() =>
    expect(
      view.getByRole('group', { name: 'Service filter' }).textContent
    ).toContain('Service: web')
  )
  await waitFor(() =>
    expect(
      view.getByRole('group', { name: 'Environment filter' }).textContent
    ).toContain('Environment: production')
  )
  expect(
    view.getByRole('group', { name: 'Client IP filter' }).textContent
  ).toContain('203.0.113.42')
  expect(
    view.getByRole('group', { name: 'Method filter' }).textContent
  ).toContain('Method: GET')
  expect(
    view.getByRole('group', { name: 'Exact path filter' }).textContent
  ).toContain('Exact path is /api/users')
  expect(
    view.getByRole('group', { name: 'Exclude Temps monitor filter' })
      .textContent
  ).toContain('Temps monitor excluded')
  const sent = view.requests[0]
  expect(sent.get('project_id')).toBe('42')
  expect(sent.get('environment_id')).toBe('7')
  expect(sent.get('path_exact')).toBe('/api/users')
  expect(sent.get('start_date')).toBe('2026-08-14T10:15:00.000Z')
  expect(sent.get('end_date')).toBe('2026-08-15T10:15:00.000Z')
  view.unmount()
})

test('a filtered window with no rows says so and Clear filters keeps the time range', async () => {
  const view = mountFiltered(
    '/proxy-logs?status_code=500&method=POST&time_range=6h&custom=keep',
    { rows: false }
  )
  await view.findByText('No matching requests')
  expect(
    view.getByText(
      'Nothing in the last 6 hours matches Method POST and Status code 500.'
    )
  ).toBeDefined()
  fireEvent.click(view.getByRole('button', { name: 'Clear filters' }))
  await view.findByText('No requests in the last 6 hours')
  expect(view.location().toString()).toBe('time_range=6h&custom=keep')
  view.unmount()
})

test('a parameter the filters do not own survives a filter change', async () => {
  const view = mountFiltered('/proxy-logs?custom=keep&filters=open&method=GET')
  await view.findByText('/checkout/1')
  fireEvent.click(view.getByRole('button', { name: 'Remove Method filter' }))
  await waitFor(() => expect(view.location().has('method')).toBe(false))
  expect(view.location().get('custom')).toBe('keep')
  // The old panel's toggle is gone from the URL at the first write.
  expect(view.location().has('filters')).toBe(false)
  view.unmount()
})

test('removing the service from a 30-day window explains the limit instead of sending it', async () => {
  const view = mountFiltered('/proxy-logs?project_id=42&time_range=30d')
  await view.findByText('/checkout/1')
  const sent = view.requests.length
  fireEvent.click(view.getByRole('button', { name: 'Remove Service filter' }))
  await view.findByText('Ranges over 7 days need a service')
  // The range stays as chosen, and no request the server would refuse is sent.
  expect(view.location().get('time_range')).toBe('30d')
  expect(view.requests).toHaveLength(sent)
  fireEvent.click(view.getByRole('button', { name: 'Last 7 days' }))
  await waitFor(() => expect(view.location().get('time_range')).toBe('7d'))
  await waitFor(() => expect(view.requests.length).toBe(sent + 1))
  view.unmount()
})

test('a scoped window past 30 days asks for a shorter range, not a service', async () => {
  const view = mountFiltered('/proxy-logs?project_id=42&time_range=31d')
  await view.findByText('Proxy logs cover at most 30 days')
  expect(view.queryByText('Ranges over 7 days need a service')).toBeNull()
  expect(view.requests).toHaveLength(0)
  fireEvent.click(view.getByRole('button', { name: 'Last 30 days' }))
  await waitFor(() => expect(view.location().get('time_range')).toBe('30d'))
  await view.findByText('/checkout/1')
  view.unmount()
})

test('a link whose window ends before it starts says so and offers the last hour', async () => {
  const view = mountFiltered(
    '/proxy-logs?time_range=custom:2026-11-01T10:00:00.000Z/2026-11-01T09:00:00.000Z'
  )
  await view.findByText('This time range is not valid')
  expect(view.requests).toHaveLength(0)
  fireEvent.click(view.getByRole('button', { name: 'Last hour' }))
  await view.findByText('/checkout/1')
  expect(view.location().has('time_range')).toBe(false)
  view.unmount()
})

test('the Service editor searches every service, not only the first page', async () => {
  const view = mountFiltered('/proxy-logs')
  await view.findByText('/checkout/1')
  fireEvent.click(view.getByRole('button', { name: 'Filter' }))
  fireEvent.change(await view.findByPlaceholderText('Filter by…'), {
    target: { value: 'serv' },
  })
  fireEvent.click(await view.findByRole('option', { name: 'Service' }))
  fireEvent.change(await view.findByPlaceholderText('Search service…'), {
    target: { value: 'bill' },
  })
  await waitFor(() => expect(view.projectSearches).toContain('bill'))
  fireEvent.click(await view.findByRole('option', { name: /billing/ }))
  await waitFor(() => expect(view.location().get('project_id')).toBe('101'))
  await waitFor(() =>
    expect(
      view.getByRole('group', { name: 'Service filter' }).textContent
    ).toContain('Service: billing')
  )
  view.unmount()
})

test('a service past the first page keeps its name after the search clears and on a link', async () => {
  const view = mountFiltered('/proxy-logs')
  await view.findByText('/checkout/1')
  fireEvent.click(view.getByRole('button', { name: 'Filter' }))
  fireEvent.change(await view.findByPlaceholderText('Filter by…'), {
    target: { value: 'serv' },
  })
  fireEvent.click(await view.findByRole('option', { name: 'Service' }))
  fireEvent.change(await view.findByPlaceholderText('Search service…'), {
    target: { value: 'bill' },
  })
  fireEvent.click(await view.findByRole('option', { name: /billing/ }))
  await waitFor(() => expect(view.location().get('project_id')).toBe('101'))
  // Opening the field again clears the search; the name must stay.
  fireEvent.click(view.getByRole('button', { name: 'Edit Service filter' }))
  await new Promise((resolve) => setTimeout(resolve, 450))
  expect(
    view.getByRole('group', { name: 'Service filter' }).textContent
  ).toContain('Service: billing')
  expect(view.getByRole('option', { name: /billing/ })).toBeDefined()
  view.unmount()

  const linked = mountFiltered('/proxy-logs?project_id=101')
  await waitFor(() =>
    expect(
      linked.getByRole('group', { name: 'Service filter' }).textContent
    ).toContain('Service: billing')
  )
  linked.unmount()
})
