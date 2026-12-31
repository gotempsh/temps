// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterEach, expect, test } from 'bun:test'
import { client } from '@/api/client/client.gen'
import { jsonResponse, mockApi, restoreAllMockApis } from '@/test/fetch-mock'
import { answersInitialize, pluginServesMcp } from './plugin-mcp-probe'

afterEach(restoreAllMockApis)

const INITIALIZED = {
  jsonrpc: '2.0',
  id: 1,
  result: { protocolVersion: '2025-03-26', capabilities: { tools: {} } },
}

const eventsAs = (type: string, ...chunks: string[]) =>
  new Response(
    new ReadableStream<Uint8Array>({
      start(controller) {
        for (const chunk of chunks)
          controller.enqueue(new TextEncoder().encode(chunk))
        controller.close()
      },
    }),
    { headers: { 'Content-Type': type } }
  )
const events = (...chunks: string[]) => eventsAs('text/event-stream', ...chunks)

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

test('the question is a request of the console like any other', async () => {
  const seen: { mark: string | null } = { mark: null }
  // As the console marks a request nobody asked for.
  const mark = client.interceptors.request.use((request) => {
    request.headers.set('X-Temps-Background', '1')
    return request
  })
  try {
    mockApi({
      'POST /x/reports/mcp': (request) => {
        seen.mark = request.headers.get('X-Temps-Background')
        return jsonResponse(INITIALIZED)
      },
    })
    expect(await pluginServesMcp('reports')).toBe(true)
    expect(seen.mark).toBe('1')
  } finally {
    client.interceptors.request.eject(mark)
  }
})

test('a plugin that is there and has no such endpoint does not serve MCP', async () => {
  for (const status of [404, 405, 501]) {
    mockApi({
      'POST /x/reports/mcp': () => jsonResponse({ title: 'No' }, status),
    })
    expect(await pluginServesMcp('reports')).toBe(false)
    restoreAllMockApis()
  }
})

test('an answer that is not MCP with tools is a no', async () => {
  for (const body of [
    { ok: true },
    { jsonrpc: '2.0', id: 2, result: INITIALIZED.result },
    { jsonrpc: '2.0', id: 1, error: { code: -32601, message: 'no' } },
    {
      jsonrpc: '2.0',
      id: 1,
      result: { protocolVersion: 'latest', capabilities: { tools: {} } },
    },
    // A server of resources only has no tools for an agent to act with.
    {
      jsonrpc: '2.0',
      id: 1,
      result: {
        protocolVersion: '2025-03-26',
        capabilities: { resources: {} },
      },
    },
    { jsonrpc: '2.0', id: 1, result: { protocolVersion: '2025-03-26' } },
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

test('a refusal or a failure is not said to be a no', async () => {
  for (const status of [400, 401, 403, 408, 429, 500, 502, 503]) {
    mockApi({
      'POST /x/reports/mcp': () => jsonResponse({ title: 'Down' }, status),
    })
    // The status is what the page explains the failure by.
    await expect(pluginServesMcp('reports')).rejects.toMatchObject({ status })
    restoreAllMockApis()
  }
  mockApi({
    'POST /x/reports/mcp': () => {
      throw new TypeError('Failed to fetch')
    },
  })
  await expect(pluginServesMcp('reports')).rejects.toThrow()
})

test('a session that ended is told as the console tells it everywhere', async () => {
  mockApi({ 'POST /x/reports/mcp': () => jsonResponse({}, 401) })
  await expect(pluginServesMcp('reports')).rejects.toMatchObject({
    status: 401,
    title: 'Authentication Required',
  })
})

test('an endpoint behind a redirect is a no, and the redirect is not followed', async () => {
  let policy: string | undefined
  const api = mockApi({
    'POST /x/reports/mcp': (request) => {
      policy = request.redirect
      return new Response(null, {
        status: 307,
        headers: { Location: '/api/x/reports/mcp/' },
      })
    },
    'POST /x/reports/mcp/': () => jsonResponse(INITIALIZED),
  })
  // The CLI refuses a redirect, so the command would fail there.
  expect(await pluginServesMcp('reports')).toBe(false)
  expect(policy).toBe('manual')
  expect(api.calls).toHaveLength(1)
})

test('nothing of a refusal is read', async () => {
  for (const status of [404, 503]) {
    let sent = 0
    let left = false
    mockApi({
      'POST /x/reports/mcp': () =>
        new Response(
          new ReadableStream<Uint8Array>({
            pull(controller) {
              sent++
              controller.enqueue(new TextEncoder().encode('x'.repeat(16384)))
            },
            cancel() {
              left = true
            },
          }),
          { status }
        ),
    })
    await pluginServesMcp('reports').catch(() => undefined)
    expect(left).toBe(true)
    expect(sent).toBeLessThanOrEqual(2)
    restoreAllMockApis()
  }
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
  // A media type is the same however it is cased.
  expect(
    await answersInitialize(
      eventsAs('Text/Event-Stream; charset=utf-8', answer)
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

test('the limit counts bytes, however the answer is cut into parts', async () => {
  const padded = (filler: string) =>
    JSON.stringify({ ...INITIALIZED, padding: filler })
  // All of it at once: only the first 64 KiB are looked at, which do not
  // hold a whole answer.
  expect(
    await answersInitialize(
      new Response(padded('x'.repeat(1024 * 1024)), {
        headers: { 'Content-Type': 'application/json' },
      })
    )
  ).toBe(false)
  // Characters of three bytes: fewer characters than the limit, more bytes.
  const wide = new TextEncoder().encode(padded('\u20ac'.repeat(30 * 1024)))
  expect(wide.byteLength).toBeGreaterThan(64 * 1024)
  const parts: Uint8Array[] = []
  for (let at = 0; at < wide.byteLength; at += 4096)
    parts.push(wide.subarray(at, at + 4096))
  expect(
    await answersInitialize(
      new Response(
        new ReadableStream<Uint8Array>({
          start(controller) {
            for (const part of parts) controller.enqueue(part)
            controller.close()
          },
        }),
        { headers: { 'Content-Type': 'application/json' } }
      )
    )
  ).toBe(false)
  // An answer within the limit is read whole.
  expect(
    await answersInitialize(
      new Response(padded('x'.repeat(32 * 1024)), {
        headers: { 'Content-Type': 'application/json' },
      })
    )
  ).toBe(true)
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
