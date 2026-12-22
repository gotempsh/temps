// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

/**
 * A form edits a draft of a record it also keeps the server's copy of. A new
 * copy arrives with each save's answer and each refetch, in any order; these
 * decide which copy is newer and what of the draft it replaces.
 */

/**
 * Nothing set: an emptied number input holds NaN, a text input '', and the
 * server leaves the field out. All of them are the same blank field.
 */
const isBlank = (value: unknown) =>
  value === undefined ||
  value === null ||
  value === '' ||
  (typeof value === 'number' && Number.isNaN(value))

const same = (a: unknown, b: unknown) =>
  (isBlank(a) && isBlank(b)) || JSON.stringify(a) === JSON.stringify(b)

const isRecord = (value: unknown): value is Record<string, unknown> =>
  typeof value === 'object' && value !== null && !Array.isArray(value)

/**
 * The draft after the server's copy changed from `reference` to `fresh`. A
 * field still as it is in `reference` was not touched, so it takes its value
 * in `fresh`; a touched one keeps the edit. Objects go field by field, so an
 * edited limit keeps a list changed meanwhile; arrays and other values are
 * one field each.
 *
 * `reference` is what the draft was compared with: the last copy after a
 * refetch, and what was sent after a save, so a field edited while the save
 * was on its way keeps that edit.
 */
export function rebaseDraft<T>(draft: T, reference: T, fresh: T): T {
  if (isRecord(draft) && isRecord(reference) && isRecord(fresh)) {
    const rebased: Record<string, unknown> = {}
    for (const key of new Set([
      ...Object.keys(draft),
      ...Object.keys(reference),
      ...Object.keys(fresh),
    ])) {
      const value = rebaseDraft(draft[key], reference[key], fresh[key])
      // A key removed from the draft, or gone from the new copy, stays gone:
      // a label deleted while a save was on its way is not shown blank. A
      // field both have, even unset, keeps its key, as forms compare keys.
      if (value !== undefined || (key in draft && key in fresh)) {
        rebased[key] = value
      }
    }
    return rebased as T
  }
  return same(draft, reference) ? fresh : draft
}

/**
 * An ISO 8601 timestamp as [milliseconds since the epoch for its whole
 * seconds, nanoseconds], so fractions finer than a millisecond still order it.
 * NaN when it cannot be read.
 */
function instant(timestamp: string | undefined): [number, number] {
  const match = /^(.*T\d{2}:\d{2}:\d{2})(?:\.(\d+))?(.*)$/.exec(timestamp ?? '')
  if (!match) return [NaN, 0]
  const [, whole, fraction = '', zone] = match
  return [Date.parse(whole + zone), Number(fraction.slice(0, 9).padEnd(9, '0'))]
}

/**
 * Whether `incoming` replaces `current` as the server's copy of a record: it
 * is another record, or not older by `updated_at` at its full precision. A
 * refetch that started before a save finished brings an older copy, which
 * does not. A copy whose time cannot be read replaces it.
 */
export function supersedes(
  incoming: { id: number; updated_at?: string },
  current: { id: number; updated_at?: string }
): boolean {
  if (incoming.id !== current.id) return true
  const [inSeconds, inNanos] = instant(incoming.updated_at)
  const [curSeconds, curNanos] = instant(current.updated_at)
  if (Number.isNaN(inSeconds) || Number.isNaN(curSeconds)) return true
  return (
    inSeconds > curSeconds || (inSeconds === curSeconds && inNanos >= curNanos)
  )
}
