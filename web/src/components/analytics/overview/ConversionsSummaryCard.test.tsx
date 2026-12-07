// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterEach, expect, test } from 'bun:test'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { cleanup, render, screen } from '@testing-library/react'
import { MemoryRouter } from 'react-router'
import type {
  AnalyticsGoalStats,
  ProjectResponse,
} from '@/api/client/types.gen'
import { installBrowserWindow } from '@/test/dom'
import { jsonResponse, mockApi } from '@/test/fetch-mock'
import { ConversionsSummaryCard } from './ConversionsSummaryCard'

installBrowserWindow()
afterEach(cleanup)

const STATS = 'GET /projects/7/analytics/goals/stats'

function goal(
  goal_id: number,
  name: string,
  unique_conversions: number,
  revenue?: AnalyticsGoalStats['revenue']
): AnalyticsGoalStats {
  return {
    goal_id,
    name,
    kind: 'event',
    unique_conversions,
    total_conversions: unique_conversions,
    conversion_rate: unique_conversions / 10,
    revenue,
  } as AnalyticsGoalStats
}

function renderCard(search = '?filter=7days') {
  return render(
    <QueryClientProvider
      client={
        new QueryClient({ defaultOptions: { queries: { retry: false } } })
      }
    >
      <MemoryRouter initialEntries={[`/projects/demo/analytics${search}`]}>
        <ConversionsSummaryCard
          project={{ id: 7, slug: 'demo' } as ProjectResponse}
          startDate={new Date('2026-11-01T00:00:00Z')}
          endDate={new Date('2026-11-08T00:00:00Z')}
          environment={undefined}
        />
      </MemoryRouter>
    </QueryClientProvider>
  )
}

test('the five goals with the most converting visitors, largest first', async () => {
  mockApi({
    [STATS]: () =>
      jsonResponse({
        visitors: 1000,
        goals: [
          goal(1, 'newsletter', 4),
          goal(2, 'signup', 40, { total: 1200, average: 30, currency: 'USD' }),
          goal(3, 'download', 12),
          goal(4, 'contact', 1),
          goal(5, 'trial', 25),
          goal(6, 'demo-request', 9),
        ],
      }),
  })
  renderCard()
  const list = await screen.findByRole('list', {
    name: 'Goals by converting visitors',
  })
  const names = [...list.querySelectorAll('[role="listitem"]')].map(
    (row) => row.textContent ?? ''
  )
  expect(names).toHaveLength(5)
  expect(names.map((text) => text.match(/^[a-z-]+/)?.[0])).toEqual([
    'signup',
    'trial',
    'download',
    'demo-request',
    'newsletter',
  ])
  // Revenue only where a goal carried some.
  expect(names[0]).toContain('$1,200')
  expect(names[1]).not.toContain('$')
})

test('View all opens the conversions page in the same range', async () => {
  mockApi({
    [STATS]: () =>
      jsonResponse({ visitors: 10, goals: [goal(1, 'signup', 2)] }),
  })
  renderCard()
  const link = await screen.findByRole('link', { name: 'View all conversions' })
  expect(link.getAttribute('href')).toBe(
    '/projects/demo/analytics/conversions?filter=7days'
  )
})

test('a bare overview URL opens conversions on the overview default, not its own', async () => {
  mockApi({
    [STATS]: () =>
      jsonResponse({ visitors: 10, goals: [goal(1, 'signup', 2)] }),
  })
  renderCard('')
  const link = await screen.findByRole('link', { name: 'View all conversions' })
  expect(link.getAttribute('href')).toBe(
    '/projects/demo/analytics/conversions?filter=24hours'
  )
})

test('without goals it says what a goal is and offers Add goal', async () => {
  mockApi({ [STATS]: () => jsonResponse({ visitors: 10, goals: [] }) })
  renderCard()
  await screen.findByText(/No conversion goal is defined\./)
  const add = screen.getByRole('link', { name: 'Add goal' })
  expect(add.getAttribute('href')).toBe(
    '/projects/demo/analytics/conversions/new'
  )
})
