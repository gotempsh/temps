// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

/**
 * Write a streamed response body to a file or stdout without holding it in
 * memory. Node APIs only: the published CLI is bundled for Node, where the
 * `Bun` global does not exist. On Bun 1.4 `Bun.write(Bun.stdout, …)` also
 * truncates stdout when there is no body, which empties the file behind
 * `>> file` and fails on a pipe.
 */

import { createWriteStream } from 'node:fs'
import { mkdir } from 'node:fs/promises'
import { dirname } from 'node:path'
import { Readable, Transform, Writable } from 'node:stream'
import { pipeline } from 'node:stream/promises'
import type { ReadableStream as WebReadableStream } from 'node:stream/web'

/**
 * Pipe `body` to `output`, creating missing parent directories, or to `stdout`
 * when no path is given. Returns the bytes written. An empty path is an error:
 * `-o "$FILE"` with an unset variable must not print the download.
 */
export async function writeStream(
  body: ReadableStream<Uint8Array> | null,
  output?: string,
  stdout: Writable = process.stdout,
): Promise<number> {
  if (output === '') throw new Error('The output file has no name')
  // Before the source exists: a body that failed with nothing listening yet
  // would end the process instead of being reported.
  if (output !== undefined) await mkdir(dirname(output), { recursive: true })
  let bytes = 0
  const count = new Transform({
    transform(chunk: Buffer, _encoding, done) {
      bytes += chunk.length
      done(null, chunk)
    },
  })
  const source = body
    ? Readable.fromWeb(body as unknown as WebReadableStream<Uint8Array>)
    : Readable.from([])
  if (output !== undefined) {
    await pipeline(source, count, createWriteStream(output))
  } else {
    // stdout belongs to the process: never end it. Every write is waited for,
    // the last one too, which `{ end: false }` would not do.
    const write = new Writable({ write: (chunk, _encoding, done) => void stdout.write(chunk, done) })
    // A failed write is also emitted, after it was reported from here: the
    // listener is there until then, or until the end when no write failed.
    const reported = () => {}
    stdout.once('error', reported)
    try {
      await pipeline(source, count, write)
    } finally {
      if (!stdout.errored) stdout.off('error', reported)
    }
  }
  return bytes
}
