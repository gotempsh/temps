// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterEach, beforeEach, describe, expect, spyOn, test } from 'bun:test'
import {
  chmodSync,
  existsSync,
  lstatSync,
  mkdtempSync,
  readdirSync,
  readFileSync,
  rmSync,
  statSync,
  symlinkSync,
  writeFileSync,
} from 'node:fs'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import { Command } from 'commander'
import { ClaudeCodeAdapter, claudeCodeHeadersHelper } from './clients/claude-code.js'
import { getPluginClientAdapter, listClientIds } from './clients/index.js'
import { CursorAdapter } from './clients/cursor.js'
import { registerMcpCommands } from './index.js'
import * as ledger from './minted-keys.js'
import {
  isPluginMcpUrl,
  PLUGIN_CLIENT_IDS,
  pluginKeyBody,
  pluginMcpUrl,
  pluginNameProblem,
  probePluginMcp,
} from './plugin.js'

const ORIGIN = 'https://temps.example.test'
const URL_OF_REPORTS = `${ORIGIN}/api/x/reports/mcp`

test('a plugin name is the server\'s own rule, and never a name Temps uses', () => {
  for (const name of ['reports', 'a', 'a-b-2', 'a'.repeat(64)]) expect(pluginNameProblem(name)).toBeUndefined()
  for (const name of ['', '-a', 'a-', 'A', 'a_b', '../x', 'a b', '$(id)', 'a'.repeat(65), 'temps', 'plugins']) {
    expect(pluginNameProblem(name), name).toBeString()
  }
})

test('the endpoint, with a path-safe match that ignores the instance', () => {
  expect(pluginMcpUrl(`${ORIGIN}/`, 'reports')).toBe(URL_OF_REPORTS)
  expect(isPluginMcpUrl('http://[::1]:8080/api/x/reports/mcp', 'reports')).toBe(true)
  // An instance under a path of its own: what add writes, remove recognises.
  expect(isPluginMcpUrl(pluginMcpUrl('https://h.example.test/temps', 'reports'), 'reports')).toBe(true)
  for (const url of [null, 'nope', `${ORIGIN}/mcp`, `${ORIGIN}/api/x/other/mcp`]) {
    expect(isPluginMcpUrl(url, 'reports')).toBe(false)
  }
})

test('the key has exactly the permissions a plugin reads, expires, and does not count as an agent of the instance', () => {
  const now = new Date('2026-12-02T00:00:00Z')
  const read = pluginKeyBody('reports', 'cursor', false, now)
  expect(read).toMatchObject({
    role_type: 'custom',
    permissions: ['projects:read'],
    expires_at: '2027-03-02T00:00:00.000Z',
  })
  expect(read.name).toMatch(/^plugin-mcp-reports-cursor-2026-12-02-[0-9a-f]{6}$/)
  expect(pluginKeyBody('reports', 'cursor', true, now).permissions).toEqual(['projects:read', 'projects:write'])
})

test('every client but Codex can connect to a plugin', () => {
  expect(listClientIds().filter((id) => getPluginClientAdapter(id, 'reports'))).toEqual([...PLUGIN_CLIENT_IDS])
  expect(listClientIds().filter((id) => !getPluginClientAdapter(id, 'reports'))).toEqual(['codex'])
})

describe('probePluginMcp', () => {
  async function probe(answer: () => Response) {
    const seen: (string | null)[] = []
    const server = Bun.serve({
      port: 0,
      fetch: (request) => {
        seen.push(request.headers.get('authorization'))
        return answer()
      },
    })
    try {
      return { result: await probePluginMcp(`http://localhost:${server.port}/api/x/reports/mcp`, 'login', 2000), seen }
    } finally {
      await server.stop(true)
    }
  }
  const initialized = { jsonrpc: '2.0', id: 1, result: { protocolVersion: '2025-03-26' } }

  test('JSON and event-stream answers are MCP', async () => {
    const { result, seen } = await probe(() => Response.json(initialized))
    expect(result).toEqual({ supported: true })
    expect(seen).toEqual(['Bearer login'])
    const stream = await probe(
      () =>
        new Response(
          new ReadableStream({
            // Left open, as a server may.
            start: (c) => c.enqueue(new TextEncoder().encode(`event: message\ndata: ${JSON.stringify(initialized)}\n\n`)),
          }),
          { headers: { 'Content-Type': 'text/event-stream' } },
        ),
    )
    expect(stream.result).toEqual({ supported: true })
  })

  test('an event-stream answer is one however its media type is cased', async () => {
    const { result } = await probe(
      () =>
        new Response(
          new ReadableStream({
            start: (c) => c.enqueue(new TextEncoder().encode(`event: message\ndata: ${JSON.stringify(initialized)}\n\n`)),
          }),
          { headers: { 'Content-Type': 'Text/Event-Stream; charset=utf-8' } },
        ),
    )
    expect(result).toEqual({ supported: true })
  })

  test('a notification before the answer is read past, in one chunk or two', async () => {
    const event = (value: unknown) => new TextEncoder().encode(`event: message\r\ndata: ${JSON.stringify(value)}\r\n\r\n`)
    const note = event({ jsonrpc: '2.0', method: 'notifications/message', params: {} })
    for (const together of [true, false]) {
      const { result } = await probe(
        () =>
          new Response(
            new ReadableStream({
              async start(c) {
                if (together) return c.enqueue(Buffer.concat([note, event(initialized)]))
                c.enqueue(note)
                await Bun.sleep(20)
                c.enqueue(event(initialized))
              },
            }),
            { headers: { 'Content-Type': 'text/event-stream' } },
          ),
      )
      expect(result).toEqual({ supported: true })
    }
  })

  test('JSON that only looks like the answer is not one', async () => {
    for (const body of [
      { result: { protocolVersion: '2025-03-26' } },
      { ...initialized, id: 2 },
      { ...initialized, result: { protocolVersion: 'unknown' } },
      { jsonrpc: '2.0', id: 1, error: { code: -1 } },
    ]) {
      expect((await probe(() => Response.json(body))).result.supported).toBe(false)
    }
  })

  test('a page, an error and a redirect are not', async () => {
    expect((await probe(() => new Response('<html></html>'))).result.reason).toContain('does not serve MCP')
    expect((await probe(() => Response.json(null))).result.reason).toContain('does not serve MCP')
    expect((await probe(() => new Response('', { status: 404 }))).result.reason).toContain('404')
    expect((await probe(() => Response.redirect('https://elsewhere.example.test/'))).result.supported).toBe(false)
  })
})

/** A `claude` that keeps its arguments and one entry per name, as the real one saves them. */
function fakeClaude(dir: string): string {
  const file = join(dir, 'fake-claude')
  writeFileSync(
    file,
    `#!${process.execPath}
import { appendFileSync, existsSync, readFileSync, writeFileSync } from 'node:fs'
const dir = ${JSON.stringify(dir)}, config = dir + '/.claude.json'
const [, action, ...rest] = process.argv.slice(2)
appendFileSync(dir + '/args', JSON.stringify(process.argv.slice(2)) + '\\n')
const servers = existsSync(config) ? JSON.parse(readFileSync(config, 'utf8')).mcpServers : {}
const die = (why) => { console.error(why); process.exit(1) }
if (action === 'get') { if (!servers[rest[0]]) die('none'); console.log('  URL: ' + servers[rest[0]].url); process.exit(0) }
const [, , name, json] = rest
if (action === 'add-json') {
  // What another process connecting now would read.
  for (const s of Object.values(servers)) if (s.headersHelper)
    appendFileSync(dir + '/seen', Bun.spawnSync(['sh', '-c', s.headersHelper]).stdout.toString())
  if (existsSync(dir + '/hang')) await Bun.sleep(60000)
  if (existsSync(dir + '/fail')) die('config is read-only')
  if (servers[name]) die('MCP server ' + name + ' already exists in user config')
  servers[name] = JSON.parse(json)
  if (existsSync(dir + '/old')) delete servers[name].headersHelper
} else delete servers[name]
writeFileSync(config, JSON.stringify({ mcpServers: servers }))
`,
  )
  chmodSync(file, 0o755)
  return file
}

describe('mcp add --plugin', () => {
  let dir: string
  beforeEach(() => {
    dir = mkdtempSync(join(tmpdir(), 'temps-plugin-mcp-'))
  })
  afterEach(() => rmSync(dir, { recursive: true, force: true }))

  async function run(
    argv: string[],
    { supported = true, url, confirm, seen, loginExpires }: { supported?: boolean; url?: string; loginExpires?: string; confirm?: (message: string) => boolean; seen?: { created: number; deleted: number[] } } = {},
  ) {
    const prompts = await import('../../ui/prompts.js')
    const contexts = await import('../../config/contexts.js')
    const api = await import('../../lib/api-client.js')
    const sdk = await import('../../api/sdk.gen.js')
    const plugin = await import('./plugin.js')
    const clients = await import('./clients/index.js')
    const created: Array<Record<string, unknown>> = []
    const deleted: number[] = []
    const printed: string[] = []
    const print = (...args: unknown[]) => void printed.push(args.join(' '))
    const spies = [
      spyOn(contexts, 'listContexts').mockResolvedValue([
        { name: 'test', url: url ?? ORIGIN, apiKey: 'login-key', email: 'test@example.test' },
      ]),
      spyOn(api, 'setupClient').mockResolvedValue(undefined),
      spyOn(plugin, 'probePluginMcp').mockResolvedValue({ supported, reason: 'it does not serve MCP itself' }),
      spyOn(clients, 'getPluginClientAdapter').mockImplementation((id, name) => {
        if (id === 'claude-code') {
          return new ClaudeCodeAdapter({ serverName: name, binary: fakeClaude(dir), home: dir, env: { PATH: process.env.PATH }, timeoutMs: 1500 })
        }
        if (id !== 'cursor') return undefined
        const adapter = new CursorAdapter(name)
        Object.assign(adapter, { getConfigPath: () => join(dir, 'cursor.json') })
        return adapter
      }),
      spyOn(ledger, 'mintedKeyFor').mockResolvedValue(undefined),
      spyOn(ledger, 'mintedKeysFor').mockResolvedValue([]),
      spyOn(ledger, 'recordedDigests').mockResolvedValue(new Set()),
      spyOn(ledger, 'recordMintedKey').mockResolvedValue(undefined),
      spyOn(ledger, 'forgetMintedKey').mockResolvedValue(undefined),
      spyOn(sdk, 'createApiKey').mockImplementation((async ({ body }: { body: Record<string, unknown> }) => {
        created.push(body)
        if (seen) seen.created++
        if (loginExpires && body.expires_at && new Date(String(body.expires_at)) > new Date(loginExpires)) {
          return { error: { detail: 'the key would outlive the login', latest_expires_at: loginExpires } }
        }
        return { data: { id: 50, api_key: 'tk_new_secret', name: body.name, key_prefix: 'tk_new' } }
      }) as never),
      spyOn(sdk, 'deleteApiKey').mockImplementation((async ({ path }: { path: { id: number } }) => {
        deleted.push(path.id)
        seen?.deleted.push(path.id)
        return {}
      }) as never),
      spyOn(prompts, 'promptConfirm').mockImplementation(async ({ message }) => confirm?.(message) ?? true),
      spyOn(console, 'log').mockImplementation(print),
      spyOn(console, 'warn').mockImplementation(print),
    ]
    const before = process.exitCode
    try {
      process.exitCode = 0
      const program = new Command().exitOverride()
      registerMcpCommands(program)
      await program.parseAsync(['mcp', ...argv], { from: 'user' })
      return { created, deleted, printed: printed.join('\n'), exitCode: process.exitCode }
    } finally {
      process.exitCode = before ?? 0
      spies.forEach((spy) => spy.mockRestore())
    }
  }
  const add = (client: string, ...more: string[]) =>
    ['add', client, '--plugin', 'reports', '--url', ORIGIN, '-y', ...more]
  const file = (name: string) => readFileSync(join(dir, name), 'utf8')

  const servers = () => JSON.parse(file('.claude.json')).mcpServers
  const keyFiles = () => (existsSync(join(dir, '.temps', 'mcp')) ? readdirSync(join(dir, '.temps', 'mcp')) : [])

  test('Claude Code reads the key from a private file: it is in no argument and not on screen', async () => {
    const { created, printed, exitCode } = await run(add('claude-code'))
    expect(exitCode).toBe(0)
    expect(created[0]).toMatchObject({ role_type: 'custom', permissions: ['projects:read'] })
    const { headersHelper, ...entry } = servers().reports
    expect(entry).toEqual({ type: 'http', url: URL_OF_REPORTS })
    // What Claude Code runs to get the headers it sends.
    const printedHeaders = Bun.spawnSync(['sh', '-c', headersHelper]).stdout.toString()
    expect(JSON.parse(printedHeaders)).toEqual({ Authorization: 'Bearer tk_new_secret' })
    const [only] = keyFiles()
    expect(statSync(join(dir, '.temps', 'mcp', only as string)).mode & 0o777).toBe(0o600)
    expect(file('args') + file('.claude.json') + printed).not.toContain('tk_new_secret')
    const adapter = new ClaudeCodeAdapter({ serverName: 'reports', binary: fakeClaude(dir), home: dir, env: {} })
    expect(await adapter.installedApiKey()).toBe('tk_new_secret')
    expect((await run(['remove', 'claude-code', '--plugin', 'reports'])).exitCode).toBe(0)
    expect(servers()).toEqual({})
    expect(keyFiles()).toEqual([])
  })

  test('the key asks for its 90 days, which an older server would make a year if left out', async () => {
    const { created } = await run(add('cursor'))
    expect(created).toHaveLength(1)
    const days = (new Date(String(created[0]?.expires_at)).getTime() - Date.now()) / (24 * 60 * 60 * 1000)
    expect(days).toBeGreaterThan(89)
    expect(days).toBeLessThanOrEqual(90)
  })

  test('a login that ends sooner gets a key that ends with it, not a refusal', async () => {
    const loginExpires = new Date(Date.now() + 10 * 24 * 60 * 60 * 1000).toISOString()
    const { created, exitCode } = await run(add('cursor'), { loginExpires })
    expect(exitCode).toBe(0)
    expect(created).toHaveLength(2)
    expect(created[1]).toEqual({ ...created[0], expires_at: loginExpires })
  })

  test('a home directory with a quote in it is one word to the shell', () => {
    const path = "/home/o'neill $(id)/k"
    const ran = Bun.spawnSync(['sh', '-c', claudeCodeHeadersHelper(path, 'linux').replace(/^cat/, "printf '%s'")])
    expect(ran.stdout.toString()).toBe(path)
  })

  test('an IPv6 instance reaches the app as it is', async () => {
    const url = 'http://[::1]:8080'
    await run(['add', 'claude-code', '--plugin', 'reports', '--url', url, '-y'], { url })
    expect(servers().reports.url).toBe(`${url}/api/x/reports/mcp`)
  })

  test.each(['fail', 'old', 'hang'])('an app that cannot be configured (%s) leaves no key behind', async (why) => {
    writeFileSync(join(dir, why), '')
    const { created, deleted, exitCode } = await run(add('claude-code'))
    expect(created).toHaveLength(1)
    expect(deleted).toEqual([50])
    expect(exitCode).toBe(1)
    expect(keyFiles()).toEqual([])
    if (why === 'old') expect(servers()).toEqual({})
  })

  test('an entry Claude Code has already is kept with its key, and the unused key deleted', async () => {
    await run(add('claude-code'))
    const before = file('.claude.json')
    const [only] = keyFiles()
    const kept = join('.temps', 'mcp', only as string)
    writeFileSync(join(dir, kept), '{"Authorization":"Bearer tk_first"}\n')
    const { deleted, printed, exitCode } = await run(add('claude-code', '--write'))
    expect(deleted).toEqual([50])
    expect(exitCode).toBe(1)
    expect(printed).toContain('temps mcp remove claude-code --plugin reports')
    expect(file('.claude.json')).toBe(before)
    expect(file(kept)).toContain('tk_first')
    // At no point could a reconnecting app have read the refused key.
    expect(file('seen')).toContain('tk_first')
    expect(file('seen')).not.toContain('tk_new_secret')
    expect(keyFiles()).toEqual([only as string])
  })

  test('another server with the name, or a plugin without MCP, makes no key and changes nothing', async () => {
    const foreign = JSON.stringify({ mcpServers: { reports: { url: 'https://other.example.test/mcp' } } })
    writeFileSync(join(dir, '.claude.json'), foreign)
    expect(await run(add('claude-code'))).toMatchObject({ created: [], exitCode: 1 })
    expect((await run(['remove', 'claude-code', '--plugin', 'reports'])).exitCode).toBe(1)
    expect(file('.claude.json')).toBe(foreign)
    const elsewhere = JSON.stringify({ mcpServers: { reports: { url: 'https://b.example.test/api/x/reports/mcp' } } })
    writeFileSync(join(dir, 'cursor.json'), elsewhere)
    const second = await run(add('cursor'))
    expect(second).toMatchObject({ created: [], exitCode: 1 })
    expect(second.printed).toContain('temps mcp remove cursor --plugin reports')
    expect(file('cursor.json')).toBe(elsewhere)
    const none = await run(add('cursor'), { supported: false })
    expect(none).toMatchObject({ created: [], exitCode: 1 })
    expect(none.printed).toContain('does not serve MCP')
  })

  test("Codex, a bad name and Temps's own options are refused before anything is asked", async () => {
    for (const argv of [
      add('codex'),
      ['add', 'cursor', '--plugin', '../x', '--url', ORIGIN, '-y'],
      add('cursor', '--groups', 'platform'),
      add('cursor', '--deploy-folder', dir),
      // A key of the user's own may do more than the connection is for.
      add('cursor', '--api-key', 'tk_mine'),
    ]) {
      expect(await run(argv)).toMatchObject({ created: [], exitCode: 1 })
    }
  })

  test('asked one by one: no write means a read key, and declining leaves no key', async () => {
    const asked: string[] = []
    const argv = ['add', 'cursor', '--plugin', 'reports', '--url', ORIGIN]
    const confirm = (message: string) => {
      asked.push(message)
      return message.startsWith('Apply')
    }
    const { created } = await run(argv, { confirm })
    expect(created[0]?.permissions).toEqual(['projects:read'])
    // Reusing the login, which may write, is not offered.
    expect(asked).toHaveLength(2)
    const declined = await run(argv, { confirm: () => false })
    expect(declined.created).toHaveLength(1)
    expect(declined.deleted).toEqual([50])
  })

  test('whatever throws after the key was made, the key goes', async () => {
    const { addServer } = CursorAdapter.prototype
    CursorAdapter.prototype.addServer = async () => {
      throw new Error('disk on fire')
    }
    try {
      const seen = { created: 0, deleted: [] as number[] }
      await expect(run(add('cursor'), { seen })).rejects.toThrow('disk on fire')
      expect(seen).toEqual({ created: 1, deleted: [50] })
    } finally {
      CursorAdapter.prototype.addServer = addServer
    }
  })

  test('an app this system cannot have is refused before a key exists', async () => {
    const { describeTarget } = CursorAdapter.prototype
    CursorAdapter.prototype.describeTarget = async () => {
      throw new Error('only available on another system')
    }
    try {
      const { created, printed, exitCode } = await run(add('cursor'))
      expect({ created, exitCode }).toEqual({ created: [], exitCode: 1 })
      expect(printed).toContain('only available on another system')
    } finally {
      CursorAdapter.prototype.describeTarget = describeTarget
    }
  })

  test('settings behind a link stay behind it, whole and private', async () => {
    writeFileSync(join(dir, 'real.json'), '{"mcpServers":{"other":{}}}', { mode: 0o644 })
    symlinkSync(join(dir, 'real.json'), join(dir, 'cursor.json'))
    for (const argv of [add('cursor'), ['remove', 'cursor', '--plugin', 'reports']]) {
      const inode = statSync(join(dir, 'real.json')).ino
      expect((await run(argv)).exitCode).toBe(0)
      expect(lstatSync(join(dir, 'cursor.json')).isSymbolicLink()).toBe(true)
      // Another file moved into place, never this one half written.
      expect(statSync(join(dir, 'real.json')).ino).not.toBe(inode)
      expect(statSync(join(dir, 'real.json')).mode & 0o777).toBe(0o600)
    }
    expect(JSON.parse(file('real.json'))).toEqual({ mcpServers: { other: {} } })
    expect(readdirSync(dir).filter((name) => /\.tmp$|-lock$/.test(name))).toEqual([])
  })

  test("a project's server of the same name never decides what happens to the user's", async () => {
    // `claude mcp get` would answer with a project entry; only the user's counts.
    const foreign = JSON.stringify({
      projects: { '/p': { mcpServers: { reports: { url: URL_OF_REPORTS } } } },
      mcpServers: { reports: { command: 'other' } },
    })
    writeFileSync(join(dir, '.claude.json'), foreign)
    expect((await run(['remove', 'claude-code', '--plugin', 'reports'])).exitCode).toBe(1)
    expect(await run(add('claude-code'))).toMatchObject({ created: [], exitCode: 1 })
    expect(file('.claude.json')).toBe(foreign)
  })

  test('a plugin named like something every object has', async () => {
    writeFileSync(join(dir, 'cursor.json'), '{"mcpServers":{}}')
    expect((await run(['add', 'cursor', '--plugin', 'constructor', '--url', ORIGIN, '-y'])).exitCode).toBe(0)
    expect(Object.keys(JSON.parse(file('cursor.json')).mcpServers)).toEqual(['constructor'])
  })

  test('plugins added to one app at once are all kept, and no lock is left', async () => {
    const names = ['a', 'b', 'c', 'd', 'e', 'f']
    const results = await Promise.all(
      names.map((name) => {
        const adapter = new CursorAdapter(name)
        Object.assign(adapter, { getConfigPath: () => join(dir, 'cursor.json') })
        return adapter.addServer({ url: pluginMcpUrl(ORIGIN, name), apiKey: `tk_${name}` })
      }),
    )
    expect(results.every((result) => result.success)).toBe(true)
    expect(Object.keys(JSON.parse(file('cursor.json')).mcpServers).sort()).toEqual(names)
    expect(readdirSync(dir).filter((name) => name.endsWith('-lock'))).toEqual([])
  })

  test("another app gets its own entry beside Temps's, with write only when asked, and loses only that one", async () => {
    writeFileSync(join(dir, 'cursor.json'), JSON.stringify({ mcpServers: { temps: { url: `${ORIGIN}/mcp` } } }))
    const { created } = await run(add('cursor', '--write'))
    expect(created[0]?.permissions).toEqual(['projects:read', 'projects:write'])
    expect(JSON.parse(file('cursor.json')).mcpServers).toEqual({
      temps: { url: `${ORIGIN}/mcp` },
      reports: { url: URL_OF_REPORTS, headers: { Authorization: 'Bearer tk_new_secret' } },
    })
    expect((await run(['remove', 'cursor', '--plugin', 'reports'])).exitCode).toBe(0)
    expect(JSON.parse(file('cursor.json')).mcpServers).toEqual({ temps: { url: `${ORIGIN}/mcp` } })
  })
})
