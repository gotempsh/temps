// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

/**
 * A part of the console whose file could not be downloaded: the connection
 * dropped, or a newer release replaced the files this tab was built from.
 * Nothing is wrong with the page itself, so it gets a retry, not a crash.
 */
export class PageLoadError extends Error {
  constructor(cause: unknown) {
    const reason = cause instanceof Error ? cause.message : String(cause)
    super(`Part of the console could not be downloaded: ${reason}`, { cause })
    this.name = 'PageLoadError'
  }
}

/** Waits before each new attempt. Short: a page is waiting for the file. */
const RETRY_DELAYS_MS = [500, 2000]

const wait = (ms: number) => new Promise((resolve) => setTimeout(resolve, ms))

/**
 * The bundler's own marks for a script and for a stylesheet it could not get.
 * Anything else `import()` rejects with was thrown by the page's code as it
 * started: a bug, which neither a retry nor a reload can fix.
 */
function isFailedDownload(error: unknown): boolean {
  const { name, code } = (error ?? {}) as { name?: string; code?: string }
  return name === 'ChunkLoadError' || code === 'CSS_CHUNK_LOAD_FAILED'
}

/**
 * Not every failed download is worth a new attempt. The bundler calls an answer
 * that is not the file (`missing`: the server now has another release) and a
 * file that never arrived (`timeout`, after two minutes) the same
 * `ChunkLoadError`; asking again gives the same answer, or doubles the wait.
 */
function worthRetrying(error: unknown): boolean {
  const type = (error as { type?: string } | null)?.type
  return type !== 'missing' && type !== 'timeout'
}

/**
 * Runs `load` (a dynamic `import()`), trying again when the download fails.
 * The bundler forgets a failed file, so each attempt asks for it anew.
 * Rejects with {@link PageLoadError} once it gives up, and with the error as it
 * is when the code arrived but did not run.
 */
export async function loadWithRetry<T>(
  load: () => Promise<T>,
  delays: readonly number[] = RETRY_DELAYS_MS
): Promise<T> {
  for (let attempt = 0; ; attempt++) {
    try {
      return await load()
    } catch (error) {
      if (!isFailedDownload(error)) throw error
      if (attempt >= delays.length || !worthRetrying(error)) {
        throw new PageLoadError(error)
      }
      await wait(delays[attempt])
    }
  }
}
