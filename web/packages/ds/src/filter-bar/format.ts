// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import type {
  AnyFilterValue,
  ChipText,
  FilterField,
  FilterOption,
  NumberRangeField,
  RangeValue,
  TextOperator,
  TextValue,
} from './types'

export const OPERATOR_LABELS: Record<TextOperator, string> = {
  is: 'is',
  contains: 'contains',
  is_not: 'is not',
  not_contains: 'does not contain',
}

/** "12.3k": short enough for a right-aligned count column. */
export function compactCount(n: number): string {
  if (n >= 1_000_000) return `${trim(n / 1_000_000, 1)}M`
  if (n >= 10_000) return `${Math.round(n / 1_000)}k`
  if (n >= 1_000) return `${trim(n / 1_000, 1)}k`
  return n.toLocaleString()
}

function trim(n: number, digits: number): string {
  return Number(n.toFixed(digits)).toString()
}

/**
 * A quantity in the largest unit it reaches: "2 s", not "2000 ms"; "1.5 KB".
 * The value is in the field's API unit (the first, factor 1).
 */
export function formatQuantity(
  value: number,
  units: NumberRangeField['units']
): string {
  let unit = units[0]
  for (const candidate of units) {
    if (value >= candidate.factor && candidate.factor >= unit.factor) {
      unit = candidate
    }
  }
  return `${trim(value / unit.factor, 2)} ${unit.label}`
}

export function rangeText(value: RangeValue, units: NumberRangeField['units']) {
  const { min, max } = value
  if (min !== undefined && max !== undefined) {
    return `${formatQuantity(min, units)} – ${formatQuantity(max, units)}`
  }
  if (min !== undefined) return `≥ ${formatQuantity(min, units)}`
  if (max !== undefined) return `≤ ${formatQuantity(max, units)}`
  return ''
}

/** The words under a range editor: "At least 500 ms", "Between 500 ms and 2 s". */
export function rangeReadback(
  value: RangeValue,
  units: NumberRangeField['units']
): string {
  const { min, max } = value
  if (min !== undefined && max !== undefined) {
    return `Between ${formatQuantity(min, units)} and ${formatQuantity(max, units)}`
  }
  if (min !== undefined) return `At least ${formatQuantity(min, units)}`
  if (max !== undefined) return `At most ${formatQuantity(max, units)}`
  return 'Any'
}

export function optionLabel(
  value: string,
  options: readonly FilterOption[] | undefined
): string {
  return options?.find((option) => option.value === value)?.label ?? value
}

/**
 * The text of a chip, split into the muted prefix and the value:
 * `Country: Spain`, `Country: Spain +2`, `Path is /api`,
 * `Response time ≥ 500 ms`, `Bots only`.
 */
export function chipText(
  field: FilterField,
  value: AnyFilterValue,
  options?: readonly FilterOption[]
): ChipText {
  switch (field.kind) {
    case 'enum': {
      const list = Array.isArray(value) ? value : [value as string]
      const labels = list.map((item) =>
        optionLabel(item, options ?? field.options)
      )
      const text =
        labels.length > 2
          ? `${labels[0]} +${labels.length - 1}`
          : labels.join(', ')
      return { prefix: `${field.label}:`, value: text }
    }
    case 'text': {
      const { op, value: text } = value as TextValue
      return { prefix: `${field.label} ${OPERATOR_LABELS[op]}`, value: text }
    }
    case 'number':
      return { prefix: `${field.label}:`, value: String(value) }
    case 'number-range':
      return {
        prefix: field.label,
        value: rangeText(value as RangeValue, field.units),
      }
    case 'boolean':
      return { prefix: '', value: value ? field.trueLabel : field.falseLabel }
    case 'flag':
      return { prefix: '', value: field.activeLabel ?? field.label }
  }
}

export function chipString({ prefix, value }: ChipText): string {
  return prefix ? `${prefix} ${value}` : value
}

/**
 * The active filters as one phrase for an empty state:
 * "Status 500, Method POST and Response time ≥ 500 ms".
 */
export function filterSummary(texts: readonly ChipText[]): string {
  const parts = texts.map(({ prefix, value }) =>
    prefix ? `${prefix.replace(/:$/, '')} ${value}` : value
  )
  if (parts.length <= 1) return parts[0] ?? ''
  return `${parts.slice(0, -1).join(', ')} and ${parts[parts.length - 1]}`
}
