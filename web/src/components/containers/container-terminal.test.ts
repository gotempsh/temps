// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { describe, expect, test } from 'bun:test'
import { containerTerminalUrl, describeSessionEnd } from './container-terminal'

describe('containerTerminalUrl', () => {
  const target = { projectId: '7', environmentId: '3', containerId: 'abc123' }

  test('uses the secure scheme only on HTTPS pages', () => {
    expect(
      containerTerminalUrl(target, {
        protocol: 'https:',
        host: 'console.example.com',
      })
    ).toBe(
      'wss://console.example.com/api/projects/7/environments/3/containers/abc123/terminal'
    )
    expect(
      containerTerminalUrl(target, {
        protocol: 'http:',
        host: 'localhost:3000',
      })
    ).toStartWith('ws://localhost:3000/')
  })

  test('escapes the container id', () => {
    expect(
      containerTerminalUrl(
        { ...target, containerId: '../x?y' },
        { protocol: 'http:', host: 'localhost' }
      )
    ).toEndWith('/containers/..%2Fx%3Fy/terminal')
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
