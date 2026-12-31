// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterEach, beforeEach, describe, expect, test } from 'bun:test'
import { client } from '@/api/client/client.gen'
import { restoreApiClient } from '@/test/api-client'
import {
  containerTerminalUrl,
  describeSessionEnd,
  foreignApiHost,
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
