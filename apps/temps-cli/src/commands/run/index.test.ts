// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterAll, afterEach, beforeEach, expect, test } from 'bun:test'
import { execFileSync } from 'node:child_process'
import { existsSync, mkdtempSync, rmSync, writeFileSync } from 'node:fs'
import { createServer, type IncomingMessage } from 'node:http'
import type { AddressInfo } from 'node:net'
import { tmpdir } from 'node:os'
import { join } from 'node:path'

import { resolveSandbox } from './index.js'
import { identifyWorkspace, readState, stateFile } from './workspace.js'

// A sandbox API that creates sandboxes and records every call.
const calls: string[] = []
const server = createServer((req: IncomingMessage, res) => {
  calls.push(`${req.method} ${req.url}`)
  req.resume()
  if (req.method === 'POST' && req.url === '/v1/sandboxes') {
    res.writeHead(201, { 'Content-Type': 'application/json' })
    res.end(JSON.stringify({ sandbox: { id: 'sbx_new', status: 'running', cwd: '/home/temps/workspace' } }))
    return
  }
  res.writeHead(500)
  res.end()
})
await new Promise<void>((r) => server.listen(0, '127.0.0.1', r))
const api = { baseUrl: `http://127.0.0.1:${(server.address() as AddressInfo).port}`, apiKey: 'tk_test' }
afterAll(() => server.close())

let home: string
let savedHome: string | undefined
beforeEach(() => {
  savedHome = process.env.HOME
  home = mkdtempSync(join(tmpdir(), 'temps-run-home-'))
  process.env.HOME = home
  calls.length = 0
})
afterEach(() => {
  process.env.HOME = savedHome
  rmSync(home, { recursive: true, force: true })
})

test('a sandbox created with --no-upload is not linked to the directory or synced', async () => {
  const repo = join(home, 'repo')
  execFileSync('git', ['init', '-q', '-b', 'main', repo])
  writeFileSync(join(repo, 'a.txt'), 'one\n')
  const ws = identifyWorkspace(repo, api.baseUrl)

  const errors: string[] = []
  const realErr = process.stderr.write.bind(process.stderr)
  process.stderr.write = ((c: string | Uint8Array) => {
    errors.push(Buffer.from(c).toString())
    return true
  }) as typeof process.stderr.write
  let result
  try {
    result = await resolveSandbox(api, ws, { upload: false })
  } finally {
    process.stderr.write = realErr
  }

  expect(result.sbx.id).toBe('sbx_new')
  expect(result.managed).toBe(false)
  // Created, then nothing else: no upload, no link.
  expect(calls).toEqual(['POST /v1/sandboxes'])
  expect(readState()[ws.key]).toBeUndefined()
  expect(existsSync(stateFile())).toBe(false)
  expect(errors.join('')).toContain('not linked to this directory')
})
