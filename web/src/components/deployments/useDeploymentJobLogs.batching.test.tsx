// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterEach, beforeEach, expect, test } from 'bun:test'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { act, cleanup, renderHook, waitFor } from '@testing-library/react'
import type { ReactNode } from 'react'
import { installBrowserWindow } from '@/test/dom'
import { mockApi } from '@/test/fetch-mock'
import { useDeploymentJobLogs } from './useDeploymentJobLogs'

installBrowserWindow()

class FakeWebSocket {
  static readonly OPEN = 1
  static opened: FakeWebSocket[] = []
  readyState = 1
  onopen: (() => void) | null = null
  onmessage: ((event: { data: string }) => void) | null = null
  onerror: (() => void) | null = null
  onclose: (() => void) | null = null
  constructor(readonly url: string) {
    FakeWebSocket.opened.push(this)
  }
  close() {}
}

const realWebSocket = globalThis.WebSocket
let api: ReturnType<typeof mockApi>
beforeEach(() => {
  FakeWebSocket.opened = []
  globalThis.WebSocket = FakeWebSocket as unknown as typeof WebSocket
  api = mockApi({
    'GET /projects/1/deployments/7/jobs/build/logs': () => new Response(''),
  })
})
afterEach(() => {
  cleanup()
  api.restore()
  globalThis.WebSocket = realWebSocket
})

function follow() {
  const client = new QueryClient({
    defaultOptions: { queries: { retry: false } },
  })
  let renders = 0
  const hook = renderHook(
    ({ status }: { status: string }) => {
      renders += 1
      return useDeploymentJobLogs({
        projectId: 1,
        deploymentId: 7,
        jobId: 'build',
        jobStatus: status,
      })
    },
    {
      initialProps: { status: 'running' },
      wrapper: ({ children }: { children: ReactNode }) => (
        <QueryClientProvider client={client}>{children}</QueryClientProvider>
      ),
    }
  )
  const [socket] = FakeWebSocket.opened
  act(() => socket.onopen?.())
  const send = (from: number, to: number) => {
    for (let line = from; line <= to; line += 1)
      socket.onmessage?.({
        data: JSON.stringify({
          level: 'info',
          message: `step ${line}`,
          timestamp: '2026-01-01T00:00:00.000Z',
          line,
        }),
      })
  }
  return {
    ...hook,
    send,
    received: () => hook.result.current.entries.map((entry) => entry.line),
    renders: () => renders,
  }
}

test('a burst of live lines is one update, not one per line', async () => {
  const log = follow()
  const before = log.renders()
  // Each line is a message, and so a task, of its own.
  for (let line = 1; line <= 200; line += 1) act(() => log.send(line, line))
  await waitFor(() => expect(log.received()).toHaveLength(200))
  expect(log.received()[199]).toBe(200)
  expect(log.renders() - before).toBeLessThan(50)
})

test('a first burst with a repeated and a late line is put in order', async () => {
  const log = follow()
  act(() => {
    for (const line of [1, 2, 2, 4, 3]) log.send(line, line)
  })
  await waitFor(() => expect(log.received()).toEqual([1, 2, 3, 4]))
})

test('lines received just before the job finishes are kept', async () => {
  const log = follow()
  act(() => {
    log.send(1, 3)
    log.rerender({ status: 'success' })
  })
  await waitFor(() => expect(log.received()).toEqual([1, 2, 3]))
})
