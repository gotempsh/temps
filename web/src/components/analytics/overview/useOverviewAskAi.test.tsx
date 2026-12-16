// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterEach, expect, test } from 'bun:test'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { act, cleanup, renderHook, waitFor } from '@testing-library/react'
import type { ReactNode } from 'react'
import type {
  EventTimeline,
  OverviewSummaryResponse,
  ProjectResponse,
} from '@/api/client/types.gen'
import {
  AiAssistantContext,
  type AiAssistantValue,
  type OpenOptions,
} from '@/components/ai/AiAssistantContext-shared'
import { installBrowserWindow } from '@/test/dom'
import { jsonResponse, mockApi } from '@/test/fetch-mock'
import { useOverviewAskAi } from './useOverviewAskAi'

installBrowserWindow()
afterEach(cleanup)

const project = { id: 7, slug: 'demo', name: 'Demo' } as ProjectResponse

function summary(visitors: number): OverviewSummaryResponse {
  return {
    window: { start: '2026-11-09T00:00:00Z', end: '2026-11-10T00:00:00Z' },
    previous_window: {
      start: '2026-11-08T00:00:00Z',
      end: '2026-11-09T00:00:00Z',
    },
    current: {
      visitors,
      sessions: visitors,
      page_views: visitors,
      bounce_rate: 40,
    },
    previous: { visitors: 10, sessions: 10, page_views: 10, bounce_rate: 40 },
    returning_visitors: 0,
  }
}

const hourly: EventTimeline[] = [{ date: '2026-11-09T10:00:00Z', count: 4 }]

function renderAsk({
  data = summary(138) as OverviewSummaryResponse | undefined,
  summaryPending = false,
  /** `null`: the chart's request has not answered. */
  chart = hourly as EventTimeline[] | null,
  breakdown = () =>
    jsonResponse({ items: [{ value: 'Search', count: 90 }] }) as
      Response | Promise<Response>,
} = {}) {
  mockApi({ 'GET /projects/7/events/properties/breakdown': breakdown })
  const opened: OpenOptions[] = []
  const client = new QueryClient({
    defaultOptions: { queries: { retry: false } },
  })
  const wrapper = ({ children }: { children: ReactNode }) => (
    <QueryClientProvider client={client}>
      <AiAssistantContext.Provider
        value={
          {
            open: (options: OpenOptions) => opened.push(options),
          } as unknown as AiAssistantValue
        }
      >
        {children}
      </AiAssistantContext.Provider>
    </QueryClientProvider>
  )
  const view = renderHook(
    () =>
      useOverviewAskAi({
        project,
        startDate: new Date('2026-11-09T00:00:00Z'),
        endDate: new Date('2026-11-10T00:00:00Z'),
        environment: undefined,
        filter: '24hours',
        summary: data,
        summaryPending,
        hourly: chart ?? undefined,
        hourlyPending: false,
        metric: 'visitors',
      }),
    { wrapper }
  )
  const ask = () => {
    act(() => view.result.current())
    return opened[opened.length - 1]
  }
  return { ask }
}

/** Let the breakdown requests answer (or not). */
const settle = () => new Promise((resolve) => setTimeout(resolve, 50))

test('with every number loaded, the chat starts from them', async () => {
  const { ask } = renderAsk()
  await waitFor(() =>
    expect(ask().context?.startPrompt).toContain('top_channels')
  )
  const options = ask()
  expect(options.projectId).toBe(7)
  expect(options.context?.contextType).toBe('project')
  expect(options.context?.projectSlug).toBe('demo')
  expect(options.context?.startPrompt).toContain('"Search"')
  // Hourly distinct visitors do not add up to daily distinct visitors.
  expect(options.context?.startPrompt).not.toContain('daily_visitors')
})

test('while the chart loads it still opens, with the range question and no numbers', async () => {
  const { ask } = renderAsk({ chart: null })
  await settle()
  const prompt = ask().context?.startPrompt ?? ''
  expect(prompt).toContain(
    "Summarise how Demo's traffic and conversions are doing in the last 24 hours"
  )
  expect(prompt).not.toContain('top_channels')
})

test('while the summary still shows the previous window it sends no numbers', async () => {
  const { ask } = renderAsk({ summaryPending: true })
  await settle()
  expect(ask().context?.startPrompt).not.toContain('top_channels')
})

test('while channels and countries load it sends no numbers', async () => {
  const { ask } = renderAsk({ breakdown: () => new Promise(() => {}) })
  await settle()
  expect(ask().context?.startPrompt).toContain('Summarise how Demo')
})

test('a range nobody visited asks the range question', async () => {
  const { ask } = renderAsk({ data: summary(0) })
  await settle()
  expect(ask().context?.startPrompt).toContain('Summarise how Demo')
})
