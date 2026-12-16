// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { expect, test } from 'bun:test'
import { renderToStaticMarkup } from 'react-dom/server'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { MemoryRouter } from 'react-router'
import { searchAnalyticsPersonsOptions } from '@/api/client/@tanstack/react-query.gen'
import type {
  PersonSearchResponse,
  ProjectResponse,
} from '@/api/client/types.gen'
import { PeopleList } from './PeopleList'

const project = { id: 4, slug: 'shop' } as ProjectResponse

function client() {
  return new QueryClient({
    defaultOptions: {
      queries: { retry: false, retryOnMount: false, staleTime: Infinity },
    },
  })
}

function searchKey(q: string) {
  return searchAnalyticsPersonsOptions({
    path: { project_id: 4 },
    query: { q, field: 'any', page: 1, page_size: 20 },
  }).queryKey
}

function render(c: QueryClient, url = '/') {
  return renderToStaticMarkup(
    <QueryClientProvider client={c}>
      <MemoryRouter initialEntries={[url]}>
        <PeopleList project={project} />
      </MemoryRouter>
    </QueryClientProvider>
  )
}

function result(
  over: Partial<PersonSearchResponse> = {}
): PersonSearchResponse {
  return {
    page: 1,
    page_size: 20,
    total: 1,
    total_pages: 1,
    truncated: false,
    persons: [
      {
        user_id: 'u-1',
        email: 'ada@example.com',
        plan: 'pro',
        first_seen: '2026-11-01T10:00:00Z',
        last_seen: '2026-12-01T10:00:00Z',
        visitor_count: 2,
      },
    ],
    ...over,
  }
}

test('without a query the page asks for one and links to identity setup', () => {
  const html = render(client())
  expect(html).toContain('Find a person')
  expect(html).toContain('Search by email, user ID, name, plan or customer ID.')
  // An email matches whole, not by its start, and the hint says so.
  expect(html).toContain('placeholder="Full email, user ID or name"')
  expect(html).toContain('/projects/shop/analytics/settings#identify-users')
  expect(html).toContain('Deletion requests')
})

test('a search shows each person with a link to the profile', () => {
  const c = client()
  c.setQueryData(searchKey('ada'), result())
  const html = render(c, '/?q=ada')
  expect(html).toContain('ada@example.com')
  expect(html).toContain('/projects/shop/analytics/people/person?user_id=u-1')
  expect(html).toContain('1 matching')
})

test('no match offers to clear the search', () => {
  const c = client()
  c.setQueryData(searchKey('nobody'), result({ persons: [], total: 0 }))
  const html = render(c, '/?q=nobody')
  expect(html).toContain('No one matches ‘nobody’')
  expect(html).toContain('Clear search')
})

test('a truncated search says how to reach the rest', () => {
  const c = client()
  c.setQueryData(searchKey('a'), result({ truncated: true }))
  const html = render(c, '/?q=a')
  expect(html).toContain('More than 5,000 visitors matched.')
})

test('a refused search names what failed', () => {
  const c = client()
  c.getQueryCache()
    .build(c, { queryKey: searchKey('ada') })
    .setState({
      status: 'error',
      error: {
        title: 'Forbidden',
        status: 403,
        detail: 'Requires analytics:read',
      } as unknown as Error,
      fetchStatus: 'idle',
    })
  const html = render(c, '/?q=ada')
  expect(html).toContain('People')
  expect(html).toContain('Requires analytics:read')
  expect(html).not.toContain('Find a person')
})
