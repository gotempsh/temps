// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterEach, expect, test } from 'bun:test'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { cleanup, renderHook, waitFor } from '@testing-library/react'
import type { ReactNode } from 'react'
import { MemoryRouter } from 'react-router'
import type { ProjectResponse } from '@/api/client/types.gen'
import { installBrowserWindow } from '@/test/dom'
import { jsonResponse, mockApi } from '@/test/fetch-mock'
import { useOverviewKpis } from './useOverviewKpis'

installBrowserWindow()
afterEach(cleanup)

const project = { id: 7, slug: 'demo' } as ProjectResponse
const startDate = new Date('2026-11-09T00:00:00Z')
const endDate = new Date('2026-11-10T00:00:00Z')

function counts(visitors: number) {
  return { visitors, sessions: visitors, page_views: visitors, bounce_rate: 40 }
}

function goalStats(total: number) {
  return {
    visitors: 100,
    goals: [
      {
        goal_id: 1,
        name: 'Purchase',
        kind: 'event',
        unique_conversions: 4,
        total_conversions: 4,
        conversion_rate: 4,
        revenue: { total, currency: 'USD' },
      },
    ],
  }
}

/** Goal stats for the current window answer; the previous one `previous`. */
function mockWindows(previous: () => Response | Promise<Response>) {
  mockApi({
    'GET /projects/7/analytics/overview-summary': () =>
      jsonResponse({
        window: { start: startDate.toISOString(), end: endDate.toISOString() },
        previous_window: {
          start: '2026-11-08T00:00:00Z',
          end: startDate.toISOString(),
        },
        current: counts(100),
        previous: counts(90),
        returning_visitors: 10,
      }),
    'GET /projects/7/analytics/goals/stats': (request) =>
      new URL(request.url).searchParams.get('start_date') ===
      startDate.toISOString()
        ? jsonResponse(goalStats(500))
        : previous(),
  })
}

function wrapper({ children }: { children: ReactNode }) {
  return (
    <QueryClientProvider
      client={
        new QueryClient({ defaultOptions: { queries: { retry: false } } })
      }
    >
      <MemoryRouter initialEntries={['/projects/demo/analytics?filter=7days']}>
        {children}
      </MemoryRouter>
    </QueryClientProvider>
  )
}

function renderKpis() {
  return renderHook(
    () =>
      useOverviewKpis({
        project,
        startDate,
        endDate,
        environment: undefined,
        comparison: 'the previous 24 hours',
      }),
    { wrapper }
  )
}

function tile(result: ReturnType<typeof renderKpis>['result'], id: string) {
  return result.current.tiles.find((t) => t.id === id)
}

test('revenue shows no change while the previous period still loads', async () => {
  mockWindows(() => new Promise<Response>(() => {}))
  const { result } = renderKpis()
  await waitFor(() => expect(tile(result, 'revenue')).toBeDefined())
  expect(tile(result, 'revenue')?.change).toBeNull()
  expect(tile(result, 'conversion_rate')?.change).toBeNull()
})

test('revenue shows no change when the previous period failed', async () => {
  mockWindows(() => jsonResponse({ title: 'Boom' }, 500))
  const { result } = renderKpis()
  await waitFor(() => expect(tile(result, 'revenue')).toBeDefined())
  // Give the failing request time to settle; it must not read as zero.
  await new Promise((resolve) => setTimeout(resolve, 50))
  expect(tile(result, 'revenue')?.change).toBeNull()
})

test('revenue compares once both periods loaded', async () => {
  mockWindows(() => jsonResponse(goalStats(400)))
  const { result } = renderKpis()
  await waitFor(() =>
    expect(tile(result, 'revenue')?.change).toMatchObject({
      text: '25%',
      direction: 'up',
    })
  )
})

test('revenue with none before reads as new', async () => {
  mockWindows(() => jsonResponse({ visitors: 90, goals: [] }))
  const { result } = renderKpis()
  await waitFor(() => expect(tile(result, 'revenue')?.change?.text).toBe('New'))
})

test('the conversion tile opens conversions on the same range', async () => {
  mockWindows(() => jsonResponse(goalStats(400)))
  const { result } = renderKpis()
  await waitFor(() =>
    expect(tile(result, 'conversion_rate')?.link?.href).toBe(
      '/projects/demo/analytics/conversions?filter=7days'
    )
  )
})
