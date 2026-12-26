// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

/**
 * Commands that download, run as real processes on Bun and, bundled as they
 * are published, on Node: neither a missing `Bun` nor what happens to the file
 * behind stdout is visible from inside a test.
 */

import { afterAll, beforeAll, describe, expect, test } from 'bun:test'
import { closeSync, copyFileSync, mkdtempSync, openSync, readFileSync, rmSync, writeFileSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { join } from 'node:path'

const dir = mkdtempSync(join(tmpdir(), 'temps-download-'))
const entry = join(import.meta.dir, '..', 'index.ts')
const bundle = join(dir, 'dist', 'index.js')
const node = Bun.which('node')
// More than a pipe holds, so a writer that does not wait loses the end of it.
const large = new Uint8Array(3 * 1024 * 1024).map((_, i) => i % 251)
const server = Bun.serve({
  port: 0,
  fetch(request) {
    const { pathname } = new URL(request.url)
    if (pathname.includes('large')) return new Response(large)
    return pathname.includes('no-content') ? new Response(null, { status: 204 }) : new Response('')
  },
})

beforeAll(async () => {
  const built = await Bun.build({ entrypoints: [entry], outdir: join(dir, 'dist'), target: 'node' })
  expect(built.success).toBe(true)
  // The bundle reads its version from the package it is in.
  copyFileSync(join(import.meta.dir, '../../package.json'), join(dir, 'package.json'))
})
afterAll(async () => {
  await server.stop(true)
  rmSync(dir, { recursive: true, force: true })
})

/** One command per place that writes a download. */
const commands: ((name: string) => string[])[] = [
  (name) => ['blob', 'get', name, '-p', '7', '-o', '-'],
  (name) => ['platform', 'file', name],
  (name) => ['domains', 'get-challenge-token', name],
]

function start(runtime: string[], argv: string[], stdout: 'pipe' | number) {
  const home = mkdtempSync(join(dir, 'home-'))
  return Bun.spawn([...runtime, ...argv], {
    env: {
      ...process.env,
      HOME: home,
      XDG_CONFIG_HOME: home,
      TEMPS_API_URL: `http://127.0.0.1:${server.port}`,
      TEMPS_TOKEN: 'test-token',
    },
    stdin: 'ignore',
    stdout,
    stderr: 'pipe',
  })
}

for (const [name, runtime] of [
  ['Bun', [process.execPath, entry]],
  ['Node', node ? [node, bundle] : null],
] as const) {
  describe.skipIf(!runtime)(`a download on ${name}`, () => {
    const run = runtime as unknown as string[]

    test.each(['empty', 'no-content'])('of nothing (%s) leaves the file it is appended to as it was', async (path) => {
      await Promise.all(
        commands.map(async (command) => {
          const file = join(mkdtempSync(join(dir, 'append-')), 'log.txt')
          writeFileSync(file, 'already here\n')
          const fd = openSync(file, 'a')
          const child = start(run, command(path), fd)
          const [code, stderr] = await Promise.all([child.exited, new Response(child.stderr).text()])
          closeSync(fd)
          expect({ code, stderr, file: readFileSync(file, 'utf8') }).toEqual({ code: 0, stderr: '', file: 'already here\n' })
        }),
      )
    }, 30_000)

    test('arrives complete at a slow reader', async () => {
      await Promise.all(
        commands.map(async (command) => {
          const child = start(run, command('large'), 'pipe')
          await Bun.sleep(1000)
          const [stdout, stderr, code] = await Promise.all([
            new Response(child.stdout as ReadableStream).arrayBuffer(),
            new Response(child.stderr).text(),
            child.exited,
          ])
          expect({ code, stderr }).toEqual({ code: 0, stderr: '' })
          expect(Buffer.compare(new Uint8Array(stdout), large)).toBe(0)
        }),
      )
    }, 30_000)

    test('is not printed for an empty -o', async () => {
      await Promise.all(
        commands.map(async (command) => {
          const argv = command('large').filter((arg) => arg !== '-o' && arg !== '-')
          const child = start(run, [...argv, '-o', ''], 'pipe')
          const [stdout, stderr, code] = await Promise.all([
            new Response(child.stdout as ReadableStream).text(),
            new Response(child.stderr).text(),
            child.exited,
          ])
          expect({ code, stdout }).toEqual({ code: 1, stdout: '' })
          expect(stderr).toContain('no name')
        }),
      )
    }, 30_000)

    test('is saved with -o', async () => {
      const file = join(mkdtempSync(join(dir, 'save-')), 'new', 'large.bin')
      const child = start(run, ['blob', 'get', 'large', '-p', '7', '-o', file], 'pipe')
      expect(await child.exited).toBe(0)
      expect(Buffer.compare(readFileSync(file), large)).toBe(0)
    }, 30_000)
  })
}
