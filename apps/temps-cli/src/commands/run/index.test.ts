// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterAll, afterEach, beforeEach, expect, test } from 'bun:test'
import { execFileSync } from 'node:child_process'
import { existsSync, mkdirSync, mkdtempSync, rmSync, writeFileSync } from 'node:fs'
import { createServer, type IncomingMessage } from 'node:http'
import type { AddressInfo } from 'node:net'
import { tmpdir } from 'node:os'
import { join } from 'node:path'

import { parseSyncEvery, resolveSandbox } from './index.js'
import { explicitSandboxMismatch, identifyWorkspace, linkSandbox, readState, stateFile } from './workspace.js'

// A sandbox API that creates sandboxes and records every call.
const calls: string[] = []
const server = createServer((req: IncomingMessage, res) => {
  calls.push(`${req.method} ${req.url}`)
  req.resume()
  if (req.method === 'POST' && /^\/v1\/sandboxes\/sbx_new\/(fs\/write|stop)$/.test(req.url ?? '')) {
    res.writeHead(200, { 'Content-Type': 'application/json' })
    res.end('{}')
    return
  }
  if (req.method === 'POST' && req.url === '/v1/sandboxes/sbx_new/exec') {
    res.writeHead(200, { 'Content-Type': 'application/json' })
    res.end(JSON.stringify({ exit_code: 0, stdout: '', stderr: '' }))
    return
  }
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

/** Run `fn` with stderr captured. */
async function quietly<T>(fn: () => Promise<T>): Promise<{ result?: T; error?: Error; stderr: string }> {
  const out: string[] = []
  const realErr = process.stderr.write.bind(process.stderr)
  process.stderr.write = ((c: string | Uint8Array) => {
    out.push(Buffer.from(c).toString())
    return true
  }) as typeof process.stderr.write
  try {
    return { result: await fn(), stderr: out.join('') }
  } catch (e) {
    return { error: e as Error, stderr: out.join('') }
  } finally {
    process.stderr.write = realErr
  }
}

test('a sandbox whose link cannot be saved is removed', async () => {
  const repo = join(home, 'repo')
  execFileSync('git', ['init', '-q', '-b', 'main', repo])
  writeFileSync(join(repo, 'a.txt'), 'one\n')
  const ws = identifyWorkspace(repo, api.baseUrl)
  // A directory where the state file should be: saving the link fails.
  mkdirSync(stateFile(), { recursive: true })

  const r = await quietly(() => resolveSandbox(api, ws, {}))
  expect(r.error?.message).toContain('Removed the new sandbox sbx_new')
  expect(calls).toContain('POST /v1/sandboxes/sbx_new/stop')
})

test('--sync-every is validated as a timer delay', () => {
  expect(parseSyncEvery(undefined)).toBe(0)
  expect(parseSyncEvery('2')).toBe(2)
  expect(parseSyncEvery('2.5')).toBe(2.5)
  for (const bad of ['1', '0', '-5', '', 'abc', '10s', 'Infinity', '1e9']) {
    expect(() => parseSyncEvery(bad)).toThrow('--sync-every')
  }
})

test('pulling an explicit sandbox needs it to be linked to this checkout and revision', () => {
  const repo = join(home, 'repo')
  execFileSync('git', ['init', '-q', '-b', 'main', repo])
  const onMain = identifyWorkspace(repo, api.baseUrl)
  const state = {
    [onMain.key]: { sandboxId: 'sbx_main', root: onMain.root, branch: 'main', apiUrl: api.baseUrl, createdAt: '' },
  }
  expect(explicitSandboxMismatch(state, 'sbx_main', onMain)).toBeNull()

  execFileSync('git', ['-C', repo, 'checkout', '-q', '-b', 'other'])
  const onOther = identifyWorkspace(repo, api.baseUrl)
  expect(explicitSandboxMismatch(state, 'sbx_main', onOther)).toContain('on branch main, not for this checkout')
  expect(explicitSandboxMismatch(state, 'sbx_unknown', onOther)).toContain('not linked to a directory')
})

test('a sandbox replaced with --new can still be pulled into its own checkout', () => {
  const repo = join(home, 'repo')
  execFileSync('git', ['init', '-q', '-b', 'main', repo])
  const ws = identifyWorkspace(repo, api.baseUrl)
  const rec = (sandboxId: string) => ({ sandboxId, root: ws.root, branch: 'main', apiUrl: api.baseUrl, createdAt: '' })
  let linked = linkSandbox(undefined, rec('sbx_one'))
  expect(linked.previous).toBeUndefined()
  linked = linkSandbox(linked, rec('sbx_two'))
  linked = linkSandbox(linked, rec('sbx_three'))
  expect(linked.sandboxId).toBe('sbx_three')
  expect(linked.previous).toEqual(['sbx_two', 'sbx_one'])
  const state = { [ws.key]: linked }
  expect(explicitSandboxMismatch(state, 'sbx_one', ws)).toBeNull()

  execFileSync('git', ['-C', repo, 'checkout', '-q', '-b', 'other'])
  expect(explicitSandboxMismatch(state, 'sbx_one', identifyWorkspace(repo, api.baseUrl))).toContain('on branch main')

  for (let i = 0; i < 30; i++) linked = linkSandbox(linked, rec(`sbx_${i}`))
  expect(linked.previous?.length).toBe(20)
})
