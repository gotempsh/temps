// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterEach, describe, expect, test } from 'bun:test'
import { installBrowserWindow } from '@/test/dom'
import { createFakeTimers } from '@/test/fake-timers'
import {
  createReconnector,
  MAX_RECONNECT_DELAY_MS,
  reconnectDelayMs,
} from './stream-reconnect'

installBrowserWindow()

const visibility = (state: DocumentVisibilityState) => {
  Object.defineProperty(document, 'visibilityState', {
    configurable: true,
    value: state,
  })
  document.dispatchEvent(new Event('visibilitychange'))
}
afterEach(() => {
  Reflect.deleteProperty(document, 'visibilityState')
})

describe('reconnectDelayMs', () => {
  const longest = () => 1
  test('doubles and is capped', () => {
    expect(
      [0, 1, 2, 3, 4, 50].map((n) => reconnectDelayMs(n, longest))
    ).toEqual([1_000, 2_000, 4_000, 8_000, 10_000, 10_000])
  })

  test('is never shorter than half, so jitter cannot turn into a burst', () => {
    expect(reconnectDelayMs(0, () => 0)).toBe(500)
    expect(reconnectDelayMs(50, () => 0)).toBe(MAX_RECONNECT_DELAY_MS / 2)
  })

  test('spreads consoles that lost the same server at the same instant', () => {
    // 1,000 tabs dropped together, server back 60 s later: when each returns.
    const returns = Array.from({ length: 1_000 }, () => {
      let at = 0
      for (let attempt = 0; at < 60_000; attempt++)
        at += reconnectDelayMs(attempt)
      return at - 60_000
    })
    const perSecond = new Map<number, number>()
    for (const at of returns) {
      const second = Math.floor(at / 1_000)
      perSecond.set(second, (perSecond.get(second) ?? 0) + 1)
    }
    expect(Math.max(...returns)).toBeLessThan(MAX_RECONNECT_DELAY_MS)
    expect(perSecond.size).toBeGreaterThan(8)
    expect(Math.max(...perSecond.values())).toBeLessThan(300)
  })
})

describe('createReconnector', () => {
  function setup() {
    const timers = createFakeTimers()
    const dialedAt: number[] = []
    const reconnector = createReconnector(() => dialedAt.push(timers.now()), {
      ...timers,
      random: () => 1,
    })
    return { timers, dialedAt, reconnector }
  }

  test('online dials at once and starts the backoff over', () => {
    const { timers, dialedAt, reconnector } = setup()
    for (let i = 0; i < 4; i++) {
      reconnector.schedule()
      timers.advance(MAX_RECONNECT_DELAY_MS)
    }
    dialedAt.length = 0
    const start = timers.now()
    reconnector.schedule()
    timers.advance(100)
    window.dispatchEvent(new Event('online'))
    expect(dialedAt).toEqual([start + 100])
    // The replaced timer does not dial a second time.
    timers.advance(60_000)
    expect(dialedAt).toHaveLength(1)
    reconnector.schedule()
    timers.advance(1_000)
    expect(dialedAt).toHaveLength(2)
  })

  test('a tab that becomes visible dials at once; one that hides does not', () => {
    const { timers, dialedAt, reconnector } = setup()
    reconnector.schedule()
    visibility('hidden')
    expect(dialedAt).toHaveLength(0)
    visibility('visible')
    expect(dialedAt).toEqual([0])
    timers.advance(60_000)
    expect(dialedAt).toHaveLength(1)
  })

  test('nothing wakes a stream that is not waiting', () => {
    const { timers, dialedAt, reconnector } = setup()
    window.dispatchEvent(new Event('online'))
    visibility('visible')
    reconnector.schedule()
    reconnector.cancel()
    window.dispatchEvent(new Event('online'))
    visibility('visible')
    timers.advance(60_000)
    expect(dialedAt).toEqual([])
    expect(timers.pending()).toBe(0)
  })
})
