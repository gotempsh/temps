// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { expect, test } from 'bun:test'
import { installBrowserWindow } from '@/test/dom'
import { createFakeTimers } from '@/test/fake-timers'
import {
  connectLogStream,
  STREAM_CONNECT_TIMEOUT_MS,
  type LogStreamOptions,
  type StreamAccess,
  UPGRADE_FAILING,
} from './logStreamConnection'

installBrowserWindow()

const settle = async () => {
  for (let i = 0; i < 5; i++) await Promise.resolve()
}

function harness(options: LogStreamOptions = {}) {
  const timers = createFakeTimers()
  const sockets: WebSocket[] = []
  const dialedAt: number[] = []
  const states: string[] = []
  const messages: string[] = []
  const replaced: boolean[] = []
  const dispose = connectLogStream(
    () => {
      const ws = { close() {} } as WebSocket
      sockets.push(ws)
      dialedAt.push(timers.now())
      return ws
    },
    (state, message) => {
      states.push(state)
      if (message) messages.push(message)
    },
    (_event, replacesBuffer) => replaced.push(replacesBuffer),
    { ...timers, random: () => 1, ...options }
  )
  const socket = () => sockets[sockets.length - 1]!
  return {
    timers,
    sockets,
    dialedAt,
    states,
    messages,
    replaced,
    dispose,
    state: () => states[states.length - 1],
    open: () => socket().onopen?.call(socket(), {} as Event),
    send: (data: string) =>
      socket().onmessage?.call(socket(), { data } as MessageEvent),
    close: (code = 1006, reason = '') =>
      socket().onclose?.call(socket(), { code, reason } as CloseEvent),
  }
}

/** Fails every attempt for `ms`, the way a stopped server does. */
async function outage(h: ReturnType<typeof harness>, ms: number) {
  const end = h.timers.now() + ms
  while (h.timers.now() < end && h.state() !== 'error') {
    const dialed = h.sockets.length
    h.close()
    await settle()
    while (h.sockets.length === dialed && h.timers.pending() > 0) {
      h.timers.advance(250)
    }
  }
}

test('an outage is retried with a capped backoff for as long as it lasts', async () => {
  const h = harness({ checkAccess: async () => ({ kind: 'unreachable' }) })
  h.open()
  h.send('hello')
  h.timers.advance(5_000)
  await outage(h, 10 * 60_000)
  expect(h.state()).toBe('reconnecting')
  const gaps = h.dialedAt.slice(1).map((at, i) => at - h.dialedAt[i]!)
  expect(gaps.slice(1, 7)).toEqual([
    2_000, 4_000, 8_000, 10_000, 10_000, 10_000,
  ])
  // Ten minutes down: about six attempts a minute, not a flood.
  expect(h.sockets.length).toBeLessThan(70)
  // And it comes back by itself.
  h.open()
  expect(h.state()).toBe('connected')
  h.dispose()
})

test('an outage is never reported as an error, even on the first connection', async () => {
  const h = harness({ checkAccess: () => Promise.reject(new Error('offline')) })
  await outage(h, 120_000)
  expect(h.states).not.toContain('error')
  expect(h.states.slice(0, 2)).toEqual(['connecting', 'reconnecting'])
  h.dispose()
})

test.each([
  ['signed out', 'Sign in again'],
  ['forbidden', 'No access'],
  ['not found', 'No longer exists'],
])('a stream refused as %s stops, and says why', async (_name, reason) => {
  const h = harness({
    checkAccess: async () => ({ kind: 'refused', reason }),
  })
  await outage(h, 10 * 60_000)
  expect(h.state()).toBe('error')
  expect(h.messages).toEqual([reason])
  expect(h.sockets).toHaveLength(3)
  expect(h.timers.pending()).toBe(0)
  window.dispatchEvent(new Event('online'))
  h.timers.advance(10 * 60_000)
  expect(h.sockets).toHaveLength(3)
  h.dispose()
})

test('a proxy answering 404 once while its server restarts does not stop the stream', async () => {
  const answers: StreamAccess[] = [
    { kind: 'unreachable' },
    { kind: 'refused', reason: 'gone' },
    { kind: 'unreachable' },
  ]
  const h = harness({
    checkAccess: async () => answers.shift() ?? { kind: 'unreachable' },
  })
  await outage(h, 120_000)
  expect(h.state()).toBe('reconnecting')
  h.dispose()
})

test('upgrades failing while requests work are retried, with a hint', async () => {
  const h = harness({ checkAccess: async () => ({ kind: 'available' }) })
  await outage(h, 10_000)
  expect(h.messages).not.toContain(UPGRADE_FAILING)
  await outage(h, 10 * 60_000)
  expect(h.state()).toBe('reconnecting')
  expect(h.messages[h.messages.length - 1]).toBe(UPGRADE_FAILING)
  // The proxy finished reloading.
  h.open()
  expect(h.state()).toBe('connected')
  h.timers.advance(5_000)
  const said = h.messages.length
  h.close()
  expect(h.messages).toHaveLength(said)
  h.dispose()
})

test('a slow answer about access neither delays nor ends a stream that connects', async () => {
  let answer: (access: StreamAccess) => void = () => {}
  let signal: AbortSignal | undefined
  const h = harness({
    checkAccess: (s) => {
      signal = s
      return new Promise((resolve) => (answer = resolve))
    },
  })
  h.close()
  h.timers.advance(1_000)
  expect(h.sockets).toHaveLength(2)
  h.open()
  expect(signal?.aborted).toBe(true)
  for (let i = 0; i < 5; i++) answer({ kind: 'refused', reason: 'no' })
  await settle()
  expect(h.state()).toBe('connected')
  h.dispose()
})

test('a server that accepts and drops the stream at once is not asked forever', () => {
  const h = harness()
  for (let i = 0; i < 3; i++) {
    h.open()
    h.send('hello')
    h.close()
    h.timers.advance(5_000)
  }
  expect(h.sockets).toHaveLength(3)
  expect(h.state()).toBe('error')
  h.dispose()
})

test('a stream that worked and drops again starts from the first delay', () => {
  const h = harness()
  for (let i = 0; i < 6; i++) {
    h.open()
    h.timers.advance(3_000)
    h.close()
    const droppedAt = h.timers.now()
    h.timers.advance(1_000)
    expect(h.dialedAt[h.dialedAt.length - 1]).toBe(droppedAt + 1_000)
  }
  expect(h.states).not.toContain('error')
  h.dispose()
})

test('an upgrade nobody answers is abandoned and tried again', () => {
  const h = harness()
  let closed = false
  h.sockets[0]!.close = () => {
    closed = true
  }
  h.timers.advance(STREAM_CONNECT_TIMEOUT_MS)
  expect(closed).toBe(true)
  expect(h.state()).toBe('reconnecting')
  h.timers.advance(1_000)
  expect(h.sockets).toHaveLength(2)
  h.dispose()
})

test('an empty close retries; a completed stream with data does not', () => {
  const h = harness()
  h.open()
  h.close(1000)
  h.timers.advance(1_000)
  expect(h.sockets).toHaveLength(2)
  h.open()
  h.send('hello')
  h.close(1000)
  expect(h.state()).toBe('complete')
  h.timers.advance(60_000)
  expect(h.sockets).toHaveLength(2)
  h.dispose()
})

test('an empty close is final where the caller says so', () => {
  const h = harness({ emptyEndIsFinal: true })
  h.open()
  h.close(1000)
  expect(h.state()).toBe('complete')
  expect(h.timers.pending()).toBe(0)
  h.dispose()
})

test('an explicit server failure after an error payload does not retry forever', () => {
  const h = harness()
  for (let i = 0; i < 3; i++) {
    h.open()
    h.send('{"error":"unavailable"}')
    h.close(1011, 'container logs unavailable')
    h.timers.advance(5_000)
  }
  expect(h.state()).toBe('error')
  expect(h.messages).toEqual(['container logs unavailable'])
  expect(h.sockets).toHaveLength(3)
  h.dispose()
})

// The server accepts the socket first and then may take 90 s to prepare the
// stream, so a failing one looks open and quiet for that long.
test.each([3_000, 90_000])(
  'a stream that fails %d ms after opening stops too',
  (failsAfter) => {
    const h = harness()
    for (let i = 0; i < 10 && h.state() !== 'error'; i++) {
      h.open()
      h.timers.advance(failsAfter)
      h.send('{"error":"unavailable"}')
      h.close(1011, 'container logs unavailable')
      h.timers.advance(10_000)
    }
    expect(h.state()).toBe('error')
    expect(h.sockets).toHaveLength(3)
    h.dispose()
  }
)

test('failures far apart do not add up', () => {
  const h = harness()
  for (let i = 0; i < 10; i++) {
    h.open()
    h.send('hello')
    h.timers.advance(5 * 60_000)
    h.close(1011, 'log stream failed')
    h.timers.advance(10_000)
  }
  expect(h.state()).toBe('reconnecting')
  h.dispose()
})

test('an outage after a working stream clears earlier failures', () => {
  const h = harness()
  for (let i = 0; i < 2; i++) {
    h.open()
    h.close(1011)
    h.timers.advance(10_000)
  }
  h.open()
  h.timers.advance(3_000)
  h.close(1006)
  h.timers.advance(10_000)
  h.open()
  h.close(1011)
  expect(h.state()).toBe('reconnecting')
  h.dispose()
})

test('cleanup cancels retries, checks and wake-ups, and ignores late events', async () => {
  let signal: AbortSignal | undefined
  const h = harness({
    checkAccess: (s) => {
      signal = s
      return new Promise(() => {})
    },
  })
  const ws = h.sockets[0]!
  const oldClose = ws.onclose!
  h.close()
  h.dispose()
  const count = h.states.length
  oldClose.call(ws, { code: 1006 } as CloseEvent)
  window.dispatchEvent(new Event('online'))
  document.dispatchEvent(new Event('visibilitychange'))
  h.timers.advance(60_000)
  await settle()
  expect(signal?.aborted).toBe(true)
  expect(h.timers.pending()).toBe(0)
  expect(h.sockets).toHaveLength(1)
  expect(h.states).toHaveLength(count)
})

test('the first frame of a replacement socket is marked as replacing the buffer', () => {
  const h = harness()
  h.open()
  h.send('a')
  h.send('b')
  h.timers.advance(3_000)
  h.close()
  h.timers.advance(1_000)
  h.open()
  h.send('a')
  h.send('b')
  expect(h.replaced).toEqual([false, false, true, false])
  h.dispose()
})
