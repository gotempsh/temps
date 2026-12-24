// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterEach, expect, test } from 'bun:test'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { cleanup, render, screen } from '@testing-library/react'
import { installBrowserWindow } from '@/test/dom'
import { jsonResponse, mockApi } from '@/test/fetch-mock'
import { capabilityStatusText, hostPolicyIsEmpty } from '@/lib/host-policy'
import { NODE_LIST_REFRESH_MS } from '@/lib/node-list-refresh'
import { HostPolicyCard } from './HostPolicyCard'

installBrowserWindow()
afterEach(cleanup)

const instructions =
  'Edit the host policy file on that machine and restart Temps there.'

const capability = {
  name: 'container_exec',
  label: 'Container terminal',
  refuses: 'running commands in containers',
  enforced: true,
  denied: false,
  reason: null,
  nodes: [] as string[],
}

const unrestricted = {
  control_plane: {
    node_id: null,
    node: 'control-plane',
    reported: true,
    denied_capabilities: [],
    pinned_compose_checks: [],
  },
  nodes: [],
  capabilities: [capability],
  change_instructions: instructions,
}

function renderCard(body: unknown, status = 200) {
  renderCardAnswering(() => jsonResponse(body, status))
}

/** The card, reading again every `refreshMs` when one is given. */
function renderCardAnswering(answer: () => Response, refreshMs?: number) {
  mockApi({ 'GET /host-policy': answer })
  render(
    <QueryClientProvider
      client={
        new QueryClient({ defaultOptions: { queries: { retry: false } } })
      }
    >
      <HostPolicyCard refreshMs={refreshMs} />
    </QueryClientProvider>
  )
}

const workerDenies = {
  ...unrestricted,
  nodes: [
    {
      node_id: 7,
      node: 'worker-a',
      reported: true,
      denied_capabilities: ['container_exec'],
      pinned_compose_checks: [],
    },
  ],
  capabilities: [{ ...capability, nodes: ['worker-a'] }],
}

// Regression: the node list above the card polls, and the card read the
// policy once. A worker that joined with a denial appeared in the list while
// the card kept saying nothing was refused anywhere.
test('a worker that joins with a denial changes the card without a reload', async () => {
  let reads = 0
  renderCardAnswering(() => {
    reads += 1
    return jsonResponse(reads === 1 ? unrestricted : workerDenies)
  }, 20)
  expect(
    await screen.findByText(/No host policy refuses anything on any machine/)
  ).toBeTruthy()
  expect(reads).toBe(1)

  // The same mounted card: nothing here remounts it or invalidates the query.
  expect(await screen.findByText('Denied on worker-a')).toBeTruthy()
  expect(
    screen.queryByText(/No host policy refuses anything on any machine/)
  ).toBeNull()
})

test('a refused read is not asked again on the timer', async () => {
  let reads = 0
  renderCardAnswering(() => {
    reads += 1
    return jsonResponse(
      { title: 'Forbidden', detail: 'Requires settings:read' },
      403
    )
  }, 20)
  expect(await screen.findByText('Could not load the host policy')).toBeTruthy()
  await new Promise((resolve) => setTimeout(resolve, 150))
  expect(reads).toBe(1)
})

test('the card reads at the node list cadence unless told otherwise', () => {
  expect(NODE_LIST_REFRESH_MS).toBe(30_000)
})

test('with no policy anywhere the card shows how to add one', async () => {
  renderCard(unrestricted)
  expect(
    await screen.findByText(/No host policy refuses anything on any machine/)
  ).toBeTruthy()
  expect(screen.getByText(/capabilities = \["container_exec"\]/)).toBeTruthy()
  expect(screen.getByText(instructions)).toBeTruthy()
})

test('a denial is shown with the machines that refuse it', async () => {
  renderCard({
    ...unrestricted,
    nodes: [
      {
        node_id: 7,
        node: 'worker-a',
        reported: true,
        denied_capabilities: ['container_exec'],
        pinned_compose_checks: ['privileged'],
      },
      {
        node_id: 8,
        node: 'worker-b',
        reported: false,
        denied_capabilities: [],
        pinned_compose_checks: [],
      },
    ],
    capabilities: [{ ...capability, nodes: ['worker-a'] }],
  })
  expect(await screen.findByText('Denied on worker-a')).toBeTruthy()
  expect(screen.getByText('privileged')).toBeTruthy()
  // An agent that does not report is unknown, not unrestricted.
  expect(screen.getByText('Not reported')).toBeTruthy()
  expect(
    screen.queryByText(/No host policy refuses anything on any machine/)
  ).toBeNull()
})

test('a failed read says so and offers a retry', async () => {
  renderCard({ title: 'Forbidden', detail: 'Requires settings:read' }, 403)
  expect(await screen.findByText('Could not load the host policy')).toBeTruthy()
  expect(screen.getByRole('button', { name: /Retry/ })).toBeTruthy()
})

test('capabilityStatusText and hostPolicyIsEmpty', () => {
  expect(capabilityStatusText(capability, true)).toBe('Allowed everywhere')
  // A machine that did not report may deny it: no universal claim.
  expect(capabilityStatusText(capability, false)).toBe('No reported denials')
  expect(capabilityStatusText({ ...capability, enforced: false }, true)).toBe(
    'Not enforced by this version'
  )
  expect(
    capabilityStatusText(
      { ...capability, nodes: ['control-plane', 'w'] },
      false
    )
  ).toBe('Denied on control-plane, w')
  expect(hostPolicyIsEmpty(unrestricted)).toBe(true)
  expect(
    hostPolicyIsEmpty({
      ...unrestricted,
      nodes: [{ ...unrestricted.control_plane, node: 'w', reported: false }],
    })
  ).toBe(false)
})
