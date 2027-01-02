// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

/**
 * Reading and writing files and stdin, with Node APIs only: the published CLI
 * is bundled for Node, where the `Bun` global does not exist.
 */

import fs from 'node:fs'
import { mkdir, open, readFile, stat, writeFile } from 'node:fs/promises'
import { basename, dirname, extname } from 'node:path'

function isMissing(error: unknown): boolean {
  return ['ENOENT', 'ENOTDIR', 'EISDIR'].includes(String((error as NodeJS.ErrnoException).code))
}

/** The text of a file without its byte-order mark, or `undefined` when there is no such file. */
export async function readTextFile(path: string): Promise<string | undefined> {
  try {
    return new TextDecoder().decode(await readFile(path))
  } catch (error) {
    if (isMissing(error)) return undefined
    throw error
  }
}

/** Everything on stdin. */
export async function readStdin(): Promise<Buffer> {
  const chunks: Buffer[] = []
  for await (const chunk of process.stdin) chunks.push(Buffer.from(chunk))
  return Buffer.concat(chunks)
}

export async function readStdinText(): Promise<string> {
  return new TextDecoder().decode(await readStdin())
}

/**
 * A file to send, or `undefined` when there is no such file. A regular file is
 * read while it is sent, so it does not have to fit in memory; one that cannot
 * be sent whole is refused. Anything else is read now: up to `limit` bytes,
 * plus one that tells the caller there are more.
 */
export async function openFile(path: string, limit = Infinity): Promise<Blob | undefined> {
  try {
    const file = await stat(path)
    if (file.isFile() && fs.openAsBlob) {
      // Say now why it cannot be read: sending it would fail without the reason.
      await (await open(path)).close()
      const content = await fs.openAsBlob(path)
      // Node counts the size of such a Blob modulo 4 GiB, and would send only that much.
      if (file.size >= 2 ** 32 && content.size !== file.size) {
        throw new Error(`${path} is ${(file.size / 2 ** 30).toFixed(2)} GiB, and only files under 4 GiB can be uploaded`)
      }
      return content
    }
    // Of a pipe, such as `<(command)`, the size is only known at the end.
    const chunks: Buffer<ArrayBuffer>[] = []
    let size = 0
    // Not a stream: it reads ahead, and the process could not end before a
    // writer that has gone quiet.
    const pipe = await open(path)
    try {
      const buffer = Buffer.alloc(64 * 1024)
      while (size <= limit) {
        const { bytesRead } = await pipe.read(buffer, 0, buffer.length, null)
        if (bytesRead === 0) break
        chunks.push(Buffer.from(buffer.subarray(0, Math.min(bytesRead, limit + 1 - size))))
        size += bytesRead
      }
    } finally {
      await pipe.close()
    }
    return new Blob(chunks)
  } catch (error) {
    if (isMissing(error)) return undefined
    throw error
  }
}

/** Node has no table of its own. The server knows the images and the texts by name, but not the rest. */
const CONTENT_TYPES: Record<string, string> = {
  '.7z': 'application/x-7z-compressed',
  '.avif': 'image/avif',
  '.css': 'text/css;charset=utf-8',
  '.csv': 'text/csv',
  '.doc': 'application/msword',
  '.docx': 'application/vnd.openxmlformats-officedocument.wordprocessingml.document',
  '.gif': 'image/gif',
  '.gz': 'application/gzip',
  '.heic': 'image/heic',
  '.html': 'text/html;charset=utf-8',
  '.jpeg': 'image/jpeg',
  '.jpg': 'image/jpeg',
  '.js': 'text/javascript;charset=utf-8',
  '.json': 'application/json;charset=utf-8',
  '.log': 'text/plain;charset=utf-8',
  '.md': 'text/markdown',
  '.mov': 'video/quicktime',
  '.mp3': 'audio/mpeg',
  '.mp4': 'video/mp4',
  '.pdf': 'application/pdf',
  '.png': 'image/png',
  '.pptx': 'application/vnd.openxmlformats-officedocument.presentationml.presentation',
  '.svg': 'image/svg+xml',
  '.tar': 'application/x-tar',
  '.tif': 'image/tiff',
  '.tiff': 'image/tiff',
  '.txt': 'text/plain;charset=utf-8',
  '.wav': 'audio/x-wav',
  '.webm': 'video/webm',
  '.webp': 'image/webp',
  '.xls': 'application/vnd.ms-excel',
  '.xlsx': 'application/vnd.openxmlformats-officedocument.spreadsheetml.sheet',
  '.xml': 'application/xml',
  '.yaml': 'text/yaml',
  '.yml': 'text/yaml',
  '.zip': 'application/zip',
}

/** The content type of a file by its name; '' when it is not a common one. */
export function contentTypeOf(path: string): string {
  return CONTENT_TYPES[extname(path).toLowerCase()] ?? ''
}

/** A file or stdin (`-`) as a field of a form, which sends its name and type along. */
export async function openFormFile(path: string): Promise<File | undefined> {
  if (path === '-') return new File([new Uint8Array(await readStdin())], 'stdin')
  const content = await openFile(path)
  return content && new File([content], basename(path), { type: contentTypeOf(path) })
}

/** Write a file, creating missing parent directories. An existing file is replaced. */
export async function saveFile(path: string, content: string | Uint8Array): Promise<void> {
  await mkdir(dirname(path), { recursive: true })
  await writeFile(path, content)
}
