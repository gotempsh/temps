// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterEach, beforeEach, describe, expect, test } from 'bun:test'
import { act, cleanup, render, waitFor } from '@testing-library/react'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { MemoryRouter } from 'react-router'
import type { ProjectResponse } from '@/api/client'
import {
  createPageSubjectStore,
  PageSubjectStoreContext,
  type PageSubjectStore,
} from '@/components/agent-handoff/page-subject'
import { installBrowserWindow } from '@/test/dom'
import { jsonResponse, mockApi } from '@/test/fetch-mock'
import LogViewer from './log-viewer'

installBrowserWindow()

/** Records every socket the viewer opens and lets a test drive it. */
class FakeWebSocket {
  static opened: FakeWebSocket[] = []
  onopen: (() => void) | null = null
  onmessage: ((event: { data: string }) => void) | null = null
  onerror: (() => void) | null = null
  onclose: ((event: { code: number }) => void) | null = null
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

const container = (id: string) => ({
  container_id: id,
  container_name: `example-${id}`,
  service_name: 'example',
  status: 'running',
})

function renderViewer(
  containers: ReturnType<typeof container>[],
  subjects: PageSubjectStore = createPageSubjectStore(),
  containerDetail?: () => Response
) {
  mockApi({
    ...(containerDetail && {
      'GET /projects/7/environments/3/containers/a': containerDetail,
      'GET /projects/7/environments/3/containers/b': containerDetail,
    }),
    'GET /projects/7/environments': () =>
      jsonResponse([
        { id: 3, name: 'production', slug: 'production', is_preview: false },
      ]),
    'GET /projects/7/environments/3/containers': () =>
      jsonResponse({ containers }),
  })
  return render(
    <QueryClientProvider
      client={
        new QueryClient({ defaultOptions: { queries: { retry: false } } })
      }
    >
      <PageSubjectStoreContext.Provider value={subjects}>
        <MemoryRouter>
          <LogViewer
            project={{ id: 7, slug: 'example' } as unknown as ProjectResponse}
          />
        </MemoryRouter>
      </PageSubjectStoreContext.Provider>
    </QueryClientProvider>
  )
}

test('all-containers streams that cannot connect show an error, not a blank pane', async () => {
  const view = renderViewer([container('a'), container('b')])

  await waitFor(() => expect(FakeWebSocket.opened).toHaveLength(2))
  expect(view.getByText('Connecting to log stream...')).toBeTruthy()

  act(() => FakeWebSocket.opened[0].onclose?.({ code: 1006 }))

  await view.findByText(/Connection lost/)
})

test('all-containers streams that opened say they are waiting for output', async () => {
  const view = renderViewer([container('a'), container('b')])

  await waitFor(() => expect(FakeWebSocket.opened).toHaveLength(2))
  act(() => FakeWebSocket.opened[0].onopen?.())

  await view.findByText(/Connected\. Waiting for these containers/)
  expect(view.queryByText('Connecting to log stream...')).toBeNull()
})

test('a stream that keeps failing gives up while the other keeps streaming, and says so', async () => {
  const view = renderViewer([container('a'), container('b')])
  await waitFor(() => expect(FakeWebSocket.opened).toHaveLength(2))
  const [healthy, failing] = FakeWebSocket.opened
  act(() => healthy.onopen?.())

  // Each failure redials after a delay, up to the limit for that stream.
  act(() => failing.onclose?.({ code: 1006 }))
  await waitFor(() => expect(FakeWebSocket.opened).toHaveLength(3), {
    timeout: 3000,
  })
  act(() => FakeWebSocket.opened[2].onclose?.({ code: 1006 }))
  await waitFor(() => expect(FakeWebSocket.opened).toHaveLength(4), {
    timeout: 3000,
  })
  act(() => FakeWebSocket.opened[3].onclose?.({ code: 1006 }))

  await view.findByText(/Not showing logs from example-b/)
  await new Promise((resolve) => setTimeout(resolve, 2200))
  expect(FakeWebSocket.opened).toHaveLength(4)
}, 12_000)

test('when the last stream closes normally the pane stops saying it is connected', async () => {
  const view = renderViewer([container('a'), container('b')])
  await waitFor(() => expect(FakeWebSocket.opened).toHaveLength(2))
  const [first, second] = FakeWebSocket.opened
  act(() => {
    first.onopen?.()
    second.onopen?.()
  })
  await view.findByText(/Connected\. Waiting for these containers/)

  act(() => first.onclose?.({ code: 1000 }))
  expect(view.queryByText(/The log stream ended/)).toBeNull()
  act(() => second.onclose?.({ code: 1000 }))

  await view.findByText(/The log stream ended/)
  expect(view.queryByText(/Connected\. Waiting/)).toBeNull()

  act(() => view.getByRole('button', { name: 'Reconnect' }).click())
  await waitFor(() => expect(FakeWebSocket.opened).toHaveLength(4))
})

test('a single stream can end and be reconnected more than once', async () => {
  const view = renderViewer([container('a')])
  await waitFor(() => expect(FakeWebSocket.opened).toHaveLength(1))
  act(() => FakeWebSocket.opened[0].onopen?.())
  act(() => FakeWebSocket.opened[0].onclose?.({ code: 1000 }))
  await view.findByText(/The log stream ended/)

  act(() => view.getByRole('button', { name: 'Reconnect' }).click())
  await waitFor(() => expect(FakeWebSocket.opened).toHaveLength(2))
  act(() => FakeWebSocket.opened[1].onopen?.())
  await waitFor(() =>
    expect(view.queryByText(/The log stream ended/)).toBeNull()
  )

  // The reconnected socket is watched like the first: its end is noticed too.
  act(() => FakeWebSocket.opened[1].onclose?.({ code: 1000 }))
  await view.findByText(/The log stream ended/)
  act(() => view.getByRole('button', { name: 'Reconnect' }).click())
  await waitFor(() => expect(FakeWebSocket.opened).toHaveLength(3))
})

const serverDown = () => {
  throw new TypeError('Failed to fetch')
}
const lastSocket = () => FakeWebSocket.opened[FakeWebSocket.opened.length - 1]!
/** Fails the open socket and dials again at once, as `online` does. */
async function failAndRedial() {
  const dialed = FakeWebSocket.opened.length
  await act(async () => {
    lastSocket().onclose?.({ code: 1006 })
    await new Promise((resolve) => setTimeout(resolve, 5))
    window.dispatchEvent(new Event('online'))
  })
  expect(FakeWebSocket.opened).toHaveLength(dialed + 1)
}
const line = (second: number) =>
  `2026-01-01T00:00:${String(second).padStart(2, '0')}.000000000Z line ${second}`

test('a stream lost to an outage keeps trying, never says Live, and resumes without repeating lines', async () => {
  const view = renderViewer([container('a')], undefined, serverDown)
  await waitFor(() => expect(FakeWebSocket.opened).toHaveLength(1))
  act(() => {
    lastSocket().onopen?.()
    for (const second of [1, 2, 3])
      lastSocket().onmessage?.({ data: line(second) })
  })
  await view.findByText(/^Live · 3 lines/)

  // Well past the three attempts that used to end it.
  for (let attempt = 0; attempt < 6; attempt++) {
    await failAndRedial()
    expect(view.getByText(/Connection lost/)).toBeTruthy()
    expect(view.getByText(/^Reconnecting · 3 lines/)).toBeTruthy()
    expect(view.queryByText(/^Live ·/)).toBeNull()
  }

  act(() => {
    lastSocket().onopen?.()
    for (const second of [2, 3, 4, 5])
      lastSocket().onmessage?.({ data: line(second) })
  })
  await view.findByText(/^Live · 5 lines/)
  expect(view.queryByText(/Connection lost/)).toBeNull()
})

test('a stream the server refuses stops, says why, and is not dialed again', async () => {
  const view = renderViewer([container('a')], undefined, () =>
    jsonResponse({ title: 'Forbidden' }, 403)
  )
  await waitFor(() => expect(FakeWebSocket.opened).toHaveLength(1))
  await failAndRedial()
  await failAndRedial()
  act(() => lastSocket().onclose?.({ code: 1006 }))

  await view.findByText('You no longer have access to these logs.')
  expect(view.getByText(/^Disconnected ·/)).toBeTruthy()
  act(() => void window.dispatchEvent(new Event('online')))
  expect(FakeWebSocket.opened).toHaveLength(3)
})

test('leaving the page stops the reconnecting', async () => {
  const view = renderViewer([container('a')], undefined, serverDown)
  await waitFor(() => expect(FakeWebSocket.opened).toHaveLength(1))
  act(() => lastSocket().onclose?.({ code: 1006 }))
  view.unmount()
  window.dispatchEvent(new Event('online'))
  await new Promise((resolve) => setTimeout(resolve, 1_100))
  expect(FakeWebSocket.opened).toHaveLength(1)
})

test('one container lost to an outage is named while the others stream', async () => {
  const view = renderViewer(
    [container('a'), container('b')],
    undefined,
    serverDown
  )
  await waitFor(() => expect(FakeWebSocket.opened).toHaveLength(2))
  const [healthy, failing] = FakeWebSocket.opened
  act(() => {
    healthy!.onopen?.()
    failing!.onclose?.({ code: 1006 })
  })
  await view.findByText(/Lost the stream from example-b/)
  expect(view.queryByText(/Connection lost/)).toBeNull()
})

test('an environment with no containers says so instead of connecting forever', async () => {
  const view = renderViewer([])

  await view.findByText('No containers are running in this environment.')
  expect(view.queryByText('Connecting to log stream...')).toBeNull()
  expect(FakeWebSocket.opened).toHaveLength(0)
})

describe('what the viewer hands off', () => {
  const MODE_KEY = 'temps:runtime-logs:mode:example'
  afterEach(() => localStorage.removeItem(MODE_KEY))

  test('Live hands off the container it tails', async () => {
    const subjects = createPageSubjectStore()
    renderViewer([container('a')], subjects)
    await waitFor(() =>
      expect(subjects.get()).toMatchObject({
        kind: 'runtime_logs',
        mode: 'live',
        environmentId: 3,
        containerId: 'a',
      })
    )
  })

  test('Interval polls the whole environment, so it hands off every container', async () => {
    localStorage.setItem(
      MODE_KEY,
      JSON.stringify({ kind: 'interval', ms: 5000 })
    )
    mockApi({
      'GET /projects/7/environments': () =>
        jsonResponse([
          { id: 3, name: 'production', slug: 'production', is_preview: false },
        ]),
      'GET /projects/7/environments/3/containers': () =>
        jsonResponse({ containers: [container('a')] }),
      'POST /logs/search': () => jsonResponse({ lines: [] }),
    })
    const subjects = createPageSubjectStore()
    render(
      <QueryClientProvider
        client={
          new QueryClient({ defaultOptions: { queries: { retry: false } } })
        }
      >
        <PageSubjectStoreContext.Provider value={subjects}>
          <MemoryRouter>
            <LogViewer
              project={{ id: 7, slug: 'example' } as unknown as ProjectResponse}
            />
          </MemoryRouter>
        </PageSubjectStoreContext.Provider>
      </QueryClientProvider>
    )
    await waitFor(() =>
      expect(subjects.get()).toMatchObject({
        kind: 'runtime_logs',
        mode: 'live',
        environmentId: 3,
        containerId: null,
      })
    )
  })
})
