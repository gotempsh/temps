// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterEach, expect, test } from 'bun:test'
import { cleanup, render, waitFor, within } from '@testing-library/react'
import { MemoryRouter } from 'react-router'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { installBrowserWindow } from '@/test/dom'
import { jsonResponse, mockApi } from '@/test/fetch-mock'
import { VaultAccessLog } from './VaultAccessLog'

installBrowserWindow()
afterEach(cleanup)

function view(
  props: Parameters<typeof VaultAccessLog>[0],
  entry = '/vault/vaults/vault_1?tab=access-log',
  client = new QueryClient({
    defaultOptions: { queries: { retry: false } },
  })
) {
  return render(
    <QueryClientProvider client={client}>
      <MemoryRouter initialEntries={[entry]}>
        <VaultAccessLog {...props} />
      </MemoryRouter>
    </QueryClientProvider>
  )
}

const refused = {
  event_id: 'evt-2',
  at: new Date().toISOString(),
  action: 'proxy.deny',
  outcome: 'denied',
  consumer_id: 'consumer_sandbox_42',
  sandbox_id: 'sbx_fixture',
  sandbox_name: 'Agent box',
  method: 'DELETE',
  host: 'api.example.com:443',
  path: '/v1/admin',
  detail: { reason: 'no rule allows DELETE /v1/admin' },
}

test('a vault lists its requests with the sandbox, outcome and reason', async () => {
  const queries: URLSearchParams[] = []
  const api = mockApi({
    'GET /vault-access-events': (request) => {
      queries.push(new URL(request.url).searchParams)
      return jsonResponse({
        items: [refused],
        total: 1,
        page: 1,
        page_size: 20,
      })
    },
  })
  const page = view(
    { vaultId: 'vault_1' },
    '/vault/vaults/vault_1?tab=access-log&log_outcome=denied'
  )
  await waitFor(() =>
    expect(page.getByText('DELETE api.example.com/v1/admin')).toBeTruthy()
  )
  expect(page.getByText('no rule allows DELETE /v1/admin')).toBeTruthy()
  expect(within(page.getByRole('table')).getByText('Refused')).toBeTruthy()
  expect(
    page.getByText('Sandboxes on worker nodes are not logged yet.')
  ).toBeTruthy()
  // In its column and, for narrow screens, in the request's own line.
  const links = page.getAllByRole('link', { name: 'Agent box' })
  expect(links).toHaveLength(2)
  for (const link of links) {
    expect(link.getAttribute('href')).toBe(
      '/sandboxes/sbx_fixture?tab=access-log'
    )
  }
  expect(queries[0].get('vault_id')).toBe('vault_1')
  expect(queries[0].get('outcome')).toBe('denied')
  expect(queries[0].get('page_size')).toBe('20')
  expect(queries[0].get('since')).toBeTruthy()
  api.restore()
})

test('a request through an agent key is named by the key and who issued it', async () => {
  const api = mockApi({
    'GET /vault-access-events': () =>
      jsonResponse({
        items: [
          {
            ...refused,
            event_id: 'evt-agent',
            consumer_id: 'consumer_api_key_77',
            sandbox_id: null,
            sandbox_name: null,
            api_key_name: 'laptop agent',
            api_key_issuer_name: 'Log user',
          },
        ],
        total: 1,
        page: 1,
        page_size: 20,
      }),
  })
  const page = view({ vaultId: 'vault_1' })
  await waitFor(() =>
    expect(page.getAllByText('laptop agent').length).toBeGreaterThan(0)
  )
  expect(
    page.getAllByText(/agent key, issued by Log user/).length
  ).toBeGreaterThan(0)
  expect(page.queryByText('consumer_api_key_77')).toBeNull()
  expect(page.queryByRole('link', { name: 'laptop agent' })).toBeNull()
  api.restore()
})

test('an empty log says what will appear', async () => {
  const api = mockApi({
    'GET /vault-access-events': () =>
      jsonResponse({
        items: [],
        total: 0,
        page: 1,
        page_size: 20,
        coverage: { recorded: true, reason: null },
      }),
  })
  const page = view({ sandboxId: 'sbx_fixture' })
  await waitFor(() => expect(page.getByText('No requests yet')).toBeTruthy())
  api.restore()
})

test('a sandbox on a worker node says plainly that it is not logged, and asks nothing', async () => {
  const api = mockApi({})
  const page = view({ sandboxId: 'sbx_fixture', workerNode: 'worker-1' })
  expect(page.getByText('Not logged yet on worker nodes')).toBeTruthy()
  expect(page.getByText(/runs on worker-1/)).toBeTruthy()
  await new Promise((resolve) => setTimeout(resolve, 20))
  expect(api.calls).toHaveLength(0)
  api.restore()
})

test('a sandbox the server reports as not recorded says so instead of an empty log', async () => {
  const api = mockApi({
    'GET /vault-access-events': () =>
      jsonResponse({
        items: [],
        total: 0,
        page: 1,
        page_size: 20,
        coverage: {
          recorded: false,
          reason: 'This sandbox runs on a worker node.',
        },
      }),
  })
  const page = view({ sandboxId: 'sbx_fixture' })
  await waitFor(() => expect(page.getByText('Requests not recorded')).toBeTruthy())
  expect(page.getByText('This sandbox runs on a worker node.')).toBeTruthy()
  expect(page.queryByText('No requests yet')).toBeNull()
  api.restore()
})

test('a failed refresh keeps the loaded rows and says the refresh failed', async () => {
  let fail = false
  const api = mockApi({
    'GET /vault-access-events': () =>
      fail
        ? jsonResponse({ title: 'Unavailable' }, 500)
        : jsonResponse({ items: [refused], total: 1, page: 1, page_size: 20 }),
  })
  const client = new QueryClient({
    defaultOptions: { queries: { retry: false } },
  })
  const page = view({ vaultId: 'vault_1' }, undefined, client)
  await waitFor(() =>
    expect(page.getByText('DELETE api.example.com/v1/admin')).toBeTruthy()
  )
  fail = true
  await client.refetchQueries()
  await waitFor(() =>
    expect(page.getByText('Could not refresh the access log')).toBeTruthy()
  )
  expect(page.getByText('DELETE api.example.com/v1/admin')).toBeTruthy()
  expect(page.getByRole('button', { name: 'Retry' })).toBeTruthy()
  api.restore()
})

test('on a sandbox page each request names its vault even where that column is hidden', async () => {
  const api = mockApi({
    'GET /vault-access-events': () =>
      jsonResponse({
        items: [{ ...refused, vault_id: 'vault_1', vault_name: 'Team vault' }],
        total: 1,
        page: 1,
        page_size: 20,
      }),
  })
  const page = view(
    { sandboxId: 'sbx_fixture' },
    '/sandboxes/sbx_fixture?tab=access-log'
  )
  await waitFor(() =>
    expect(page.getByText('DELETE api.example.com/v1/admin')).toBeTruthy()
  )
  // Once in the request's own line (narrow screens), once in its column, and
  // a link to the vault's log in both.
  const links = page.getAllByRole('link', { name: 'Team vault' })
  expect(links).toHaveLength(2)
  for (const link of links) {
    expect(link.getAttribute('href')).toBe(
      '/vault/vaults/vault_1?tab=access-log'
    )
  }
  api.restore()
})
