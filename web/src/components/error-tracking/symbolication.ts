// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import type { FrameSymbolicationError } from '@/types/sentry'

/** One reason frames of a stack could not be mapped back to the source. */
export interface SymbolicationProblem {
  reason: string
  title: string
  /** What was expected and what to do, from the server. */
  detail: string | null
  /** Console path that fixes it, under the project. */
  setupPath: string | null
  frames: number
}

const TITLES: Record<string, string> = {
  missing_proguard_mapping: 'No ProGuard/R8 mapping for this build',
  malformed_source_map: 'The source map could not be read',
  index_map_external_section: 'The index source map points to another file',
  index_map_flatten_failed: 'The index source map could not be merged',
}

/** A readable title for a reason code, falling back to the code itself. */
export function symbolicationTitle(reason: string): string {
  return TITLES[reason] ?? `Not symbolicated (${reason})`
}

/**
 * The distinct reasons a stack's frames were not symbolicated, most frames
 * first, so one notice per reason sits above the trace instead of one per
 * frame.
 */
export function symbolicationProblems(
  frames: ReadonlyArray<{ symbolication_error?: FrameSymbolicationError }>
): SymbolicationProblem[] {
  const byReason = new Map<string, SymbolicationProblem>()
  for (const frame of frames) {
    const error = frame.symbolication_error
    if (!error?.reason) continue
    const existing = byReason.get(error.reason)
    if (existing) {
      existing.frames += 1
      continue
    }
    byReason.set(error.reason, {
      reason: error.reason,
      title: symbolicationTitle(error.reason),
      detail: error.detail ?? null,
      setupPath: error.setup_path ?? null,
      frames: 1,
    })
  }
  return [...byReason.values()].sort((a, b) => b.frames - a.frames)
}

/** The console URL for a project-relative setup path, or null if unsafe. */
export function setupHref(
  projectSlug: string,
  setupPath: string
): string | null {
  // Only a plain relative console path: never another origin or a parent.
  if (!/^[a-z0-9][a-z0-9/_-]*$/i.test(setupPath) || setupPath.includes('..')) {
    return null
  }
  return `/projects/${projectSlug}/${setupPath}`
}
