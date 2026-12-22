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

/** The request path keys that `keys` allows. */
export function allowedRequestPathKeys(keys: string[]): string[] {
  return CLOUD_REQUEST_PATH_KEYS.filter((key) => keys.includes(key))
}

/**
 * The request path toggle's state for `keys`: `true` when both keys are
 * allowed, `false` when neither is, and `'indeterminate'` when only one is,
 * so a single allowed key is shown (and can be cleared) rather than read as
 * none.
 */
export function cloudRequestPathState(
  keys: string[]
): boolean | 'indeterminate' {
  const allowed = allowedRequestPathKeys(keys).length
  if (allowed === 0) return false
  return allowed === CLOUD_REQUEST_PATH_KEYS.length ? true : 'indeterminate'
}

/**
 * The change to save for a toggle at `draft` that was `saved`: `true` adds
 * both keys, `false` removes whichever are saved, and `null` changes nothing.
 */
export function requestPathChange(
  draft: boolean | 'indeterminate',
  saved: boolean | 'indeterminate'
): boolean | null {
  return draft === saved || draft === 'indeterminate' ? null : draft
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
