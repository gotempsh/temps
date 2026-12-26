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
 * read while it is sent, so it does not have to fit in memory.
 */
export async function openFile(path: string): Promise<Blob | undefined> {
  try {
    // Of a pipe, such as `<(command)`, the size is only known at the end.
    if ((await stat(path)).isFile() && fs.openAsBlob) return await fs.openAsBlob(path)
    return new Blob([await readFile(path)])
  } catch (error) {
    if (isMissing(error)) return undefined
    throw error
  }
}

/** The types the server tells apart by name when a client declares none. */
const CONTENT_TYPES: Record<string, string> = {
  '.csv': 'text/csv',
  '.gif': 'image/gif',
  '.jpeg': 'image/jpeg',
  '.jpg': 'image/jpeg',
  '.json': 'application/json;charset=utf-8',
  '.log': 'text/plain;charset=utf-8',
  '.md': 'text/markdown',
  '.pdf': 'application/pdf',
  '.png': 'image/png',
  '.svg': 'image/svg+xml',
  '.txt': 'text/plain;charset=utf-8',
  '.webp': 'image/webp',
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
