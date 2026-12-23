// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { expect, test } from 'bun:test'
import { renderToStaticMarkup } from 'react-dom/server'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { MemoryRouter } from 'react-router'
import { explainFunnelDropOffOptions } from '@/api/client/@tanstack/react-query.gen'
import type { DropOffResponse, ProjectResponse } from '@/api/client/types.gen'
import { FunnelDropOffPanel } from './FunnelDropOffPanel'
import { FunnelVisualization } from './FunnelVisualization'
import { clampToDays } from './funnel-drop-off'

const project = { id: 4, slug: 'shop' } as ProjectResponse
const key = explainFunnelDropOffOptions({
  path: { project_id: 4, funnel_id: 3 },
  query: { step: 2, start: undefined, end: undefined },
}).queryKey

function client() {
  return new QueryClient({
    defaultOptions: {
      queries: { retry: false, retryOnMount: false, staleTime: Infinity },
    },
  })
}

function render(c: QueryClient, node: React.ReactNode) {
  return renderToStaticMarkup(
    <QueryClientProvider client={c}>
      <MemoryRouter>{node}</MemoryRouter>
    </QueryClientProvider>
  )
}

const panel = (
  <FunnelDropOffPanel
    project={project}
    funnelId={3}
    step={2}
    onClose={() => {}}
  />
)

function response(over: Partial<DropOffResponse> = {}): DropOffResponse {
  return {
    project_id: 4,
    funnel_id: 3,
    funnel_name: 'Checkout',
    step: 2,
    step_name: 'Pricing',
    next_step_name: 'Signup',
    window_start: '2026-11-07T00:00:00Z',
    window_end: '2026-12-07T00:00:00Z',
    reached: 1240,
    continued: 410,
    dropped: 830,
    sampled_continued: 410,
    sampled_dropped: 830,
    findings: ['830 of 1,240 sessions stopped at Pricing.'],
    errors: [
      {
        error_group_id: 12,
        title: 'TypeError: plan is undefined',
        api_path: '/projects/4/error-groups/12',
        dropped_sessions: 120,
        continued_sessions: 4,
        dropped_share: 0.145,
        continued_share: 0.01,
        difference: 0.135,
      },
    ],
    latency: null,
    browsers: [
      {
        value: 'Safari',
        continued_share: 0.2,
        dropped_share: 0.5,
        difference: 0.3,
      },
    ],
    devices: [],
    replays: {
      continued: [],
      dropped: [
        { id: 41, visitor_id: 12, session_replay_id: 'rec-abcdef123456' },
      ],
    },
    unavailable: [
      { section: 'latency', reason: 'Request logs are stored in ClickHouse.' },
    ],
    ...over,
  }
}

test('the drop-off names the steps, counts, errors and replays', () => {
  const c = client()
  c.setQueryData(key, response())
  const html = render(c, panel)
  expect(html).toContain('Step 2 → 3: Pricing → Signup')
  expect(html).toContain('1,240 reached · 410 continued · 830 left')
  expect(html).toContain('830 of 1,240 sessions stopped at Pricing.')
  expect(html).toContain('/projects/shop/errors/12')
  expect(html).toContain('Request logs are stored in ClickHouse.')
  expect(html).toContain('Safari')
  expect(html).toContain(
    '/projects/shop/analytics/visitors/12/session-replay/41'
  )
})

test('a refused drop-off names what failed', () => {
  const c = client()
  c.getQueryCache()
    .build(c, { queryKey: key })
    .setState({
      status: 'error',
      error: {
        status: 400,
        detail: 'step must be between 1 and 2',
      } as unknown as Error,
      fetchStatus: 'idle',
    })
  const html = render(c, panel)
  expect(html).toContain('Drop-off unavailable')
  expect(html).toContain('HTTP 400')
})

test('each step but the last can explain its drop-off', () => {
  const steps = ['Cart', 'Pricing', 'Signup'].map((name, i) => ({
    step_id: i + 1,
    step_order: i + 1,
    step_name: name,
    completions: 100 - i * 30,
    conversion_rate: 0,
    drop_off_rate: 0,
    average_time_to_complete_seconds: 0,
  }))
  const html = render(
    client(),
    <FunnelVisualization
      totalEntries={100}
      stepConversions={steps}
      conversionRate={40}
      averageCompletionTime={0}
      onExplainDropOff={() => {}}
    />
  )
  expect(html.match(/Explain drop-off/g)?.length).toBe(2)
})

test('the range is clamped to the last 90 days', () => {
  const to = new Date('2026-12-07T00:00:00Z')
  const long = clampToDays(new Date('2026-01-01T00:00:00Z'), to, 90)
  expect(long.clamped).toBe(true)
  expect(long.start).toBe('2026-09-08T00:00:00.000Z')
  expect(long.days).toBe(90)
  const short = clampToDays(new Date('2026-11-30T00:00:00Z'), to, 90)
  expect(short).toMatchObject({ clamped: false, days: 7 })
})
