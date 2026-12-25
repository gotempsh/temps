// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

/**
 * Tells the server which requests somebody asked for.
 *
 * A console page keeps refreshing itself, so to the server an abandoned page
 * looks like one in use, and a session would never end for lack of use. Every
 * request sent when nobody touched the page for a while is therefore marked
 * as the page's own. The opposite also happens: somebody can type for a long
 * time (in a terminal, in an editor) without a request. Input then sends one
 * small request of its own, at most once per interval.
 */

export const BACKGROUND_HEADER = 'X-Temps-Background'

/** How long after the last input a request still counts as somebody's. */
export const IN_USE_MS = 60_000

/**
 * The least time between two reports of input. The server allows for exactly
 * this much when it decides that a session was not used: keep it equal to
 * `CONSOLE_REPORT_INTERVAL` in `crates/temps-auth/src/session_idle.rs`.
 */
export const REPORT_MS = 30_000

/** Sent to the window for input this page cannot see: inside a plugin's page. */
export const INPUT_ELSEWHERE = 'temps:input'

const INPUT_EVENTS = [
  'pointerdown',
  'keydown',
  'wheel',
  'touchstart',
  INPUT_ELSEWHERE,
] as const

export interface SessionActivity {
  /** Request interceptor: marks a request nobody asked for. */
  mark: (request: Request) => Request
  /** Record input; sends `keepAlive` when nothing else told the server. */
  input: () => void
}

export function createSessionActivity({
  keepAlive,
  now = Date.now,
}: {
  keepAlive: () => void
  now?: () => number
}): SessionActivity {
  // Opening the page is somebody using it.
  let lastInput = now()
  let lastReported = 0
  const background = () => {
    if (now() - lastInput > IN_USE_MS) return true
    lastReported = now()
    return false
  }
  return {
    mark(request) {
      if (background()) request.headers.set(BACKGROUND_HEADER, '1')
      return request
    },
    input() {
      lastInput = now()
      if (lastInput - lastReported <= REPORT_MS) return
      // Set first: a burst of input sends one request, not one per key.
      lastReported = lastInput
      keepAlive()
    },
  }
}

/** Listen for input anywhere on the page. Returns how to stop. */
export function watchInput(activity: SessionActivity): () => void {
  // Capture, so a widget that stops its events (a terminal) still counts.
  const options = { capture: true, passive: true }
  for (const event of INPUT_EVENTS) {
    window.addEventListener(event, activity.input, options)
  }
  return () => {
    for (const event of INPUT_EVENTS) {
      window.removeEventListener(event, activity.input, options)
    }
  }
}
