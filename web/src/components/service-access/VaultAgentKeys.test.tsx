// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0
import { afterEach, expect, test } from 'bun:test'
import {
  cleanup,
  fireEvent,
  render,
  waitFor,
  within,
} from '@testing-library/react'
import { MemoryRouter } from 'react-router'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import type { AgentKeyResponse, AgentProxyStatus } from '@/api/client'
import { installBrowserWindow } from '@/test/dom'
import { jsonResponse, mockApi } from '@/test/fetch-mock'
import { VaultAgentKeys } from './VaultAgentKeys'

installBrowserWindow()
afterEach(cleanup)

const future = new Date(Date.now() + 30 * 24 * 60 * 60 * 1000).toISOString()

function agentKey(id: number, overrides: Partial<AgentKeyResponse> = {}) {
  return {
    id,
    name: `laptop-${id}`,
    key_prefix: `tkv_abc${id}`,
    vault_id: 'vault_fixture',
    bundle_id: 'bundle_fixture',
    bundle_name: 'Model access',
    active: true,
    expires_at: future,
    last_used_at: null,
    live_sessions: 0,
    created_at: '2026-01-01T00:00:00Z',
    ...overrides,
  } satisfies AgentKeyResponse
}

const listening: AgentProxyStatus = {
  enabled: true,
  listening: true,
  port: 7443,
  bind_address: '0.0.0.0',
  public_host: '',
  effective_host: 'temps.test',
}

function mount() {
  const client = new QueryClient({
    defaultOptions: { queries: { retry: false }, mutations: { retry: false } },
  })
  render(
    <QueryClientProvider client={client}>
      <MemoryRouter
        initialEntries={['/vault/vaults/vault_fixture?tab=agent-keys']}
      >
        <VaultAgentKeys vaultId="vault_fixture" />
      </MemoryRouter>
    </QueryClientProvider>
  )
  return client
}

test('lists the keys and revokes only the one confirmed', async () => {
  const keys = [agentKey(1, { live_sessions: 2 }), agentKey(2)]
  const deleted: string[] = []
  const api = mockApi({
    'GET /vault-agent/proxy': () => jsonResponse(listening),
    'GET /access-vaults/vault_fixture/agent-keys': () =>
      jsonResponse({ items: keys, total: keys.length, page: 1, page_size: 20 }),
    'DELETE /access-vaults/vault_fixture/agent-keys/1': (request) => {
      deleted.push(new URL(request.url).pathname)
      keys[0] = { ...keys[0], active: false, live_sessions: 0 }
      return new Response(null, { status: 204 })
    },
  })
  const client = mount()
  try {
    const ui = within(document.body)
    await waitFor(() => expect(ui.getByText('laptop-1')).toBeTruthy())
    expect(ui.getByText('laptop-2')).toBeTruthy()
    expect(ui.getByText('· 2 live')).toBeTruthy()
    // The proxy is listening, so no notice.
    expect(ui.queryByText('Agent proxy is off')).toBeNull()
    fireEvent.click(ui.getAllByRole('button', { name: 'Revoke' })[0])
    const dialog = within(ui.getByRole('alertdialog'))
    expect(dialog.getByText(/stops working now/)).toBeTruthy()
    expect(dialog.getByText(/Its 2 live sessions end/)).toBeTruthy()
    fireEvent.click(dialog.getByRole('button', { name: 'Revoke key' }))
    await waitFor(() => {
      expect(ui.queryByRole('alertdialog')).toBeNull()
      expect(ui.getAllByRole('button', { name: 'Revoke' })).toHaveLength(1)
    })
    expect(deleted).toEqual(['/api/access-vaults/vault_fixture/agent-keys/1'])
    expect(ui.getByText('Revoked')).toBeTruthy()
    expect(api.calls.filter((call) => call.method === 'DELETE')).toHaveLength(1)
  } finally {
    client.clear()
    api.restore()
  }
})

test('an empty vault offers to issue a key and says why the proxy refuses', async () => {
  const api = mockApi({
    'GET /vault-agent/proxy': () =>
      jsonResponse({
        ...listening,
        enabled: false,
        listening: false,
        reason: 'The agent proxy is off, so agent keys cannot start sessions.',
        setup_path: '/settings/vault-agent-proxy',
      }),
    'GET /access-vaults/vault_fixture/agent-keys': () =>
      jsonResponse({ items: [], total: 0, page: 1, page_size: 20 }),
  })
  const client = mount()
  try {
    const ui = within(document.body)
    await waitFor(() => expect(ui.getByText('No agent keys')).toBeTruthy())
    expect(
      ui.getByRole('link', { name: /Issue agent key/ }).getAttribute('href')
    ).toBe('/vault/vaults/vault_fixture/agent-keys/new')
    await waitFor(() => expect(ui.getByText('Agent proxy is off')).toBeTruthy())
    expect(
      ui.getByRole('link', { name: 'Proxy settings' }).getAttribute('href')
    ).toBe('/settings/vault-agent-proxy')
  } finally {
    client.clear()
    api.restore()
  }
})

test('a failed refresh keeps the rows already shown', async () => {
  let fail = false
  const api = mockApi({
    'GET /vault-agent/proxy': () => jsonResponse(listening),
    'GET /access-vaults/vault_fixture/agent-keys': () =>
      fail
        ? jsonResponse({ detail: 'Storage temporarily unavailable' }, 503)
        : jsonResponse({
            items: [agentKey(1)],
            total: 1,
            page: 1,
            page_size: 20,
          }),
  })
  const client = mount()
  try {
    const ui = within(document.body)
    await waitFor(() => expect(ui.getByText('laptop-1')).toBeTruthy())
    fail = true
    await client.refetchQueries()
    await waitFor(() =>
      expect(ui.getByText('Could not refresh agent keys')).toBeTruthy()
    )
    expect(ui.getByText('laptop-1')).toBeTruthy()
  } finally {
    client.clear()
    api.restore()
  }
})
