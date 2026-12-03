// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

/** One label a worker asks to add, remove or change (ADR-124). */
export interface LabelChange {
  key: string
  from: string | null
  to: string | null
}

function labelMap(labels: unknown): Record<string, unknown> {
  return labels && typeof labels === 'object' && !Array.isArray(labels)
    ? (labels as Record<string, unknown>)
    : {}
}

function text(value: unknown): string {
  return typeof value === 'string' ? value : JSON.stringify(value)
}

/** Whether the node waits for an operator to approve other labels. */
export function hasLabelRequest(node: { reported_labels?: unknown }): boolean {
  return node.reported_labels !== null && node.reported_labels !== undefined
}

/** What approving `requested` changes, sorted by key. */
export function labelChanges(
  current: unknown,
  requested: unknown
): LabelChange[] {
  const before = labelMap(current)
  const after = labelMap(requested)
  const has = (map: Record<string, unknown>, key: string) =>
    Object.prototype.hasOwnProperty.call(map, key)
  return [...new Set([...Object.keys(before), ...Object.keys(after)])]
    .sort()
    .filter(
      (key) =>
        has(before, key) !== has(after, key) ||
        JSON.stringify(before[key]) !== JSON.stringify(after[key])
    )
    .map((key) => {
      // `true` and `"true"` are different labels: shown as JSON when their
      // text alone would look the same.
      const same =
        has(before, key) &&
        has(after, key) &&
        text(before[key]) === text(after[key])
      const shown = same ? JSON.stringify : text
      return {
        key,
        from: has(before, key) ? shown(before[key]) : null,
        to: has(after, key) ? shown(after[key]) : null,
      }
    })
}
