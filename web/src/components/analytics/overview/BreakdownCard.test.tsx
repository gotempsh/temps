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
import { Link2, Waypoints } from 'lucide-react'
import { MemoryRouter, useSearchParams } from 'react-router'
import type { ProjectResponse } from '@/api/client/types.gen'
import { installBrowserWindow } from '@/test/dom'
import { jsonResponse, mockApi } from '@/test/fetch-mock'
import { BreakdownCard } from './BreakdownCard'
import { ChannelsPanel } from './ChannelsPanel'
import { ReferrersPanel } from './ReferrersPanel'
import type { OverviewRange } from './useBreakdown'
import { buildAnalyticsDimensionUrl } from './viewAllUrl'

installBrowserWindow()
afterEach(cleanup)

const BREAKDOWN = 'GET /projects/7/events/properties/breakdown'
const SEARCH =
  '?filter=custom&from=2026-11-01T00%3A00%3A00.000Z&to=2026-11-08T00%3A00%3A00.000Z&metric=sessions'

const range: OverviewRange = {
  project: { id: 7, slug: 'demo' } as ProjectResponse,
  startDate: new Date('2026-11-01T00:00:00Z'),
  endDate: new Date('2026-11-08T00:00:00Z'),
  environment: undefined,
}

function SourcesCard() {
  const [searchParams] = useSearchParams()
  return (
    <BreakdownCard
      title="Sources"
      tabs={[
        {
          value: 'channels',
          label: 'Channels',
          icon: Waypoints,
          viewAll: {
            href: buildAnalyticsDimensionUrl('demo', 'channels', searchParams),
            label: 'View all channels',
          },
          content: <ChannelsPanel {...range} />,
        },
        {
          value: 'referrers',
          label: 'Referrers',
          icon: Link2,
          measure: 'Referred',
          viewAll: {
            href: buildAnalyticsDimensionUrl('demo', 'referrers', searchParams),
            label: 'View all referrers',
          },
          content: <ReferrersPanel {...range} />,
        },
      ]}
    />
  )
}

function renderCard() {
  return render(
    <QueryClientProvider
      client={
        new QueryClient({ defaultOptions: { queries: { retry: false } } })
      }
    >
      <MemoryRouter initialEntries={[`/projects/demo/analytics${SEARCH}`]}>
        <SourcesCard />
      </MemoryRouter>
    </QueryClientProvider>
  )
}

function groupsAsked(calls: { request: Request }[]) {
  return calls.map((call) =>
    new URL(call.request.url).searchParams.get('group_by')
  )
}

function items(n: number) {
  return Array.from({ length: n }, (_, i) => ({
    value: `value-${i + 1}`,
    count: 100 - i,
  }))
}

function selectTab(name: string) {
  const tab = screen.getByRole('tab', { name })
  fireEvent.mouseDown(tab, { button: 0, ctrlKey: false })
  fireEvent.click(tab)
}

test('only the visible tab queries; switching sends the next one', async () => {
  const seen: { request: Request }[] = []
  mockApi({
    [BREAKDOWN]: (request) => {
      seen.push({ request })
      return jsonResponse({ items: items(3) })
    },
  })
  renderCard()
  await screen.findByText('value-1')
  expect(groupsAsked(seen)).toEqual(['channel'])

  selectTab('Referrers')
  await waitFor(() =>
    expect(groupsAsked(seen)).toEqual(['channel', 'referrer_hostname'])
  )
})

test('View all follows the tab and carries the range', async () => {
  mockApi({ [BREAKDOWN]: () => jsonResponse({ items: items(3) }) })
  renderCard()
  const channels = screen.getByRole('link', { name: 'View all channels' })
  const href = new URL(channels.getAttribute('href') ?? '', 'http://x')
  expect(href.pathname).toBe('/projects/demo/analytics/dimensions/channels')
  expect(href.searchParams.get('filter')).toBe('custom')
  expect(href.searchParams.get('from')).toBe('2026-11-01T00:00:00.000Z')
  expect(href.searchParams.get('to')).toBe('2026-11-08T00:00:00.000Z')
  // The chart's metric is the overview's own, not the report's.
  expect(href.searchParams.get('metric')).toBeNull()
  expect(screen.getByText('Visitors')).toBeTruthy()

  selectTab('Referrers')
  const referrers = await screen.findByRole('link', {
    name: 'View all referrers',
  })
  expect(referrers.getAttribute('href')).toStartWith(
    '/projects/demo/analytics/dimensions/referrers?'
  )
  expect(screen.getByText('Referred')).toBeTruthy()
})

test('five rows from ten items', async () => {
  mockApi({ [BREAKDOWN]: () => jsonResponse({ items: items(10) }) })
  renderCard()
  const list = await screen.findByRole('list', { name: 'channels' })
  expect(list.querySelectorAll('[role="listitem"]')).toHaveLength(5)
  expect(screen.queryByText('value-6')).toBeNull()
})

test('an empty range is one line, not an empty-state card', async () => {
  mockApi({ [BREAKDOWN]: () => jsonResponse({ items: [] }) })
  renderCard()
  await screen.findByText('No channels in this range.')
  // The tabs carry icons; the panel has no empty-state illustration.
  expect(screen.getByRole('tabpanel').querySelector('svg.lucide')).toBeNull()
})

test('Retry asks again in place', async () => {
  let attempts = 0
  mockApi({
    [BREAKDOWN]: () => {
      attempts += 1
      return attempts === 1
        ? jsonResponse({ title: 'Boom' }, 500)
        : jsonResponse({ items: items(2) })
    },
  })
  renderCard()
  fireEvent.click(await screen.findByRole('button', { name: 'Retry' }))
  await screen.findByText('value-1')
  expect(attempts).toBe(2)
})
