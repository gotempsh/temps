// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterEach, beforeEach, expect, test } from 'bun:test'
import {
  act,
  cleanup,
  render,
  renderHook,
  waitFor,
} from '@testing-library/react'
import { installBrowserWindow } from '@/test/dom'
import { jsonResponse, mockApi } from '@/test/fetch-mock'
import { useLogStream } from '@/hooks/useLogStream'
import { ContainerLogs } from './ContainerLogs'

installBrowserWindow()

class FakeWebSocket {
  static opened: FakeWebSocket[] = []
  onopen: (() => void) | null = null
  onmessage: ((event: { data: string }) => void) | null = null
  onerror: (() => void) | null = null
  onclose: ((event: { code: number; reason: string }) => void) | null = null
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

const lastSocket = () => FakeWebSocket.opened[FakeWebSocket.opened.length - 1]!

/** The newest attempt fails, and the browser coming back online redials. */
async function failAndRedial() {
  const attempts = FakeWebSocket.opened.length
  act(() => lastSocket().onclose?.({ code: 1006, reason: '' }))
  // Lets the access check of this attempt answer.
  await act(() => Bun.sleep(20))
  act(() => void window.dispatchEvent(new Event('online')))
  await waitFor(() =>
    expect(FakeWebSocket.opened.length).toBeGreaterThan(attempts)
  )
}

function show(detail: () => Response) {
  mockApi({ 'GET /projects/1/environments/2/containers/abc': detail })
  return render(
    <ContainerLogs projectId="1" environmentId="2" containerId="abc" />
  )
}

test('an outage says Reconnecting for as long as it lasts, then Live', async () => {
  const view = show(() => {
    throw new TypeError('Failed to fetch')
  })
  await waitFor(() => expect(FakeWebSocket.opened).toHaveLength(1))
  act(() => lastSocket().onopen?.())
  await view.findByText('Live')
  for (let attempt = 0; attempt < 6; attempt++) {
    await failAndRedial()
    expect(view.getByText('Reconnecting…')).toBeTruthy()
    expect(view.queryByText('Live')).toBeNull()
  }
  act(() => lastSocket().onopen?.())
  await view.findByText('Live')
})

test('a refused stream stops and says why', async () => {
  const view = show(() => jsonResponse({ title: 'Forbidden' }, 403))
  await waitFor(() => expect(FakeWebSocket.opened).toHaveLength(1))
  await failAndRedial()
  await failAndRedial()
  act(() => lastSocket().onclose?.({ code: 1006, reason: '' }))

  await view.findByText('You no longer have access to these logs.')
  expect(view.getByText('Disconnected')).toBeTruthy()
  act(() => void window.dispatchEvent(new Event('online')))
  expect(FakeWebSocket.opened).toHaveLength(3)
})

test('a line keeps its indentation once its timestamp has its own column', async () => {
  const { result } = renderHook(() => useLogStream({ wsUrl: '/api/logs' }))
  await waitFor(() => expect(FakeWebSocket.opened).toHaveLength(1))
  act(() => {
    lastSocket().onopen?.()
    lastSocket().onmessage?.({
      data: '2026-01-01T00:00:01.5Z     at handler (app.js:10)',
    })
  })
  await waitFor(() => expect(result.current.logs).toHaveLength(1))
  expect(result.current.logs[0]).toMatchObject({
    timestamp: '2026-01-01T00:00:01.5Z',
    message: '    at handler (app.js:10)',
  })
})
