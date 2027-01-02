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

/**
 * A key per log line: its number, which is also the same after the log is read
 * again. Two writers to one log can give two lines the same number, and rows
 * with one key would be drawn wrong, so a repeat gets a key of its own.
 */
export function lineKeys(logs: { line: number }[]): string[] {
  const seen = new Map<number, number>()
  return logs.map(({ line }) => {
    const repeats = seen.get(line) ?? 0
    seen.set(line, repeats + 1)
    return repeats === 0 ? `${line}` : `${line}-${repeats}`
  })
}
