// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterAll, afterEach, beforeEach, expect, spyOn, test } from 'bun:test'
import { execFileSync, spawn, spawnSync } from 'node:child_process'
import { chmodSync, copyFileSync, existsSync, mkdirSync, readdirSync, mkdtempSync, rmSync, writeFileSync } from 'node:fs'
import { createServer, type IncomingMessage } from 'node:http'
import type { AddressInfo } from 'node:net'
import { tmpdir } from 'node:os'
import { dirname, join } from 'node:path'
import { WebSocketServer } from 'ws'

import { encodeOutputFrame, FRAME_EXIT, FRAME_STDOUT } from './pipe.js'
import { applyingFiles } from './sync.js'

import * as contexts from '../../config/contexts.js'
import * as workspace from './workspace.js'
import {
  api as resolveApi,
  parseSyncEvery,
  pullAction,
  plaintextCredentialProblem,
  processControl,
  remoteAgentName,
  resolveSandbox,
  runAction,
  settleLostCreate,
  unpackScript,
} from './index.js'
import {
  buildUploadBundle,
  explicitSandboxMismatch,
  identifyWorkspace,
  linkSandbox,
  pendingSyncFile,
  pullLockFile,
  readState,
  stateFile,
  READY_MARKER,
  withFileLock,
  writeState,
} from './workspace.js'

// A sandbox API that creates sandboxes and records every call.
const calls: string[] = []
const upgradeUrls: string[] = []
/** Called on each upload write (lets a test act in the middle of an upload). */
let onUploadWrite: (() => void) | undefined
/** Make every `/fs/write` fail. */
let failWrites = false
/** Delay before answering a sandbox create. */
let createDelayMs = 0
/**
 * Sandbox creates that lose their answer: `drop` cuts the connection, `reject`
 * answers 400. `creation` is what the creation lookup then reports (null: 404).
 */
let createFails: 'drop' | 'reject' | undefined
/** Accept creation lookups and never answer them. */
let creationHangs = false
let creation: { sandbox_id: string | null; status: string } | null = null
let createBodies: Array<Record<string, unknown>> = []
/** The scripts run through `/exec`. */
const execScripts: string[] = []
/** Called with each `/exec` script; the answer waits for what it returns. */
let beforeExecAnswer: ((script: string) => Promise<void> | undefined) | undefined
const server = createServer((req: IncomingMessage, res) => {
  // Read the whole body before answering: a response sent first can cut it off.
  let body = ''
  req.on('data', (c: Buffer) => (body += c.toString()))
  req.on('end', () => route(req, res, body))
})
function route(req: IncomingMessage, res: import('node:http').ServerResponse, body: string): void {
  // The CLI talks to `<server>/api`; record paths without that prefix.
  req.url = req.url?.replace(/^\/api(?=\/)/, '')
  calls.push(`${req.method} ${req.url}`)
  if (req.url?.endsWith('/exec')) execScripts.push((JSON.parse(body) as { cmd: string[] }).cmd.at(-1) ?? '')
  if (req.url?.endsWith('/fs/write')) {
    onUploadWrite?.()
    writeBodies.push(body)
  }
  if (failWrites && req.url?.endsWith('/fs/write')) {
    res.writeHead(500)
    res.end()
    return
  }
  if (req.method === 'POST' && req.url === '/v1/sandboxes') createBodies.push(JSON.parse(body) as Record<string, unknown>)
  if (req.method === 'POST' && req.url === '/v1/sandboxes' && createFails === 'drop') {
    req.socket.destroy()
    return
  }
  if (req.method === 'POST' && req.url === '/v1/sandboxes' && createFails === 'reject') {
    res.writeHead(400, { 'Content-Type': 'application/problem+json' })
    res.end(JSON.stringify({ title: 'Invalid image' }))
    return
  }
  if (req.method === 'GET' && req.url?.startsWith('/v1/sandboxes/creations/')) {
    if (creationHangs) return
    res.writeHead(creation ? 200 : 404, { 'Content-Type': 'application/json' })
    res.end(JSON.stringify(creation ?? { title: 'not found' }))
    return
  }
  if (req.method === 'GET' && req.url === '/v1/sandboxes/sbx_new') {
    res.writeHead(200, { 'Content-Type': 'application/json' })
    res.end(JSON.stringify({ sandbox: { id: 'sbx_new', status: 'running', cwd: sandboxCwd } }))
    return
  }
  if (req.method === 'POST' && /^\/v1\/sandboxes\/sbx_new\/(fs\/write|stop)$/.test(req.url ?? '')) {
    res.writeHead(200, { 'Content-Type': 'application/json' })
    res.end('{}')
    return
  }
  if (req.method === 'POST' && req.url === '/v1/sandboxes/sbx_new/exec') {
    const answer = () => {
      res.writeHead(200, { 'Content-Type': 'application/json' })
      res.end(JSON.stringify({ exit_code: 0, stdout: '', stderr: '' }))
    }
    const wait = beforeExecAnswer?.(execScripts.at(-1) ?? '')
    if (wait) void wait.then(answer)
    else answer()
    return
  }
  if (req.method === 'POST' && req.url === '/v1/sandboxes' && createDelayMs > 0) {
    setTimeout(() => {
      res.writeHead(201, { 'Content-Type': 'application/json' })
      res.end(JSON.stringify({ sandbox: { id: 'sbx_new', status: 'running', cwd: sandboxCwd } }))
    }, createDelayMs)
    return
  }
  if (req.method === 'POST' && req.url === '/v1/sandboxes') {
    res.writeHead(201, { 'Content-Type': 'application/json' })
    res.end(JSON.stringify({ sandbox: { id: 'sbx_new', status: 'running', cwd: sandboxCwd } }))
    return
  }
  res.writeHead(500)
  res.end()
}
// The terminal endpoint: by default the connection breaks during the
// upgrade; with `launchThenDrop` the tab opens and the connection is then lost.
let launchThenDrop = false
/** Bodies of `/fs/write` calls, and the first frame each terminal received. */
let writeBodies: string[] = []
let envFrames: string[] = []
/** The tab opens, its command fails before the start marker (say a missing agent) and exits 127. */
let tabFailsBeforeStart = false
/** The work directory the server reports. */
let sandboxCwd = '/home/temps/workspace'
/** The agent prints this many bytes and exits with `agentExits`. */
let agentPrints = 0
let agentExits = 7
const wss = new WebSocketServer({ noServer: true })
server.on('upgrade', (req: IncomingMessage, socket, head) => {
  calls.push(`UPGRADE ${req.url?.replace(/^\/api(?=\/)/, '').split('?')[0]}`)
  upgradeUrls.push(req.url ?? '')
  if (!launchThenDrop && !tabFailsBeforeStart && !agentPrints) {
    socket.destroy()
    return
  }
  wss.handleUpgrade(req, socket, head, (ws) => {
    // A session with variables sends them first; one without starts at once.
    const start = (m?: Buffer) => {
      if (m) envFrames.push(m.toString())
      if (tabFailsBeforeStart) {
        ws.send(JSON.stringify({ type: 'ready', existed: false }))
        ws.send(Buffer.from('temps run: sh is not installed in the sandbox\r\n'))
        ws.send(JSON.stringify({ type: 'exit', code: 127 }))
        ws.close()
        return
      }
      ws.send(JSON.stringify({ type: 'ready', existed: false }))
      // The remote command's start marker: the agent is starting.
      ws.send(Buffer.from(READY_MARKER))
      if (agentPrints) {
        const piece = Buffer.alloc(32 * 1024, 'x')
        let seq = 0
        for (let sent = 0; sent < agentPrints; sent += piece.length) ws.send(encodeOutputFrame(FRAME_STDOUT, seq++, piece))
        ws.send(encodeOutputFrame(FRAME_EXIT, seq, Buffer.from(String(agentExits))))
        ws.send(JSON.stringify({ type: 'exit', code: agentExits }))
        ws.close()
        return
      }
      setTimeout(() => ws.terminate(), 50)
    }
    if (req.url?.includes('session_env=true')) ws.once('message', start)
    else start()
  })
})
await new Promise<void>((r) => server.listen(0, '127.0.0.1', r))
const api = { baseUrl: `http://127.0.0.1:${(server.address() as AddressInfo).port}`, apiKey: 'tk_test' }
afterAll(() => server.close())

let home: string
let savedHome: string | undefined
let savedExitCode: typeof process.exitCode
beforeEach(() => {
  savedHome = process.env.HOME
  savedExitCode = process.exitCode
  home = mkdtempSync(join(tmpdir(), 'temps-run-home-'))
  process.env.HOME = home
  calls.length = 0
  execScripts.length = 0
  onUploadWrite = undefined
  failWrites = false
  createDelayMs = 0
  launchThenDrop = false
  tabFailsBeforeStart = false
  agentPrints = 0
  agentExits = 7
  beforeExecAnswer = undefined
  sandboxCwd = '/home/temps/workspace'
  creationHangs = false
  writeBodies = []
  envFrames = []
  createFails = undefined
  creation = null
  createBodies = []
})
afterEach(() => {
  process.env.HOME = savedHome
  rmSync(home, { recursive: true, force: true })
  // `runAction` and `pullAction` report through `process.exitCode`, which
  // would otherwise become this test run's own exit status. Assigning
  // `undefined` does not clear it under Bun, hence the 0.
  process.exitCode = savedExitCode ?? 0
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
  // Nothing was uploaded, so the agent starts in the sandbox's own directory.
  expect(result.unseeded).toBe(true)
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

test.skipIf(process.getuid?.() === 0)('a sandbox whose link cannot be saved is removed', async () => {
  const repo = join(home, 'repo')
  execFileSync('git', ['init', '-q', '-b', 'main', repo])
  writeFileSync(join(repo, 'a.txt'), 'one\n')
  const ws = identifyWorkspace(repo, api.baseUrl)
  // The state's directory is read-only (its lock directory is not): the
  // registry reads as empty, and saving the link fails.
  mkdirSync(join(dirname(stateFile()), 'run-locks'), { recursive: true })
  chmodSync(dirname(stateFile()), 0o500)
  try {
    const r = await quietly(() => resolveSandbox(api, ws, {}))
    expect(r.error?.message).toContain('Removed the new sandbox sbx_new')
    expect(calls).toContain('POST /v1/sandboxes/sbx_new/stop')
  } finally {
    chmodSync(dirname(stateFile()), 0o700)
  }
})

test('a sandbox linked to the directory is kept when a later setup step fails', async () => {
  const repo = join(home, 'repo')
  execFileSync('git', ['init', '-q', '-b', 'main', repo])
  writeFileSync(join(repo, 'a.txt'), 'one\n')
  const ws = identifyWorkspace(repo, api.baseUrl)
  // The link is saved, then something after it fails (releasing a lock).
  const realUpdate = workspace.updateState
  const spy = spyOn(workspace, 'updateState').mockImplementation(async (change, file) => {
    await realUpdate(change, file)
    throw new Error('could not release the lock')
  })
  try {
    const r = await quietly(() => resolveSandbox(api, ws, {}))
    expect(r.error).toBeUndefined()
    expect(r.result?.sbx.id).toBe('sbx_new')
    expect(r.stderr).toContain('it is kept and used')
    expect(calls).not.toContain('POST /v1/sandboxes/sbx_new/stop')
    expect(readState()[ws.key]?.sandboxId).toBe('sbx_new')
  } finally {
    spy.mockRestore()
  }
})

test('an unreadable registry stops the run before any sandbox is created', async () => {
  const repo = join(home, 'repo')
  execFileSync('git', ['init', '-q', '-b', 'main', repo])
  mkdirSync(dirname(stateFile()), { recursive: true })
  writeFileSync(stateFile(), '{"truncated": ')
  const r = await quietly(() => resolveSandbox(api, identifyWorkspace(repo, api.baseUrl), {}))
  expect(r.error?.message).toContain('Could not read')
  expect(calls).toEqual([])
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

test('switching branches while the sandbox is set up discards it instead of seeding the wrong files', async () => {
  const repo = join(home, 'repo')
  execFileSync('git', ['init', '-q', '-b', 'main', repo])
  writeFileSync(join(repo, 'a.txt'), 'one\n')
  execFileSync('git', ['-C', repo, '-c', 'user.email=d@example.test', '-c', 'user.name=D', 'add', '-A'])
  execFileSync('git', ['-C', repo, '-c', 'user.email=d@example.test', '-c', 'user.name=D', 'commit', '-qm', 'init'])
  const ws = identifyWorkspace(repo, api.baseUrl)
  onUploadWrite = () => {
    onUploadWrite = undefined
    execFileSync('git', ['-C', repo, 'checkout', '-q', '-b', 'other'])
  }

  const r = await quietly(() => resolveSandbox(api, ws, {}))
  expect(r.error?.message).toContain('The checkout changed while the sandbox was being set up')
  expect(r.error?.message).toContain('Removed the new sandbox sbx_new')
  expect(calls).toContain('POST /v1/sandboxes/sbx_new/stop')
  expect(readState()[ws.key]).toBeUndefined()
})

test('a connection that never launches the agent syncs nothing, removes the staged command and reports the error', async () => {
  const repo = join(home, 'repo')
  execFileSync('git', ['init', '-q', '-b', 'main', repo])
  const apiUrl = `${api.baseUrl}/api`
  const ws = identifyWorkspace(repo, apiUrl)
  writeState({
    [ws.key]: { sandboxId: 'sbx_new', root: ws.root, branch: 'main', apiUrl, createdAt: '' },
  })
  const saved = { url: process.env.TEMPS_API_URL, token: process.env.TEMPS_TOKEN }
  process.env.TEMPS_API_URL = apiUrl
  process.env.TEMPS_TOKEN = api.apiKey
  try {
    // A prompt far longer than any URI limit.
    const prompt = 'p'.repeat(200_000)
    const r = await quietly(() => runAction('sh', ['-c', 'true', prompt], { workspace: repo }))
    expect(r.error?.message).toContain('Could not reach sandbox sbx_new')
    // The command went in a staged file, not in the upgrade URL.
    expect(calls).toContain('POST /v1/sandboxes/sbx_new/fs/write')
    const url = upgradeUrls.at(-1) ?? ''
    expect(url.length).toBeLessThan(2000)
    expect(decodeURIComponent(url)).toContain('/home/temps/.cache/temps-run/cmd/')
    // The command never ran, so its file is removed for it.
    expect(
      execScripts.some((sc) =>
        /^rm -f '\/home\/temps\/\.cache\/temps-run\/cmd\/run-[^']+\.sh' '\/home\/temps\/\.cache\/temps-run\/pipe-v2-run-[^']+\.pl'$/.test(sc),
      ),
    ).toBe(true)
    expect(calls).toContain('UPGRADE /v1/sandboxes/sbx_new/terminal')
    // The agent never ran: the only command is the cleanup, no sync that
    // could bring an earlier run's changes into the checkout.
    expect(execScripts).toHaveLength(1)
    expect(r.stderr).toContain('the agent never started in sbx_new; nothing was synced')
  } finally {
    process.env.TEMPS_API_URL = saved.url
    process.env.TEMPS_TOKEN = saved.token
    if (saved.url === undefined) delete process.env.TEMPS_API_URL
    if (saved.token === undefined) delete process.env.TEMPS_TOKEN
  }
})

test('setting up a workspace fails when its .git does not unpack, and works when it does, from a staging path with a space', () => {
  const repo = join(home, 'repo')
  execFileSync('git', ['init', '-q', '-b', 'main', repo])
  writeFileSync(join(repo, 'a.txt'), 'one\n')
  execFileSync('git', ['-C', repo, '-c', 'user.email=d@example.test', '-c', 'user.name=D', 'add', '-A'])
  execFileSync('git', ['-C', repo, '-c', 'user.email=d@example.test', '-c', 'user.name=D', 'commit', '-qm', 'init'])
  const bundle = buildUploadBundle(identifyWorkspace(repo, api.baseUrl))
  try {
    const stage = (name: string, gitArchive: (to: string) => void) => {
      const staging = join(home, `${name} staging`)
      mkdirSync(staging)
      copyFileSync(bundle.tree, join(staging, 'tree.0000'))
      gitArchive(join(staging, 'git.0000'))
      return { staging, wd: join(home, `${name}-wd`) }
    }
    const sh = (script: string) => spawnSync('sh', ['-c', script], { encoding: 'utf8' })

    const bad = stage('bad', (to) => writeFileSync(to, 'not a gzip archive'))
    const failed = sh(unpackScript(bad.staging, bad.wd, true))
    expect(failed.status).not.toBe(0)
    expect(existsSync(join(bad.wd, '.git'))).toBe(false)

    const good = stage('good', (to) => copyFileSync(bundle.gitDir as string, to))
    const ok = sh(unpackScript(good.staging, good.wd, true))
    expect(ok.status).toBe(0)
    expect(execFileSync('git', ['-C', good.wd, 'rev-parse', '-q', '--verify', 'refs/temps-run/baseline']).length).toBeGreaterThan(0)
    expect(existsSync(good.staging)).toBe(false)
  } finally {
    bundle.dispose()
  }
})

test('a host path to the agent becomes its name, a path in the checkout is kept', () => {
  expect(remoteAgentName('/usr/local/bin/codex')).toBe('codex')
  expect(remoteAgentName('claude')).toBe('claude')
  expect(remoteAgentName('./scripts/agent')).toBe('./scripts/agent')
  expect(remoteAgentName('node_modules/.bin/tool')).toBe('node_modules/.bin/tool')
})

test('periodic syncs never start for a run whose agent could not be started', async () => {
  const repo = join(home, 'repo')
  execFileSync('git', ['init', '-q', '-b', 'main', repo])
  const apiUrl = `${api.baseUrl}/api`
  const ws = identifyWorkspace(repo, apiUrl)
  writeState({ [ws.key]: { sandboxId: 'sbx_new', root: ws.root, branch: 'main', apiUrl, createdAt: '' } })
  failWrites = true
  const saved = { url: process.env.TEMPS_API_URL, token: process.env.TEMPS_TOKEN }
  process.env.TEMPS_API_URL = apiUrl
  process.env.TEMPS_TOKEN = api.apiKey
  try {
    // Piped (no TTY in tests), so the pipe helper is written first, and fails.
    const r = await quietly(() => runAction('sh', ['-c', 'true'], { workspace: repo, syncEvery: '2' }))
    expect(r.error).toBeDefined()
    await new Promise((res) => setTimeout(res, 2500))
    expect(calls.filter((c) => c.endsWith('/exec'))).toEqual([])
  } finally {
    process.env.TEMPS_API_URL = saved.url
    process.env.TEMPS_TOKEN = saved.token
    if (saved.url === undefined) delete process.env.TEMPS_API_URL
    if (saved.token === undefined) delete process.env.TEMPS_TOKEN
  }
})

test('a new sandbox is seeded only after a sync of the same checkout has finished', async () => {
  const repo = join(home, 'repo')
  execFileSync('git', ['init', '-q', '-b', 'main', repo])
  writeFileSync(join(repo, 'a.txt'), 'one\n')
  const ws = identifyWorkspace(repo, api.baseUrl)
  let syncDone = 0
  let firstWrite = 0
  onUploadWrite = () => {
    if (!firstWrite) firstWrite = Date.now()
  }
  // Another run's sync of this checkout is in progress.
  const sync = withFileLock(pullLockFile(ws.key), async () => {
    await new Promise((r) => setTimeout(r, 400))
    syncDone = Date.now()
  })
  await new Promise((r) => setTimeout(r, 50))
  const r = await quietly(() => resolveSandbox(api, ws, { new: true }))
  await sync
  expect(r.error).toBeUndefined()
  expect(firstWrite).toBeGreaterThanOrEqual(syncDone)
  expect(r.stderr).toContain('waiting for a sync of this workspace')
})

test('an interruption while the new sandbox is uploading removes it and the local archives before exiting', async () => {
  const repo = join(home, 'repo')
  execFileSync('git', ['init', '-q', '-b', 'main', repo])
  writeFileSync(join(repo, 'a.txt'), 'one\n')
  const ws = identifyWorkspace(repo, api.baseUrl)
  const realExit = processControl.exit
  let exited: (code: number) => void = () => undefined
  const exitCode = new Promise<number>((r) => {
    exited = r
  })
  const archives = () => readdirSync(tmpdir()).filter((n) => n.startsWith('temps-run-') && !n.startsWith('temps-run-home-'))
  const before = new Set(archives())
  let leftAtExit: string[] = []
  processControl.exit = (code: number) => {
    leftAtExit = archives().filter((n) => !before.has(n))
    exited(code)
  }
  onUploadWrite = () => {
    onUploadWrite = undefined
    process.emit('SIGTERM')
  }
  try {
    const run = quietly(() => resolveSandbox(api, ws, {}))
    expect(await exitCode).toBe(143)
    // Gone by the time the process exits, not whenever the upload unwinds.
    expect(leftAtExit).toEqual([])
    await run
    expect(calls).toContain('POST /v1/sandboxes/sbx_new/stop')
  } finally {
    processControl.exit = realExit
  }
})

test('an interruption while the sandbox is still being created waits for it and removes it', async () => {
  const repo = join(home, 'repo')
  execFileSync('git', ['init', '-q', '-b', 'main', repo])
  writeFileSync(join(repo, 'a.txt'), 'one\n')
  const ws = identifyWorkspace(repo, api.baseUrl)
  createDelayMs = 1500
  const realExit = processControl.exit
  let exited: (code: number) => void = () => undefined
  const exitCode = new Promise<number>((r) => {
    exited = r
  })
  processControl.exit = (code: number) => exited(code)
  try {
    const run = quietly(() => resolveSandbox(api, ws, {}))
    setTimeout(() => process.emit('SIGINT', 'SIGINT'), 100)
    expect(await exitCode).toBe(130)
    expect(calls).toContain('POST /v1/sandboxes/sbx_new/stop')
    await run
  } finally {
    processControl.exit = realExit
  }
})

test('an interrupted setup never replaces the link to the previous sandbox', async () => {
  const repo = join(home, 'repo')
  execFileSync('git', ['init', '-q', '-b', 'main', repo])
  writeFileSync(join(repo, 'a.txt'), 'one\n')
  const ws = identifyWorkspace(repo, api.baseUrl)
  writeState({ [ws.key]: { sandboxId: 'sbx_old', root: ws.root, branch: 'main', apiUrl: api.baseUrl, createdAt: '' } })
  const realExit = processControl.exit
  let exited: (code: number) => void = () => undefined
  const exitCode = new Promise<number>((r) => {
    exited = r
  })
  processControl.exit = (code: number) => exited(code)
  onUploadWrite = () => {
    onUploadWrite = undefined
    process.emit('SIGTERM', 'SIGTERM')
    // The rest of the upload fails, as against a sandbox being removed.
    failWrites = true
  }
  try {
    // --new: replacing sbx_old, then interrupted mid-upload.
    const r = await quietly(() => resolveSandbox(api, ws, { new: true }))
    expect(await exitCode).toBe(143)
    expect(r.error?.message).toBe('temps run: setup was interrupted')
    expect(calls.filter((c) => c === 'POST /v1/sandboxes/sbx_new/stop').length).toBe(1)
    expect(readState()[ws.key]?.sandboxId).toBe('sbx_old')
  } finally {
    processControl.exit = realExit
  }
})

test('credentials are not sent over plain HTTP to another host', () => {
  expect(plaintextCredentialProblem('http://10.0.0.5:8080/api', ['ANTHROPIC_API_KEY'])).toContain(
    'Refusing to send ANTHROPIC_API_KEY',
  )
  expect(plaintextCredentialProblem('https://temps.example.test/api', ['ANTHROPIC_API_KEY'])).toBeNull()
  expect(plaintextCredentialProblem('http://127.0.0.1:8180/api', ['ANTHROPIC_API_KEY'])).toBeNull()
  expect(plaintextCredentialProblem('http://localhost/api', ['X'])).toBeNull()
  expect(plaintextCredentialProblem('http://[::1]:80/api', ['X'])).toBeNull()
  // A name that only looks like a loopback address can resolve anywhere.
  expect(plaintextCredentialProblem('http://127.example.test/api', ['X'])).toContain('Refusing')
  expect(plaintextCredentialProblem('http://127.0.0.1.example.test/api', ['X'])).toContain('Refusing')
  expect(plaintextCredentialProblem('http://127.10.20.30:8080/api', ['X'])).toBeNull()
  expect(plaintextCredentialProblem('http://10.0.0.5/api', [])).toBeNull()
})

test('a connection lost after the agent launched still runs the final sync', async () => {
  const repo = join(home, 'repo')
  execFileSync('git', ['init', '-q', '-b', 'main', repo])
  const apiUrl = `${api.baseUrl}/api`
  const ws = identifyWorkspace(repo, apiUrl)
  writeState({ [ws.key]: { sandboxId: 'sbx_new', root: ws.root, branch: 'main', apiUrl, createdAt: '' } })
  launchThenDrop = true
  const saved = { url: process.env.TEMPS_API_URL, token: process.env.TEMPS_TOKEN }
  process.env.TEMPS_API_URL = apiUrl
  process.env.TEMPS_TOKEN = api.apiKey
  try {
    const r = await quietly(() => runAction('sh', ['-c', 'true'], { workspace: repo }))
    expect(r.stderr).not.toContain('never started')
    // The cleanup, then the final sync's snapshot.
    expect(execScripts.length).toBeGreaterThan(1)
    expect(execScripts.slice(1).some((sc) => sc.includes('refs/temps-run/baseline'))).toBe(true)
  } finally {
    process.env.TEMPS_API_URL = saved.url
    process.env.TEMPS_TOKEN = saved.token
    if (saved.url === undefined) delete process.env.TEMPS_API_URL
    if (saved.token === undefined) delete process.env.TEMPS_TOKEN
  }
})

test('a create whose answer is lost is found by its creation id and removed', async () => {
  const repo = join(home, 'repo')
  execFileSync('git', ['init', '-q', '-b', 'main', repo])
  const ws = identifyWorkspace(repo, api.baseUrl)
  createFails = 'drop'
  creation = { sandbox_id: 'sbx_new', status: 'succeeded' }

  const r = await quietly(() => resolveSandbox(api, ws, {}))
  const id = createBodies[0]?.creation_id as string
  expect(id).toMatch(/^temps-run-[0-9a-f]{24}$/)
  expect(calls).toContain(`GET /v1/sandboxes/creations/${id}`)
  expect(calls).toContain('POST /v1/sandboxes/sbx_new/stop')
  expect(r.error?.message).toContain('Removed the new sandbox sbx_new')
  expect(readState()[ws.key]).toBeUndefined()
})

test('a lost create with no record on the server is reported as unconfirmed, after asking again', async () => {
  creation = null
  const msg = await settleLostCreate({ ...api, baseUrl: `${api.baseUrl}/api` }, 'temps-run-0123456789ab', {
    unseenWaitMs: 60,
    pollMs: 10,
  })
  expect(msg).toContain('Could not confirm whether the server created the sandbox')
  expect(msg).toContain('temps sandbox rm')
  expect(calls.filter((c) => c.includes('/creations/')).length).toBeGreaterThan(1)
  expect(calls.some((c) => c.endsWith('/stop'))).toBe(false)
})

test('a lost create registered only after a first lookup is still found and removed', async () => {
  creation = null
  setTimeout(() => (creation = { sandbox_id: 'sbx_new', status: 'succeeded' }), 40)
  const msg = await settleLostCreate({ ...api, baseUrl: `${api.baseUrl}/api` }, 'temps-run-0123456789ab', {
    unseenWaitMs: 1000,
    pollMs: 10,
  })
  expect(msg).toContain('Removed the new sandbox sbx_new')
})

test('a lost create still running past the wait is reported with how to remove it', async () => {
  createFails = 'drop'
  creation = { sandbox_id: null, status: 'running' }
  const msg = await settleLostCreate({ ...api, baseUrl: `${api.baseUrl}/api` }, 'temps-run-0123456789ab', {
    waitMs: 50,
    pollMs: 10,
  })
  expect(msg).toContain('temps sandbox rm')
  expect(calls.some((c) => c.endsWith('/stop'))).toBe(false)
})

test('a sandbox still being created is not stopped, only named', async () => {
  creation = { sandbox_id: 'sbx_new', status: 'running' }
  const msg = await settleLostCreate({ ...api, baseUrl: `${api.baseUrl}/api` }, 'temps-run-0123456789ab', { waitMs: 50, pollMs: 10 })
  expect(msg).toContain('still creating sandbox sbx_new')
  expect(msg).toContain('temps sandbox rm sbx_new')
  expect(calls.some((c) => c.endsWith('/stop'))).toBe(false)
})

test('a lookup the server never answers does not outlast the wait for a lost create', async () => {
  creationHangs = true
  const started = Date.now()
  const msg = await settleLostCreate({ ...api, baseUrl: `${api.baseUrl}/api` }, 'temps-run-0123456789ab', {
    unseenWaitMs: 300,
    pollMs: 10,
  })
  expect(Date.now() - started).toBeLessThan(2000)
  expect(msg).toContain('Could not confirm whether the server created the sandbox')
})

test('no lookup starts after the wait for a lost create ended during a pause', async () => {
  const started = Date.now()
  await settleLostCreate({ ...api, baseUrl: `${api.baseUrl}/api` }, 'temps-run-0123456789ab', { unseenWaitMs: 200, pollMs: 5000 })
  expect(Date.now() - started).toBeLessThan(1500)
  expect(calls.filter((c) => c.includes('/creations/'))).toHaveLength(1)
})

test('temps run exits with the status of the agent when nobody reads its output', async () => {
  const repo = join(home, 'repo')
  execFileSync('git', ['init', '-q', '-b', 'main', repo])
  agentPrints = 4 * 1024 * 1024
  const script = `
    const { runAction } = await import(${JSON.stringify(join(import.meta.dir, 'index.ts'))})
    const { outputLimits } = await import(${JSON.stringify(join(import.meta.dir, 'session.ts'))})
    outputLimits.settleMs = 200
    outputLimits.abandonMs = 200
    await runAction('sh', [], { sandbox: 'sbx_new' })
  `
  const run = async (read: boolean) => {
    const child = spawn(process.execPath, ['-e', script], {
      cwd: repo,
      env: { ...process.env, HOME: home, TEMPS_API_URL: `${api.baseUrl}/api`, TEMPS_TOKEN: api.apiKey },
      stdio: ['ignore', 'pipe', 'pipe'],
    })
    let bytes = 0
    let stderr = ''
    child.stderr.on('data', (d: Buffer) => (stderr += d.toString()))
    if (read) child.stdout.on('data', (d: Buffer) => (bytes += d.length))
    const code = await new Promise<number | string | null>((r) => {
      const timer = setTimeout(() => {
        child.kill('SIGKILL')
        r('hung')
      }, 8000)
      child.on('exit', (c) => {
        clearTimeout(timer)
        r(c)
      })
    })
    if (read) await new Promise((r) => setTimeout(r, 50))
    return { code, bytes, stderr }
  }
  const [unread, whole] = await Promise.all([run(false), run(true)])
  expect(unread.code).toBe(7)
  expect(unread.stderr).toContain('the reader of the output stopped reading')
  expect(whole.code).toBe(7)
  expect(whole.bytes).toBe(agentPrints)
}, 20_000)

test('a create the server turned down is not looked up', async () => {
  const repo = join(home, 'repo')
  execFileSync('git', ['init', '-q', '-b', 'main', repo])
  createFails = 'reject'
  const r = await quietly(() => resolveSandbox(api, identifyWorkspace(repo, api.baseUrl), {}))
  expect(r.error?.message).toContain('Invalid image')
  expect(calls.some((c) => c.includes('/creations/'))).toBe(false)
})

test('the server and its key come from the same context even if it switches meanwhile', async () => {
  const saved = { url: process.env.TEMPS_API_URL, token: process.env.TEMPS_TOKEN }
  delete process.env.TEMPS_API_URL
  delete process.env.TEMPS_TOKEN
  const first = { name: 'first', url: 'https://first.example.test', apiKey: 'tk_first' }
  const second = { name: 'second', url: 'https://second.example.test', apiKey: 'tk_second' }
  let reads = 0
  // Every read after the first sees another context, as if `temps context
  // use` ran in between.
  const spy = spyOn(contexts, 'getActiveContextSync').mockImplementation(
    () => (reads++ === 0 ? first : second) as unknown as ReturnType<typeof contexts.getActiveContextSync>,
  )
  try {
    const target = await resolveApi()
    expect(target.apiKey).toBe('tk_first')
    expect(target.baseUrl.startsWith('https://first.example.test')).toBe(true)
  } finally {
    spy.mockRestore()
    if (saved.url !== undefined) process.env.TEMPS_API_URL = saved.url
    if (saved.token !== undefined) process.env.TEMPS_TOKEN = saved.token
  }
})

test('a tab whose command fails before starting the agent syncs nothing', async () => {
  const repo = join(home, 'repo')
  execFileSync('git', ['init', '-q', '-b', 'main', repo])
  const apiUrl = `${api.baseUrl}/api`
  const ws = identifyWorkspace(repo, apiUrl)
  writeState({ [ws.key]: { sandboxId: 'sbx_new', root: ws.root, branch: 'main', apiUrl, createdAt: '' } })
  tabFailsBeforeStart = true
  const saved = { url: process.env.TEMPS_API_URL, token: process.env.TEMPS_TOKEN }
  process.env.TEMPS_API_URL = apiUrl
  process.env.TEMPS_TOKEN = api.apiKey
  try {
    const r = await quietly(() => runAction('sh', ['-c', 'true'], { workspace: repo }))
    expect(r.error).toBeUndefined()
    expect(r.stderr).toContain('the agent never started in sbx_new; nothing was synced')
    // Only the staged command's cleanup ran, no sync.
    expect(execScripts).toHaveLength(1)
  } finally {
    process.env.TEMPS_API_URL = saved.url
    process.env.TEMPS_TOKEN = saved.token
    if (saved.url === undefined) delete process.env.TEMPS_API_URL
    if (saved.token === undefined) delete process.env.TEMPS_TOKEN
  }
})

test('--mark-synced refuses when the checkout changed branch while it waited for a sync', async () => {
  const repo = join(home, 'repo')
  execFileSync('git', ['init', '-q', '-b', 'main', repo])
  execFileSync('git', ['-C', repo, '-c', 'user.email=d@example.test', '-c', 'user.name=D', 'commit', '-q', '--allow-empty', '-m', 'init'])
  const apiUrl = `${api.baseUrl}/api`
  const ws = identifyWorkspace(repo, apiUrl)
  writeState({ [ws.key]: { sandboxId: 'sbx_new', root: ws.root, branch: 'main', apiUrl, createdAt: '' } })
  const saved = { url: process.env.TEMPS_API_URL, token: process.env.TEMPS_TOKEN, cwd: process.cwd() }
  process.env.TEMPS_API_URL = apiUrl
  process.env.TEMPS_TOKEN = api.apiKey
  process.chdir(repo)
  try {
    let marking: Promise<{ error?: Error }> | undefined
    // A sync holds the lock; the branch changes before it lets go.
    await withFileLock(pullLockFile(ws.key), async () => {
      marking = quietly(() => pullAction({ markSynced: true }))
      await new Promise((r) => setTimeout(r, 300))
      execFileSync('git', ['-C', repo, 'checkout', '-q', '-b', 'other'])
    })
    const r = await (marking as Promise<{ error?: Error }>)
    expect(r.error?.message).toContain('is now on branch other')
    expect(r.error?.message).toContain('--mark-synced')
    expect(execScripts).toEqual([])
  } finally {
    process.chdir(saved.cwd)
    process.env.TEMPS_API_URL = saved.url
    process.env.TEMPS_TOKEN = saved.token
    if (saved.url === undefined) delete process.env.TEMPS_API_URL
    if (saved.token === undefined) delete process.env.TEMPS_TOKEN
  }
})

for (const markSynced of [false, true]) {
  test(`${markSynced ? '--mark-synced' : 'a pull'} without --sandbox stops when the directory got another sandbox meanwhile`, async () => {
    const repo = join(home, 'repo')
    execFileSync('git', ['init', '-q', '-b', 'main', repo])
    execFileSync('git', ['-C', repo, '-c', 'user.email=d@example.test', '-c', 'user.name=D', 'commit', '-q', '--allow-empty', '-m', 'init'])
    const apiUrl = `${api.baseUrl}/api`
    const ws = identifyWorkspace(repo, apiUrl)
    const link = { root: ws.root, branch: 'main', apiUrl, createdAt: '' }
    writeState({ [ws.key]: { sandboxId: 'sbx_new', ...link } })
    const saved = { url: process.env.TEMPS_API_URL, token: process.env.TEMPS_TOKEN, cwd: process.cwd() }
    process.env.TEMPS_API_URL = apiUrl
    process.env.TEMPS_TOKEN = api.apiKey
    process.chdir(repo)
    try {
      let acting: Promise<{ error?: Error }> | undefined
      await withFileLock(pullLockFile(ws.key), async () => {
        acting = quietly(() => pullAction({ markSynced }))
        await new Promise((r) => setTimeout(r, 300))
        writeState({ [ws.key]: { sandboxId: 'sbx_next', ...link, previous: ['sbx_new'] } })
      })
      const r = await (acting as Promise<{ error?: Error }>)
      expect(r.error?.message).toContain('changed from sbx_new to sbx_next')
      expect(execScripts).toEqual([])
      // Named explicitly, the previous one can still be used.
      if (markSynced) {
        expect((await quietly(() => pullAction({ markSynced, sandbox: 'sbx_new' }))).error).toBeUndefined()
        expect(execScripts.length).toBe(1)
      }
    } finally {
      process.chdir(saved.cwd)
      process.env.TEMPS_API_URL = saved.url
      process.env.TEMPS_TOKEN = saved.token
      if (saved.url === undefined) delete process.env.TEMPS_API_URL
      if (saved.token === undefined) delete process.env.TEMPS_TOKEN
    }
  })
}

test('--mark-synced after an interrupted apply records only that sync, and drops its record', async () => {
  const repo = join(home, 'repo')
  execFileSync('git', ['init', '-q', '-b', 'main', repo])
  execFileSync('git', ['-C', repo, '-c', 'user.email=d@example.test', '-c', 'user.name=D', 'commit', '-q', '--allow-empty', '-m', 'init'])
  const apiUrl = `${api.baseUrl}/api`
  const ws = identifyWorkspace(repo, apiUrl)
  writeState({ [ws.key]: { sandboxId: 'sbx_new', root: ws.root, branch: 'main', apiUrl, createdAt: '' } })
  const rec = applyingFiles(pendingSyncFile('sbx_new'))
  mkdirSync(dirname(rec.tree), { recursive: true })
  writeFileSync(rec.patch, 'an older patch\n')
  writeFileSync(rec.tree, '0123456789abcdef0123456789abcdef01234567\n')
  const saved = { url: process.env.TEMPS_API_URL, token: process.env.TEMPS_TOKEN, cwd: process.cwd() }
  process.env.TEMPS_API_URL = apiUrl
  process.env.TEMPS_TOKEN = api.apiKey
  process.chdir(repo)
  try {
    const r = await quietly(() => pullAction({ markSynced: true }))
    expect(r.error).toBeUndefined()
    expect(existsSync(rec.tree) || existsSync(rec.patch)).toBe(false)
    // Moved to the interrupted sync's tree only, so later sandbox changes still sync.
    expect(execScripts.at(-1)).toContain("now='0123456789abcdef0123456789abcdef01234567'")
    expect(r.stderr).toContain('recorded the interrupted sync of sbx_new as applied')
  } finally {
    process.chdir(saved.cwd)
    process.env.TEMPS_API_URL = saved.url
    process.env.TEMPS_TOKEN = saved.token
    if (saved.url === undefined) delete process.env.TEMPS_API_URL
    if (saved.token === undefined) delete process.env.TEMPS_TOKEN
  }
})

test('forwarded variables carry a session token the staged command checks before starting the agent', async () => {
  const repo = join(home, 'repo')
  execFileSync('git', ['init', '-q', '-b', 'main', repo])
  const apiUrl = `${api.baseUrl}/api`
  const ws = identifyWorkspace(repo, apiUrl)
  writeState({ [ws.key]: { sandboxId: 'sbx_new', root: ws.root, branch: 'main', apiUrl, createdAt: '' } })
  launchThenDrop = true
  const saved = { url: process.env.TEMPS_API_URL, token: process.env.TEMPS_TOKEN, extra: process.env.EXTRA_VAR }
  process.env.TEMPS_API_URL = apiUrl
  process.env.TEMPS_TOKEN = api.apiKey
  process.env.EXTRA_VAR = 'value'
  try {
    await quietly(() => runAction('sh', ['-c', 'true'], { workspace: repo, env: ['EXTRA_VAR'] }))
    const vars = (JSON.parse(envFrames[0] ?? '{}') as { vars?: Record<string, string> }).vars ?? {}
    expect(vars.EXTRA_VAR).toBe('value')
    const token = vars.TEMPS_RUN_SESSION
    expect(token).toMatch(/^[0-9a-f]{24}$/)
    const staged = writeBodies
      .map((b) => JSON.parse(b) as { path: string; content_b64?: string; contents_b64?: string })
      .find((b) => b.path.includes('/temps-run/cmd/'))
    const script = Buffer.from(staged?.content_b64 ?? staged?.contents_b64 ?? '', 'base64').toString()
    expect(script).toContain(`= '${token}' ]`)
  } finally {
    process.env.TEMPS_API_URL = saved.url
    process.env.TEMPS_TOKEN = saved.token
    if (saved.url === undefined) delete process.env.TEMPS_API_URL
    if (saved.token === undefined) delete process.env.TEMPS_TOKEN
    if (saved.extra === undefined) delete process.env.EXTRA_VAR
    else process.env.EXTRA_VAR = saved.extra
  }
})

test('each run on a reused tab records and stops only its own process', async () => {
  const repo = join(home, 'repo')
  execFileSync('git', ['init', '-q', '-b', 'main', repo])
  const apiUrl = `${api.baseUrl}/api`
  const ws = identifyWorkspace(repo, apiUrl)
  writeState({ [ws.key]: { sandboxId: 'sbx_new', root: ws.root, branch: 'main', apiUrl, createdAt: '' } })
  launchThenDrop = true
  const saved = { url: process.env.TEMPS_API_URL, token: process.env.TEMPS_TOKEN }
  process.env.TEMPS_API_URL = apiUrl
  process.env.TEMPS_TOKEN = api.apiKey
  try {
    const pidFiles: string[] = []
    for (let i = 0; i < 2; i++) {
      writeBodies = []
      await quietly(() => runAction('sh', ['-c', 'true'], { workspace: repo, tab: 'fixed' }))
      const staged = writeBodies
        .map((b) => JSON.parse(b) as { path: string; contents_b64: string })
        .find((b) => b.path.includes('/temps-run/cmd/'))
      const script = Buffer.from(staged?.contents_b64 ?? '', 'base64').toString()
      const m = /\/tmp\/temps-run\/(fixed-[0-9a-f]{8})\.pid/.exec(script)
      expect(m).not.toBeNull()
      pidFiles.push(m?.[1] ?? '')
    }
    expect(pidFiles[0]).not.toBe(pidFiles[1])
  } finally {
    process.env.TEMPS_API_URL = saved.url
    process.env.TEMPS_TOKEN = saved.token
    if (saved.url === undefined) delete process.env.TEMPS_API_URL
    if (saved.token === undefined) delete process.env.TEMPS_TOKEN
  }
})

test('an explicit sandbox not seeded from this checkout starts in its own directory', async () => {
  const repo = join(home, 'repo')
  execFileSync('git', ['init', '-q', '-b', 'main', repo])
  const ws = identifyWorkspace(repo, api.baseUrl)
  const unlinked = await resolveSandbox(api, ws, { sandbox: 'sbx_new' })
  expect(unlinked.unseeded).toBe(true)
  writeState({ [ws.key]: { sandboxId: 'sbx_new', root: ws.root, branch: 'main', apiUrl: api.baseUrl, createdAt: '' } })
  const linked = await resolveSandbox(api, ws, { sandbox: 'sbx_new' })
  expect(linked.unseeded).toBe(false)
})

/** Run `fn` against the fake server, as `temps run` finds it in the environment. */
async function withServer<T>(fn: (apiUrl: string) => Promise<T>): Promise<T> {
  const saved = { url: process.env.TEMPS_API_URL, token: process.env.TEMPS_TOKEN }
  const apiUrl = `${api.baseUrl}/api`
  process.env.TEMPS_API_URL = apiUrl
  process.env.TEMPS_TOKEN = api.apiKey
  try {
    return await fn(apiUrl)
  } finally {
    process.env.TEMPS_API_URL = saved.url
    process.env.TEMPS_TOKEN = saved.token
    if (saved.url === undefined) delete process.env.TEMPS_API_URL
    if (saved.token === undefined) delete process.env.TEMPS_TOKEN
  }
}

test("--sandbox naming this directory's own sandbox still syncs back; one it replaced or a stranger does not", async () => {
  const repo = join(home, 'repo')
  execFileSync('git', ['init', '-q', '-b', 'main', repo])
  await withServer(async (apiUrl) => {
    const ws = identifyWorkspace(repo, apiUrl)
    const rec = { root: ws.root, branch: 'main', apiUrl, createdAt: '' }
    writeState({ [ws.key]: { ...rec, sandboxId: 'sbx_new' } })
    launchThenDrop = true
    const own = await quietly(() => runAction('sh', ['-c', 'true'], { workspace: repo, sandbox: 'sbx_new' }))
    expect(own.stderr).not.toContain('stay in the sandbox')
    expect(execScripts.some((sc) => sc.includes('refs/temps-run/baseline'))).toBe(true)

    const others: Array<[Parameters<typeof writeState>[0], string]> = [
      [{ [ws.key]: { ...rec, sandboxId: 'sbx_newer', previous: ['sbx_new'] } }, 'was replaced'],
      [{}, 'does not belong to this checkout'],
    ]
    for (const [state, says] of others) {
      writeState(state)
      execScripts.length = 0
      const other = await quietly(() => runAction('sh', ['-c', 'true'], { workspace: repo, sandbox: 'sbx_new' }))
      expect(other.stderr).toContain(says)
      expect(other.stderr).toContain('stay in the sandbox')
      expect(execScripts.some((sc) => sc.includes('refs/temps-run/baseline'))).toBe(false)

      // Asked to sync, it says it cannot instead of never syncing.
      calls.length = 0
      const refused = await quietly(() =>
        runAction('sh', ['-c', 'true'], { workspace: repo, sandbox: 'sbx_new', syncEvery: '5' }),
      )
      expect(refused.error?.message).toContain('--sync-every cannot be used here')
      expect(refused.error?.message).toContain(says)
      expect(calls.filter((c) => !c.startsWith('GET '))).toEqual([])
    }
  })
})

test('outside git a run says its changes stay in the sandbox, and --sync-every is refused before anything is created', async () => {
  const dir = join(home, 'plain')
  mkdirSync(dir)
  writeFileSync(join(dir, 'a.txt'), 'one\n')
  await withServer(async () => {
    const refused = await quietly(() => runAction('sh', ['-c', 'true'], { workspace: dir, syncEvery: '5' }))
    expect(refused.error?.message).toContain('--sync-every needs a git checkout')
    expect(calls).toEqual([])

    launchThenDrop = true
    const ran = await quietly(() => runAction('sh', ['-c', 'true'], { workspace: dir }))
    expect(ran.stderr).toContain("the agent's changes are not applied here; they stay in sbx_new under /home/temps/workspace")
    expect(ran.stderr).toContain('git init')
  })
})

test('--sync-every with --no-upload is refused before a sandbox is created', async () => {
  const repo = join(home, 'repo')
  execFileSync('git', ['init', '-q', '-b', 'main', repo])
  await withServer(async () => {
    const r = await quietly(() => runAction('sh', [], { workspace: repo, upload: false, syncEvery: '5' }))
    expect(r.error?.message).toContain('--no-upload')
    expect(createBodies).toEqual([])
  })
})

test('a VM sandbox is seeded, run and synced in the work directory its server reports', async () => {
  const repo = join(home, 'repo')
  execFileSync('git', ['init', '-q', '-b', 'main', repo])
  writeFileSync(join(repo, 'a.txt'), 'one\n')
  sandboxCwd = '/workspace'
  launchThenDrop = true
  await withServer(async () => {
    await quietly(() => runAction('sh', ['-c', 'true'], { workspace: repo }))
  })
  const commands = [...execScripts, ...writeBodies.map((b) => Buffer.from((JSON.parse(b) as { contents_b64?: string }).contents_b64 ?? '', 'base64').toString())]
  expect(commands.some((c) => c.includes("tar -xzPf - -C '/workspace'"))).toBe(true)
  expect(commands.some((c) => c.includes("{ mkdir -p '/workspace' 2>/dev/null; cd '/workspace' 2>/dev/null; } || "))).toBe(true)
  expect(commands.some((c) => c.includes('/home/temps/workspace'))).toBe(false)
})

test('a reader that closes the output loses only the output: the run ends normally and still syncs', async () => {
  const repo = join(home, 'repo')
  execFileSync('git', ['init', '-q', '-b', 'main', repo])
  const ws = identifyWorkspace(repo, `${api.baseUrl}/api`)
  writeState({
    [ws.key]: { sandboxId: 'sbx_new', root: ws.root, branch: 'main', apiUrl: `${api.baseUrl}/api`, createdAt: '' },
  })
  agentPrints = 4 * 1024 * 1024
  const entry = join(home, 'entry.ts')
  writeFileSync(
    entry,
    `import { runAction } from ${JSON.stringify(join(import.meta.dir, 'index.ts'))}\nawait runAction('sh', [], {})\n`,
  )
  // As shipped: the CLI is bundled for, and runs on, Node.
  const built = await Bun.build({ entrypoints: [entry], target: 'node', format: 'esm', outdir: join(home, 'dist') })
  expect(built.success).toBe(true)
  const run = async (closeStderr: boolean) => {
    execScripts.length = 0
    const child = spawn('node', [join(home, 'dist', 'entry.js')], {
      cwd: repo,
      env: { ...process.env, HOME: home, TEMPS_API_URL: `${api.baseUrl}/api`, TEMPS_TOKEN: api.apiKey },
      stdio: ['ignore', 'pipe', 'pipe'],
    })
    let stderr = ''
    child.stderr.on('data', (d: Buffer) => (stderr += d.toString()))
    child.stdout.destroy()
    if (closeStderr) child.stderr.destroy()
    const code = await new Promise<number | string | null>((r) => {
      const timer = setTimeout(() => {
        child.kill('SIGKILL')
        r('hung')
      }, 15_000)
      child.on('exit', (c) => {
        clearTimeout(timer)
        r(c)
      })
    })
    return { code, stderr, synced: execScripts.some((sc) => sc.includes('refs/temps-run/baseline')) }
  }
  const out = await run(false)
  expect(out.stderr).toContain('the reader of the output closed it (EPIPE)')
  expect(out).toMatchObject({ code: 7, synced: true })
  expect(await run(true)).toMatchObject({ code: 7, synced: true })
}, 40_000)

test('a reader that closes the output during the final sync does not make the run a success', async () => {
  const repo = join(home, 'repo')
  execFileSync('git', ['init', '-q', '-b', 'main', repo])
  const ws = identifyWorkspace(repo, `${api.baseUrl}/api`)
  writeState({
    [ws.key]: { sandboxId: 'sbx_new', root: ws.root, branch: 'main', apiUrl: `${api.baseUrl}/api`, createdAt: '' },
  })
  // More than a pipe holds, less than makes the session stop reading the
  // sandbox: the agent's exit arrives with output still queued.
  agentPrints = 1024 * 1024
  agentExits = 0
  const entry = join(home, 'entry.ts')
  writeFileSync(
    entry,
    `import { runAction } from ${JSON.stringify(join(import.meta.dir, 'index.ts'))}\n` +
      `import { outputLimits } from ${JSON.stringify(join(import.meta.dir, 'session.ts'))}\n` +
      'outputLimits.settleMs = 200\nawait runAction("sh", [], {})\n',
  )
  // As shipped: the CLI is bundled for, and runs on, Node.
  const built = await Bun.build({ entrypoints: [entry], target: 'node', format: 'esm', outdir: join(home, 'dist') })
  expect(built.success).toBe(true)
  const child = spawn('node', [join(home, 'dist', 'entry.js')], {
    cwd: repo,
    env: { ...process.env, HOME: home, TEMPS_API_URL: `${api.baseUrl}/api`, TEMPS_TOKEN: api.apiKey },
    stdio: ['ignore', 'pipe', 'pipe'],
  })
  let stderr = ''
  child.stderr.on('data', (d: Buffer) => (stderr += d.toString()))
  // Nobody reads stdout; it closes once the final sync is under way, and the
  // sync ends only after the run has noticed.
  let closedDuringSync = false
  beforeExecAnswer = (script) => {
    if (closedDuringSync || !script.includes('refs/temps-run/baseline')) return undefined
    closedDuringSync = true
    child.stdout.destroy()
    return new Promise((r) => setTimeout(r, 500))
  }
  const code = await new Promise<number | string | null>((r) => {
    const timer = setTimeout(() => {
      child.kill('SIGKILL')
      r('hung')
    }, 15_000)
    child.on('exit', (c) => {
      clearTimeout(timer)
      r(c)
    })
  })
  expect(closedDuringSync).toBe(true)
  expect(stderr).toContain('the reader of the output closed it (EPIPE)')
  // The agent exited 0, but its reader has only part of what it printed.
  expect(code).toBe(1)
}, 40_000)
