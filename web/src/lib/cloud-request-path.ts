// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { withCloudAiMetadata } from './cloud-ai-metadata'

/**
 * The span attributes a page's backend requests are matched by: `url.path`,
 * and `http.target` from older semantic conventions. Allowing them sends each
 * request's path (and, for `http.target`, its query string) to Temps Cloud.
 */
export const CLOUD_REQUEST_PATH_KEYS = ['url.path', 'http.target'] as const

/** `keys` with the request path keys added or removed. */
export function withCloudRequestPath(
  keys: string[],
  enabled: boolean
): string[] {
  const paths = new Set<string>(CLOUD_REQUEST_PATH_KEYS)
  return enabled
    ? [...new Set([...keys, ...paths])]
    : keys.filter((key) => !paths.has(key))
}

/** Whether every request path key is in `keys`. */
export function cloudRequestPathAllowed(keys: string[]): boolean {
  return CLOUD_REQUEST_PATH_KEYS.every((key) => keys.includes(key))
}

/**
 * The allowlist to save: the server's `latest` copy with each requested
 * change applied (`null` leaves that group as it is), or `null` when nothing
 * changes, so the request leaves the allowlist out. Built from the copy read
 * at save time, so another operator's keys survive this edit.
 */
export function nextCloudAllowlist(
  latest: string[],
  changes: { aiMetadata: boolean | null; requestPath: boolean | null }
): string[] | null {
  if (changes.aiMetadata === null && changes.requestPath === null) return null
  let keys = latest
  if (changes.aiMetadata !== null)
    keys = withCloudAiMetadata(keys, changes.aiMetadata)
  if (changes.requestPath !== null)
    keys = withCloudRequestPath(keys, changes.requestPath)
  return keys
}
