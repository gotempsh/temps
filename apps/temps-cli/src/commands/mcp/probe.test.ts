// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterEach, describe, expect, spyOn, test } from 'bun:test'
import { checkMcpKey } from './probe.js'

const URL_MCP = 'https://temps.example.test/mcp'

describe('checkMcpKey', () => {
  let fetchSpy: { mockRestore(): void } | undefined
  afterEach(() => fetchSpy?.mockRestore())
  const answering = (answer: () => Promise<Response>) => {
    const calls: [string, RequestInit][] = []
    fetchSpy = spyOn(globalThis, 'fetch').mockImplementation((async (url: string, init: RequestInit) => {
      calls.push([url, init])
      return answer()
    }) as never)
    return calls
  }

  test('sends the key to that address only, and takes a success for accepted', async () => {
    const calls = answering(async () => new Response('{}', { status: 200 }))
    expect(await checkMcpKey(URL_MCP, 'tk_key')).toEqual({ state: 'accepted' })
    expect(calls).toHaveLength(1)
    expect(calls[0]![0]).toBe(URL_MCP)
    expect(calls[0]![1].redirect).toBe('error')
    expect(new Headers(calls[0]![1].headers).get('authorization')).toBe('Bearer tk_key')
  })

  test('only a 401 is a rejected key', async () => {
    answering(async () => new Response('', { status: 401 }))
    expect(await checkMcpKey(URL_MCP, 'tk_key')).toEqual({ state: 'rejected' })
  })

  test.each([403, 404, 429, 500, 503])('a %d says nothing about the key', async (status) => {
    answering(async () => new Response('', { status }))
    expect(await checkMcpKey(URL_MCP, 'tk_key')).toEqual({
      state: 'unknown',
      reason: `the instance answered ${status}`,
    })
  })

  test('no answer says nothing about the key', async () => {
    answering(async () => {
      throw new Error('connection refused')
    })
    expect(await checkMcpKey(URL_MCP, 'tk_key')).toEqual({ state: 'unknown', reason: 'connection refused' })
  })
})
