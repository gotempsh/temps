// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

/**
 * A clock a test advances by hand, for code that takes its timers as options.
 * It leaves the real timers alone, which the shared `bun test` process needs.
 */
export function createFakeTimers() {
  let now = 0
  let nextId = 1
  const timers = new Map<number, { at: number; run: () => void }>()
  return {
    schedule: ((run: () => void, delay = 0) => {
      timers.set(nextId, { at: now + delay, run })
      return nextId++
    }) as unknown as typeof setTimeout,
    cancel: ((id: number) => {
      timers.delete(id)
    }) as unknown as typeof clearTimeout,
    pending: () => timers.size,
    now: () => now,
    /** Runs every timer due within the next `ms`, in order. */
    advance(ms: number) {
      const end = now + ms
      for (;;) {
        const due = [...timers.entries()]
          .filter(([, timer]) => timer.at <= end)
          .sort((a, b) => a[1].at - b[1].at)[0]
        if (!due) break
        timers.delete(due[0])
        now = due[1].at
        due[1].run()
      }
      now = end
    },
  }
}
