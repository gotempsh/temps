// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { expect, test } from 'bun:test'
import { renderToStaticMarkup } from 'react-dom/server'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import type { ControlPlaneReachStatus } from '@/api/client'
import { getControlPlaneReachQueryKey } from '@/api/client/@tanstack/react-query.gen'
import { ControlPlaneReachSummary } from './ControlPlaneReachSummary'

function render(reach: Partial<ControlPlaneReachStatus> | undefined) {
  const client = new QueryClient({
    defaultOptions: {
      queries: { retry: false, retryOnMount: false, staleTime: Infinity },
    },
  })
  if (reach) client.setQueryData(getControlPlaneReachQueryKey(), reach)
  const html = renderToStaticMarkup(
    <QueryClientProvider client={client}>
      <ControlPlaneReachSummary />
    </QueryClientProvider>
  )
  client.clear()
  return html
}

test('an address containers cannot use is a warning with the fix', () => {
  const html = render({
    api_url: 'http://localhost:8080/api',
    state: 'not_reachable',
    cause: 'address',
    reason:
      'Containers are given TEMPS_API_URL=http://localhost:8080/api. Inside a container that name is the container itself.',
    fix: 'Set the external URL under Settings to an address containers can reach.',
  })
  expect(html).toContain('http://localhost:8080/api')
  expect(html).toContain('Deployed apps cannot reach Temps')
  expect(html).toContain('Inside a container that name is the container itself')
  expect(html).toContain('Set the external URL under Settings')
})

test('a connection that opened says where it was tried from', () => {
  const html = render({
    api_url: 'https://temps.example.com/api',
    state: 'reachable',
    reason:
      'A connection from inside a running container to temps.example.com:443 opened.',
  })
  expect(html).toContain('https://temps.example.com/api')
  expect(html).toContain('A connection from inside a running container')
  expect(html).not.toContain('Deployed apps cannot reach Temps')
})

test('before anything is deployed it says nothing was checked, not that it works', () => {
  const html = render({
    api_url: 'https://temps.example.com/api',
    state: 'unknown',
    reason:
      'Not checked: no deployed container is running on this machine to try temps.example.com:443 from.',
  })
  expect(html).toContain('Not checked: no deployed container is running')
  expect(html).not.toContain('Deployed apps cannot reach Temps')
})

test('while the answer is loading it holds its place', () => {
  expect(render(undefined)).toContain('animate-pulse')
})

function renderFailed(error: object) {
  const client = new QueryClient({
    defaultOptions: {
      queries: { retry: false, retryOnMount: false, staleTime: Infinity },
    },
  })
  const query = client
    .getQueryCache()
    .build(client, { queryKey: getControlPlaneReachQueryKey() })
  query.setState({
    status: 'error',
    fetchStatus: 'idle',
    error: error as Error,
    errorUpdatedAt: Date.now(),
  })
  const html = renderToStaticMarkup(
    <QueryClientProvider client={client}>
      <ControlPlaneReachSummary />
    </QueryClientProvider>
  )
  client.clear()
  return html
}

test('a check that could not be read says so and offers to try again', () => {
  const html = renderFailed({ status: 503, title: 'Service Unavailable' })
  expect(html).toContain('Reach check for deployed apps unavailable')
  expect(html).toContain('Retry')
})

test('an older server without the check says nothing', () => {
  expect(renderFailed({ status: 404, title: 'Not Found' })).toBe('')
})
