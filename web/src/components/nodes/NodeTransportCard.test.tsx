// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterEach, expect, test } from 'bun:test'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import {
  act,
  cleanup,
  fireEvent,
  render,
  waitFor,
} from '@testing-library/react'
import { Toaster, toast } from 'sonner'
import type { NodeTransportStatus } from '@/lib/node-transport'
import { installBrowserWindow } from '@/test/dom'
import { jsonResponse, mockApi } from '@/test/fetch-mock'
import { NodeTransportCard } from './NodeTransportCard'

installBrowserWindow()
afterEach(() => {
  cleanup()
  toast.dismiss()
})

const READ = 'GET /nodes/transport'
const WRITE = 'PUT /settings'
const MTLS_REASON =
  '1 of 2 nodes is not on mutual TLS: worker-b. The control plane reaches it over plain HTTP with a bearer token.'
const TOKEN_REASON =
  'The shared join token is still accepted: it never expires and whoever holds it can register a node.'

const OPEN: NodeTransportStatus = {
  mtls: {
    configured: false,
    reason: MTLS_REASON,
    setup_path: '/settings/nodes',
    setting: 'multi_node.require_mtls',
    value: false,
    hardened_value: true,
  },
  shared_join_token: {
    configured: false,
    reason: TOKEN_REASON,
    setup_path: '/settings/nodes',
    setting: 'multi_node.legacy_shared_token_enabled',
    value: true,
    hardened_value: false,
  },
  has_shared_join_token: true,
  nodes: [
    {
      node_id: 1,
      name: 'worker-a',
      role: 'worker',
      status: 'active',
      mtls: true,
    },
    {
      node_id: 2,
      name: 'worker-b',
      role: 'worker',
      status: 'active',
      mtls: false,
    },
  ],
}

const HARDENED: NodeTransportStatus = {
  mtls: {
    ...OPEN.mtls,
    configured: true,
    reason: null,
    setup_path: null,
    value: true,
  },
  shared_join_token: {
    ...OPEN.shared_join_token,
    configured: true,
    reason: null,
    setup_path: null,
    value: false,
  },
  has_shared_join_token: false,
  nodes: [OPEN.nodes[0]],
}

function renderCard() {
  const client = new QueryClient({
    defaultOptions: { queries: { retry: false }, mutations: { retry: false } },
  })
  return render(
    <QueryClientProvider client={client}>
      <NodeTransportCard />
      <Toaster />
    </QueryClientProvider>
  )
}

test('what is still open is named with its reason, setting and fix', async () => {
  const api = mockApi({ [READ]: () => jsonResponse(OPEN) })
  const view = renderCard()

  expect(await view.findByText(MTLS_REASON)).toBeTruthy()
  expect(view.getByText('Not every node')).toBeTruthy()
  expect(view.getByText('multi_node.require_mtls')).toBeTruthy()
  expect(view.getByText(TOKEN_REASON)).toBeTruthy()
  expect(view.getByText('Still accepted')).toBeTruthy()
  expect(view.getByText('multi_node.legacy_shared_token_enabled')).toBeTruthy()
  // worker-b is still reached without a certificate: requiring mutual TLS
  // now is what the setting warns against, so only the token is offered.
  expect(view.queryByRole('button', { name: 'Require mTLS' })).toBeNull()
  expect(view.getByRole('button', { name: 'Stop accepting' })).toBeTruthy()
  api.restore()
})

test('requiring mutual TLS is offered once every node is on it', async () => {
  const api = mockApi({
    [READ]: () => jsonResponse({ ...OPEN, nodes: [OPEN.nodes[0]] }),
  })
  const view = renderCard()

  expect(await view.findByRole('button', { name: 'Require mTLS' })).toBeTruthy()
  // Every node has a certificate; only the setting is missing.
  expect(view.getByText('Not required')).toBeTruthy()
  expect(view.queryByText('Not every node')).toBeNull()
  api.restore()
})

test('a hardened cluster shows both checks closed and offers nothing to change', async () => {
  const api = mockApi({ [READ]: () => jsonResponse(HARDENED) })
  const view = renderCard()

  expect(await view.findByText('Every node')).toBeTruthy()
  expect(view.getByText('Not accepted')).toBeTruthy()
  expect(view.queryByRole('button', { name: 'Require mTLS' })).toBeNull()
  expect(view.queryByRole('button', { name: 'Stop accepting' })).toBeNull()
  api.restore()
})

test('mutual TLS that is required but not yet in place offers no setting to flip', async () => {
  const api = mockApi({
    [READ]: () =>
      jsonResponse({ ...OPEN, mtls: { ...OPEN.mtls, value: true } }),
  })
  const view = renderCard()

  // Still reported as open: the node has to join again.
  expect(await view.findByText('Not every node')).toBeTruthy()
  expect(view.queryByRole('button', { name: 'Require mTLS' })).toBeNull()
  api.restore()
})

test('stopping the shared token sends only that setting and re-reads the status', async () => {
  let sent: unknown
  let reads = 0
  const api = mockApi({
    [READ]: () => {
      reads += 1
      return jsonResponse(
        reads === 1
          ? OPEN
          : { ...OPEN, shared_join_token: HARDENED.shared_join_token }
      )
    },
    [WRITE]: async (request) => {
      sent = await request.json()
      return jsonResponse({ message: 'saved' })
    },
  })
  const view = renderCard()
  await view.findByText(TOKEN_REASON)

  await act(async () => {
    fireEvent.click(view.getByRole('button', { name: 'Stop accepting' }))
  })

  await waitFor(() => expect(api.called('PUT', '/settings')).toBe(true))
  expect(sent).toEqual({ multi_node: { legacy_shared_token_enabled: false } })
  expect(await view.findByText('Not accepted')).toBeTruthy()
  expect(
    await view.findByText('The shared join token is no longer accepted')
  ).toBeTruthy()
  api.restore()
})

test('a refused change is reported and the check stays open', async () => {
  const api = mockApi({
    [READ]: () => jsonResponse(OPEN),
    [WRITE]: () =>
      jsonResponse(
        {
          title: 'Insufficient Permissions',
          status: 403,
          detail: 'This operation requires the settings:write permission',
        },
        403
      ),
  })
  const view = renderCard()
  await view.findByText(MTLS_REASON)

  await act(async () => {
    fireEvent.click(view.getByRole('button', { name: 'Stop accepting' }))
  })

  expect(await view.findByText('Could not change the setting')).toBeTruthy()
  expect(
    await view.findByText(
      'This operation requires the settings:write permission'
    )
  ).toBeTruthy()
  expect(view.getByText('Still accepted')).toBeTruthy()
  api.restore()
})

test('a failed read says so instead of showing an empty card', async () => {
  let reads = 0
  const api = mockApi({
    [READ]: () => {
      reads += 1
      return jsonResponse(
        {
          title: 'Node Transport Unavailable',
          status: 500,
          detail: 'could not list the nodes to report how each one is reached',
        },
        500
      )
    },
  })
  const view = renderCard()

  // Waits for the failure itself, not for the read to have been sent: the
  // loading card has no controls either.
  expect(
    await view.findByText(/could not list the nodes to report/)
  ).toBeTruthy()
  expect(view.queryByRole('button', { name: 'Require mTLS' })).toBeNull()
  expect(view.queryByText('Every node')).toBeNull()

  const before = reads
  await act(async () => {
    fireEvent.click(view.getByRole('button', { name: 'Retry' }))
  })
  await waitFor(() => expect(reads).toBe(before + 1))
  expect(
    await view.findByText(/could not list the nodes to report/)
  ).toBeTruthy()
  api.restore()
})
