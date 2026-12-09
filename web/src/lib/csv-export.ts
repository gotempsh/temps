// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

/**
 * CSV exports of the analytics API: the downloaded file, whether the server
 * stopped at its row limit, and how a failure reads.
 */

export const TRUNCATED_HEADER = 'X-Temps-Export-Truncated'

export interface CsvDownload {
  blob: Blob
  fileName: string
  /** The server stopped at `max_rows`; the last row says where to resume. */
  truncated: boolean
}

/** The file name a `Content-Disposition` header names, if any. */
export function dispositionFileName(header: string | null): string | null {
  if (!header) return null
  const match = /filename="?([^";]+)"?/i.exec(header)
  return match ? match[1].trim() : null
}

/** What an export call returned, as a file to save. */
export function csvDownload(
  data: unknown,
  response: Response | undefined,
  fallbackName: string
): CsvDownload {
  const blob =
    data instanceof Blob
      ? data
      : new Blob([String(data ?? '')], { type: 'text/csv' })
  return {
    blob,
    fileName:
      dispositionFileName(
        response?.headers.get('content-disposition') ?? null
      ) ?? fallbackName,
    truncated:
      response?.headers.get(TRUNCATED_HEADER)?.toLowerCase() === 'true',
  }
}

function status(error: unknown): number | undefined {
  if (error && typeof error === 'object' && 'status' in error) {
    const value = (error as { status: unknown }).status
    return typeof value === 'number' ? value : undefined
  }
  return undefined
}

/** Two exports already run on this server (429). */
export function isExportBusy(error: unknown): boolean {
  return status(error) === 429
}

/** What a failed export says, in one line. */
export function exportFailureMessage(error: unknown): string {
  if (isExportBusy(error))
    return 'Two exports are already running on this server. Try again in a minute.'
  if (error && typeof error === 'object' && 'detail' in error) {
    const detail = (error as { detail: unknown }).detail
    if (typeof detail === 'string' && detail) return detail
  }
  if (status(error) === undefined)
    return 'The export was cut off. Try a shorter range.'
  return 'The export failed.'
}
