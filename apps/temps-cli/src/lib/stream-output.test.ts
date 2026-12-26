// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { describe, expect, test } from 'bun:test'
import { mkdtempSync, readFileSync, rmSync, writeFileSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import { pathToFileURL } from 'node:url'
import { PassThrough, Writable } from 'node:stream'
import { writeStream } from './stream-output'

const csv = 'a,b\n1,2\n'

function body(): ReadableStream<Uint8Array> {
  return new Response(csv).body as ReadableStream<Uint8Array>
}

/** The URL of the module without its types, which Node 20 cannot leave out itself. */
function moduleForNode(dir: string): string {
  const path = join(dir, 'stream-output.mjs')
  const source = readFileSync(join(import.meta.dir, 'stream-output.ts'), 'utf8')
  writeFileSync(path, new Bun.Transpiler({ loader: 'ts' }).transformSync(source))
  return pathToFileURL(path).href
}

describe('writeStream', () => {
  test('writes a body to a file and counts its bytes', async () => {
    const dir = mkdtempSync(join(tmpdir(), 'temps-cli-stream-'))
    try {
      const path = join(dir, 'out.csv')
      expect(await writeStream(body(), path)).toBe(csv.length)
      expect(readFileSync(path, 'utf8')).toBe(csv)
    } finally {
      rmSync(dir, { recursive: true, force: true })
    }
  })

  test('creates the missing directories of the file', async () => {
    const dir = mkdtempSync(join(tmpdir(), 'temps-cli-stream-'))
    try {
      const path = join(dir, 'new', 'deeper', 'out.csv')
      await writeStream(body(), path)
      expect(readFileSync(path, 'utf8')).toBe(csv)
    } finally {
      rmSync(dir, { recursive: true, force: true })
    }
  })

  test('refuses a file without a name instead of printing the body', async () => {
    const out = new PassThrough()
    await expect(writeStream(body(), '', out)).rejects.toThrow('no name')
    expect(out.readableLength).toBe(0)
  })

  test('waits for the last write to stdout, and fails when it fails', async () => {
    const failing = new Writable({
      write: (_chunk, _encoding, done) => void setTimeout(() => done(new Error('disk full')), 20),
    })
    await expect(writeStream(body(), undefined, failing)).rejects.toThrow('disk full')
    let written = 0
    const slow = new Writable({
      write(chunk: Buffer, _encoding, done) {
        setTimeout(() => {
          written += chunk.length
          done()
        }, 20)
      },
    })
    await writeStream(body(), undefined, slow)
    expect(written).toBe(csv.length)
  })

  test('leaves no listener on stdout, whatever fails', async () => {
    const settle = () => new Promise((resolve) => setTimeout(resolve, 20))
    const failing = new Writable({ write: (_chunk, _encoding, done) => done(new Error('disk full')) })
    await expect(writeStream(body(), undefined, failing)).rejects.toThrow('disk full')
    await settle()
    expect(failing.listenerCount('error')).toBe(0)

    const working = new PassThrough()
    await writeStream(body(), undefined, working)
    expect(working.listenerCount('error')).toBe(0)
    const broken = new ReadableStream<Uint8Array>({ start: (controller) => controller.error(new Error('connection lost')) })
    await expect(writeStream(broken, undefined, working)).rejects.toThrow('connection lost')
    expect(working.listenerCount('error')).toBe(0)
  })

  test('writes to stdout without ending it', async () => {
    const out = new PassThrough()
    const chunks: Buffer[] = []
    out.on('data', (c: Buffer) => chunks.push(c))
    expect(await writeStream(body(), undefined, out)).toBe(csv.length)
    expect(Buffer.concat(chunks).toString()).toBe(csv)
    expect(out.writableEnded).toBe(false)
  })

  // Node ends the process when a stream fails before anything listens to it.
  test.skipIf(!Bun.which('node'))('reports under Node a body that fails before the file is open', () => {
    const dir = mkdtempSync(join(tmpdir(), 'temps-cli-stream-node-'))
    try {
      const module = moduleForNode(dir)
      const script = `
        const { writeStream } = await import(${JSON.stringify(module)})
        const body = new ReadableStream({ start: (controller) => controller.error(new Error('connection lost')) })
        await writeStream(body, ${JSON.stringify(join(dir, 'new', 'out.csv'))}).catch((error) => console.log('caught:', error.message))
      `
      const run = Bun.spawnSync(['node', '--input-type=module', '-e', script])
      expect({ code: run.exitCode, stdout: run.stdout.toString() }).toEqual({ code: 0, stdout: 'caught: connection lost\n' })
    } finally {
      rmSync(dir, { recursive: true, force: true })
    }
  })

  // The published CLI runs under Node, where `Bun` is undefined.
  test('works under Node', () => {
    const node = Bun.which('node')
    if (!node) {
      console.warn('node is not installed; skipping the Node run')
      return
    }
    const dir = mkdtempSync(join(tmpdir(), 'temps-cli-stream-node-'))
    try {
      const path = join(dir, 'out.csv')
      const module = moduleForNode(dir)
      const script = `
        const { writeStream } = await import(${JSON.stringify(module)})
        const file = await writeStream(new Response(${JSON.stringify(csv)}).body, ${JSON.stringify(path)})
        const out = await writeStream(new Response(${JSON.stringify(csv)}).body)
        process.stderr.write(String(file + out))
      `
      const run = Bun.spawnSync([node, '--input-type=module', '-e', script])
      expect(run.stderr.toString()).toBe(String(csv.length * 2))
      expect(run.stdout.toString()).toBe(csv)
      expect(run.exitCode).toBe(0)
      expect(readFileSync(path, 'utf8')).toBe(csv)
    } finally {
      rmSync(dir, { recursive: true, force: true })
    }
  })
})
