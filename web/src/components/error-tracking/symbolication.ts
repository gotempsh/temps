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
  /** ProGuard/R8 mapping UUIDs the frames still need, once each. */
  missingMappings: string[]
  /** Other app frames of the stack were mapped, so only some still need it. */
  partial: boolean
}

/**
 * Where a reason is fixed, ahead of the path the event carries: events stored
 * before the server knew better point a missing mapping at `errors/setup`,
 * which has no ProGuard instructions.
 */
export const REASON_DESTINATION: Record<string, string> = {
  missing_proguard_mapping: 'errors/source-maps#proguard-mappings',
}

const UUID = /^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/i

/** The mapping UUIDs a `proguard:<uuid>, proguard:<uuid>` note names. */
export function missingMappingUuids(
  error: Pick<FrameSymbolicationError, 'reason' | 'source_map'>
): string[] {
  if (error.reason !== 'missing_proguard_mapping' || !error.source_map) {
    return []
  }
  const uuids: string[] = []
  for (const name of error.source_map.split(',')) {
    const trimmed = name.trim()
    if (!trimmed.startsWith('proguard:')) continue
    const uuid = trimmed.slice('proguard:'.length).toLowerCase()
    if (UUID.test(uuid) && !uuids.includes(uuid)) uuids.push(uuid)
  }
  return uuids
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
  frames: ReadonlyArray<{
    symbolication_error?: FrameSymbolicationError
    in_app?: boolean
  }>
): SymbolicationProblem[] {
  const byReason = new Map<string, SymbolicationProblem>()
  // The server notes every obfuscated app frame, so an app frame without a
  // note was mapped by a mapping that is present.
  const mappedAppFrames = frames.some(
    (frame) => frame.in_app === true && !frame.symbolication_error?.reason
  )
  for (const frame of frames) {
    const error = frame.symbolication_error
    if (!error?.reason) continue
    let problem = byReason.get(error.reason)
    if (problem) {
      problem.frames += 1
    } else {
      problem = {
        reason: error.reason,
        title: symbolicationTitle(error.reason),
        detail: error.detail ?? null,
        setupPath: error.setup_path ?? null,
        frames: 1,
        missingMappings: [],
        partial: false,
      }
      byReason.set(error.reason, problem)
    }
    for (const uuid of missingMappingUuids(error)) {
      if (!problem.missingMappings.includes(uuid)) {
        problem.missingMappings.push(uuid)
      }
    }
  }
  for (const problem of byReason.values()) {
    if (problem.reason === 'missing_proguard_mapping' && mappedAppFrames) {
      problem.partial = true
      problem.title = 'Some frames still need a mapping'
    }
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

/**
 * The console URL that fixes a problem: the reason's own destination first,
 * then the path the event carries. A missing mapping names the mapping it
 * waits for and the group to come back to.
 */
export function problemHref(
  projectSlug: string,
  problem: Pick<
    SymbolicationProblem,
    'reason' | 'setupPath' | 'missingMappings'
  >,
  fromGroupId?: number
): string | null {
  const destination = REASON_DESTINATION[problem.reason] ?? problem.setupPath
  if (!destination) return null
  const [path, hash] = destination.split('#', 2)
  const base = setupHref(projectSlug, path)
  if (!base || (hash !== undefined && !/^[a-z0-9-]+$/i.test(hash))) {
    return null
  }
  const query = new URLSearchParams()
  if (problem.missingMappings.length > 0) {
    query.set('mapping', problem.missingMappings[0])
    if (fromGroupId !== undefined) query.set('from', String(fromGroupId))
  }
  const search = query.toString()
  return `${base}${search ? `?${search}` : ''}${hash ? `#${hash}` : ''}`
}
