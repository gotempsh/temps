// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { expect, test } from 'bun:test'
import { renderToStaticMarkup } from 'react-dom/server'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { listReleaseImagesOptions } from '@/api/client/@tanstack/react-query.gen'
import { ReleaseImagesCard } from './ReleaseImagesCard'

const DIGEST = `sha256:${'a'.repeat(64)}`

function render(client: QueryClient) {
  return renderToStaticMarkup(
    <QueryClientProvider client={client}>
      <ReleaseImagesCard />
    </QueryClientProvider>
  )
}

function createClient() {
  return new QueryClient({
    defaultOptions: {
      queries: { retry: false, retryOnMount: false, staleTime: Infinity },
    },
  })
}

test('shows each image with its digest and what it is for', () => {
  const client = createClient()
  client.setQueryData(listReleaseImagesOptions().queryKey, {
    version: 'v1.0.0',
    images: [
      {
        reference: `example/db:18@${DIGEST}`,
        digest: DIGEST,
        used_as: 'service',
        purpose: 'The default database',
      },
    ],
  })
  const html = render(client)
  expect(html).toContain('Managed services')
  expect(html).toContain('example/db:18')
  expect(html).toContain(DIGEST)
  expect(html).toContain('The default database')
  expect(html).toContain('Copy list')
  expect(html).toContain('Release v1.0.0')
  client.clear()
})

test('a list kept after a failed refresh says so', () => {
  const client = createClient()
  client
    .getQueryCache()
    .build(client, { queryKey: listReleaseImagesOptions().queryKey })
    .setState({
      status: 'error',
      data: {
        version: 'v1.0.0',
        images: [
          {
            reference: `example/db:18@${DIGEST}`,
            digest: DIGEST,
            used_as: 'service',
            purpose: 'The default database',
          },
        ],
      },
      error: {
        title: 'Unavailable',
        status: 503,
        detail: 'The server is restarting',
      } as unknown as Error,
      fetchStatus: 'idle',
    })
  const html = render(client)
  expect(html).toContain('The server is restarting')
  expect(html).toContain('Release v1.0.0')
  expect(html).toContain('example/db:18')
  client.clear()
})

test('a refused read is reported, not shown as an empty list', () => {
  const client = createClient()
  client
    .getQueryCache()
    .build(client, { queryKey: listReleaseImagesOptions().queryKey })
    .setState({
      status: 'error',
      error: {
        title: 'Forbidden',
        status: 403,
        detail: 'Requires platform_info:read permission',
      } as unknown as Error,
      fetchStatus: 'idle',
    })
  const html = render(client)
  expect(html).toContain('Images of this release: access denied')
  expect(html).not.toContain('Copy list')
  client.clear()
})
