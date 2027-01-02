// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

const ANSI_SEQUENCE = new RegExp(
  `${String.fromCharCode(27)}\\[[\\d;]*[A-Za-z]`,
  'g'
)

const LINE_BREAK = /\r\n|\r|\n/g

/** How many lines of text a message takes: one, plus one per line break. */
export function textLineCount(message: string): number {
  return 1 + (message.match(LINE_BREAK)?.length ?? 0)
}

/** Columns of the widest line of text, not counting colour codes. */
export function widestColumns(logs: { message: string }[]): number {
  let widest = 0
  for (const { message } of logs) {
    if (message.length <= widest) continue
    for (const line of message.replace(ANSI_SEQUENCE, '').split(LINE_BREAK))
      widest = Math.max(widest, line.length)
  }
  return widest
}

const keyOfLine = new WeakMap<object, string>()

/**
 * A key per log line: its number, which is also the same after the log is read
 * again. Two writers to one log can give two lines the same number, and rows
 * with one key would be drawn wrong, so a repeat gets a key of its own.
 *
 * A line keeps its key for good: a filter that hides the first of two lines
 * with one number, or the cap dropping it, must not hand its key, and the
 * height measured for it, to the other.
 */
export function lineKeys(logs: { line: number }[]): string[] {
  const taken = new Set<string>()
  const keys = logs.map((log) => {
    const known = keyOfLine.get(log)
    // Two lines that were each given a key while the other was away can have
    // the same one; the later of them gets a new key below.
    if (known === undefined || taken.has(known)) return undefined
    taken.add(known)
    return known
  })
  return keys.map((known, index) => {
    if (known !== undefined) return known
    const { line } = logs[index]
    let key = `${line}`
    for (let repeat = 1; taken.has(key); repeat++) key = `${line}-${repeat}`
    taken.add(key)
    keyOfLine.set(logs[index], key)
    return key
  })
}
