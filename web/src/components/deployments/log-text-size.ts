// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

const ANSI_SEQUENCE = new RegExp(
  `${String.fromCharCode(27)}\\[[\\d;]*[A-Za-z]`,
  'g'
)

/** How many lines of text a message takes: one, plus one per line break. */
export function textLineCount(message: string): number {
  let lines = 1
  let at = message.indexOf('\n')
  while (at !== -1) {
    lines += 1
    at = message.indexOf('\n', at + 1)
  }
  return lines
}

/** Columns of the widest line of text, not counting colour codes. */
export function widestColumns(logs: { message: string }[]): number {
  let widest = 0
  for (const { message } of logs) {
    if (message.length <= widest) continue
    for (const line of message.replace(ANSI_SEQUENCE, '').split('\n'))
      widest = Math.max(widest, line.length)
  }
  return widest
}
