// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterEach, expect, test } from 'bun:test'
import { jsonResponse, mockApi, restoreAllMockApis } from '@/test/fetch-mock'
import { answersInitialize, pluginServesMcp } from './plugin-mcp-probe'

afterEach(restoreAllMockApis)

const INITIALIZED = {
  jsonrpc: '2.0',
  id: 1,
  result: { protocolVersion: '2025-03-26', capabilities: { tools: {} } },
}

const events = (...chunks: string[]) =>
  new Response(
    new ReadableStream<Uint8Array>({
      start(controller) {
        for (const chunk of chunks)
          controller.enqueue(new TextEncoder().encode(chunk))
        controller.close()
      },
    }),
    { headers: { 'Content-Type': 'text/event-stream' } }
  )

test('asks the plugin the way an app does first, at its own endpoint', async () => {
  let asked: { accept: string | null; body: unknown } | undefined
  const api = mockApi({
    'POST /x/reports/mcp': async (request) => {
      asked = {
        accept: request.headers.get('accept'),
        body: await request.json(),
      }
      return jsonResponse(INITIALIZED)
    },
  })
  expect(await pluginServesMcp('reports')).toBe(true)
  expect(api.calls).toEqual([{ method: 'POST', path: '/x/reports/mcp' }])
  expect(asked?.accept).toContain('text/event-stream')
  expect(asked?.body).toMatchObject({
    jsonrpc: '2.0',
    id: 1,
    method: 'initialize',
  })
})

test('a plugin that is there and has no such endpoint does not serve MCP', async () => {
  for (const status of [400, 404, 405]) {
    mockApi({
      'POST /x/reports/mcp': () => jsonResponse({ title: 'No' }, status),
    })
    expect(await pluginServesMcp('reports')).toBe(false)
    restoreAllMockApis()
  }
})

test('an answer that is not MCP is a no', async () => {
  for (const body of [
    { ok: true },
    { jsonrpc: '2.0', id: 2, result: INITIALIZED.result },
    { jsonrpc: '2.0', id: 1, error: { code: -32601, message: 'no' } },
    { jsonrpc: '2.0', id: 1, result: { protocolVersion: 'latest' } },
  ]) {
    mockApi({ 'POST /x/reports/mcp': () => jsonResponse(body) })
    expect(await pluginServesMcp('reports')).toBe(false)
    restoreAllMockApis()
  }
  mockApi({
    'POST /x/reports/mcp': () =>
      new Response('<html>The page of the plugin</html>', {
        headers: { 'Content-Type': 'text/html' },
      }),
  })
  expect(await pluginServesMcp('reports')).toBe(false)
})

test('a plugin that could not be asked is not said to have answered no', async () => {
  for (const status of [500, 502, 503]) {
    mockApi({
      'POST /x/reports/mcp': () => jsonResponse({ title: 'Down' }, status),
    })
    await expect(pluginServesMcp('reports')).rejects.toThrow(String(status))
    restoreAllMockApis()
  }
  mockApi({
    'POST /x/reports/mcp': () => {
      throw new TypeError('Failed to fetch')
    },
  })
  await expect(pluginServesMcp('reports')).rejects.toThrow()
})

/** A plugin that never answers, as `fetch` reports one: until it is left. */
function silent() {
  const seen = { asked: 0, left: 0 }
  mockApi({
    'POST /x/reports/mcp': (request) =>
      new Promise<Response>((_, reject) => {
        seen.asked++
        const leave = () => {
          seen.left++
          reject(new DOMException('Aborted', 'AbortError'))
        }
        if (request.signal.aborted) leave()
        else request.signal.addEventListener('abort', leave)
      }),
  })
  return seen
}

test('a plugin that does not answer in time could not be asked', async () => {
  const seen = silent()
  await expect(pluginServesMcp('reports', undefined, 20)).rejects.toThrow()
  expect(seen).toEqual({ asked: 1, left: 1 })
})

test('a reader who leaves ends the question', async () => {
  const seen = silent()
  const leaving = new AbortController()
  const asked = pluginServesMcp('reports', leaving.signal)
  await new Promise((resolve) => setTimeout(resolve, 10))
  leaving.abort()
  await expect(asked).rejects.toThrow()
  expect(seen).toEqual({ asked: 1, left: 1 })
})

test('a reader who left already is not waited for', async () => {
  const seen = silent()
  const left = new AbortController()
  left.abort()
  await expect(pluginServesMcp('reports', left.signal)).rejects.toThrow()
  expect(seen.left).toBe(seen.asked)
})

test('an answer sent as events is read up to the answer, in whatever parts it comes', async () => {
  const answer = `data: ${JSON.stringify(INITIALIZED)}\n\n`
  expect(await answersInitialize(events(answer))).toBe(true)
  // Another message first, the answer cut in two, and line ends of another kind.
  expect(
    await answersInitialize(
      events(
        'event: message\r\ndata: {"jsonrpc":"2.0","method":"notifications/x"}\r\n\r\n',
        answer.slice(0, 20),
        answer.slice(20)
      )
    )
  ).toBe(true)
  // An answer whose last event was never ended.
  expect(
    await answersInitialize(events(`data: ${JSON.stringify(INITIALIZED)}`))
  ).toBe(true)
  expect(
    await answersInitialize(events('data: {"jsonrpc":"2.0","id":7}\n\n'))
  ).toBe(false)
})

test('a stream that stays open after the answer is left, not waited for', async () => {
  let cancelled = false
  const open = new Response(
    new ReadableStream<Uint8Array>({
      start(controller) {
        controller.enqueue(
          new TextEncoder().encode(`data: ${JSON.stringify(INITIALIZED)}\n\n`)
        )
      },
      cancel() {
        cancelled = true
      },
    }),
    { headers: { 'Content-Type': 'text/event-stream' } }
  )
  expect(await answersInitialize(open)).toBe(true)
  expect(cancelled).toBe(true)
})

test('an answer without end is read no further than its limit', async () => {
  let sent = 0
  const endless = new Response(
    new ReadableStream<Uint8Array>({
      pull(controller) {
        sent += 16 * 1024
        controller.enqueue(new TextEncoder().encode('x'.repeat(16 * 1024)))
      },
    }),
    { headers: { 'Content-Type': 'text/event-stream' } }
  )
  expect(await answersInitialize(endless)).toBe(false)
  expect(sent).toBeLessThanOrEqual(128 * 1024)
})
