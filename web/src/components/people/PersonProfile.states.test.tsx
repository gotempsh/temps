// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { expect, test } from 'bun:test'
import { renderToStaticMarkup } from 'react-dom/server'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { MemoryRouter } from 'react-router'
import {
  getAnalyticsPersonOptions,
  getAnalyticsPersonTimelineInfiniteOptions,
} from '@/api/client/@tanstack/react-query.gen'
import type {
  PersonProfile as Profile,
  ProjectResponse,
  TimelineResponse,
} from '@/api/client/types.gen'
import { PersonProfile } from './PersonProfile'
import { personSelector } from './person-timeline'
import { PersonTimeline } from './PersonTimeline'

const project = { id: 4, slug: 'shop' } as ProjectResponse
const NOW = Date.parse('2026-12-07T12:00:00Z')

function client() {
  return new QueryClient({
    defaultOptions: {
      queries: { retry: false, retryOnMount: false, staleTime: Infinity },
    },
  })
}

function profileKey(query: { user_id?: string; visitor_id?: number }) {
  return getAnalyticsPersonOptions({ path: { project_id: 4 }, query }).queryKey
}

function wrap(c: QueryClient, url: string, node: React.ReactNode) {
  return renderToStaticMarkup(
    <QueryClientProvider client={c}>
      <MemoryRouter initialEntries={[url]}>{node}</MemoryRouter>
    </QueryClientProvider>
  )
}

const touch = {
  visitor_id: 3,
  first_seen: '2026-11-01T10:00:00Z',
  channel: 'Organic search',
  referrer_hostname: 'search.example',
}

function profile(over: Partial<Profile['person']> = {}): Profile {
  return {
    person: {
      visitor_id: 3,
      first_seen: '2026-11-01T10:00:00Z',
      last_seen: '2026-12-01T10:00:00Z',
      visitor_count: 1,
      ...over,
    },
    devices: [
      {
        visitor_id: 3,
        label: 'Chrome on macOS',
        first_seen: '2026-11-01T10:00:00Z',
        last_seen: '2026-12-01T10:00:00Z',
      },
    ],
    devices_truncated: false,
    first_touch: touch,
    traits: { plan: 'pro' },
  }
}

test('the selector comes from the query string', () => {
  expect(personSelector(new URLSearchParams('user_id=a%2Fb'))).toEqual({
    user_id: 'a/b',
  })
  expect(personSelector(new URLSearchParams('visitor_id=8'))).toEqual({
    visitor_id: 8,
  })
  expect(personSelector(new URLSearchParams('visitor_id=-1'))).toBeNull()
  expect(personSelector(new URLSearchParams(''))).toBeNull()
})

test('an anonymous visitor is shown as anonymous with its device and first touch', () => {
  const c = client()
  c.setQueryData(profileKey({ visitor_id: 3 }), profile())
  const html = wrap(c, '/?visitor_id=3', <PersonProfile project={project} />)
  expect(html).toContain('Anonymous visitor')
  expect(html).toContain('Anonymous')
  expect(html).toContain('Chrome on macOS')
  expect(html).toContain('/projects/shop/analytics/visitors/3')
  expect(html).toContain('Organic search')
  expect(html).toContain('Unlink device')
})

test('an identified person shows their user id and the delete menu', () => {
  const c = client()
  c.setQueryData(
    profileKey({ user_id: 'u-1' }),
    profile({ user_id: 'u-1', email: 'ada@example.com', visitor_id: null })
  )
  const html = wrap(c, '/?user_id=u-1', <PersonProfile project={project} />)
  expect(html).toContain('ada@example.com')
  expect(html).toContain('Identified')
  expect(html).toContain('u-1')
  expect(html).toContain('Person actions')
})

test('a person that is gone points to the deletion requests', () => {
  const c = client()
  c.getQueryCache()
    .build(c, { queryKey: profileKey({ user_id: 'gone' }) })
    .setState({
      status: 'error',
      error: { status: 404, detail: 'No person' } as unknown as Error,
      fetchStatus: 'idle',
    })
  const html = wrap(c, '/?user_id=gone', <PersonProfile project={project} />)
  expect(html).toContain('This person is no longer here')
  expect(html).toContain('/projects/shop/analytics/people/deletions')
})

test('the timeline names the sources it cannot show', () => {
  const c = client()
  const request = {
    path: { project_id: 4 },
    query: {
      user_id: 'u-1',
      start: new Date(NOW - 90 * 86_400_000).toISOString(),
      limit: 50,
    },
  }
  const timeline: TimelineResponse = {
    first_touch: touch,
    person: profile({ user_id: 'u-1' }).person,
    items: [
      {
        at: '2026-12-01T10:00:00Z',
        kind: 'conversion',
        detail: {
          type: 'conversion',
          event_id: 5,
          goal_id: 1,
          goal_name: 'Signup',
        },
        device: { visitor_id: 3, label: 'Chrome on macOS' },
      },
    ],
    unavailable_sources: [{ kind: 'revenue', reason: 'no payment provider' }],
    window_start: request.query.start,
    window_end: '2026-12-07T12:00:00Z',
  }
  c.setQueryData(getAnalyticsPersonTimelineInfiniteOptions(request).queryKey, {
    pages: [timeline],
    pageParams: [request],
  })
  const html = wrap(
    c,
    '/',
    <PersonTimeline
      project={project}
      selector={{ user_id: 'u-1' }}
      multipleDevices={false}
      now={NOW}
    />
  )
  expect(html).toContain('Converted on Signup')
  expect(html).toContain('Not shown: payment (no payment provider)')
  expect(html).not.toContain('Load older')
})
