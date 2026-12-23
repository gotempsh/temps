// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterEach, expect, test } from 'bun:test'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { cleanup, fireEvent, render, screen } from '@testing-library/react'
import { MemoryRouter } from 'react-router'
import type {
  EventTimeline,
  OverviewSummaryResponse,
  ProjectResponse,
} from '@/api/client/types.gen'
import type { QuickFilter } from '@/hooks/useAnalyticsDateRange'
import { installBrowserWindow } from '@/test/dom'
import { jsonResponse, mockApi } from '@/test/fetch-mock'
import { OverviewHighlights } from './OverviewHighlights'
import { MAX_HIGHLIGHTS, overviewHighlights } from './OverviewHighlights-shared'

installBrowserWindow()
afterEach(cleanup)

const comparison = 'the previous 24 hours'

function summary(
  visitors: number,
  previousVisitors: number,
  sessions = visitors
): OverviewSummaryResponse {
  return {
    window: { start: '2026-11-09T00:00:00Z', end: '2026-11-10T00:00:00Z' },
    previous_window: {
      start: '2026-11-08T00:00:00Z',
      end: '2026-11-09T00:00:00Z',
    },
    current: { visitors, sessions, page_views: visitors * 3, bounce_rate: 40 },
    previous: {
      visitors: previousVisitors,
      sessions: previousVisitors,
      page_views: previousVisitors * 3,
      bounce_rate: 42,
    },
    returning_visitors: 0,
  }
}

const burst: EventTimeline[] = [
  { date: '2026-11-09T14:00:00Z', count: 2 },
  { date: '2026-11-09T15:00:00Z', count: 40 },
  { date: '2026-11-09T16:00:00Z', count: 8 },
]

test('a 38% rise leads with the visitors sentence', () => {
  const [first] = overviewHighlights({
    summary: summary(138, 100),
    comparison,
    hourly: [],
    metric: 'visitors',
    rangeHours: 24,
    channels: [],
    countries: [],
  })
  expect(first.title).toBe('Visitors are up 38% on the previous 24 hours.')
})

test('80% in one hour is called out as a burst', () => {
  const found = overviewHighlights({
    summary: summary(50, 48),
    comparison,
    hourly: burst,
    metric: 'visitors',
    rangeHours: 24,
    channels: [],
    countries: [],
  })
  expect(found.map((insight) => insight.id)).toContain('stat-burst')
})

test('never more than three', () => {
  const found = overviewHighlights({
    summary: summary(300, 100, 600),
    comparison,
    hourly: burst,
    metric: 'visitors',
    rangeHours: 24,
    channels: [
      { value: 'Search', count: 90 },
      { value: 'Direct', count: 10 },
    ],
    countries: [
      { value: 'Portugal', count: 95 },
      { value: 'Spain', count: 5 },
    ],
  })
  expect(found).toHaveLength(MAX_HIGHLIGHTS)
  expect(MAX_HIGHLIGHTS).toBe(3)
})

test('a share is of every country, not only the ten listed', () => {
  // 20 countries of 10 visitors each; the breakdown returns ten of them.
  const found = overviewHighlights({
    summary: undefined,
    comparison,
    hourly: [],
    metric: 'visitors',
    rangeHours: 24,
    channels: [],
    countries: Array.from({ length: 10 }, (_, i) => ({
      value: `Country ${i}`,
      count: 10,
    })),
    countryTotal: 200,
  })
  expect(found[0].value).toBe('5.0%')
})

function renderLine({
  filter = '24hours',
  data = summary(138, 100),
  onAskAi = () => {},
}: {
  filter?: QuickFilter
  data?: OverviewSummaryResponse
  onAskAi?: () => void
} = {}) {
  mockApi({
    'GET /projects/7/events/properties/breakdown': () =>
      jsonResponse({ items: [] }),
  })
  return render(
    <QueryClientProvider
      client={
        new QueryClient({ defaultOptions: { queries: { retry: false } } })
      }
    >
      <MemoryRouter>
        <OverviewHighlights
          project={{ id: 7, slug: 'demo', name: 'Demo' } as ProjectResponse}
          startDate={new Date('2026-11-09T00:00:00Z')}
          endDate={new Date('2026-11-10T00:00:00Z')}
          environment={undefined}
          filter={filter}
          comparison={comparison}
          summary={data}
          hourly={[]}
          metric="visitors"
          onAskAi={onAskAi}
        />
      </MemoryRouter>
    </QueryClientProvider>
  )
}

test('with nothing to say the line is not there', () => {
  const view = renderLine({ data: summary(10, 10) })
  expect(view.container.textContent).toBe('')
  expect(screen.queryByRole('list', { name: 'What changed' })).toBeNull()
})

test('"Why?" opens What changed for the same window', async () => {
  renderLine()
  await screen.findByText('Visitors are up 38% on the previous 24 hours.')
  const why = screen.getByRole('link', { name: /Why did it change/ })
  expect(why.getAttribute('href')).toBe(
    '/projects/demo/analytics/insights/what-changed?metric=visitors&window=24'
  )
})

test('a custom range has no "Why?"', async () => {
  renderLine({ filter: 'custom' })
  await screen.findByText('Visitors are up 38% on the previous 24 hours.')
  expect(screen.queryByRole('link', { name: /Why did it change/ })).toBeNull()
})

test('with findings, the line\'s "Ask AI" opens the assistant, never disabled', async () => {
  let asked = 0
  renderLine({ onAskAi: () => (asked += 1) })
  const ask = await screen.findByRole('button', { name: 'Ask AI' })
  expect(ask.hasAttribute('disabled')).toBe(false)
  fireEvent.click(ask)
  expect(asked).toBe(1)
})
