// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { z } from 'zod'

/** How a group is resolved: now, or tied to a release (ADR 111, D1.5). */
export type ResolveTarget =
  | { kind: 'now' }
  | { kind: 'next_release' }
  | { kind: 'current_release' }
  | { kind: 'release'; release: string }

/** Longest release (version or commit SHA) the server accepts. */
export const MAX_RELEASE_CHARS = 250

/** The release fields of a resolve request; at most one is set. */
export function resolveReleaseFields(target: ResolveTarget): {
  in_next_release: boolean
  in_current_release: boolean
  in_release: string | null
} {
  return {
    in_next_release: target.kind === 'next_release',
    in_current_release: target.kind === 'current_release',
    in_release: target.kind === 'release' ? target.release.trim() : null,
  }
}

export const releaseFormSchema = z.object({
  release: z
    .string()
    .trim()
    .min(1, 'Enter a version or commit SHA.')
    .max(
      MAX_RELEASE_CHARS,
      `A release can be at most ${MAX_RELEASE_CHARS} characters.`
    ),
})
export type ReleaseFormData = z.output<typeof releaseFormSchema>

/** The commit message line that resolves a group when the commit is pushed. */
export function fixesLine(shortId: string): string {
  return `Fixes ${shortId}`
}
