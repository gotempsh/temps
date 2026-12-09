// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

/** The server's reason in a problem body, else a generic line. */
export function problemDetail(error: unknown): string {
  const problem = (error ?? {}) as { detail?: unknown; title?: unknown }
  if (typeof problem.detail === 'string' && problem.detail)
    return problem.detail
  if (typeof problem.title === 'string' && problem.title) return problem.title
  return 'The server refused the request.'
}
