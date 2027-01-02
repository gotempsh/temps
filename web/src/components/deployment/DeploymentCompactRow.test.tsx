// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterEach, beforeEach, expect, test } from 'bun:test'
import {
  environmentManager,
  focusManager,
  QueryClient,
  QueryClientProvider,
} from '@tanstack/react-query'
import { act, cleanup, render, waitFor } from '@testing-library/react'
import { MemoryRouter } from 'react-router'
import type { DeploymentResponse } from '@/api/client'
import { installBrowserWindow } from '@/test/dom'
import { jsonResponse, mockApi } from '@/test/fetch-mock'
import DeploymentCompactRow from './DeploymentCompactRow'

installBrowserWindow()

// React Query's server check is process-wide: put back the value this file
// found, or every later test file loses interval polling.
const wasServer = environmentManager.isServer()

beforeEach(() => {
  environmentManager.setIsServer(() => false)
  focusManager.setFocused(true)
})
afterEach(() => {
  cleanup()
  environmentManager.setIsServer(() => wasServer)
  focusManager.setFocused(undefined)
})

const deployment = (status: string) =>
  ({
    id: 5,
    project_id: 7,
    environment_id: 3,
    status,
    is_current: false,
    created_at: '2026-01-01T00:00:00Z',
    environment: { id: 3, name: 'production', slug: 'production', domains: [] },
  }) as unknown as DeploymentResponse

/** A little over one poll of the row (2 s). */
const ONE_POLL_MS = 2300
const wait = (ms: number) => act(() => Bun.sleep(ms))

function show(listed: string, answer: () => Response | Promise<Response>) {
  const requests: number[] = []
  mockApi({
    'GET /projects/7/deployments/5': () => {
      requests.push(Date.now())
      return answer()
    },
  })
  const updates: string[] = []
  const onDeploymentUpdate = (updated: DeploymentResponse) => {
    updates.push(updated.status)
  }
  const client = new QueryClient({
    defaultOptions: { queries: { retry: false, refetchOnWindowFocus: false } },
  })
  const tree = (status: string) => (
    <QueryClientProvider client={client}>
      <MemoryRouter>
        <DeploymentCompactRow
          deployment={deployment(status)}
          onDeploymentUpdate={onDeploymentUpdate}
        />
      </MemoryRouter>
    </QueryClientProvider>
  )
  const view = render(tree(listed))
  return {
    view,
    requests,
    updates,
    list: (status: string) => view.rerender(tree(status)),
  }
}

test('a row in progress follows its deployment and stops when it ends', async () => {
  let status = 'running'
  const { view, requests, updates } = show('running', () =>
    jsonResponse(deployment(status))
  )
  await waitFor(() => expect(requests.length).toBe(1))
  status = 'completed'
  await wait(ONE_POLL_MS)
  await waitFor(() => expect(updates[updates.length - 1]).toBe('completed'))
  expect(view.container.textContent).not.toContain('running')
  const asked = requests.length
  await wait(ONE_POLL_MS)
  expect(requests.length).toBe(asked)
}, 10_000)

test('a hidden tab does not poll, and is brought up to date when shown', async () => {
  let status = 'running'
  const { requests, updates } = show('running', () =>
    jsonResponse(deployment(status))
  )
  await waitFor(() => expect(updates).toEqual(['running']))
  act(() => focusManager.setFocused(false))
  status = 'failed'
  await wait(ONE_POLL_MS)
  expect(requests.length).toBe(1)
  act(() => focusManager.setFocused(true))
  // At once, not at the next poll.
  await waitFor(() => expect(updates[updates.length - 1]).toBe('failed'), {
    timeout: 1000,
  })
}, 10_000)

test('a deployment that is not in progress is never polled', async () => {
  const shown = ['completed', 'deployed', 'paused', 'stopped'].map((status) =>
    show(status, () => jsonResponse(deployment(status)))
  )
  await wait(ONE_POLL_MS)
  expect(shown.map(({ requests }) => requests.length)).toEqual([0, 0, 0, 0])
})

test('an answer slower than the poll still arrives', async () => {
  let status = 'pending'
  const { updates } = show('pending', async () => {
    const now = status
    await Bun.sleep(now === 'pending' ? 0 : 2600)
    return jsonResponse(deployment(now))
  })
  await waitFor(() => expect(updates).toEqual(['pending']))
  status = 'running'
  await wait(ONE_POLL_MS + 2900)
  expect(updates).toEqual(['pending', 'running'])
}, 12_000)

test('the row shows what the list says once the list says it is over', async () => {
  const { view, requests, list } = show('running', () =>
    jsonResponse(deployment('running'))
  )
  await waitFor(() => expect(requests.length).toBe(1))
  await waitFor(() => expect(view.container.textContent).toContain('running'))
  list('cancelled')
  expect(view.container.textContent).toContain('cancelled')
  const asked = requests.length
  await wait(ONE_POLL_MS)
  expect(requests.length).toBe(asked)
}, 10_000)

test('a row that is gone stops asking', async () => {
  const { view, requests } = show('running', () =>
    jsonResponse(deployment('running'))
  )
  await waitFor(() => expect(requests.length).toBe(1))
  view.unmount()
  await wait(ONE_POLL_MS)
  expect(requests.length).toBe(1)
})
