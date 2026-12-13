// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { describe, expect, spyOn, test } from 'bun:test'
import { colors, header, icons, json, keyValue, list } from './output.js'
import { isQuietMode, setQuietMode } from './spinner.js'

function captureOutput(quiet: boolean, render: () => void): string[] {
  const previous = isQuietMode()
  const lines: string[] = []
  const log = spyOn(console, 'log').mockImplementation((line = '') => {
    lines.push(line)
  })
  try {
    setQuietMode(quiet)
    render()
    return lines
  } finally {
    setQuietMode(previous)
    log.mockRestore()
  }
}

describe('terminal data rendering', () => {
  test('sizes the heading after cleaning a database or destination name', () => {
    const title = 'db\x1b[31m-one\x1b[0m'
    expect(captureOutput(false, () => header(title))).toEqual([
      '',
      colors.bold('db-one'),
      colors.muted('─'.repeat(10)),
    ])
  })

  test('keeps node, replication slot and connection diagnostics on a single line', () => {
    const lines = captureOutput(false, () => {
      keyValue('worker\x07\u202e', 'sync\r\nfailed')
      keyValue('slot\t1', 'active')
      keyValue('Last Sync Failed', '\x1b]0;title\x07retry later')
      keyValue('archive_command', null)
    })
    expect(lines).toEqual([
      `  ${colors.muted('worker:')} sync failed`,
      `  ${colors.muted('slot 1:')} active`,
      `  ${colors.muted('Last Sync Failed:')} retry later`,
      `  ${colors.muted('archive_command:')} ${colors.muted('not set')}`,
    ])
  })

  test('keeps label text and the trusted warning prefix', () => {
    const lines = captureOutput(false, () => {
      list(['地域\u2066', 'München\x9b0m'])
      list(['slot\nwarning'], icons.warning)
    })
    expect(lines).toEqual([
      `  ${icons.bullet} 地域`,
      `  ${icons.bullet} München`,
      `  ${icons.warning} slot warning`,
    ])
  })

  test('quiet mode prints only the unchanged JSON payload', () => {
    const label = 'line\nwith\tformatting\x1b[0m'
    const lines = captureOutput(true, () => {
      header(label)
      keyValue(label, label)
      list([label])
      json({ label })
    })
    expect(lines).toEqual([JSON.stringify({ label }, null, 2)])
  })
})
