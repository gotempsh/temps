// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterEach, beforeEach, expect, test } from 'bun:test'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { act, cleanup, renderHook, waitFor } from '@testing-library/react'
import type { ReactNode } from 'react'
import { installBrowserWindow } from '@/test/dom'
import { jsonResponse, mockApi } from '@/test/fetch-mock'
import { useDeploymentJobLogs } from './useDeploymentJobLogs'

installBrowserWindow()

class FakeWebSocket {
  static readonly OPEN = 1
  static opened: FakeWebSocket[] = []
  readyState = 0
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
beforeEach(() => {
  FakeWebSocket.opened = []
  globalThis.WebSocket = FakeWebSocket as unknown as typeof WebSocket
})
afterEach(() => {
  cleanup()
  globalThis.WebSocket = realWebSocket
})
const sockets = () => FakeWebSocket.opened
const online = () => act(() => void window.dispatchEvent(new Event('online')))

function follow(readLogs: () => Response | Promise<Response>) {
  mockApi({ 'GET /projects/1/deployments/7/jobs/build/logs': readLogs })
  const client = new QueryClient()
  return renderHook(
    () =>
      useDeploymentJobLogs({
        projectId: 1,
        deploymentId: 7,
        jobId: 'build',
        jobStatus: 'running',
      }),
    {
      wrapper: ({ children }: { children: ReactNode }) => (
        <QueryClientProvider client={client}>{children}</QueryClientProvider>
      ),
    }
  )
}

test('a build log lost to an outage reconnects as soon as the browser is online', async () => {
  const hook = follow(() => {
    throw new TypeError('Failed to fetch')
  })
  expect(sockets()).toHaveLength(1)
  for (let attempt = 1; attempt <= 5; attempt++) {
    act(() => sockets()[attempt - 1]!.onclose?.())
    await waitFor(() => expect(hook.result.current.view.body).toBe('error'))
    online()
    expect(sockets()).toHaveLength(attempt + 1)
  }
  act(() => sockets()[5]!.onopen?.())
  expect(hook.result.current.view.body).toBe('waiting-for-output')
})

test('a refused build log stops dialing and polling until Retry', async () => {
  let reads = 0
  let answer = () => jsonResponse({ title: 'Forbidden' }, 403)
  const hook = follow(() => {
    reads += 1
    return answer()
  })
  act(() => sockets()[0]!.onclose?.())
  await waitFor(() => expect(hook.result.current.view.body).toBe('error'))
  online()
  await new Promise((resolve) => setTimeout(resolve, 2_300))
  expect(sockets()).toHaveLength(1)
  expect(reads).toBe(1)

  answer = () => new Response('')
  act(() => hook.result.current.retry())
  await waitFor(() => expect(sockets()).toHaveLength(2))
})

test('a late refusal does not close a stream that was let in since', async () => {
  let answer: (response: Response) => void = () => {}
  const hook = follow(
    () => new Promise<Response>((resolve) => (answer = resolve))
  )
  act(() => sockets()[0]!.onclose?.())
  await waitFor(() =>
    expect(hook.result.current.view.body).toBe('polling-for-output')
  )
  await act(() => Bun.sleep(20))
  online()
  act(() => sockets()[1]!.onopen?.())
  await act(async () => {
    answer(jsonResponse({ title: 'Forbidden' }, 403))
    await Bun.sleep(50)
  })
  expect(hook.result.current.view.body).toBe('waiting-for-output')
  // Lost again: it is still redialed.
  act(() => sockets()[1]!.onclose?.())
  online()
  expect(sockets()).toHaveLength(3)
})

test('a bare 404 from a proxy does not end the log of a running build', async () => {
  const hook = follow(() => new Response('404 page not found', { status: 404 }))
  act(() => sockets()[0]!.onclose?.())
  await waitFor(() => expect(hook.result.current.view.body).toBe('error'))
  online()
  expect(sockets()).toHaveLength(2)
})

test('leaving the page cancels the pending reconnect', () => {
  const hook = follow(() => new Response(''))
  act(() => sockets()[0]!.onclose?.())
  hook.unmount()
  window.dispatchEvent(new Event('online'))
  expect(sockets()).toHaveLength(1)
})
