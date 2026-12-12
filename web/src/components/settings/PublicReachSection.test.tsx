// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { expect, test } from 'bun:test'
import { renderToStaticMarkup } from 'react-dom/server'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import type { PublicReachStatus } from '@/api/client'
import { getPublicReachQueryKey } from '@/api/client/@tanstack/react-query.gen'
import { PublicReachSection } from './PublicReachSection'

function newClient() {
  return new QueryClient({
    defaultOptions: {
      queries: { retry: false, retryOnMount: false, staleTime: Infinity },
    },
  })
}

function renderWith(client: QueryClient) {
  const html = renderToStaticMarkup(
    <QueryClientProvider client={client}>
      <PublicReachSection />
    </QueryClientProvider>
  )
  client.clear()
  return html
}

function render(status: PublicReachStatus) {
  const client = newClient()
  client.setQueryData(getPublicReachQueryKey(), status)
  return renderWith(client)
}

function renderRefused(error: unknown) {
  const client = newClient()
  client
    .getQueryCache()
    .build(client, { queryKey: getPublicReachQueryKey() })
    .setState({ status: 'error', error: error as Error, fetchStatus: 'idle' })
  return renderWith(client)
}

test('without an observer the section onboards with an example and the URL field', () => {
  const html = render({
    configured: false,
    reason: 'no reachability observer is configured',
    setup_path: '/settings#public-reach',
    observer_url: null,
    last_measurement: null,
  })
  expect(html).toContain('id="public-reach"')
  expect(html).toContain('No reachability observer is configured')
  expect(html).toContain('port 80 reachable, port 443 refused')
  expect(html).toContain('Observer URL')
  expect(html).toContain('Measure now')
  // The button is visible but explains why it cannot run.
  expect(html).toMatch(
    /<button[^>]*disabled=""[^>]*title="no reachability observer/
  )
})

test('a split proxy says why it cannot measure', () => {
  const html = render({
    configured: false,
    reason: 'this process does not run the proxy that serves ports 80 and 443',
    setup_path: '/settings#public-reach',
    observer_url: 'https://observer.example.com/',
    last_measurement: null,
  })
  expect(html).toContain('Reachability cannot be measured here')
  expect(html).toContain('does not run the proxy')
})

test('a measurement lists each port with what it means', () => {
  const html = render({
    configured: true,
    reason: null,
    setup_path: null,
    observer_url: 'https://observer.example.com/',
    last_measurement: {
      measured_at: '2026-12-10T10:00:00Z',
      measured: true,
      reason: null,
      ports: [
        {
          port: 80,
          state: 'reachable',
          outcome: 'reachable',
          detail: 'The internet reaches this server on port 80.',
        },
        {
          port: 443,
          state: 'not_reachable',
          outcome: 'refused',
          detail: 'Connections to port 443 were refused.',
        },
      ],
    },
  })
  expect(html).toContain('Port 80 reachable')
  expect(html).toContain('Port 443 not reachable')
  expect(html).toContain('Connections to port 443 were refused.')
  expect(html).not.toContain('No reachability observer')
})

test('an unmeasured result shows its reason and never a port as reachable', () => {
  const html = render({
    configured: true,
    reason: null,
    setup_path: null,
    observer_url: 'https://observer.example.com/',
    last_measurement: {
      measured_at: '2026-12-10T10:00:00Z',
      measured: false,
      reason: 'The reachability observer is rate limiting this server',
      ports: [
        { port: 80, state: 'unmeasured', outcome: null, detail: 'x' },
        { port: 443, state: 'unmeasured', outcome: null, detail: 'x' },
      ],
    },
  })
  expect(html).toContain('rate limiting this server')
  expect(html).toContain('Port 80 not measured')
  expect(html).not.toContain('Port 80 reachable')
})

test('a role that cannot read settings is told so and gets no controls', () => {
  const html = renderRefused({
    title: 'Forbidden',
    status: 403,
    detail: 'Requires settings:read permission',
  })
  expect(html).toContain('Public reachability: access denied')
  expect(html).not.toContain('<form')
  expect(html).not.toContain('Measure now')
  expect(html).not.toContain('Retry')
})

test('an older server without the route shows nothing broken', () => {
  const html = renderRefused({ title: 'Not Found', status: 404 })
  expect(html).toContain('Public reachability')
  expect(html).not.toContain('unavailable')
  expect(html).not.toContain('Measure now')
})

test('a failed refresh keeps the last result and says it is stale', () => {
  const client = newClient()
  const cached: PublicReachStatus = {
    configured: true,
    reason: null,
    setup_path: null,
    observer_url: 'https://observer.example.com/',
    last_measurement: {
      measured_at: '2026-12-10T10:00:00Z',
      measured: true,
      reason: null,
      ports: [
        { port: 80, state: 'reachable', outcome: 'reachable', detail: 'ok' },
        { port: 443, state: 'reachable', outcome: 'reachable', detail: 'ok' },
      ],
    },
  }
  client
    .getQueryCache()
    .build(client, { queryKey: getPublicReachQueryKey() })
    .setState({
      status: 'error',
      data: cached,
      dataUpdatedAt: Date.now(),
      error: {
        title: 'Internal Server Error',
        status: 500,
      } as unknown as Error,
      fetchStatus: 'idle',
    })
  const html = renderWith(client)
  expect(html).toContain('Public reachability unavailable')
  expect(html).toContain('Showing last-known data')
  expect(html).toContain('Retry')
  expect(html).toContain('Port 80 reachable')
  expect(html).toContain('Observer URL')
})
