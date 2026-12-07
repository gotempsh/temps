// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterEach, beforeEach, expect, mock, test } from 'bun:test'
import {
  cleanup,
  fireEvent,
  render,
  waitFor,
  within,
} from '@testing-library/react'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { MemoryRouter, useLocation } from 'react-router'
import type { ProjectResponse } from '@/api/client'
import {
  AiAssistantContext,
  type AiAssistantValue,
} from '@/components/ai/AiAssistantContext-shared'
import { analyticsAlertHref } from '@/lib/alert-analytics'
import { installBrowserWindow } from '@/test/dom'
import { jsonResponse, mockApi } from '@/test/fetch-mock'

// The globe pulls in three.js, which the test runner cannot load.
mock.module('@/components/analytics/EarthGlobe', () => ({
  EarthGlobe: () => null,
}))
const { ProjectAnalyticsOverview } = await import('./ProjectAnalytics')

installBrowserWindow()
beforeEach(() => {
  localStorage.clear()
})
afterEach(cleanup)

function counts(visitors: number) {
  return {
    visitors,
    sessions: visitors,
    page_views: visitors * 2,
    bounce_rate: visitors > 0 ? 40 : null,
  }
}

function mockPage({
  hasEvents = true,
  visitors = 120,
}: { hasEvents?: boolean; visitors?: number } = {}) {
  return mockApi({
    'GET /projects/17/has-events': () =>
      jsonResponse({ has_events: hasEvents }),
    'GET /projects/17/analytics/overview-summary': () =>
      jsonResponse({
        window: { start: '2026-11-09T00:00:00Z', end: '2026-11-10T00:00:00Z' },
        previous_window: {
          start: '2026-11-08T00:00:00Z',
          end: '2026-11-09T00:00:00Z',
        },
        current: counts(visitors),
        previous: counts(visitors),
        returning_visitors: 0,
      }),
    'GET /projects/17/analytics/goals/stats': () =>
      jsonResponse({ visitors, goals: [] }),
    'GET /projects/17/hourly-visits': () => jsonResponse([]),
    'GET /projects/17/events/properties/breakdown': () =>
      jsonResponse({ items: [] }),
    'GET /projects/17/events': () => jsonResponse([]),
  })
}

function Location() {
  const location = useLocation()
  return (
    <output data-testid="location">
      {location.pathname}
      {location.search}
    </output>
  )
}

function renderPage(entry = '/projects/demo/analytics') {
  const view = render(
    <QueryClientProvider
      client={
        new QueryClient({ defaultOptions: { queries: { retry: false } } })
      }
    >
      <AiAssistantContext.Provider
        value={{ open: () => {} } as unknown as AiAssistantValue}
      >
        <MemoryRouter initialEntries={[entry]}>
          <ProjectAnalyticsOverview
            project={{ id: 17, slug: 'demo', name: 'Demo' } as ProjectResponse}
          />
          <Location />
        </MemoryRouter>
      </AiAssistantContext.Provider>
    </QueryClientProvider>
  )
  const location = () => view.getByTestId('location').textContent ?? ''
  return { view, location }
}

function header(view: ReturnType<typeof render>) {
  const element = view.container.querySelector('[data-page-header]')
  if (!element) throw new Error('The overview rendered no page header')
  return within(element as HTMLElement)
}

test('the header is the title, Refresh, the range and More', async () => {
  mockPage()
  const { view } = renderPage()
  await view.findByRole('tab', { name: /Visitors/ })
  const row = header(view)
  expect(row.queryByText(/Traffic, audience, and engagement/)).toBeNull()
  expect(row.getByRole('button', { name: '24h' })).toBeTruthy()
  expect(row.getByRole('button', { name: 'Refresh' })).toBeTruthy()
  expect(row.getByRole('button', { name: 'More actions' })).toBeTruthy()
  // Export and alerts moved into More.
  expect(row.queryByRole('button', { name: 'Export CSV' })).toBeNull()
  expect(view.queryByRole('button', { name: 'Show insights' })).toBeNull()
})

test('More holds Export CSV and Create alert', async () => {
  mockPage()
  const { view } = renderPage()
  fireEvent.pointerDown(
    await view.findByRole('button', { name: 'More actions' }),
    { button: 0, pointerType: 'mouse' }
  )
  const alert = await view.findByRole('menuitem', { name: /Create alert/ })
  expect(alert.getAttribute('href')).toBe(analyticsAlertHref('demo'))
  fireEvent.click(view.getByRole('menuitem', { name: /Export CSV/ }))
  await view.findByRole('heading', { name: 'Export events' })
})

test('a project without events shows setup in place, without leaving', async () => {
  mockPage({ hasEvents: false })
  const { view, location } = renderPage()
  await view.findByText('No visits recorded yet')
  const setup = view.getByRole('link', { name: 'Set up analytics' })
  expect(setup.getAttribute('href')).toBe('/projects/demo/analytics/setup')
  expect(location()).toBe('/projects/demo/analytics')
})

test('a range with no visits is one surface with a longer range to try', async () => {
  mockPage({ visitors: 0 })
  const { view, location } = renderPage()
  await view.findByText('No visits in the last 24 hours')
  expect(view.queryByRole('tabpanel')).toBeNull()
  expect(view.queryByRole('region', { name: 'Top pages' })).toBeNull()
  fireEvent.click(view.getByRole('button', { name: 'Show 7 days' }))
  await waitFor(() => expect(location()).toContain('filter=7days'))
})

test('one summary request, no unique counts, and all six cards', async () => {
  const api = mockPage()
  const { view } = renderPage()
  for (const name of [
    'Top pages',
    'Sources',
    'Locations',
    'Technology',
    'Conversions',
    'Events',
  ]) {
    expect(await view.findByRole('region', { name })).toBeTruthy()
  }
  const summaries = api.calls.filter((call) =>
    call.path.endsWith('/analytics/overview-summary')
  )
  expect(summaries).toHaveLength(1)
  expect(api.calls.some((call) => call.path.includes('unique-counts'))).toBe(
    false
  )
})
