// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterEach, beforeEach, describe, expect, test } from 'bun:test'
import { client } from '@/api/client/client.gen'
import { restoreApiClient } from '@/test/api-client'
import {
  containerTerminalUrl,
  describeSessionEnd,
  foreignApiHost,
  terminalOutputWriter,
} from './container-terminal'

describe('containerTerminalUrl', () => {
  const target = { projectId: '7', environmentId: '3', containerId: 'abc123' }
  const saved = client.getConfig()
  beforeEach(() => client.setConfig({ baseUrl: '/api' }))
  afterEach(() => restoreApiClient(saved))

  test('uses the secure scheme only on HTTPS pages', () => {
    expect(containerTerminalUrl(target, 'https://console.example.com')).toBe(
      'wss://console.example.com/api/projects/7/environments/3/containers/abc123/terminal'
    )
    expect(containerTerminalUrl(target, 'http://localhost:3000')).toStartWith(
      'ws://localhost:3000/'
    )
  })

  test('follows the base URL an embedding page configured', () => {
    const path = '/projects/7/environments/3/containers/abc123/terminal'

    client.setConfig({ baseUrl: '/instance/api' })
    expect(containerTerminalUrl(target, 'https://example.test')).toBe(
      `wss://example.test/instance/api${path}`
    )

    // Relative to the page, like the console's other requests.
    client.setConfig({ baseUrl: './api' })
    expect(containerTerminalUrl(target, 'https://example.test/edition/')).toBe(
      `wss://example.test/edition/api${path}`
    )
  })

  test('escapes the container id', () => {
    expect(
      containerTerminalUrl(
        { ...target, containerId: '../x?y' },
        'http://localhost'
      )
    ).toEndWith('/containers/..%2Fx%3Fy/terminal')
  })
})

describe('foreignApiHost', () => {
  test('names the API host only when the page is on another one', () => {
    const url = 'wss://api.example.test/v1/terminal'
    expect(foreignApiHost(url, 'api.example.test')).toBeNull()
    expect(foreignApiHost(url, 'console.example.test')).toBe('api.example.test')
    // The server compares ports too.
    expect(foreignApiHost(url, 'api.example.test:8443')).toBe(
      'api.example.test'
    )
  })
})

describe('describeSessionEnd', () => {
  test('prefers what the server said over how the connection ended', () => {
    expect(describeSessionEnd(true, { type: 'exit', code: 0 })).toBe(
      'Shell exited with code 0'
    )
    expect(describeSessionEnd(true, { type: 'error', message: 'busy' })).toBe(
      'busy'
    )
  })

  test('tells a failed connection from a dropped one', () => {
    expect(describeSessionEnd(false, null)).toContain('Could not connect')
    expect(describeSessionEnd(true, null)).toContain('15 minutes')
  })
})

describe('terminalOutputWriter', () => {
  /** A terminal that draws only when told to. */
  function slowTerminal() {
    const written: string[] = []
    const drawn: (() => void)[] = []
    return {
      written,
      write(data: Uint8Array | string, onParsed?: () => void) {
        written.push(typeof data === 'string' ? data : `${data.length} bytes`)
        if (onParsed) drawn.push(onParsed)
      },
      drawAll() {
        while (drawn.length > 0) drawn.shift()!()
      },
    }
  }

  test('skips what the terminal cannot keep up with, and says so', () => {
    const terminal = slowTerminal()
    const write = terminalOutputWriter(terminal, 3000)

    for (let i = 0; i < 5; i++) write(new Uint8Array(1024))
    expect(terminal.written).toEqual(['1024 bytes', '1024 bytes'])

    terminal.drawAll()
    expect(terminal.written).toHaveLength(3)
    expect(terminal.written[2]).toContain('3 KB of output skipped')

    // Caught up: output is shown again, and the notice is not repeated.
    write(new Uint8Array(10))
    terminal.drawAll()
    expect(terminal.written).toHaveLength(4)
    expect(terminal.written[3]).toBe('10 bytes')
  })

  test('applies the modes a program changed in what was skipped', () => {
    const terminal = slowTerminal()
    const write = terminalOutputWriter(terminal, 3000)
    const encoder = new TextEncoder()

    write(new Uint8Array(3000))
    // Skipped: an editor opens with the mouse on and closes again, the last
    // sequence arriving in two messages.
    write(encoder.encode('\x1b[?1049h\x1b[?1000;1006h text \x1b[?25l'))
    write(encoder.encode('\x1b[?1000;1006l\x1b[?25h\x1b[?10'))
    write(encoder.encode('49l$ '))
    terminal.drawAll()

    expect(terminal.written[1]).toStartWith(
      '\x1b[?1000l\x1b[?1006l\x1b[?25h\x1b[?1049l\x1b[0m'
    )

    // Used up: a later notice does not repeat them.
    write(new Uint8Array(3000))
    write(new Uint8Array(10))
    terminal.drawAll()
    expect(terminal.written).toHaveLength(4)
    expect(terminal.written[3]).toStartWith('\x1b[0m')
  })

  test('shows everything while the terminal keeps up', () => {
    const terminal = slowTerminal()
    const write = terminalOutputWriter(terminal, 3000)

    // More than the limit, but never waiting together.
    for (let i = 0; i < 5; i++) {
      write(new Uint8Array(4000))
      terminal.drawAll()
    }
    expect(terminal.written).toEqual(Array(5).fill('4000 bytes'))
  })
})
