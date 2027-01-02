// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

/** What `temps deploy:static` sends, from source on Bun and as the published CLI on Node. */

import { afterAll, beforeAll, beforeEach, describe, expect, test } from 'bun:test'
import { chmodSync, mkdirSync, mkdtempSync, readdirSync, rmSync, truncateSync, writeFileSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import { buildPublishedCli, node, sourceCli, startCli } from '../../lib/published-cli.js'
import { assertArchiveSize } from './drop.js'

const MIB = 1024 * 1024
const dir = mkdtempSync(join(tmpdir(), 'temps-static-upload-'))
/** Where the CLI puts its temporary files. */
const temporary = join(dir, 'tmp')
const site = join(dir, 'site')
let published: string[]

beforeAll(async () => {
  mkdirSync(join(site, 'assets'), { recursive: true })
  writeFileSync(join(site, 'index.html'), '<h1>Hello</h1>')
  writeFileSync(join(site, 'assets', 'app.js'), 'run()')
  writeFileSync(join(site, '.env'), 'SECRET=1')
  if (node) published = await buildPublishedCli(dir)
}, 60_000)
beforeEach(() => {
  rmSync(temporary, { recursive: true, force: true })
  mkdirSync(temporary)
})
afterAll(() => rmSync(dir, { recursive: true, force: true }))

/**
 * Start `temps deploy:static`; `onUpload` is called when the first bytes of the
 * upload have arrived, and what it returns is the answer to the upload.
 */
function deploy(cli: string[], path: string, onUpload?: () => void | Response | Promise<void>) {
  const sent: string[] = []
  const upload: { bytes: number; form?: FormData } = { bytes: 0 }
  const server = Bun.serve({
    port: 0,
    hostname: '127.0.0.1',
    maxRequestBodySize: 1024 * MIB,
    idleTimeout: 60,
    async fetch(request) {
      const name = `${request.method} ${new URL(request.url).pathname.replace('/api', '')}`
      if (name.endsWith('/feature-maturity')) return Response.json({})
      if (request.method === 'POST') sent.push(name)
      if (name.endsWith('/upload/static')) {
        if (Number(request.headers.get('content-length')) < MIB) upload.form = await request.clone().formData()
        let answer: void | Response = undefined
        const reader = request.body!.getReader()
        for (let read = await reader.read(); !read.done; read = await reader.read()) {
          if (upload.bytes === 0) answer = await onUpload?.()
          upload.bytes += read.value.byteLength
        }
        if (answer) return answer
      }
      if (name.endsWith('/environments')) return Response.json([{ id: 12, name: 'production' }])
      return Response.json({ id: 9, slug: 'shop', name: 'shop' })
    },
  })
  const variables = ['TMPDIR', 'TEMP', 'TMP']
  const before = variables.map((name) => process.env[name])
  for (const name of variables) process.env[name] = temporary
  const argv = ['deploy:static', '--path', path, '-p', '9', '--environment-id', '12', '--metadata', '{"by":\n"me"}', '--no-wait', '-y']
  const child = startCli(cli, argv, { dir, url: `http://127.0.0.1:${server.port}` })
  variables.forEach((name, index) => {
    if (before[index] === undefined) delete process.env[name]
    else process.env[name] = before[index]
  })
  return {
    child,
    sent,
    upload,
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

const left = () => readdirSync(temporary).filter((name) => name.startsWith('temps-static-'))

/** A file of zeros that takes no disk space. */
function sparse(name: string, bytes: number): string {
  const path = join(dir, name)
  writeFileSync(path, '')
  truncateSync(path, bytes)
  return path
}

describe.each([
  ['Node', () => published, !node],
  ['Bun', () => sourceCli, false],
] as const)('temps deploy:static on %s', (_, cli, missing) => {
  const run = test.skipIf(missing)

  run('sends an archive as it is, and then its metadata and content type', async () => {
    const archive = join(dir, 'my "site".zip')
    writeFileSync(archive, 'the bytes of an archive')
    const { finished, sent, upload } = deploy(cli(), archive)
    const { code, output } = await finished()
    expect(output).toContain('Static deployment initiated successfully')
    expect(code).toBe(0)
    expect(sent).toEqual(['POST /projects/9/upload/static', 'POST /projects/9/environments/12/deploy/static'])
    expect([...upload.form!.keys()]).toEqual(['file', 'metadata', 'content_type'])
    const file = upload.form!.get('file') as File
    expect(file.name.replaceAll('%22', '"')).toBe('my "site".zip')
    expect(file.type).toBe('application/zip')
    expect(await file.text()).toBe('the bytes of an archive')
    expect(JSON.parse(upload.form!.get('metadata') as string)).toEqual({ by: 'me' })
    expect(upload.form!.get('content_type')).toBe('application/zip')
  }, 30_000)

  run('sends what it publishes of a folder, and leaves no archive behind', async () => {
    let during: string[] = []
    const { finished, upload } = deploy(cli(), site, () => {
      during = left()
    })
    const { code, output } = await finished()
    expect(output).toContain('Static deployment initiated successfully')
    expect(code).toBe(0)
    const file = upload.form!.get('file') as File
    expect(file.name).toBe('site.tar.gz')
    expect(file.type).toBe('application/gzip')
    const listing = Bun.spawnSync(['tar', '-tzf', '-'], { stdin: new Uint8Array(await file.arrayBuffer()) })
    expect(listing.stdout.toString().split(/\r?\n/).filter(Boolean)).toEqual(['assets/app.js', 'index.html'])
    expect(during).toHaveLength(1)
    expect(left()).toEqual([])
  }, 30_000)

  run('leaves no archive of a folder behind when the server refuses it', async () => {
    let during: string[] = []
    const { finished, sent } = deploy(cli(), site, () => {
      during = left()
      return Response.json({ title: 'Upload Failed' }, { status: 500 })
    })
    const { code, output } = await finished()
    expect(output).toContain('Upload failed: 500')
    expect(code).toBe(1)
    expect(sent).toEqual(['POST /projects/9/upload/static'])
    expect(during).toHaveLength(1)
    expect(left()).toEqual([])
  }, 30_000)

  test.skipIf(missing || process.platform === 'win32' || process.getuid?.() === 0)(
    'leaves no archive of a folder behind when it cannot be packed',
    async () => {
      const locked = mkdtempSync(join(dir, 'locked-'))
      writeFileSync(join(locked, 'index.html'), 'x')
      chmodSync(join(locked, 'index.html'), 0o000)
      const { finished, sent } = deploy(cli(), locked)
      const { code, output } = await finished()
      expect(output).toContain('tar command failed')
      expect(code).toBe(1)
      expect(sent).toEqual([])
      expect(left()).toEqual([])
    },
    30_000
  )

  run('sends nothing of an archive over the limit, and says what the limit is', async () => {
    const { finished, sent } = deploy(cli(), sparse('over.tar.gz', 500 * MIB + 1))
    const { code, output } = await finished()
    expect(output).toContain('The archive is 500.01 MiB and Temps accepts at most 500 MiB. Nothing was uploaded')
    expect(code).toBe(1)
    expect(sent).toEqual([])
  }, 30_000)

  // On Windows a signal sent by another process ends it at once.
  test.skipIf(missing || process.platform === 'win32')('removes its archive of a folder when it is interrupted', async () => {
    const { child, finished, sent } = deploy(cli(), site, async () => {
      child.kill('SIGINT')
      await child.exited
    })
    expect((await finished()).signal).toBe('SIGINT')
    expect(sent).toHaveLength(1)
    expect(left()).toEqual([])
  }, 30_000)
})

test.skipIf(!node)('an archive that changes while it is sent is not deployed', async () => {
  const archive = sparse('changing.tar.gz', 24 * MIB)
  const { finished, sent } = deploy(published, archive, () => truncateSync(archive, 1000))
  const { code, output } = await finished()
  expect(output).toContain('The archive changed or could no longer be read while it was uploaded. Nothing was deployed')
  expect(code).toBe(1)
  expect(sent).toEqual(['POST /projects/9/upload/static'])
}, 30_000)

test.skipIf(!node || process.platform === 'win32')('does not hold the archive in memory', async () => {
  const { finished, upload } = deploy(published, sparse('large.tar.gz', 400 * MIB))
  const { code, maxRSS } = await finished()
  expect(code).toBe(0)
  expect(upload.bytes).toBeGreaterThan(400 * MIB)
  // Reading it whole took over 2000 MiB.
  expect(maxRSS / MIB).toBeLessThan(1_000)
}, 60_000)

test('says how to make the archive of a folder smaller, without naming an ignore file it does not read', () => {
  expect(() => assertArchiveSize(501 * MIB, true, 'Move large files out of the folder')).toThrow(
    'The archive is 501.00 MiB and Temps accepts at most 500 MiB. Nothing was uploaded. Move large files out of the folder'
  )
})
