// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

/**
 * Deadlines for the sandbox API calls `temps run` makes. Every call has one:
 * a request that hangs would otherwise hold the workspace lock (blocking
 * every later run and sync of that directory) or keep `temps run` from
 * returning the agent's exit status.
 */

/** Reads and small writes: look up a sandbox, record a sync point. */
export const DEFAULT_REQUEST_TIMEOUT_MS = 2 * 60 * 1000
/** Creating a sandbox can pull or build its image first. */
export const CREATE_TIMEOUT_MS = 15 * 60 * 1000
/** Unpacking an upload, snapshotting a big tree, moving a 32 MiB piece. */
export const TRANSFER_TIMEOUT_MS = 10 * 60 * 1000

/**
 * `fetch` that gives up after `timeoutMs`, or earlier if the caller's own
 * signal fires, with an error naming the request.
 */
export async function fetchWithDeadline(
  url: string,
  init: RequestInit,
  timeoutMs: number,
  label: string,
): Promise<Response> {
  const deadline = AbortSignal.timeout(timeoutMs)
  const signal = init.signal ? AbortSignal.any([init.signal, deadline]) : deadline
  try {
    return await fetch(url, { ...init, signal })
  } catch (e) {
    if (deadline.aborted) {
      throw new Error(`${label} did not answer within ${Math.round(timeoutMs / 1000)}s; is the Temps server reachable?`)
    }
    throw e
  }
}
