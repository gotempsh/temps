// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

/**
 * Uploads of the published CLI on Node, where a file that changes while it is
 * in a `FormData` ends the process, and the size of a large one is wrong.
 */

import { afterAll, beforeAll, describe, expect, test } from 'bun:test'
import { appendFileSync, mkdtempSync, rmSync, truncateSync, writeFileSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import { buildPublishedCli, node, startCli } from './published-cli.js'

const MIB = 1024 * 1024

describe.skipIf(!node)('uploads on Node', () => {
  const dir = mkdtempSync(join(tmpdir(), 'temps-multipart-'))
  let cli: string[]
  beforeAll(async () => {
    cli = await buildPublishedCli(dir)
  }, 60_000)
  afterAll(() => rmSync(dir, { recursive: true, force: true }))

  function file(name: string, bytes: number): string {
    const path = join(dir, name)
    writeFileSync(path, '')
    truncateSync(path, bytes)
    return path
  }

  /** Run one command; `onUpload` is called once, when the first bytes of the upload have arrived. */
  async function run(argv: string[], onUpload?: () => void) {
    const sent: string[] = []
    const forms: Record<string, unknown>[] = []
    let uploads = onUpload
    const server = Bun.serve({
      port: 0,
      hostname: '127.0.0.1',
      async fetch(request) {
        const { pathname, search } = new URL(request.url)
        if (pathname.endsWith('/feature-maturity')) return Response.json({})
        sent.push(`${request.method} ${pathname.replace('/api', '')}${search}`)
        if (Number(request.headers.get('content-length')) < MIB && request.headers.get('content-type')?.startsWith('multipart/')) {
          const entries: [string, string | File][] = []
          ;(await request.clone().formData()).forEach((value, name) => entries.push([name, value]))
          const fields = entries.map(async ([name, value]) => [
            name,
            typeof value === 'string' ? value : [value.name, value.type.split(';')[0], await value.text()],
          ])
          forms.push(Object.fromEntries(await Promise.all(fields)))
        }
        let received = 0
        const reader = request.headers.get('content-type')?.startsWith('application/json') ? undefined : request.body?.getReader()
        for (let read = await reader?.read(); read && !read.done; read = await reader?.read()) {
          received += read.value.byteLength
          uploads?.()
          uploads = undefined
        }
        if (pathname.endsWith('/revenue/integrations')) return Response.json([{ id: 9, provider: 'stripe' }])
        return Response.json({ id: 'file-1', upload_id: 'up_1', chunk_bytes: 1000, received_bytes: 1000, received })
      },
    })
    try {
      const child = startCli(cli, argv, { dir, url: `http://127.0.0.1:${server.port}` })
      const [stdout, stderr, code] = await Promise.all([
        new Response(child.stdout as ReadableStream).text(),
        new Response(child.stderr).text(),
        child.exited,
      ])
      return { code, output: stdout + stderr, sent, forms }
    } finally {
      await server.stop(true)
    }
  }

  test('a form is sent byte for byte as Node sends a FormData', async () => {
    const built = await Bun.build({ entrypoints: [join(import.meta.dir, 'multipart.ts')], outdir: join(dir, 'lib'), target: 'node' })
    expect(built.success).toBe(true)
    const script = join(dir, 'compare.mjs')
    writeFileSync(
      script,
      `import { openAsBlob, writeFileSync } from 'node:fs'
       import { formBody } from ${JSON.stringify(join(dir, 'lib', 'multipart.js'))}
       writeFileSync('content.bin', Buffer.from([0, 13, 10, 45, 45, 255]))
       const form = new FormData()
       form.append('file', new File([await openAsBlob('content.bin')], 'my "site"\\n.zip', { type: 'application/zip' }))
       form.append('meta "data"\\n', '{\\n"a": "ñ"\\r\\n}\\r')
       form.append('untyped', new Blob(['x']))
       form.append('repeated', '')
       form.append('repeated', 'twice')
       const bytes = async (body) => {
         const response = new Response(body)
         const boundary = response.headers.get('content-type').split('boundary=')[1]
         return Buffer.from(await response.arrayBuffer()).toString('latin1').replaceAll(boundary, 'boundary')
       }
       console.log(JSON.stringify([await bytes(formBody(form)), await bytes(form)]))`
    )
    const { stdout, stderr } = Bun.spawnSync([node!, script], { cwd: dir })
    expect(stderr.toString()).toBe('')
    const [body, formData] = JSON.parse(stdout.toString())
    expect(body).toContain('filename="my %22site%22%0A.zip"')
    // Whether a form ends with a line break changed between versions of undici.
    expect(body.trimEnd()).toBe(formData.trimEnd())
  })

  for (const [how, change] of [
    ['is truncated', (path: string) => truncateSync(path, 1000)],
    ['grows', (path: string) => appendFileSync(path, 'more')],
  ] as const) {
    test(`a file that ${how} while it is sent in a form is reported`, async () => {
      const path = file('batch.jsonl', 24 * MIB)
      const { code, output, sent } = await run(
        ['ai', 'gateway', 'upload-file', '--file', path, '--purpose', 'batch'],
        () => change(path)
      )
      expect(output).toMatch(/Could not upload file: The file sent to \S+\/ai\/v1\/files changed or could no longer be read while it was uploaded/)
      expect(output).not.toContain('Node.js v')
      expect(code).toBe(1)
      expect(sent).toEqual(['POST /ai/v1/files'])
    }, 30_000)
  }

  test('a source map and a revenue CSV are sent under their name, with their fields', async () => {
    const map = join(dir, 'small.js.map')
    writeFileSync(map, '{"version":3}')
    const argv = ['errors', 'sourcemaps', 'upload', '--project-id', '9', '--release', 'r', '--file', map]
    expect((await run(argv)).forms).toEqual([{ file: ['small.js.map', 'application/json', '{"version":3}'] }])
    expect((await run([...argv, '--file-path', '~/small.js', '--dist', 'd'])).forms).toEqual([
      { file: ['small.js.map', 'application/json', '{"version":3}'], file_path: '~/small.js', dist: 'd' },
    ])

    const csv = join(dir, 'small.csv')
    writeFileSync(csv, 'id\n1\n')
    const { forms } = await run(['revenue', 'import', 'invoices', csv, '-p', '9', '--integration-id', '9'])
    expect(forms).toEqual([{ file: ['small.csv', 'text/csv', 'id\n1\n'] }])
  }, 60_000)

  for (const [what, name, argv] of [
    ['a source map', 'app.js.map', ['errors', 'sourcemaps', 'upload', '--project-id', '9', '--release', 'r', '--file']],
    ['a revenue CSV', 'invoices.csv', ['revenue', 'import', 'invoices', '-p', '9', '--integration-id', '9']],
  ] as const) {
    test(`${what} is read while it is sent, and reported when it changes`, async () => {
      const path = file(name, 24 * MIB)
      const { code, output } = await run([...argv, path], () => truncateSync(path, 1000))
      expect(output).toContain(`${path} changed or could no longer be read while it was uploaded`)
      expect(code).toBe(1)
    }, 30_000)
  }

  test('a file that changes between two chunks is reported', async () => {
    const path = file('notes.txt', 3000)
    const { code, output, sent } = await run(['ai', 'chat', 'upload', 'c1', path], () => truncateSync(path, 1000))
    expect(output).toContain(`${path} changed or could no longer be read while it was uploaded (upload up_1)`)
    expect(output).not.toContain('Node.js v')
    expect(code).toBe(1)
    expect(sent).toHaveLength(2)
  }, 30_000)

  test('a file Node would send only a part of is refused, and nothing is sent', async () => {
    // 20 MiB when its size is cut to 32 bits.
    const path = file('backup.tar', 4116 * MIB)
    const { code, output, sent } = await run(['blob', 'put', path, '-p', '9'])
    expect(output).toContain(`${path} is 4.02 GiB, and only files under 4 GiB can be uploaded`)
    expect(code).toBe(1)
    expect(sent).toEqual([])
  }, 30_000)

  test.skipIf(process.platform === 'win32' || process.getuid?.() === 0)('a file without read permission is reported as that', async () => {
    const path = join(dir, 'secret.jsonl')
    writeFileSync(path, 'x', { mode: 0o000 })
    const { code, output, sent } = await run(['ai', 'gateway', 'upload-file', '--file', path, '--purpose', 'batch'])
    expect(output).toContain('permission denied')
    expect(output).not.toContain('Node.js v')
    expect(code).toBe(1)
    expect(sent).toEqual([])
  }, 30_000)
})
