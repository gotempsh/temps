// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

/**
 * What `temps drop` sends, as the published CLI on Node: sending a file while
 * it is read works differently there than on Bun, which the other tests run on.
 */

import { afterAll, beforeAll, beforeEach, describe, expect, test } from 'bun:test'
import { appendFileSync, mkdirSync, mkdtempSync, readdirSync, rmSync, truncateSync, writeFileSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import { buildPublishedCli, node, sourceCli, startCli } from '../../lib/published-cli.js'
import { assertArchiveSize, openArchive } from './drop.js'

const MIB = 1024 * 1024
const dir = mkdtempSync(join(tmpdir(), 'temps-drop-upload-'))
/** Where the CLI puts its temporary files. */
const temporary = join(dir, 'tmp')
const source = join(dir, 'shop')
let published: string[]

beforeAll(async () => {
  mkdirSync(source)
  writeFileSync(join(source, 'package.json'), '{"name":"shop"}')
  writeFileSync(join(source, 'large.bin'), crypto.getRandomValues(new Uint8Array(65_536)))
  if (node) published = await buildPublishedCli(dir)
}, 60_000)
beforeEach(() => {
  rmSync(temporary, { recursive: true, force: true })
  mkdirSync(temporary)
})
afterAll(() => rmSync(dir, { recursive: true, force: true }))

interface Sent {
  request: string
  bytes: number
  /** The form's file, unless it is large. */
  file?: File
  /** The names of the form's fields, unless it is large. */
  fields?: string[]
}

interface Server {
  isStatic?: boolean
  /** Called before a request is answered. */
  onRequest?: (request: string) => void | Promise<void>
}

async function dropWith(cli: string[], path: string, { isStatic = false, onRequest }: Server = {}) {
  const sent: Sent[] = []
  const server = Bun.serve({
    port: 0,
    // On every address it could get a port someone else has on this one.
    hostname: '127.0.0.1',
    maxRequestBodySize: 1024 * MIB,
    idleTimeout: 60,
    async fetch(request) {
      const url = new URL(request.url)
      const name = `${request.method} ${url.pathname.replace('/api', '')}`
      if (name.endsWith('/feature-maturity')) return Response.json({})
      const entry: Sent = { request: name, bytes: 0 }
      sent.push(entry)
      await onRequest?.(name)
      if (request.headers.get('content-type')?.startsWith('multipart/') && Number(request.headers.get('content-length')) < MIB) {
        const form = await request.formData()
        entry.file = form.get('file') as File
        entry.fields = [...form.keys()]
        entry.bytes = entry.file.size
      } else if (request.body) {
        const reader = request.body.getReader()
        for (let read = await reader.read(); !read.done; read = await reader.read()) entry.bytes += read.value.byteLength
      }
      if (name === 'POST /drop/inspect') {
        const candidate = { directory: '.', preset: 'nodejs', label: 'Node.js', confidence: 'high', reason: 'found', isStatic }
        return Response.json({ suggestedName: 'shop', candidates: [candidate] })
      }
      if (name === 'GET /projects/9/environments') return Response.json([{ id: 12, name: 'production' }])
      if (name === 'DELETE /projects/9') return new Response(null, { status: 204 })
      return Response.json({ id: 9, slug: 'shop', name: 'shop', state: 'pending' })
    },
  })
  // Windows has the last two.
  const variables = ['TMPDIR', 'TEMP', 'TMP']
  const before = variables.map((name) => process.env[name])
  for (const name of variables) process.env[name] = temporary
  const child = startCli(cli, ['drop', path, '--no-wait'], { dir, url: `http://127.0.0.1:${server.port}` })
  variables.forEach((name, index) => {
    if (before[index] === undefined) delete process.env[name]
    else process.env[name] = before[index]
  })
  return {
    child,
    sent,
    async finished() {
      try {
        const [stdout, stderr] = await Promise.all([
          new Response(child.stdout as ReadableStream).text(),
          new Response(child.stderr).text(),
        ])
        await child.exited
        return { code: child.exitCode, signal: child.signalCode, output: stdout + stderr, maxRSS: child.resourceUsage()!.maxRSS }
      } finally {
        await server.stop(true)
      }
    },
  }
}

const left = () => readdirSync(temporary).filter((name) => name.startsWith('temps-drop-'))

describe.each([
  ['Node', () => published, !node],
  ['Bun', () => sourceCli, false],
] as const)('temps drop on %s', (_, cli, missing) => {
  const run = test.skipIf(missing)

  run('sends the whole source once, and what presets are detected from before it', async () => {
    const drop = await dropWith(cli(), source)
    const { code, output } = await drop.finished()
    expect(output).toContain('running in the background')
    expect(code).toBe(0)
    const [inspected, created, , uploaded] = drop.sent
    expect(drop.sent.map((entry) => entry.request)).toEqual([
      'POST /drop/inspect',
      'POST /projects',
      'GET /projects/9/environments',
      'POST /projects/9/environments/12/deploy/source',
    ])
    expect(created!.bytes).toBeGreaterThan(0)
    expect(inspected!.file!.name).toBe('shop.zip')
    expect(inspected!.bytes).toBeLessThan(1_000)
    expect([inspected!.fields, uploaded!.fields]).toEqual([['file'], ['file']])
    expect(uploaded!.file!.name).toBe('source.zip')
    expect(uploaded!.file!.type).toBe('application/zip')
    expect(uploaded!.bytes).toBeGreaterThan(65_536)
    expect(left()).toEqual([])
  }, 30_000)

  run('sends a static site whole', async () => {
    const drop = await dropWith(cli(), source, { isStatic: true })
    const { code, output } = await drop.finished()
    expect(output).toContain('running in the background')
    expect(code).toBe(0)
    const uploaded = drop.sent.find((entry) => entry.request === 'POST /projects/9/upload/static')!
    expect(uploaded.file!.name).toBe('source.zip')
    expect(uploaded.bytes).toBeGreaterThan(65_536)
  }, 30_000)

  run('sends a .zip as it is, under its own name', async () => {
    const archive = join(dir, 'my "shop".zip')
    writeFileSync(archive, 'the bytes of an archive')
    const drop = await dropWith(cli(), archive)
    const { code, output } = await drop.finished()
    expect(output).toContain('running in the background')
    expect(code).toBe(0)
    const files = drop.sent.flatMap((entry) => entry.file ?? [])
    expect(files.map((file) => file.name.replaceAll('%22', '"'))).toEqual(['my "shop".zip', 'source.zip'])
    expect(await Promise.all(files.map((file) => file.text()))).toEqual(Array(2).fill('the bytes of an archive'))
  }, 30_000)

  run('sends nothing of an archive over the limit, and says what the limit is', async () => {
    const archive = join(dir, 'over.zip')
    // The second is 20 MiB when its size is cut to 32 bits.
    for (const [bytes, shown] of [[500 * MIB + 1, '500.01'], [4116 * MIB, '4116.00']] as const) {
      writeFileSync(archive, '')
      truncateSync(archive, bytes)
      const drop = await dropWith(cli(), archive)
      const { code, output } = await drop.finished()
      expect(output).toContain(`The archive is ${shown} MiB and Temps accepts at most 500 MiB. Nothing was uploaded`)
      expect(code).toBe(1)
      expect(drop.sent).toEqual([])
    }
  }, 30_000)

  // On Windows a signal sent by another process ends it at once.
  test.skipIf(missing || process.platform === 'win32')('removes its temporary archive when it is interrupted', async () => {
    let archives: string[] = []
    const drop = await dropWith(cli(), source, {
      onRequest: async () => {
        archives = left()
        drop.child.kill('SIGINT')
        await drop.child.exited
      },
    })
    const { signal } = await drop.finished()
    expect(archives).toHaveLength(1)
    expect(signal).toBe('SIGINT')
    expect(drop.sent).toHaveLength(1)
    expect(left()).toEqual([])
  }, 30_000)
})

test.skipIf(!node)('a .zip that changes before it is sent fails clearly and leaves no project behind', async () => {
  const archive = join(dir, 'changing.zip')
  writeFileSync(archive, 'the bytes of an archive')
  const drop = await dropWith(published, archive, {
    onRequest: (request) => {
      if (request === 'GET /projects/9/environments') appendFileSync(archive, 'more')
    },
  })
  const { code, output } = await drop.finished()
  expect(output).toContain('The archive changed or could no longer be read while it was uploaded. Nothing was deployed')
  expect(code).toBe(1)
  // Known to have started nothing: it does not ask the server whether it did.
  expect(drop.sent.some((entry) => entry.request.includes('/deploy/source/'))).toBe(false)
  expect(drop.sent.at(-1)!.request).toBe('DELETE /projects/9')
}, 30_000)

test.skipIf(!node || process.platform === 'win32')('sends what comes out of a pipe named .zip', async () => {
  const pipe = join(dir, 'pipe.zip')
  expect(Bun.spawnSync(['mkfifo', pipe]).exitCode).toBe(0)
  const writer = Bun.spawn(['sh', '-c', 'printf "the bytes of an archive" > "$0"', pipe])
  try {
    const drop = await dropWith(published, pipe)
    const { code, output } = await drop.finished()
    expect(output).toContain('running in the background')
    expect(code).toBe(0)
    const files = drop.sent.flatMap((entry) => entry.file ?? [])
    expect(await Promise.all(files.map((file) => file.text()))).toEqual(Array(2).fill('the bytes of an archive'))
  } finally {
    writer.kill()
  }
}, 30_000)

test.skipIf(process.platform === 'win32')('gives no size for a pipe over the limit: it is not read to its end', async () => {
  const pipe = join(dir, 'over-pipe.zip')
  expect(Bun.spawnSync(['mkfifo', pipe]).exitCode).toBe(0)
  for (const [limit, size] of [[9, Infinity], [10, 10]] as const) {
    const writer = Bun.spawn(['sh', '-c', 'printf 0123456789 > "$0"', pipe])
    try {
      expect((await openArchive(pipe, limit)).size).toBe(size)
    } finally {
      writer.kill()
    }
  }
  expect(() => assertArchiveSize(Infinity, false)).toThrow(
    'The archive is larger than the 500 MiB Temps accepts. Nothing was uploaded. Make it again without its large files'
  )
}, 30_000)

test.skipIf(!node || process.platform === 'win32' || process.getuid?.() === 0)(
  'says why a .zip cannot be read, and sends nothing',
  async () => {
    const archive = join(dir, 'unreadable.zip')
    writeFileSync(archive, 'x', { mode: 0o000 })
    const drop = await dropWith(published, archive)
    const { code, output } = await drop.finished()
    expect(output).toContain('permission denied')
    expect(code).toBe(1)
    expect(drop.sent).toEqual([])
  },
  30_000
)

test.skipIf(!node || process.platform === 'win32')('does not hold the archive in memory', async () => {
  const archive = join(dir, 'large.zip')
  writeFileSync(archive, '')
  truncateSync(archive, 400 * MIB)
  const drop = await dropWith(published, archive)
  const { code, maxRSS } = await drop.finished()
  expect(code).toBe(0)
  expect(drop.sent.at(-1)!.bytes).toBeGreaterThan(400 * MIB)
  // Reading it whole took about 3000 MiB. What is sent and not yet collected
  // as garbage varies, around 600 MiB.
  expect(maxRSS / MIB).toBeLessThan(1_000)
}, 60_000)
