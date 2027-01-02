// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

const BASE_RECONNECT_DELAY_MS = 1_000
/** Longest wait between two attempts, however long the outage lasts. */
export const MAX_RECONNECT_DELAY_MS = 10_000

/**
 * Wait before reconnect attempt `attempt` (0-based): 1s, 2s, 4s, 8s, 10s…,
 * each shortened by a random amount of up to half. A restarted server drops
 * every open console at the same instant; without the randomness they would
 * all come back at the same instant too.
 */
export function reconnectDelayMs(
  attempt: number,
  random: () => number = Math.random
): number {
  const delay = Math.min(
    BASE_RECONNECT_DELAY_MS * 2 ** Math.max(0, attempt),
    MAX_RECONNECT_DELAY_MS
  )
  return Math.round(delay * (0.5 + random() / 2))
}

export interface ReconnectOptions {
  schedule?: typeof setTimeout
  cancel?: typeof clearTimeout
  random?: () => number
}

export interface Reconnector {
  /** Connect again after the next delay, or sooner if the browser wakes us. */
  schedule(): void
  /** The stream works again: the next failure starts from the first delay. */
  reset(): void
  /** Drop a pending attempt. Later `schedule` calls still work. */
  cancel(): void
}

/**
 * Keeps one dropped stream coming back, without an attempt limit: an outage
 * ends when it ends, and a page nobody reloads has to notice. The caller
 * decides what is *not* an outage and stops scheduling.
 *
 * While an attempt is pending, the browser coming back online or the tab
 * becoming visible runs it at once: timers of a hidden tab are throttled, and
 * somebody looking at the page should not wait out a long delay.
 */
export function createReconnector(
  connect: () => void,
  {
    schedule: setTimer = setTimeout,
    cancel: clearTimer = clearTimeout,
    random = Math.random,
  }: ReconnectOptions = {}
): Reconnector {
  let attempt = 0
  let timer: ReturnType<typeof setTimeout> | undefined

  const cancel = () => {
    if (timer === undefined) return
    clearTimer(timer)
    timer = undefined
    window.removeEventListener('online', onOnline)
    document.removeEventListener('visibilitychange', onVisibility)
  }
  const run = () => {
    cancel()
    connect()
  }
  const onOnline = () => {
    // The network just changed, so what earlier attempts found says nothing.
    attempt = 0
    run()
  }
  const onVisibility = () => {
    if (document.visibilityState === 'visible') run()
  }

  return {
    schedule() {
      cancel()
      timer = setTimer(run, reconnectDelayMs(attempt++, random))
      window.addEventListener('online', onOnline)
      document.addEventListener('visibilitychange', onVisibility)
    },
    reset() {
      attempt = 0
    },
    cancel,
  }
}
