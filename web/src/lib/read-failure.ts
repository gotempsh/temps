// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { extractProblemDetails } from '@/utils/errorHandling'
import { httpStatusOf, isProxyNotFound } from './http-error-status'

/**
 * Why a read failed, in the three ways a console page must tell apart.
 *
 * - `not-found`: the server answered 404. Only this proves a record is gone.
 * - `forbidden`: the server refused the caller (401/403). The record may well
 *   exist; the user lacks a permission, which is a different fix.
 * - `failed`: anything else -- a 5xx, a network error, an unparsable body.
 *   Nothing is known about the record.
 */
export type ReadFailureKind = 'not-found' | 'forbidden' | 'failed'

/**
 * Only a numeric HTTP 404 establishes that a record is missing. The status
 * may sit on a problem document or on an `Error` a fetcher built from one
 * (`errorWithStatus`), which has no `title` to be recognised as a problem.
 */
export function isVerifiedNotFound(error: unknown): boolean {
  return (
    extractProblemDetails(error)?.status === 404 || httpStatusOf(error) === 404
  )
}

/**
 * The server answered 403: this role may not do it. Unlike
 * {@link isForbiddenRead} this leaves out 401 (the session ending, which has
 * its own flow), and it also reads the status line copied onto the error, so a
 * 403 whose body names neither a status nor a title is still recognised.
 */
export function isRoleRefusal(error: unknown): boolean {
  const problem = extractProblemDetails(error)
  return (
    httpStatusOf(error) === 403 ||
    problem?.status === 403 ||
    problem?.title === 'Forbidden'
  )
}

export function isForbiddenRead(error: unknown): boolean {
  const problem = extractProblemDetails(error)
  return (
    problem?.status === 401 ||
    problem?.status === 403 ||
    problem?.title === 'Forbidden' ||
    problem?.title === 'Unauthorized'
  )
}

export function readFailureKind(error: unknown): ReadFailureKind {
  if (isVerifiedNotFound(error)) return 'not-found'
  if (isForbiddenRead(error)) return 'forbidden'
  return 'failed'
}

export function readFailureExplanation(error: unknown): string {
  if (isForbiddenRead(error)) {
    return 'You do not have permission to read this resource. Sign in with an authorized account or ask an administrator for access.'
  }
  // A 4xx that is neither "missing" nor "refused" (a 413 from a proxy, say)
  // is an answer: Temps, or whatever sits in front of it, was reached and
  // declined the request. "Could not contact Temps" would be wrong.
  const status = httpStatusOf(error)
  if (isProxyNotFound(error)) {
    return 'A proxy in front of Temps answered HTTP 404. It does that while Temps restarts: wait a moment, then retry.'
  }
  // A timeout or a rate limit is a passing condition: the retry policy treats
  // it as retryable, so telling the user a retry cannot help would be wrong.
  if (status === 408 || status === 429) {
    return `Temps or a proxy in front of it answered HTTP ${status} (${
      status === 429 ? 'too many requests' : 'request timeout'
    }). This is usually temporary: wait a moment, then retry.`
  }
  if (status !== undefined && status >= 400 && status < 500) {
    return `The request was rejected with HTTP ${status} by Temps or a proxy in front of it. Retrying the same request will not help.`
  }
  return 'Could not contact Temps or the server could not complete the request. Retry to check its current state.'
}

/**
 * The server's own reason for a failed read, when it sent one.
 *
 * Only an RFC 7807 `detail` counts. A thrown JavaScript error's `message`
 * (`Failed to fetch`, react-query's `... data is undefined`) describes the
 * console's internals, not the request, and is never shown as the reason.
 */
export function readFailureServerDetail(error: unknown): string | undefined {
  // `extractProblemDetails` checks a body's shape, not its field types, so a
  // malformed response can carry a non-string `detail`. Rendering must not
  // throw on it: this runs inside the very component meant to recover.
  const detail: unknown = extractProblemDetails(error)?.detail
  return typeof detail === 'string' ? detail.trim() || undefined : undefined
}
