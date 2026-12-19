// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterAll, expect, test } from 'bun:test'
import { createServer } from 'node:http'
import type { AddressInfo } from 'node:net'

import { fetchWithDeadline } from './deadline.js'

// A server that accepts requests and never answers them.
const silent = createServer(() => undefined)
await new Promise<void>((r) => silent.listen(0, '127.0.0.1', r))
const url = `http://127.0.0.1:${(silent.address() as AddressInfo).port}/v1/sandboxes/sbx_1/exec`
afterAll(() => {
  silent.closeAllConnections()
  silent.close()
})

test('a request that never answers fails after its deadline, naming the request', async () => {
  const started = Date.now()
  await expect(fetchWithDeadline(url, { method: 'POST' }, 200, 'POST /v1/sandboxes/sbx_1/exec')).rejects.toThrow(
    'POST /v1/sandboxes/sbx_1/exec did not answer within 0s',
  )
  expect(Date.now() - started).toBeLessThan(2000)
})

test("the caller's own signal still cancels before the deadline", async () => {
  const controller = new AbortController()
  setTimeout(() => controller.abort(), 50)
  const err = await fetchWithDeadline(url, { signal: controller.signal }, 60_000, 'GET x').catch((e: Error) => e)
  expect(err).toBeInstanceOf(Error)
  expect((err as Error).message).not.toContain('did not answer')
})
