// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

/** The HTTP status codes an environment monitor counts as healthy. */

export const ACCEPTED_PRESETS = [
  'default',
  'success',
  'only200',
  'custom',
] as const
export type AcceptedPreset = (typeof ACCEPTED_PRESETS)[number]

/** What each preset stores. An empty list is the server's default. */
const PRESET_PATTERNS: Record<Exclude<AcceptedPreset, 'custom'>, string[]> = {
  default: [],
  success: ['2xx', '3xx'],
  only200: ['200'],
}

/** At most this many entries, as the server accepts. */
export const MAX_ACCEPTED_STATUSES = 10

type Range = readonly [from: number, to: number]

/** The codes one entry covers, or `null` when it is not one. */
function patternRange(pattern: string): Range | null {
  const value = pattern.trim().toLowerCase()
  const statusClass = /^([1-5])xx$/.exec(value)
  if (statusClass) {
    const from = Number(statusClass[1]) * 100
    return [from, from + 99]
  }
  const range = /^(\d{3})(?:\s*-\s*(\d{3}))?$/.exec(value)
  if (!range) return null
  const from = Number(range[1])
  const to = range[2] === undefined ? from : Number(range[2])
  return from >= 100 && to <= 599 && from <= to ? [from, to] : null
}

/** Comma-separated entries, trimmed and lower-cased, empties dropped. */
export function splitAcceptedStatuses(value: string): string[] {
  return value
    .split(/[,\n]/)
    .map((item) => item.trim().toLowerCase())
    .filter(Boolean)
}

/** Why a custom list cannot be saved, or `null`. */
export function acceptedStatusesProblem(patterns: string[]): string | null {
  if (patterns.length === 0) return 'Enter at least one status code.'
  const invalid = patterns.find((pattern) => patternRange(pattern) === null)
  if (invalid !== undefined)
    return `“${invalid}” is not a code (401), a class (2xx) or a range (200-299).`
  if (new Set(patterns).size > MAX_ACCEPTED_STATUSES)
    return `Enter at most ${MAX_ACCEPTED_STATUSES} entries. Use a class (2xx) or a range (200-299) for several codes.`
  return null
}

export function accepts(patterns: string[], code: number): boolean {
  if (patterns.length === 0) return code < 500
  return patterns.some((pattern) => {
    const range = patternRange(pattern)
    return range !== null && code >= range[0] && code <= range[1]
  })
}

/** Whether a list counts some server error as healthy. */
export function acceptsServerErrors(patterns: string[]): boolean {
  return patterns.some((pattern) => {
    const range = patternRange(pattern)
    return range !== null && range[1] >= 500
  })
}

export function presetOf(patterns: string[]): AcceptedPreset {
  const key = [...patterns].sort().join()
  for (const preset of ['default', 'success', 'only200'] as const)
    if ([...PRESET_PATTERNS[preset]].sort().join() === key) return preset
  return 'custom'
}

export function patternsOf(preset: AcceptedPreset, custom: string): string[] {
  return preset === 'custom'
    ? splitAcceptedStatuses(custom)
    : PRESET_PATTERNS[preset]
}

/**
 * The code a failing check could be told to treat as healthy from now on:
 * one the application answered with and the monitor does not accept. Never a
 * server error, which is only accepted on purpose in a custom list, and
 * never once the list accepts it and the next check is still to come.
 */
export function acceptableCode(
  patterns: string[],
  status: string,
  httpStatus: number | null | undefined
): number | null {
  if (status === 'operational' || httpStatus == null || httpStatus >= 500)
    return null
  if (patterns.length === 0 || accepts(patterns, httpStatus)) return null
  return patterns.length < MAX_ACCEPTED_STATUSES ? httpStatus : null
}
