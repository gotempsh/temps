// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

/** A background tab gets no animation frames; its lines are flushed by this. */
const HIDDEN_TAB_FLUSH_MS = 250

export interface LiveLineBatch<T> {
  push: (line: T) => void
  /** Hand over what is waiting now, e.g. before the stream is torn down. */
  flush: () => void
}

/**
 * Collects lines that arrive one per socket message and hands them over once
 * per frame, so a busy build renders once per frame, not once per line. Keeps
 * at most the newest `maxLines` while waiting, as the viewer itself does.
 */
export function createLiveLineBatch<T>(
  deliver: (lines: T[]) => void,
  maxLines: number
): LiveLineBatch<T> {
  let waiting: T[] = []
  let frame: number | null = null
  let timer: ReturnType<typeof setTimeout> | null = null

  const flush = () => {
    if (frame !== null) cancelAnimationFrame(frame)
    if (timer !== null) clearTimeout(timer)
    frame = null
    timer = null
    if (waiting.length === 0) return
    const lines = waiting.slice(-maxLines)
    waiting = []
    deliver(lines)
  }

  return {
    push: (line) => {
      waiting.push(line)
      // Trimmed in bulk: a shift per line would copy the array every time.
      if (waiting.length >= maxLines * 2) waiting = waiting.slice(-maxLines)
      if (timer !== null) return
      frame = requestAnimationFrame(flush)
      timer = setTimeout(flush, HIDDEN_TAB_FLUSH_MS)
    },
    flush,
  }
}
