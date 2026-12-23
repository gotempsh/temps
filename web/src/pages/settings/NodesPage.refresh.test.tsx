// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterEach, expect, test } from 'bun:test'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import {
  cleanup,
  fireEvent,
  render,
  screen,
  waitFor,
} from '@testing-library/react'
import { MemoryRouter } from 'react-router'
import { BreadcrumbProvider } from '@/contexts/BreadcrumbContext'
import { installBrowserWindow } from '@/test/dom'
import { jsonResponse, mockApi } from '@/test/fetch-mock'
import { NodesPage } from './NodesPage'

installBrowserWindow()
afterEach(cleanup)

test('Refresh also reloads the mesh, cluster network, node transport and host policy shown with the nodes', async () => {
  const api = mockApi({
    'GET /internal/nodes': () => jsonResponse([]),
    'GET /nodes/wireguard': () =>
      jsonResponse({ state: 'disabled', nodes: [] }),
    'GET /settings/cluster-network': () => jsonResponse({}),
    'GET /host-policy': () =>
      jsonResponse({
        control_plane: {
          node: 'control-plane',
          reported: true,
          denied_capabilities: [],
          pinned_compose_checks: [],
        },
        nodes: [],
        capabilities: [],
      }),
    'GET /nodes/transport': () =>
      jsonResponse({
        mtls: {
          configured: true,
          setting: 'multi_node.require_mtls',
          value: true,
          hardened_value: true,
        },
        shared_join_token: {
          configured: true,
          setting: 'multi_node.legacy_shared_token_enabled',
          value: false,
          hardened_value: false,
        },
        has_shared_join_token: false,
        nodes: [],
      }),
  })
  const reads = (path: string) =>
    api.calls.filter((call) => call.method === 'GET' && call.path === path)
      .length
  render(
    <QueryClientProvider
      client={
        new QueryClient({
          defaultOptions: { queries: { retry: false, staleTime: Infinity } },
        })
      }
    >
      <MemoryRouter>
        <BreadcrumbProvider>
          <NodesPage />
        </BreadcrumbProvider>
      </MemoryRouter>
    </QueryClientProvider>
  )
  await waitFor(() => {
    expect(reads('/nodes/wireguard')).toBe(1)
    expect(reads('/settings/cluster-network')).toBe(1)
    expect(reads('/host-policy')).toBe(1)
    expect(reads('/nodes/transport')).toBeGreaterThan(0)
  })
  const transportReads = reads('/nodes/transport')

  fireEvent.click(await screen.findByRole('button', { name: 'Refresh' }))

  await waitFor(() => {
    expect(reads('/nodes/wireguard')).toBe(2)
    expect(reads('/settings/cluster-network')).toBe(2)
    expect(reads('/host-policy')).toBe(2)
    // A re-enrolled node shows up on mutual TLS without reloading the page.
    expect(reads('/nodes/transport')).toBe(transportReads + 1)
  })
})
