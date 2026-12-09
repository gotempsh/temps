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
} from '@testing-library/react'
import { MemoryRouter, useLocation } from 'react-router'
import type { ProjectResponse } from '@/api/client/types.gen'
import {
  AiAssistantContext,
  type AiAssistantValue,
  type OpenOptions,
} from '@/components/ai/AiAssistantContext-shared'
import { dateFilterFromParams } from '@/hooks/useAnalyticsDateRange'
import { installBrowserWindow } from '@/test/dom'
import { jsonResponse, mockApi } from '@/test/fetch-mock'
import { presetBeforeZoom } from '@/lib/overview-kpis'
import { OverviewTrendCard } from './OverviewTrendCard'
import { useOverviewKpis } from './useOverviewKpis'

installBrowserWindow()
afterEach(cleanup)

const project = { id: 7, slug: 'demo', name: 'Demo' } as ProjectResponse
const startDate = new Date('2026-11-09T00:00:00Z')
const endDate = new Date('2026-11-10T00:00:00Z')

function counts(visitors: number) {
  return {
    visitors,
    sessions: visitors + 5,
    page_views: visitors * 3,
    bounce_rate: 40,
  }
}

function mockOverview() {
  const levels: string[] = []
  const api = mockApi({
    'GET /projects/7/analytics/overview-summary': () =>
      jsonResponse({
        window: { start: startDate.toISOString(), end: endDate.toISOString() },
        previous_window: {
          start: '2026-11-08T00:00:00Z',
          end: startDate.toISOString(),
        },
        current: counts(120),
        previous: counts(100),
        returning_visitors: 30,
      }),
    'GET /projects/7/analytics/goals/stats': () =>
      jsonResponse({ visitors: 120, goals: [] }),
    'GET /projects/7/hourly-visits': (request) => {
      levels.push(
        new URL(request.url).searchParams.get('aggregation_level') ?? ''
      )
      return jsonResponse([{ date: '2026-11-09T10:00:00Z', count: 4 }])
    },
    'GET /projects/7/events/properties/breakdown': () =>
      jsonResponse({ items: [] }),
  })
  return { api, levels }
}

function Location() {
  const location = useLocation()
  return <output data-testid="search">{location.search}</output>
}

function Harness({ search }: { search: string }) {
  const params = new URLSearchParams(search)
  const dateFilter = dateFilterFromParams(
    params.get('filter'),
    params.get('from'),
    params.get('to')
  )
  const kpis = useOverviewKpis({
    project,
    startDate,
    endDate,
    environment: undefined,
    comparison: 'the previous 24 hours',
  })
  return (
    <OverviewTrendCard
      project={project}
      startDate={startDate}
      endDate={endDate}
      environment={undefined}
      dateFilter={dateFilter}
      kpis={kpis}
      comparison="the previous 24 hours"
      showChart
    />
  )
}

function Page() {
  const location = useLocation()
  return (
    <>
      <Harness search={location.search} />
      <Location />
    </>
  )
}

const opened: OpenOptions[] = []

function renderCard(search = '') {
  opened.length = 0
  return render(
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
        <MemoryRouter initialEntries={[`/projects/demo/analytics${search}`]}>
          <Page />
        </MemoryRouter>
      </AiAssistantContext.Provider>
    </QueryClientProvider>
  )
}

function search() {
  return new URLSearchParams(screen.getByTestId('search').textContent ?? '')
}

test('the tiles drive the chart: Page views asks for events and lands in the URL', async () => {
  const { levels } = mockOverview()
  renderCard()
  await waitFor(() => expect(levels).toContain('visitors'))

  fireEvent.click(screen.getByRole('tab', { name: /Page views/ }))
  await waitFor(() => expect(levels).toContain('events'))
  expect(search().get('metric')).toBe('page_views')
  expect(
    screen
      .getByRole('tab', { name: /Page views/ })
      .getAttribute('aria-selected')
  ).toBe('true')

  // Back to the default leaves the URL clean.
  fireEvent.click(screen.getByRole('tab', { name: /Visitors/ }))
  await waitFor(() => expect(search().has('metric')).toBe(false))
})

test('a link with ?metric=sessions opens on Sessions', async () => {
  const { levels } = mockOverview()
  renderCard('?metric=sessions')
  await waitFor(() => expect(levels).toEqual(['sessions']))
  expect(
    screen.getByRole('tab', { name: /Sessions/ }).getAttribute('aria-selected')
  ).toBe('true')
})

test('the chart has no metric switch of its own', async () => {
  mockOverview()
  renderCard()
  await screen.findByRole('tab', { name: /Visitors/ })
  expect(screen.queryByRole('group', { name: 'Traffic metric' })).toBeNull()
  expect(screen.queryByText('Traffic metric')).toBeNull()
})

test('Reset zoom returns to the preset the zoom replaced', async () => {
  mockOverview()
  renderCard(
    '?filter=custom&from=2026-11-09T10%3A00%3A00.000Z&to=2026-11-09T12%3A00%3A00.000Z&before_zoom=6hours'
  )
  fireEvent.click(await screen.findByRole('button', { name: 'Reset zoom' }))
  await waitFor(() => expect(search().get('filter')).toBe('6hours'))
  expect(search().has('from')).toBe(false)
  expect(search().has('to')).toBe(false)
  expect(search().has('before_zoom')).toBe(false)
})

test('a zoom with no recorded preset resets to the last 24 hours', () => {
  expect(presetBeforeZoom(null)).toBe('24hours')
  expect(presetBeforeZoom('custom')).toBe('24hours')
  expect(presetBeforeZoom('nonsense')).toBe('24hours')
  expect(presetBeforeZoom('7days')).toBe('7days')
})

test('"Ask about traffic" is always on the card, labelled on phones too, and opens the project chat', async () => {
  mockOverview()
  renderCard()
  const ask = await screen.findByRole('button', { name: 'Ask about traffic' })
  // The label is the button's own text, never screen-reader-only.
  expect(ask.querySelector('[class*="sr-only"]')).toBeNull()
  expect(ask.className).not.toContain('sr-only')
  fireEvent.click(ask)
  expect(opened).toHaveLength(1)
  expect(opened[0].projectId).toBe(7)
  expect(opened[0].context?.contextType).toBe('project')
  expect(opened[0].context?.projectSlug).toBe('demo')
})

test('with nothing changed there is no "What changed" line, and Ask AI is still there', async () => {
  // A handful of visitors, as many as before: nothing worth a finding.
  mockApi({
    'GET /projects/7/analytics/overview-summary': () =>
      jsonResponse({
        window: { start: startDate.toISOString(), end: endDate.toISOString() },
        previous_window: {
          start: '2026-11-08T00:00:00Z',
          end: startDate.toISOString(),
        },
        current: counts(10),
        previous: counts(10),
        returning_visitors: 0,
      }),
    'GET /projects/7/analytics/goals/stats': () =>
      jsonResponse({ visitors: 10, goals: [] }),
    'GET /projects/7/hourly-visits': () => jsonResponse([]),
    'GET /projects/7/events/properties/breakdown': () =>
      jsonResponse({ items: [] }),
  })
  renderCard()
  await screen.findByRole('tab', { name: /Visitors/ })
  await waitFor(() => expect(screen.getByText(/Hourly visitors/)).toBeTruthy())
  expect(screen.queryByRole('list', { name: 'What changed' })).toBeNull()
  fireEvent.click(screen.getByRole('button', { name: 'Ask about traffic' }))
  // Everything loaded: the chat starts from this range's numbers.
  expect(opened[0].context?.startPrompt).toContain('"visitors": 10')
})

test('zoomed, the caption wraps its controls instead of clipping them on a phone', async () => {
  mockOverview()
  renderCard(
    '?filter=custom&from=2026-11-09T10%3A00%3A00.000Z&to=2026-11-09T12%3A00%3A00.000Z&before_zoom=6hours'
  )
  const reset = await screen.findByRole('button', { name: 'Reset zoom' })
  const ask = screen.getByRole('button', { name: 'Ask about traffic' })
  const controls = reset.parentElement as HTMLElement
  expect(ask.parentElement).toBe(controls)
  // Layout is not computed here: assert the wrapping the 320px check needs.
  expect(controls.className).toContain('flex-wrap')
  expect((controls.parentElement as HTMLElement).className).toContain(
    'flex-wrap'
  )
})
