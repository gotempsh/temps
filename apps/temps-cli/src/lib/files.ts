// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

/**
 * Reading and writing files and stdin, with Node APIs only: the published CLI
 * is bundled for Node, where the `Bun` global does not exist.
 */

import fs from 'node:fs'
import { mkdir, readFile, stat, writeFile } from 'node:fs/promises'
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
 * read while it is sent, so it does not have to fit in memory. Anything else is
 * read now: up to `limit` bytes, plus one that tells the caller there are more.
 */
export async function openFile(path: string, limit = Infinity): Promise<Blob | undefined> {
  try {
    if ((await stat(path)).isFile() && fs.openAsBlob) return await fs.openAsBlob(path)
    // Of a pipe, such as `<(command)`, the size is only known at the end.
    const chunks: Buffer<ArrayBuffer>[] = []
    let size = 0
    for await (const chunk of fs.createReadStream(path)) {
      chunks.push(Buffer.from(chunk).subarray(0, limit + 1 - size))
      size += chunk.length
      if (size > limit) break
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
