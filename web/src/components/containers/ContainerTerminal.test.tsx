// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterEach, beforeEach, expect, test } from 'bun:test'
import type { ContainerTerminalCapabilityResponse } from '@/api/client'
import { getContainerTerminalCapabilityOptions } from '@/api/client/@tanstack/react-query.gen'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { client as apiClient } from '@/api/client/client.gen'
import { restoreApiClient } from '@/test/api-client'
import { installBrowserWindow } from '@/test/dom'
import { jsonResponse, mockApi } from '@/test/fetch-mock'
import { act, cleanup, render, screen, waitFor } from '@testing-library/react'
import { MemoryRouter } from 'react-router'
import { ContainerTerminal } from './ContainerTerminal'

installBrowserWindow()

/** Records every shell connection and whether the console closed it. */
class FakeWebSocket {
  static readonly OPEN = 1
  static opened: FakeWebSocket[] = []
  readyState = 1
  closed = false
  onopen: (() => void) | null = null
  constructor(readonly url: string) {
    FakeWebSocket.opened.push(this)
  }
  send() {}
  close() {
    this.closed = true
  }
}

const realWebSocket = globalThis.WebSocket
beforeEach(() => {
  FakeWebSocket.opened = []
  globalThis.WebSocket = FakeWebSocket as unknown as typeof WebSocket
})
afterEach(() => {
  cleanup()
  globalThis.WebSocket = realWebSocket
})

function renderTerminal(
  capability: ContainerTerminalCapabilityResponse | null,
  isRunning = true,
  runtime = 'docker'
) {
  const client = new QueryClient({
    defaultOptions: { queries: { staleTime: Infinity, retry: false } },
  })
  if (capability) {
    const { queryKey } = getContainerTerminalCapabilityOptions({
      path: { project_id: 7, environment_id: 3, container_id: 'abc' },
    })
    client.setQueryData(queryKey, capability)
  }
  render(
    <QueryClientProvider client={client}>
      <MemoryRouter>
        <ContainerTerminal
          projectId="7"
          environmentId="3"
          containerId="abc"
          isRunning={isRunning}
          runtime={runtime}
        />
      </MemoryRouter>
    </QueryClientProvider>
  )
  return client
}

test('links to the setting when container exec is off', () => {
  const setupPath =
    '/projects/app/environments?environment=3&view=settings#setting-environment-container-exec'
  renderTerminal({
    available: false,
    blocker: 'disabled_for_environment',
    reason: 'Container exec is turned off for this environment.',
    setup_path: setupPath,
  })

  expect(screen.getByText('Container exec is off')).toBeTruthy()
  expect(screen.getByRole('link').getAttribute('href')).toBe(setupPath)
})

test('explains a missing permission without offering a setting to change', () => {
  renderTerminal({
    available: false,
    blocker: 'permission_required',
    reason: 'Opening a terminal requires the containers:exec permission.',
    setup_path: null,
  })

  expect(screen.getByText(/containers:exec permission/)).toBeTruthy()
  expect(screen.queryByRole('link')).toBeNull()
})

test('a stopped container asks to be started instead of failing to connect', () => {
  renderTerminal(null, false)

  expect(screen.getByText('Container is not running')).toBeTruthy()
})

test('a microVM says it cannot be entered', () => {
  renderTerminal(null, true, 'firecracker')

  expect(screen.getByText('Terminals need a Docker container')).toBeTruthy()
  expect(screen.getByText(/Firecracker microVM/)).toBeTruthy()
})

async function refresh(client: QueryClient) {
  await act(async () => {
    await client.invalidateQueries()
    // React Query tells its components on a later timer.
    await new Promise((resolve) => setTimeout(resolve, 20))
  })
}

test('a failed background check leaves an open shell alone', async () => {
  const api = mockApi({
    'GET /projects/7/environments/3/containers/abc/terminal/capability': () =>
      jsonResponse({ title: 'Internal Server Error' }, 500),
  })
  const client = renderTerminal({ available: true })
  await waitFor(() => expect(FakeWebSocket.opened).toHaveLength(1))
  act(() => FakeWebSocket.opened[0].onopen?.())

  await refresh(client)

  expect(api.calls).toHaveLength(1)
  expect(client.getQueryCache().getAll()[0].state.status).toBe('error')
  expect(screen.getByText('Connected')).toBeTruthy()
  expect(FakeWebSocket.opened[0].closed).toBe(false)
})

test('a first check that fails can be retried', async () => {
  mockApi({
    'GET /projects/7/environments/3/containers/abc/terminal/capability': () =>
      jsonResponse({ title: 'Internal Server Error' }, 500),
  })
  renderTerminal(null)

  expect(
    await screen.findByText('Could not check terminal access')
  ).toBeTruthy()
  expect(FakeWebSocket.opened).toHaveLength(0)
})

test('a background check that refuses access closes the open shell', async () => {
  mockApi({
    'GET /projects/7/environments/3/containers/abc/terminal/capability': () =>
      jsonResponse(
        { title: 'Forbidden', detail: 'You no longer have this project.' },
        403
      ),
  })
  const client = renderTerminal({ available: true })
  await waitFor(() => expect(FakeWebSocket.opened).toHaveLength(1))
  act(() => FakeWebSocket.opened[0].onopen?.())

  await refresh(client)

  expect(FakeWebSocket.opened[0].closed).toBe(true)
  expect(FakeWebSocket.opened).toHaveLength(1)
  expect(screen.getByText('You no longer have this project.')).toBeTruthy()
})

test('an API on another host is explained instead of failing to connect', async () => {
  const saved = apiClient.getConfig()
  apiClient.setConfig({ baseUrl: 'https://api.example.test/v1' })
  try {
    renderTerminal({ available: true })

    expect(screen.getByText(/its API is on api\.example\.test/)).toBeTruthy()
    await new Promise((resolve) => setTimeout(resolve, 20))
    expect(FakeWebSocket.opened).toHaveLength(0)
  } finally {
    cleanup()
    restoreApiClient(saved)
  }
})
