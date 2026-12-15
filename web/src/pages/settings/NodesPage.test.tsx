// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { expect, test } from 'bun:test'
import { renderToStaticMarkup } from 'react-dom/server'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import type { QueryKey } from '@tanstack/react-query'
import { MemoryRouter } from 'react-router'
import { BreadcrumbProvider } from '@/contexts/BreadcrumbContext'
import { adminListNodesOptions } from '@/api/client/@tanstack/react-query.gen'
import { NodesPage } from './NodesPage'

const refused = {
  title: 'Forbidden',
  status: 403,
  detail: 'Requires settings:read permission',
}

function createClient() {
  return new QueryClient({
    defaultOptions: {
      queries: { retry: false, retryOnMount: false, staleTime: Infinity },
    },
  })
}

function fail(client: QueryClient, queryKey: QueryKey, error: unknown) {
  client
    .getQueryCache()
    .build(client, { queryKey })
    .setState({ status: 'error', error: error as Error, fetchStatus: 'idle' })
}

function render(client: QueryClient) {
  return renderToStaticMarkup(
    <QueryClientProvider client={client}>
      <MemoryRouter>
        <BreadcrumbProvider>
          <NodesPage />
        </BreadcrumbProvider>
      </MemoryRouter>
    </QueryClientProvider>
  )
}

const nodesKey = adminListNodesOptions().queryKey

test('a refused node list keeps the page heading and explains the refusal', () => {
  const client = createClient()
  fail(client, nodesKey, refused)
  const html = render(client)
  expect(html).toMatch(/<h[12][^>]*>Worker nodes<\/h[12]>/)
  expect(html).toContain('Worker nodes: access denied')
  expect(html).toContain('Requires settings:read permission')
  expect(html).not.toContain('Failed to load worker nodes')
  // A refused read is refused again on replay, so no Retry is offered.
  expect(html).not.toContain('Retry')
  client.clear()
})

test('a worker that takes no deployments says why to screen readers too', () => {
  const client = createClient()
  const message = 'worker-a has almost no free disk; free some space'
  client.setQueryData(nodesKey, {
    nodes: [
      {
        id: 2,
        name: 'worker-a',
        role: 'worker',
        status: 'active',
        address: '10.0.0.2',
        private_address: '10.0.0.2',
        created_at: '2026-01-01T00:00:00Z',
        last_heartbeat: '2026-01-01T00:00:00Z',
        capacity: {},
        labels: {},
        build_limits: {},
        public_ingress_enabled: false,
        public_ingress_unsupported_reasons: [],
        build_limits_revision: '0',
        public_ingress_effective_lease_secs: 60,
        placement_block: { code: 'NodeDiskFull', message },
      },
    ],
    total: 1,
  })
  const html = render(client)
  expect(html).toContain('No deployments')
  // The name is a real link to the node's page, where the reason is an
  // alert: keyboard users reach it without the row's click.
  expect(html).toMatch(/<a [^>]*href="\/settings\/nodes\/2"[^>]*>.*worker-a/)
  expect(html).toContain(`<span class="sr-only">: ${message}</span>`)
  client.clear()
})
