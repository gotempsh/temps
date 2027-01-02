// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { randomUUID } from 'node:crypto'

/** A field or file name as a browser writes it in a form's header. */
function escapeQuoted(name: string): string {
  return name.replace(/\n/g, '%0A').replace(/\r/g, '%0D').replace(/"/g, '%22')
}

/** Line breaks as a form sends them. */
function normalizeLineBreaks(text: string): string {
  return text.replace(/\r?\n|\r/g, '\r\n')
}

/**
 * `form` as the body of a request. A file in it that comes from `openFile` is
 * read while it is sent, its length is known up front and a redirect can send
 * it again.
 *
 * Not a `FormData` on Node: when the file of one changes while it is read, the
 * process ends with an unhandled rejection, or waits forever. A `Blob` with the
 * same bytes makes the request fail (see `isUnreadable`). Bun handles a
 * `FormData` well, and sends a file inside another `Blob` as nothing.
 */
export function formBody(form: FormData): FormData | Blob {
  if (process.versions.bun) return form
  const boundary = `temps-${randomUUID()}`
  const parts: BlobPart[] = []
  form.forEach((value, name) => {
    const field = `--${boundary}\r\nContent-Disposition: form-data; name="${escapeQuoted(normalizeLineBreaks(name))}"`
    if (typeof value === 'string') {
      parts.push(`${field}\r\n\r\n${normalizeLineBreaks(value)}\r\n`)
    } else {
      const type = value.type || 'application/octet-stream'
      parts.push(`${field}; filename="${escapeQuoted(value.name)}"\r\nContent-Type: ${type}\r\n\r\n`, value, '\r\n')
    }
  })
  parts.push(`--${boundary}--\r\n`)
  return new Blob(parts, { type: `multipart/form-data; boundary=${boundary}` })
}

/** A form with a field `file`, and then `fields`, as the body of a request (see `formBody`). */
export function fileForm(content: Blob, filename: string, type: string, fields: Record<string, string> = {}): FormData | Blob {
  const form = new FormData()
  form.append('file', new File([content], filename, { type }))
  for (const [name, value] of Object.entries(fields)) form.append(name, value)
  return formBody(form)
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
