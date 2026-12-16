// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { expect, test } from 'bun:test'
import { renderToStaticMarkup } from 'react-dom/server'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { MemoryRouter } from 'react-router'
import { getIncidentImpactOptions } from '@/api/client/@tanstack/react-query.gen'
import type {
  IncidentImpactResponse,
  IncidentMetric,
  ProjectResponse,
} from '@/api/client/types.gen'
import { IncidentImpact } from './IncidentImpact'
import {
  baselineWeeksLabel,
  incidentParams,
  shortfallLine,
} from './incident-impact-params'

const project = { id: 4, slug: 'shop' } as ProjectResponse
const URL = '/?source=alarm&id=7'

function client() {
  return new QueryClient({
    defaultOptions: {
      queries: { retry: false, retryOnMount: false, staleTime: Infinity },
    },
  })
}

const key = getIncidentImpactOptions({
  path: { project_id: 4 },
  query: { source: 'alarm', id: 7 },
}).queryKey

function render(c: QueryClient, url = URL) {
  return renderToStaticMarkup(
    <QueryClientProvider client={c}>
      <MemoryRouter initialEntries={[url]}>
        <IncidentImpact project={project} />
      </MemoryRouter>
    </QueryClientProvider>
  )
}

function metric(over: Partial<IncidentMetric> = {}): IncidentMetric {
  return {
    metric: 'visitors',
    unit: 'visitors',
    during: 80,
    baseline: [
      { weeks_ago: 1, value: 200, start: '', end: '' },
      { weeks_ago: 2, value: 210, start: '', end: '' },
    ],
    baseline_mean: 205,
    baseline_min: 200,
    baseline_max: 210,
    change: -125,
    relative_change: -0.61,
    estimated_shortfall: 125,
    verdict: 'below_normal',
    verdict_reason: 'Below every one of the last 2 weeks.',
    ...over,
  }
}

function response(
  over: Partial<IncidentImpactResponse> = {}
): IncidentImpactResponse {
  return {
    project_id: 4,
    baseline_weeks: 2,
    window_minutes: 95,
    method: 'Same weekday and hours in each earlier week.',
    incident: {
      label: 'Checkout API down',
      ongoing: false,
      source: 'alarm',
      id: 7,
      start: '2026-12-07T10:00:00Z',
      end: '2026-12-07T11:35:00Z',
    },
    metrics: [metric()],
    unavailable: [
      { metric: 'revenue', reason: 'No revenue events in this project.' },
    ],
    ...over,
  }
}

test('a resolved incident shows each metric against its usual value', () => {
  const c = client()
  c.setQueryData(key, response())
  const html = render(c)
  expect(html).toContain('Checkout API down')
  expect(html).toContain('Resolved')
  expect(html).toContain('1 h 35 min')
  expect(html).toContain('2 earlier weeks')
  expect(html).toContain('role="img"')
  expect(html).toContain('usually 205')
  expect(html).toContain('≈ 125 fewer than usual')
  expect(html).toContain('Below every one of the last 2 weeks.')
  expect(html).toContain('Revenue during the incident')
})

test('a metric with no earlier weeks draws no bars to compare', () => {
  const c = client()
  c.setQueryData(
    key,
    response({
      metrics: [
        metric({
          baseline: [],
          baseline_mean: null,
          verdict: 'not_enough_data',
          verdict_reason:
            'Only 0 earlier week(s) at the same weekday and hour to compare with; 2 are needed',
        }),
      ],
    })
  )
  const html = render(c)
  expect(html).toContain('Only 0 earlier week(s)')
  expect(html).not.toContain('role="img"')
})

test('a metric without enough earlier weeks shows no usual value or shortfall', () => {
  const c = client()
  c.setQueryData(
    key,
    response({
      baseline_weeks: 1,
      metrics: [
        metric({
          during: 12,
          baseline: [{ weeks_ago: 1, value: 88, start: '', end: '' }],
          baseline_mean: 88,
          baseline_min: 88,
          baseline_max: 88,
          change: -76,
          relative_change: -0.86,
          estimated_shortfall: 76,
          verdict: 'not_enough_data',
          verdict_reason:
            'Only 1 earlier week(s) at the same weekday and hour to compare with; 2 are needed',
        }),
      ],
    })
  )
  const html = render(c)
  expect(html).toContain('Only 1 earlier week(s)')
  expect(html).not.toContain('usually 88')
  expect(html).not.toContain('76 fewer than usual')
})

test('an ongoing incident says so', () => {
  const c = client()
  c.setQueryData(
    key,
    response({ incident: { ...response().incident, ongoing: true } })
  )
  expect(render(c)).toContain('Ongoing')
})

test('loading shows skeletons', () => {
  expect(render(client())).toContain('aria-busy')
})

test('an incident too short to measure says so', () => {
  const c = client()
  c.getQueryCache()
    .build(c, { queryKey: key })
    .setState({
      status: 'error',
      error: {
        status: 400,
        // The server's own wording (temps-insights incidents service).
        detail:
          'Invalid request for project 4: The incident window is 4 minutes (from 2026-12-07 10:55:47 UTC to 2026-12-07 11:00:07 UTC); at least 5 are needed',
      } as unknown as Error,
      fetchStatus: 'idle',
    })
  expect(render(c)).toContain(
    'This incident has lasted under 5 minutes, too short to measure yet.'
  )
})

test('another failure offers a retry', () => {
  const c = client()
  c.getQueryCache()
    .build(c, { queryKey: key })
    .setState({
      status: 'error',
      error: { status: 500, detail: 'boom' } as unknown as Error,
      fetchStatus: 'idle',
    })
  expect(render(c)).toContain('Incident impact')
  expect(render(c)).toContain('Retry')
})

test('no incident in the URL asks for one', () => {
  expect(render(client(), '/')).toContain('Pick an incident')
})

test('the URL names an alarm, an uptime incident or a window', () => {
  expect(incidentParams({ source: 'alarm', id: '7' })).toEqual({
    source: 'alarm',
    id: 7,
  })
  expect(incidentParams({ source: 'alarm', id: 'x' })).toBeNull()
  expect(
    incidentParams({
      source: 'window',
      start: '2026-12-07T10:00:00Z',
      end: '2026-12-07T09:00:00Z',
    })
  ).toBeNull()
})

test('revenue shortfalls read as money', () => {
  expect(
    shortfallLine(
      metric({
        metric: 'revenue',
        unit: 'minor_units',
        currency: 'USD',
        estimated_shortfall: 186000,
      })
    )
  ).toBe('≈ $1,860.00 less than usual')
  expect(shortfallLine(metric({ estimated_shortfall: -3 }))).toBe(
    '≈ 3 more than usual'
  )
})

test('the baseline fact counts earlier weeks in words', () => {
  expect(baselineWeeksLabel(0)).toBe('No earlier week yet')
  expect(baselineWeeksLabel(1)).toBe('1 earlier week')
  expect(baselineWeeksLabel(4)).toBe('4 earlier weeks')
})

test('a metric that failed to read shows the failure, not setup', () => {
  const c = client()
  c.setQueryData(
    key,
    response({
      unavailable: [
        {
          metric: 'conversions',
          reason: 'failed: Database error in project 4 while counting goals',
        },
      ],
    })
  )
  const html = render(c)
  expect(html).toContain('Conversions could not be measured')
  expect(html).toContain('Database error in project 4 while counting goals')
  expect(html).not.toContain('failed:')
})
