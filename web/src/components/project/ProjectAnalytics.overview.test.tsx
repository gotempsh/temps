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
  type OpenOptions,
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
  events = [],
}: {
  hasEvents?: boolean
  /** A number, or a getter for a range that changes between requests. */
  visitors?: number | (() => number)
  events?: { event_name: string; count: number; percentage: number }[]
} = {}) {
  const current = () => (typeof visitors === 'number' ? visitors : visitors())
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
        current: counts(current()),
        previous: counts(current()),
        returning_visitors: 0,
      }),
    'GET /projects/17/analytics/goals/stats': () =>
      jsonResponse({ visitors: current(), goals: [] }),
    'GET /projects/17/hourly-visits': () => jsonResponse([]),
    'GET /projects/17/events/properties/breakdown': () =>
      jsonResponse({ items: [] }),
    'GET /projects/17/events': () => jsonResponse(events),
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

const opened: OpenOptions[] = []

function renderPage(entry = '/projects/demo/analytics') {
  opened.length = 0
  const view = render(
    <QueryClientProvider
      client={
        new QueryClient({ defaultOptions: { queries: { retry: false } } })
      }
    >
      <AiAssistantContext.Provider
        value={
          {
            open: (options: OpenOptions) => opened.push(options),
          } as unknown as AiAssistantValue
        }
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

test('a project without events offers setup help from the AI, beside setup', async () => {
  mockPage({ hasEvents: false })
  const { view } = renderPage()
  fireEvent.click(await view.findByRole('button', { name: 'Get setup help' }))
  expect(opened).toHaveLength(1)
  expect(opened[0].projectId).toBe(17)
  expect(opened[0].context?.startPrompt).toContain(
    'Demo has not sent any analytics events yet'
  )
})

test('a range with no visits still offers Ask AI', async () => {
  mockPage({ visitors: 0 })
  const { view } = renderPage()
  const empty = await view.findByText('No visits in the last 24 hours')
  const surface = within(empty.closest('.rounded-lg') as HTMLElement)
  fireEvent.click(surface.getByRole('button', { name: 'Ask about traffic' }))
  expect(opened[0].context?.startPrompt).toContain(
    "Summarise how Demo's traffic and conversions are doing in the last 24 hours"
  )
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

test('a range with custom events but no visits still shows the cards', async () => {
  mockPage({
    visitors: 0,
    events: [{ event_name: 'job_finished', count: 12, percentage: 100 }],
  })
  const { view } = renderPage()
  expect(await view.findByText('job_finished')).toBeTruthy()
  expect(view.getByRole('region', { name: 'Events' })).toBeTruthy()
  expect(view.queryByText('No visits in the last 24 hours')).toBeNull()
})

test('an empty zoom offers Reset zoom back to the preset it replaced', async () => {
  mockPage({ visitors: 0 })
  const { view, location } = renderPage(
    '/projects/demo/analytics?filter=custom&from=2026-11-09T10%3A00%3A00.000Z&to=2026-11-09T11%3A00%3A00.000Z&before_zoom=6hours'
  )
  // The empty state, not the chart caption the page shows while loading.
  const empty = await view.findByText(/^No visits/)
  expect(view.queryByRole('tabpanel')).toBeNull()
  const surface = within(empty.closest('.rounded-lg') as HTMLElement)
  fireEvent.click(surface.getByRole('button', { name: 'Reset zoom' }))
  await waitFor(() => expect(location()).toContain('filter=6hours'))
  expect(location()).not.toContain('before_zoom')
  expect(location()).not.toContain('from=')
})

test('the cards keep their tab through an empty range', async () => {
  let visitors = 120
  mockPage({ visitors: () => visitors })
  const { view } = renderPage()
  const sources = within(await view.findByRole('region', { name: 'Sources' }))
  const referrers = sources.getByRole('tab', { name: /Referrers/ })
  fireEvent.mouseDown(referrers, { button: 0, ctrlKey: false })
  fireEvent.click(referrers)
  await waitFor(() =>
    expect(referrers.getAttribute('aria-selected')).toBe('true')
  )

  visitors = 0
  fireEvent.click(header(view).getByRole('button', { name: 'Refresh' }))
  await view.findByText('No visits in the last 24 hours')

  visitors = 120
  fireEvent.click(header(view).getByRole('button', { name: 'Refresh' }))
  await waitFor(() =>
    expect(view.queryByText('No visits in the last 24 hours')).toBeNull()
  )
  expect(
    within(view.getByRole('region', { name: 'Sources' }))
      .getByRole('tab', { name: /Referrers/ })
      .getAttribute('aria-selected')
  ).toBe('true')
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
