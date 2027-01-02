// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { randomUUID } from 'node:crypto'

/** A file name as a browser writes it in a form's header. */
function escapeFilename(name: string): string {
  return name.replace(/\n/g, '%0A').replace(/\r/g, '%0D').replace(/"/g, '%22')
}

/**
 * A form with one field `file`, to send as the body of a request. A `content`
 * from `openFile` is read while it is sent, its length is known up front and a
 * redirect can send it again.
 *
 * Not a `FormData` on Node: when the file of one changes while it is read, the
 * process ends with an unhandled rejection, or waits forever. A `Blob` makes
 * the request fail (see `isUnreadable`). Bun handles a `FormData` well, and
 * sends a file inside another `Blob` as nothing.
 */
export function fileForm(content: Blob, filename: string, type: string): FormData | Blob {
  if (process.versions.bun) {
    const form = new FormData()
    form.append('file', new File([content], filename, { type }))
    return form
  }
  const boundary = `temps-${randomUUID()}`
  return new Blob(
    [
      `--${boundary}\r\nContent-Disposition: form-data; name="file"; filename="${escapeFilename(filename)}"\r\n` +
        `Content-Type: ${type}\r\n\r\n`,
      content,
      `\r\n--${boundary}--\r\n`,
    ],
    { type: `multipart/form-data; boundary=${boundary}` }
  )
}

/**
 * Whether a request failed because the file it was sending could no longer be
 * read: it changed since it was opened, or its disk failed. The server never
 * got the end of it.
 */
export function isUnreadable(error: unknown): boolean {
  for (let cause = error, depth = 0; cause instanceof Error && depth < 5; cause = cause.cause, depth++) {
    if (cause.name === 'NotReadableError') return true
  }
  return false
}
